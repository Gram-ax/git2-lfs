use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use git2::AttrValue;
use git2::CustomFilter;
use git2::FilterCheck;
use git2::FilterMode;
use git2::FilterRepository;
use git2::FilterSource;
use git2::FilterStream;
use git2::FilterWriter;
use tracing::*;

use crate::Error;
use crate::POINTER_ROUGH_LEN;
use crate::Pointer;
use crate::object::IO_BUF_SIZE;
use crate::object::StagingObjectWriter;

/// Maximum bytes `clean` buffers in memory before spilling to a temporary file
/// in `.git/lfs/tmp`. Files at or below this threshold are hashed in memory so
/// re-cleaning an already-stored object performs zero disk/OPFS writes; larger
/// files stream straight to disk so RAM stays bounded.
const CLEAN_SPILL_THRESHOLD: usize = 2 * 1024 * 1024;

#[derive(Default, Clone, Debug)]
pub struct LfsBuilder {
	exts: Option<HashSet<String>>,
	max_file_size: Option<u64>,
}

pub struct Lfs<'a> {
	config: &'a LfsBuilder,
	repo: FilterRepository<'a>,
}

impl<'a> Lfs<'a> {
	pub fn new(repo: FilterRepository<'a>, config: &'a LfsBuilder) -> Self {
		Self { config, repo }
	}

	pub fn check(self, path: &Path) -> Result<bool, Error> {
		if let Some(exts) = &self.config.exts
			&& let Some(ext) = path.extension().and_then(|value| value.to_str())
		{
			return Ok(exts.contains(ext));
		}

		if let Some(max_file_size) = self.config.max_file_size {
			let full_path = match self.repo.workdir() {
				Some(workdir) => workdir.join(path),
				None => path.to_path_buf(),
			};
			let size = full_path.metadata()?.len();
			return Ok(size <= max_file_size);
		}

		Ok(false)
	}
}

struct LfsFilter {
	attributes: String,
	config: LfsBuilder,
}

enum LfsStream {
	Clean {
		object_dir: PathBuf,
		path: PathBuf,
		state: CleanState,
	},
	Smudge {
		object_dir: PathBuf,
		path: PathBuf,
		state: SmudgeState,
	},
}

enum CleanState {
	/// Buffering up to `CLEAN_SPILL_THRESHOLD` bytes in memory so empty files,
	/// existing LFS pointers, and already-stored medium files never touch `.git/lfs/tmp`.
	Buffering(Vec<u8>),
	/// Streaming bytes directly into `.git/lfs/tmp/*.part` while hashing.
	Streaming(StagingObjectWriter),
}

enum SmudgeState {
	/// Buffering up to `POINTER_ROUGH_LEN.end` bytes to parse an LFS pointer.
	Buffering(Vec<u8>),
	/// Input exceeded pointer size; forwarding chunks unmodified downstream.
	Passthrough,
}

impl LfsStream {
	fn map_err(path: &Path, op: &str, err: Error) -> git2::Error {
		let msg = crate::report_error(&err);
		error!(path = %path.display(), "error {} lfs: {}", op, msg);
		git2::Error::from_str(&msg)
	}

	fn write_clean(
		object_dir: &Path,
		state: &mut CleanState,
		data: &[u8],
	) -> Result<(), Error> {
		if data.is_empty() {
			return Ok(());
		}

		match state {
			CleanState::Streaming(writer) => {
				writer.write_all(data)?;
				Ok(())
			}
			CleanState::Buffering(buf) => {
				if buf.len() + data.len() <= CLEAN_SPILL_THRESHOLD {
					buf.extend_from_slice(data);
					return Ok(());
				}

				let mut writer = StagingObjectWriter::create(object_dir)?;
				writer.write_all(buf)?;
				writer.write_all(data)?;
				*state = CleanState::Streaming(writer);
				Ok(())
			}
		}
	}

	fn close_clean(
		object_dir: &Path,
		state: CleanState,
		next: &mut FilterWriter<'_>,
	) -> Result<(), Error> {
		match state {
			CleanState::Buffering(buf) => {
				if buf.is_empty() {
					info!("clean: passing through zero-sized object");
					return Ok(());
				}

				if buf.len() <= POINTER_ROUGH_LEN.end && Pointer::is_pointer(&buf) {
					warn!("clean: will not add a pointer file pointing to another pointer");
					next.write_bytes(&buf)?;
					return Ok(());
				}

				let pointer = Pointer::from_blob_bytes(&buf)?;
				if !pointer.is_object_present(object_dir) {
					pointer.write_blob_bytes(object_dir, &buf)?;
				} else {
					debug!(path = %pointer.path().display(), "object already exists, skipping");
				}
				pointer.write_pointer(next)?;
				Ok(())
			}
			CleanState::Streaming(writer) => {
				let pointer = writer.commit()?;
				pointer.write_pointer(next)?;
				Ok(())
			}
		}
	}

