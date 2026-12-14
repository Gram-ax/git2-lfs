use std::path::Path;
use std::pin::pin;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::Pointer;
use crate::object::ObjectWriter;

use async_trait::async_trait;

use futures::StreamExt;
use futures::future::Either;
use serde::Deserialize;
use serde::Serialize;
use tracing::*;

pub use download_progress::{DownloadProgress, DownloadSnapshot, DownloadTracker, OnDownloadProgress};
pub use dto::*;
pub use upload_progress::UploadProgress;

mod download_progress;
mod dto;
mod upload_progress;

use upload_progress::UploadMessage;
use upload_progress::UploadTracker;

#[cfg(all(feature = "reqwest-backend", not(target_family = "wasm")))]
pub mod reqwest;

pub const MEDIA_TYPE: &str = "application/vnd.git-lfs+json";

const DOWNLOAD_ATTEMPTS: usize = 3;
const UPLOAD_ATTEMPTS: usize = 3;

#[derive(thiserror::Error, Debug)]
pub enum RemoteError {
	#[error("access denied")]
	AccessDenied,

	#[error("object error: {0}")]
	ObjectError(String),

	#[error("not found")]
	NotFound,

	#[error("batch failed: {0}")]
	Batch(String),

	#[error("download failed: {0}")]
	Download(String),

	#[error("upload failed: {0}")]
	Upload(String),

	#[error("verify failed: {0}")]
	Verify(String),

	/// For [`LfsRemote`] implementations that check the checksum themselves; [`LfsClient`] reports a
	/// mismatch of what it wrote as [`RemoteError::Object`].
	#[error("checksum mismatch")]
	ChecksumMismatch,

	#[error(transparent)]
	Object(#[from] crate::object::ObjectWriteError),

	#[error("empty response")]
	EmptyResponse,

	#[error("url parse error: {0}")]
	UrlParse(#[from] url::ParseError),

	#[error("io: {0}")]
	Io(#[from] std::io::Error),

	#[error(transparent)]
	Custom(#[from] Box<dyn std::error::Error + Send + Sync>),
}

pub type Write = dyn std::io::Write + Send;
pub type Read = dyn std::io::Read + Send;

pub type OnProgress<'a> = dyn Fn(Progress) -> () + 'a;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Progress {
	Download(ProgressEvent),
	Verify(ProgressEvent),
	Upload(ProgressEvent),
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProgressEvent {
	pub total_objects: usize,
	pub total_bytes: usize,

	pub bytes_handled: usize,
	pub objects_handled: usize,

	pub next_object_size: usize,
}

impl Progress {
	pub fn total_objects(&self) -> usize {
		match self {
			Progress::Download(event) | Progress::Upload(event) | Progress::Verify(event) => event.total_objects,
		}
	}

	pub fn total_bytes(&self) -> usize {
		match self {
			Progress::Download(event) | Progress::Upload(event) | Progress::Verify(event) => event.total_bytes,
		}
	}

	pub fn bytes_handled(&self) -> usize {
		match self {
			Progress::Download(event) | Progress::Upload(event) | Progress::Verify(event) => event.bytes_handled,
		}
	}

	pub fn objects_handled(&self) -> usize {
		match self {
			Progress::Download(event) | Progress::Upload(event) | Progress::Verify(event) => event.objects_handled,
		}
	}

	pub fn next_object_size(&self) -> usize {
		match self {
			Progress::Download(event) | Progress::Upload(event) | Progress::Verify(event) => event.next_object_size,
		}
	}
}

#[async_trait]
pub trait LfsRemote: Send + Sync {
	async fn batch(&self, req: BatchRequest) -> Result<BatchResponse, RemoteError>;
	async fn download(&self, action: &ObjectAction, to: &mut Write, progress: &DownloadProgress<'_>) -> Result<Pointer, RemoteError>;
	/// Streams the file at `path` (`size` bytes) and reports through `progress` how much of it is sent; see [`UploadProgress`].
	async fn upload_file(&self, action: &ObjectAction, path: &Path, size: u64, progress: UploadProgress) -> Result<(), RemoteError>;
	async fn verify(&self, action: &ObjectAction, pointer: &Pointer) -> Result<(), RemoteError>;
}

pub struct LfsClient<'a, C: LfsRemote + Send + Sync> {
	repo: &'a git2::Repository,
	client: C,
	on_progress: Option<Box<OnProgress<'a>>>,
	download_tracker: Option<&'a DownloadTracker>,
	on_download_progress: Option<&'a OnDownloadProgress<'a>>,
	concurrency_limit: usize,
}

impl<'a, C: LfsRemote + Send + Sync> LfsClient<'a, C> {
	pub fn new(repo: &'a git2::Repository, client: C) -> Self {
		Self {
			repo,
			client,
			on_progress: None,
			download_tracker: None,
			on_download_progress: None,
			concurrency_limit: 1,
		}
	}

	pub fn concurrency_limit(self, concurrency_limit: usize) -> Self {
		Self { concurrency_limit, ..self }
	}

	pub fn on_progress(self, on_progress: Option<Box<OnProgress<'a>>>) -> Self {
		Self { on_progress, ..self }
	}

	pub fn track_downloads(self, tracker: &'a DownloadTracker) -> Self {
		Self {
			download_tracker: Some(tracker),
			..self
		}
	}

	/// Reports changed byte counts for each object, including a reset when a retry starts.
	pub fn on_download_progress(self, on_download_progress: Option<&'a OnDownloadProgress<'a>>) -> Self {
		Self {
			on_download_progress,
			..self
		}
	}

	pub async fn pull(&self, pointers: &[Pointer]) -> Result<(), RemoteError> {
		if pointers.is_empty() {
			return Ok(());
		}

		let request = BatchRequest {
			operation: "download".to_string(),
			transfers: vec!["basic".to_string()],
			objects: pointers
				.iter()
				.map(|p| BatchObject {
					oid: p.hex(),
					size: p.size() as u64,
				})
				.collect(),
			hash_algo: Some("sha256".to_string()),
		};

		let response = self.client.batch(request).await?;

		self.download_objects(response, pointers).await
	}

	pub async fn push(&self, pointers: &[Pointer]) -> Result<(), RemoteError> {
		if pointers.is_empty() {
			return Ok(());
		}

		let request = BatchRequest {
			operation: "upload".to_string(),
			transfers: vec!["basic".to_string()],
			objects: pointers
				.iter()
				.map(|p| BatchObject {
					oid: p.hex(),
					size: p.size() as u64,
				})
				.collect(),
			hash_algo: Some("sha256".to_string()),
		};

		let response = self.client.batch(request).await?;

		self.upload_objects(response, pointers).await
	}

	async fn download_objects(&self, response: BatchResponse, pointers: &[Pointer]) -> Result<(), RemoteError> {
		let repo_path = self.repo.path();
		let object_dir = repo_path.join("lfs/objects");
		crate::object::remove_stale_tmp_files(&object_dir);

		debug!(response = ?response, "download: got batch response");
		let total_objects = response.objects.len();
		let total_bytes = response.objects.iter().map(|o| o.size).sum::<u64>() as usize;

		let handled_bytes = AtomicUsize::new(0);
		let handled_objects = AtomicUsize::new(0);

		let futures = response.objects.into_iter().map(async |object| {
			let n = handled_objects.fetch_add(1, Ordering::Relaxed) + 1;
			if let Some(error) = object.error {
				return Err(RemoteError::ObjectError(format!("{} - {}", error.code, error.message)));
			}

			let Some(actions) = object.actions else {
				debug!(
					"download ({}/{}): server didn't want us to do anything with '{}' (actions is None); skip",
					n, total_objects, object.oid
				);
				return Ok(());
			};

			let download_action = actions.download.ok_or(RemoteError::EmptyResponse)?;

			if let Some(on_progress) = &self.on_progress {
				let event = ProgressEvent {
					total_objects,
					total_bytes,
					bytes_handled: handled_bytes.fetch_add(object.size as usize, Ordering::Relaxed),
					objects_handled: n - 1,
					next_object_size: object.size as usize,
				};

				on_progress(Progress::Download(event));
			}

			let pointer = pointers.iter().find(|p| p.hex() == object.oid).ok_or(RemoteError::NotFound)?;
			let progress = DownloadProgress::new(self.download_tracker, self.on_download_progress, repo_path, pointer);

			let retry_delay = Duration::from_millis(500);
			let mut attempt = 0;

			loop {
				attempt += 1;
				info!(url = %download_action.href, size = %pointer.size(), attempt = %attempt, "download ({}/{})", n, total_objects);

				// the object reaches its path only through commit, once it matches the pointer; a failed or
				// cancelled download drops the writer, which removes what was written so far
				let download = async {
					progress.received(0);
					let mut writer = ObjectWriter::create(&object_dir, pointer)?;
					self.client.download(&download_action, &mut writer, &progress).await?;
					writer.commit()?;
					Ok::<_, RemoteError>(())
				};

				match download.await {
					Ok(()) => break,
					Err(e) if attempt < DOWNLOAD_ATTEMPTS => {
						error!(path = %pointer.path().display(), error = %e, "download ({}/{}): failed, retrying", n, total_objects);
						std::thread::sleep(retry_delay);
					}
					// as before: an object that keeps failing is left missing, not turned into a failed pull, so a
					// clone or sync still completes and the object is pulled the next time it is needed
					Err(e) => {
						error!(path = %pointer.path().display(), error = %e, "download ({}/{}): failed {} times, giving up", n, total_objects, attempt);
						break;
					}
				}
			}

			Ok(())
		});

		let r = futures::stream::iter(futures)
			.buffer_unordered(self.concurrency_limit)
			.collect::<Vec<_>>()
			.await;

		for r in r.iter().filter_map(|r| r.as_ref().err()) {
			error!(error = %r, "download failed");
		}

		if let Some(res) = r.into_iter().find_map(|r| r.err()) {
			return Err(res);
		}

		Ok(())
	}

	async fn upload_objects(&self, response: BatchResponse, pointers: &[Pointer]) -> Result<(), RemoteError> {
		let object_dir = self.repo.path().join("lfs/objects");

		debug!(response = ?response, "upload: got batch response");

		let retry_delay = Duration::from_millis(500);
		let total = response.objects.len();

		// only the objects the server asked to upload count towards the totals, each under its index in the tracker
		let mut to_upload = 0;
		let objects = response
			.objects
			.into_iter()
			.map(|object| {
				let wants_upload = object.error.is_none() && object.actions.as_ref().is_some_and(|a| a.upload.is_some());
				let index = wants_upload.then(|| {
					to_upload += 1;
					to_upload - 1
				});
				(index, object)
			})
			.collect::<Vec<_>>();

		let mut tracker = UploadTracker::new(objects.iter().filter(|(index, _)| index.is_some()).map(|(_, o)| o.size as usize));
		let (tx, mut rx) = futures::channel::mpsc::unbounded();

		let futures = objects.into_iter().enumerate().map(async |(i, (index, object))| {
			let n = i + 1;

			if let Some(error) = object.error.as_ref() {
				return Err(RemoteError::ObjectError(format!("{} - {}", error.code, error.message)));
			}

			let Some(actions) = object.actions.as_ref() else {
				debug!(
					"upload ({}/{}): server didn't want us to do anything with '{}' (actions is None); skip",
					n, total, object.oid
				);
				return Ok(());
			};

			let pointer = pointers.iter().find(|p| p.hex() == object.oid).ok_or(RemoteError::NotFound)?;
			let rel_object_path = pointer.path();

			if let (Some(index), Some(upload_action)) = (index, actions.upload.as_ref()) {
				let object_path = object_dir.join(&rel_object_path);
				let size = std::fs::metadata(&object_path)?.len();

				let mut last_err = None;

				for attempt in 0..UPLOAD_ATTEMPTS {
					debug!(url = %upload_action.href, size = %size, attempt = %attempt, "upload ({}/{})", n, total);
					let progress = UploadProgress::new(index, attempt, tx.clone());
					match self.client.upload_file(upload_action, &object_path, size, progress).await {
						Ok(()) => {
							_ = tx.unbounded_send(UploadMessage::Uploaded { object: index });
							last_err = None;
							break;
						}
						Err(e) if attempt + 1 < UPLOAD_ATTEMPTS => {
							error!(error = %e, "upload ({}/{}): failed, retrying", n, total);
							last_err = Some(e);
							std::thread::sleep(retry_delay);
						}
						Err(e) => {
							error!(error = %e, "upload ({}/{}): failed {} times, giving up", n, total, attempt + 1);
							last_err = Some(e);
						}
					}
				}

				if let Some(err) = last_err {
					return Err(err);
				}
			}

			if let Some(verify_action) = actions.verify.as_ref() {
				info!(path = %rel_object_path.display(), verify = %verify_action.href, "upload ({}/{}): verifying lfs object", n, total);
				self.client.verify(verify_action, pointer).await?;
			}

			Ok(())
		});

		// `on_progress` is not `Send`, so events go out here, in the task that runs the push
		let mut emit = |message| {
			if let (Some(on_progress), Some(event)) = (&self.on_progress, tracker.handle(message)) {
				on_progress(event);
			}
		};

		let uploads = futures::stream::iter(futures)
			.buffer_unordered(self.concurrency_limit)
			.collect::<Vec<_>>();
		let drain = async {
			while let Some(message) = rx.next().await {
				emit(message);
			}
		};

		let r = match futures::future::select(pin!(uploads), pin!(drain)).await {
			Either::Left((r, _)) => r,
			// `tx` is alive, so the channel doesn't close
			Either::Right(((), uploads)) => uploads.await,
		};

		// not waiting for the channel to close: an upload may keep its `UploadProgress` past its end, as hyper
		// does with a request body
		while let Ok(Some(message)) = rx.try_next() {
			emit(message);
		}

		for r in r.iter().filter_map(|r| r.as_ref().err()) {
			error!(error = %r, "upload failed");
		}

		if let Some(res) = r.into_iter().find_map(|r| r.err()) {
			return Err(res);
		}

		Ok(())
	}
}