	fn write_smudge(
		state: &mut SmudgeState,
		data: &[u8],
		next: &mut FilterWriter<'_>,
	) -> Result<(), Error> {
		if data.is_empty() {
			return Ok(());
		}

		match state {
			SmudgeState::Passthrough => {
				next.write_bytes(data)?;
				Ok(())
			}
			SmudgeState::Buffering(buf) => {
				if buf.len() + data.len() <= POINTER_ROUGH_LEN.end {
					buf.extend_from_slice(data);
					return Ok(());
				}

				debug!("not a lfs pointer (exceeded max pointer length), passing through");
				next.write_bytes(buf)?;
				next.write_bytes(data)?;
				*state = SmudgeState::Passthrough;
				Ok(())
			}
		}
	}

	fn close_smudge(
		object_dir: &Path,
		state: SmudgeState,
		next: &mut FilterWriter<'_>,
	) -> Result<(), Error> {
		let SmudgeState::Buffering(buf) = state else {
			return Ok(());
		};

		if buf.is_empty() {
			info!("smudge: passing through zero-sized object");
			return Ok(());
		}

		let Some(pointer) = Pointer::from_str_short(&buf) else {
			debug!("not a lfs pointer, passing through");
			next.write_bytes(&buf)?;
			return Ok(());
		};

		let path = object_dir.join(pointer.path());
		if !pointer.is_object_present(object_dir) {
			debug!(
				path = %path.strip_prefix(object_dir).unwrap_or(&path).display(),
				"object not found or incomplete, skipping"
			);
			next.write_bytes(&buf)?;
			return Ok(());
		}

		debug!(
			path = %path.strip_prefix(object_dir).unwrap_or(&path).display(),
			"reading lfs object"
		);

		let mut file = File::open(&path)?;
		let mut chunk = vec![0u8; IO_BUF_SIZE];
		loop {
			let n = match file.read(&mut chunk) {
				Ok(0) => break,
				Ok(n) => n,
				Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
				Err(err) => return Err(err.into()),
			};
			next.write_bytes(&chunk[..n])?;
		}

		Ok(())
	}
}

impl FilterStream for LfsStream {
	fn write(&mut self, data: &[u8], next: &mut FilterWriter<'_>) -> Result<(), git2::Error> {
		match self {
			LfsStream::Clean { object_dir, path, state } => {
				Self::write_clean(object_dir, state, data).map_err(|e| Self::map_err(path, "cleaning", e))
			}
			LfsStream::Smudge { path, state, .. } => {
				Self::write_smudge(state, data, next).map_err(|e| Self::map_err(path, "smudging", e))
			}
		}
	}

	fn close(self, next: &mut FilterWriter<'_>) -> Result<(), git2::Error> {
		match self {
			LfsStream::Clean { object_dir, path, state } => {
				Self::close_clean(&object_dir, state, next).map_err(|e| Self::map_err(&path, "cleaning", e))
			}
			LfsStream::Smudge { object_dir, path, state } => {
				Self::close_smudge(&object_dir, state, next).map_err(|e| Self::map_err(&path, "smudging", e))
			}
		}
	}
}

impl CustomFilter for LfsFilter {
	type Payload = ();
	type Stream = LfsStream;

	fn attributes(&self) -> &str {
		&self.attributes
	}

	fn check(&self, src: &FilterSource<'_>, attrs: &[AttrValue<'_>]) -> Result<FilterCheck<()>, git2::Error> {
		if attrs
			.iter()
			.any(|attr| !matches!(attr, AttrValue::Unspecified | AttrValue::False))
		{
			return Ok(FilterCheck::Apply(()));
		}

		let lfs = Lfs::new(src.repo(), &self.config);

		let Some(path) = src.path() else {
			warn!("filter didn't provide a path, skipping");
			return Ok(FilterCheck::Passthrough);
		};

		match lfs.check(path) {
			Ok(true) => Ok(FilterCheck::Apply(())),
			Ok(false) => Ok(FilterCheck::Passthrough),
			Err(e) => {
				error!(path = %path.display(), "error checking lfs: {}", crate::report_error(&e));
				Err(git2::Error::from_str(&crate::report_error(&e)))
			}
		}
	}

	fn stream(&self, _payload: &mut (), src: &FilterSource<'_>) -> Result<LfsStream, git2::Error> {
		let object_dir = src.repo().path().join("lfs/objects");
		let path = src.path().map(Path::to_path_buf).unwrap_or_default();

		Ok(match src.mode() {
			FilterMode::Clean => LfsStream::Clean {
				object_dir,
				path,
				state: CleanState::Buffering(Vec::new()),
			},
			FilterMode::Smudge => LfsStream::Smudge {
				object_dir,
				path,
				state: SmudgeState::Buffering(Vec::new()),
			},
		})
	}
}

impl LfsBuilder {
	pub fn with_file_extensions(mut self, exts: &[&str]) -> Self {
		self.exts = Some(exts.iter().map(|ext| ext.to_string()).collect());
		self
	}

	pub fn with_max_file_size(mut self, max_file_size: u64) -> Self {
		self.max_file_size = Some(max_file_size);
		self
	}

	pub fn install(self, attributes: &str) -> Result<(), Error> {
		let filter = LfsFilter {
			attributes: attributes.to_owned(),
			config: self,
		};

		// SAFETY: installed once during application initialization before concurrent git usage.
		unsafe {
			git2::filter::register("lfs", filter, 1)?;
		}
		Ok(())
	}
}
