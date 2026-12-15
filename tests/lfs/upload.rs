//! Uploads report how far they have got inside each object, not only object by object.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use git2_lfs::Pointer;
use git2_lfs::remote::reqwest::ReqwestLfsClient;
use git2_lfs::remote::*;
use rstest::rstest;
use tempfile::TempDir;
use url::Url;

use crate::repo;
use crate::sandbox;

const CHUNK: usize = 1024;

/// A push that doesn't end by then is taken for hung.
const PUSH_TIMEOUT: Duration = Duration::from_secs(20);

/// What the server asks for an object in its batch response.
#[derive(Clone, Copy)]
enum Ask {
	Upload,
	UploadAndVerify,
	/// No actions: the server has the object.
	Nothing,
	Verify,
}

/// How the remote takes one upload attempt.
#[derive(Clone)]
enum Take {
	/// Reports every chunk and yields after it, as a transport that blocks while it sends has to.
	Object,
	/// Reports chunks up to this many bytes, then the connection breaks.
	BreakAfter(usize),
	/// Reports every chunk from another thread, as a body sent by another task does, and keeps its
	/// `UploadProgress` after the upload is over.
	FromThreadAndKeep,
}

struct MockObject {
	pointer: Pointer,
	ask: Ask,
}

struct MockRemote {
	objects: Vec<MockObject>,
	/// One entry per attempt; the last one repeats.
	plan: Mutex<VecDeque<Take>>,
	/// What `on_progress` got so far.
	events: Arc<Mutex<Vec<Progress>>>,
	/// `bytes_handled` of the last event right after each report of a chunk.
	seen_after_report: Mutex<Vec<usize>>,
	kept: Mutex<Vec<UploadProgress>>,
	uploads: AtomicUsize,
	verifies: AtomicUsize,
}

impl MockRemote {
	fn new(objects: Vec<MockObject>, plan: &[Take]) -> Self {
		Self {
			objects,
			plan: Mutex::new(plan.iter().cloned().collect()),
			events: Arc::new(Mutex::new(vec![])),
			seen_after_report: Mutex::new(vec![]),
			kept: Mutex::new(vec![]),
			uploads: AtomicUsize::new(0),
			verifies: AtomicUsize::new(0),
		}
	}

	fn next(&self) -> Take {
		let mut plan = self.plan.lock().unwrap();
		if plan.len() > 1 {
			plan.pop_front().unwrap()
		} else {
			plan.front().unwrap().clone()
		}
	}

	fn pointers(&self) -> Vec<Pointer> {
		self.objects.iter().map(|o| o.pointer).collect()
	}

	fn events(&self) -> Vec<Progress> {
		self.events.lock().unwrap().clone()
	}

	fn last_bytes_handled(&self) -> usize {
		self.events.lock().unwrap().last().map(|e| e.bytes_handled()).unwrap_or_default()
	}
}

fn action(href: String) -> ObjectAction {
	ObjectAction {
		href,
		header: HashMap::new(),
		expires_in: None,
		expires_at: None,
	}
}

fn chunk_ends(size: usize, chunk: usize) -> Vec<usize> {
	(1..=size.div_ceil(chunk)).map(|i| (i * chunk).min(size)).collect()
}

#[async_trait]
impl LfsRemote for MockRemote {
	async fn batch(&self, _req: BatchRequest) -> Result<BatchResponse, RemoteError> {
		let objects = self
			.objects
			.iter()
			.map(|o| {
				let href = format!("https://lfs.invalid/{}", o.pointer.hex());
				let upload = matches!(o.ask, Ask::Upload | Ask::UploadAndVerify).then(|| action(href.clone()));
				let verify = matches!(o.ask, Ask::Verify | Ask::UploadAndVerify).then(|| action(href.clone()));

				BatchResponseObject {
					oid: o.pointer.hex(),
					size: o.pointer.size() as u64,
					authenticated: None,
					error: None,
					actions: (!matches!(o.ask, Ask::Nothing)).then_some(ObjectActions {
						download: None,
						upload,
						verify,
					}),
				}
			})
			.collect();

		Ok(BatchResponse {
			transfer: None,
			hash_algo: None,
			objects,
		})
	}

	async fn download(&self, _action: &ObjectAction, _to: &mut Write, _progress: &DownloadProgress<'_>) -> Result<Pointer, RemoteError> {
		unreachable!("the tests only upload")
	}

	async fn upload_file(&self, _action: &ObjectAction, path: &Path, size: u64, progress: UploadProgress) -> Result<(), RemoteError> {
		self.uploads.fetch_add(1, Ordering::SeqCst);
		assert_eq!(std::fs::metadata(path)?.len(), size);
		let size = size as usize;

		match self.next() {
			Take::Object => {
				for end in chunk_ends(size, CHUNK) {
					progress.sent_and_yield(end).await;
					self.seen_after_report.lock().unwrap().push(self.last_bytes_handled());
				}
				Ok(())
			}
			Take::BreakAfter(n) => {
				for end in chunk_ends(n, CHUNK) {
					progress.sent_and_yield(end).await;
				}
				Err(RemoteError::Upload("connection reset".to_string()))
			}
			Take::FromThreadAndKeep => {
				self.kept.lock().unwrap().push(progress.clone());

				let (done, sent) = futures::channel::oneshot::channel();
				std::thread::spawn(move || {
					for end in chunk_ends(size, CHUNK) {
						progress.sent(end);
						std::thread::sleep(Duration::from_millis(1));
					}
					_ = done.send(());
				});

				sent.await.unwrap();
				Ok(())
			}
		}
	}

	async fn verify(&self, _action: &ObjectAction, _pointer: &Pointer) -> Result<(), RemoteError> {
		self.verifies.fetch_add(1, Ordering::SeqCst);
		Ok(())
	}
}

#[async_trait]
impl LfsRemote for &MockRemote {
	async fn batch(&self, req: BatchRequest) -> Result<BatchResponse, RemoteError> {
		(*self).batch(req).await
	}

	async fn download(&self, action: &ObjectAction, to: &mut Write, progress: &DownloadProgress<'_>) -> Result<Pointer, RemoteError> {
		(*self).download(action, to, progress).await
	}

	async fn upload_file(&self, action: &ObjectAction, path: &Path, size: u64, progress: UploadProgress) -> Result<(), RemoteError> {
		(*self).upload_file(action, path, size, progress).await
	}

	async fn verify(&self, action: &ObjectAction, pointer: &Pointer) -> Result<(), RemoteError> {
		(*self).verify(action, pointer).await
	}
}

/// Puts `content` into the repository's lfs objects, as `git add` of an lfs file does.
fn store(repo: &git2::Repository, content: &[u8]) -> Pointer {
	let pointer = Pointer::from_blob_bytes(content).unwrap();
	let path = repo.path().join("lfs/objects").join(pointer.path());
	std::fs::create_dir_all(path.parent().unwrap()).unwrap();
	std::fs::write(path, content).unwrap();
	pointer
}

fn content(size: usize, seed: usize) -> Vec<u8> {
	(0..size).map(|i| ((i + seed) * 31 % 251) as u8).collect()
}

async fn push<C: LfsRemote>(
	repo: &git2::Repository,
	client: C,
	pointers: &[Pointer],
	events: Arc<Mutex<Vec<Progress>>>,
	concurrency: usize,
) -> Result<(), RemoteError> {
	let client = LfsClient::new(repo, client)
		.concurrency_limit(concurrency)
		.on_progress(Some(Box::new(move |event| events.lock().unwrap().push(event))));

	tokio::time::timeout(PUSH_TIMEOUT, client.push(pointers)).await.expect("the push hung")
}

fn assert_monotonic(events: &[Progress]) {
	for pair in events.windows(2) {
		assert!(
			pair[1].bytes_handled() >= pair[0].bytes_handled() && pair[1].objects_handled() >= pair[0].objects_handled(),
			"went back: {:?} -> {:?}",
			pair[0],
			pair[1]
		);
	}
}

fn assert_last_is_final(events: &[Progress], total_objects: usize, total_bytes: usize) {
	let last = events.last().expect("no events");
	assert_eq!((last.objects_handled(), last.total_objects()), (total_objects, total_objects));
	assert_eq!((last.bytes_handled(), last.total_bytes()), (total_bytes, total_bytes));
}

/// `bytes_handled` of the events before the first object is uploaded.
fn in_flight(events: &[Progress]) -> Vec<usize> {
	events.iter().filter(|e| e.objects_handled() == 0).map(|e| e.bytes_handled()).collect()
}

#[rstest]
#[tokio::test]
async fn upload_reports_every_chunk_while_object_uploads(_sandbox: TempDir, #[with(&_sandbox)] repo: git2::Repository) -> anyhow::Result<()> {
	let size = CHUNK * 10 + 17;
	let pointer = store(&repo, &content(size, 0));
	let remote = MockRemote::new(vec![MockObject { pointer, ask: Ask::Upload }], &[Take::Object]);
	let events = remote.events.clone();

	push(&repo, &remote, &remote.pointers(), events, 1).await?;

	assert_eq!(
		*remote.seen_after_report.lock().unwrap(),
		chunk_ends(size, CHUNK),
		"each report reaches on_progress before the upload goes on"
	);

	let events = remote.events();
	assert!(events.iter().all(|e| e.total_objects() == 1 && e.total_bytes() == size));
	assert_monotonic(&events);
	assert_eq!(in_flight(&events), chunk_ends(size, CHUNK));
	assert_last_is_final(&events, 1, size);

	Ok(())
}

#[rstest]
#[tokio::test]
async fn upload_counts_only_objects_server_asks_to_upload(_sandbox: TempDir, #[with(&_sandbox)] repo: git2::Repository) -> anyhow::Result<()> {
	let uploaded = [CHUNK * 3, CHUNK * 2 + 3];
	let objects = vec![
		MockObject {
			pointer: store(&repo, &content(uploaded[0], 1)),
			ask: Ask::Upload,
		},
		MockObject {
			pointer: store(&repo, &content(5000, 2)),
			ask: Ask::Nothing,
		},
		MockObject {
			pointer: store(&repo, &content(700, 3)),
			ask: Ask::Verify,
		},
		MockObject {
			pointer: store(&repo, &content(uploaded[1], 4)),
			ask: Ask::UploadAndVerify,
		},
	];
	let remote = MockRemote::new(objects, &[Take::Object]);
	let events = remote.events.clone();
	let total_bytes = uploaded.iter().sum::<usize>();

	push(&repo, &remote, &remote.pointers(), events, 1).await?;

	assert_eq!(remote.uploads.load(Ordering::SeqCst), 2);
	assert_eq!(remote.verifies.load(Ordering::SeqCst), 2);

	let events = remote.events();
	for event in &events {
		assert!(matches!(event, Progress::Upload(_)), "{event:?}");
		assert_eq!((event.total_objects(), event.total_bytes()), (2, total_bytes), "{event:?}");
	}

	assert_monotonic(&events);
	assert_last_is_final(&events, 2, total_bytes);

	Ok(())
}

#[rstest]
#[tokio::test]
async fn upload_retry_reports_from_zero(_sandbox: TempDir, #[with(&_sandbox)] repo: git2::Repository) -> anyhow::Result<()> {
	let size = CHUNK * 8;
	let pointer = store(&repo, &content(size, 5));
	let remote = MockRemote::new(
		vec![MockObject { pointer, ask: Ask::Upload }],
		&[Take::BreakAfter(CHUNK * 5), Take::Object],
	);
	let events = remote.events.clone();

	push(&repo, &remote, &remote.pointers(), events, 1).await?;

	assert_eq!(remote.uploads.load(Ordering::SeqCst), 2);

	let events = remote.events();
	let retry = events
		.windows(2)
		.position(|pair| pair[1].bytes_handled() < pair[0].bytes_handled())
		.expect("the retry starts over")
		+ 1;

	let (first, second) = events.split_at(retry);
	assert_monotonic(first);
	assert_monotonic(second);
	assert_eq!(first.last().unwrap().bytes_handled(), CHUNK * 5);
	assert_eq!(second[0].bytes_handled(), CHUNK, "the failed attempt's bytes are replaced, not added to");

	assert_last_is_final(&events, 1, size);

	Ok(())
}

#[rstest]
#[tokio::test]
async fn upload_bytes_of_objects_in_flight_add_up(_sandbox: TempDir, #[with(&_sandbox)] repo: git2::Repository) -> anyhow::Result<()> {
	let sizes = [CHUNK * 6, CHUNK * 3 + 5];
	let objects = sizes
		.iter()
		.enumerate()
		.map(|(i, size)| MockObject {
			pointer: store(&repo, &content(*size, i)),
			ask: Ask::Upload,
		})
		.collect();
	let remote = MockRemote::new(objects, &[Take::Object]);
	let events = remote.events.clone();
	let total_bytes = sizes.iter().sum::<usize>();

	push(&repo, &remote, &remote.pointers(), events, 2).await?;

	let events = remote.events();
	assert_monotonic(&events);
	// before either object is uploaded, more is sent than the larger one holds: both count
	assert!(
		in_flight(&events).into_iter().any(|bytes| bytes > sizes[0]),
		"the bytes of both objects add up: {events:?}"
	);

	assert_last_is_final(&events, 2, total_bytes);

	Ok(())
}

/// An `UploadProgress` kept after its upload holds the channel open; the push must end anyway.
#[rstest]
#[tokio::test]
async fn upload_reported_from_another_thread_ends_with_progress_kept(
	_sandbox: TempDir,
	#[with(&_sandbox)] repo: git2::Repository,
) -> anyhow::Result<()> {
	let sizes = [CHUNK * 4 + 1, CHUNK * 2];
	let objects = sizes
		.iter()
		.enumerate()
		.map(|(i, size)| MockObject {
			pointer: store(&repo, &content(*size, i + 10)),
			ask: Ask::Upload,
		})
		.collect();
	let remote = MockRemote::new(objects, &[Take::FromThreadAndKeep]);
	let events = remote.events.clone();
	let total_bytes = sizes.iter().sum::<usize>();

	push(&repo, &remote, &remote.pointers(), events, 1).await?;

	let events = remote.events();
	assert_monotonic(&events);
	assert_eq!(in_flight(&events), chunk_ends(sizes[0], CHUNK));
	assert_last_is_final(&events, 2, total_bytes);

	let kept = remote.kept.lock().unwrap();
	assert_eq!(kept.len(), 2);
	kept[0].sent(1);
	assert_eq!(remote.events().len(), events.len(), "a report after the push goes nowhere");

	Ok(())
}

struct CapturedRequest {
	head: Vec<String>,
	body: Vec<u8>,
}

impl CapturedRequest {
	fn header(&self, name: &str) -> Option<&str> {
		self.headers(name).into_iter().next()
	}

	fn headers(&self, name: &str) -> Vec<&str> {
		self.head
			.iter()
			.skip(1)
			.filter_map(|line| {
				let (key, value) = line.split_once(':')?;
				key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
			})
			.collect()
	}
}

fn response(status: &str, headers: &str, body: &str) -> String {
	format!(
		"HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
		body.len()
	)
}

/// Serves `responses` one request per connection, in order, and hands every request over.
fn serve(listener: TcpListener, responses: Vec<String>) -> std::sync::mpsc::Receiver<CapturedRequest> {
	let (tx, rx) = std::sync::mpsc::channel();

	std::thread::spawn(move || {
		for response in responses {
			let (stream, _) = listener.accept().unwrap();
			let mut reader = BufReader::new(stream.try_clone().unwrap());

			let mut head = vec![];
			loop {
				let mut line = String::new();
				reader.read_line(&mut line).unwrap();
				let line = line.trim_end().to_string();
				if line.is_empty() {
					break;
				}
				head.push(line);
			}

			let mut request = CapturedRequest { head, body: vec![] };
			let len = request.header("content-length").map(|l| l.parse::<usize>().unwrap()).unwrap_or_default();
			request.body = vec![0; len];
			reader.read_exact(&mut request.body).unwrap();

			std::io::Write::write_all(&mut &stream, response.as_bytes()).unwrap();
			tx.send(request).unwrap();
		}
	});

	rx
}

#[rstest]
#[case::direct(false)]
#[case::redirected(true)]
#[tokio::test]
async fn reqwest_upload_streams_body_with_content_length(
	#[case] redirected: bool,
	_sandbox: TempDir,
	#[with(&_sandbox)] repo: git2::Repository,
) -> anyhow::Result<()> {
	const BODY_CHUNK: usize = 64 * 1024;

	let size = BODY_CHUNK * 3 + 5;
	let object = content(size, 7);
	let pointer = store(&repo, &object);

	let listener = TcpListener::bind("127.0.0.1:0")?;
	let base = format!("http://{}", listener.local_addr()?);
	let batch = serde_json::json!({
		"objects": [{
			"oid": pointer.hex(),
			"size": size,
			"actions": {
				"upload": {
					"href": format!("{base}/upload/{}", pointer.hex()),
					"header": { "X-Test": "yes", "Authorization": "Basic dGVzdA==" }
				}
			}
		}]
	});

	let mut responses = vec![response("200 OK", &format!("Content-Type: {MEDIA_TYPE}\r\n"), &batch.to_string())];
	if redirected {
		let location = format!("Location: /moved/{}\r\n", pointer.hex());
		responses.push(response("307 Temporary Redirect", &location, ""));
	}
	responses.push(response("200 OK", "", ""));
	let requests = serve(listener, responses);

	let client = ReqwestLfsClient::new(Url::parse(&format!("{base}/repo.git/info/lfs"))?, None);
	let events = Arc::new(Mutex::new(vec![]));
	push(&repo, client, &[pointer], events.clone(), 1).await?;

	let batch = requests.recv_timeout(PUSH_TIMEOUT)?;
	assert_eq!(batch.head[0], "POST /repo.git/info/lfs/objects/batch HTTP/1.1");

	if redirected {
		let first = requests.recv_timeout(PUSH_TIMEOUT)?;
		assert_eq!(first.head[0], format!("PUT /upload/{} HTTP/1.1", pointer.hex()));
	}

	let upload = requests.recv_timeout(PUSH_TIMEOUT)?;
	let path = if redirected { "moved" } else { "upload" };
	assert_eq!(upload.head[0], format!("PUT /{path}/{} HTTP/1.1", pointer.hex()));
	assert_eq!(upload.header("content-length"), Some(size.to_string().as_str()));
	assert_eq!(upload.header("transfer-encoding"), None, "the body goes out with a length, not chunked");
	assert_eq!(upload.header("user-agent"), Some("gx-lfs/0.0.0"));
	assert_eq!(upload.header("x-test"), Some("yes"), "the action's headers go along");
	assert_eq!(
		upload.header("authorization"),
		Some("Basic dGVzdA=="),
		"a redirect on the same host keeps them all"
	);
	assert!(upload.body == object, "the body is the object, byte for byte");

	let events = events.lock().unwrap();
	let sends = if redirected { 2 } else { 1 };
	assert_eq!(
		in_flight(&events),
		chunk_ends(size, BODY_CHUNK).repeat(sends),
		"every chunk of the body is reported, and a redirected send counts from 0 again"
	);
	assert_last_is_final(&events, 1, size);

	Ok(())
}

#[rstest]
#[tokio::test]
async fn upload_returns_error_after_three_failed_attempts(_sandbox: TempDir, #[with(&_sandbox)] repo: git2::Repository) -> anyhow::Result<()> {
	let size = CHUNK * 6;
	let pointer = store(&repo, &content(size, 11));
	let remote = MockRemote::new(
		vec![MockObject {
			pointer,
			ask: Ask::UploadAndVerify,
		}],
		&[Take::BreakAfter(CHUNK * 2)],
	);
	let events = remote.events.clone();

	let res = push(&repo, &remote, &remote.pointers(), events, 1).await;

	assert!(matches!(res, Err(RemoteError::Upload(_))), "expected upload error, got {res:?}");
	assert_eq!(remote.uploads.load(Ordering::SeqCst), 3);
	assert_eq!(remote.verifies.load(Ordering::SeqCst), 0, "verify must not run when upload fails");

	Ok(())
}

#[rstest]
#[tokio::test]
async fn reqwest_upload_propagates_error_after_three_500_responses(
	_sandbox: TempDir,
	#[with(&_sandbox)] repo: git2::Repository,
) -> anyhow::Result<()> {
	const BODY_CHUNK: usize = 64 * 1024;

	let size = BODY_CHUNK * 2 + 13;
	let object = content(size, 19);
	let pointer = store(&repo, &object);

	let listener = TcpListener::bind("127.0.0.1:0")?;
	let base = format!("http://{}", listener.local_addr()?);
	let batch = serde_json::json!({
		"objects": [{
			"oid": pointer.hex(),
			"size": size,
			"actions": {
				"upload": {
					"href": format!("{base}/upload/{}", pointer.hex())
				}
			}
		}]
	});

	let responses = vec![
		response("200 OK", &format!("Content-Type: {MEDIA_TYPE}\r\n"), &batch.to_string()),
		response("500 Internal Server Error", "", "server error 1"),
		response("500 Internal Server Error", "", "server error 2"),
		response("500 Internal Server Error", "", "server error 3"),
	];
	let requests = serve(listener, responses);

	let client = ReqwestLfsClient::new(Url::parse(&format!("{base}/repo.git/info/lfs"))?, None);
	let events = Arc::new(Mutex::new(vec![]));
	let res = push(&repo, client, &[pointer], events, 1).await;

	assert!(
		matches!(&res, Err(RemoteError::Upload(msg)) if msg.contains("500")),
		"expected 500 upload error, got {res:?}"
	);

	let batch_req = requests.recv_timeout(PUSH_TIMEOUT)?;
	assert_eq!(batch_req.head[0], "POST /repo.git/info/lfs/objects/batch HTTP/1.1");

	for attempt in 0..3 {
		let upload = requests.recv_timeout(PUSH_TIMEOUT)?;
		assert_eq!(upload.head[0], format!("PUT /upload/{} HTTP/1.1", pointer.hex()));
		assert_eq!(upload.header("content-length"), Some(size.to_string().as_str()));
		assert!(upload.body == object, "attempt {attempt} must re-open and stream the complete file");
	}

	Ok(())
}

#[rstest]
#[case::temporary("307 Temporary Redirect")]
#[case::permanent("308 Permanent Redirect")]
#[tokio::test]
async fn reqwest_upload_cross_host_redirect_strips_authorization_and_reopens_file(
	#[case] status: &str,
	_sandbox: TempDir,
	#[with(&_sandbox)] repo: git2::Repository,
) -> anyhow::Result<()> {
	const BODY_CHUNK: usize = 64 * 1024;

	let size = BODY_CHUNK * 2 + 29;
	let object = content(size, 23);
	let pointer = store(&repo, &object);

	let listener1 = TcpListener::bind("127.0.0.1:0")?;
	let listener2 = TcpListener::bind("127.0.0.1:0")?;
	let base1 = format!("http://{}", listener1.local_addr()?);
	let base2 = format!("http://{}", listener2.local_addr()?);

	let batch = serde_json::json!({
		"objects": [{
			"oid": pointer.hex(),
			"size": size,
			"actions": {
				"upload": {
					"href": format!("{base1}/upload/{}", pointer.hex()),
					"header": { "X-Test": "yes", "aUtHoRiZaTiOn": "Basic dGVzdA==" }
				}
			}
		}]
	});

	let location = format!("Location: {base2}/moved/{}\r\n", pointer.hex());
	let requests1 = serve(
		listener1,
		vec![
			response("200 OK", &format!("Content-Type: {MEDIA_TYPE}\r\n"), &batch.to_string()),
			response(status, &location, ""),
		],
	);
	let requests2 = serve(listener2, vec![response("200 OK", "", "")]);

	let client = ReqwestLfsClient::new(Url::parse(&format!("{base1}/repo.git/info/lfs"))?, None);
	let events = Arc::new(Mutex::new(vec![]));
	push(&repo, client, &[pointer], events.clone(), 1).await?;

	let batch_req = requests1.recv_timeout(PUSH_TIMEOUT)?;
	assert_eq!(batch_req.head[0], "POST /repo.git/info/lfs/objects/batch HTTP/1.1");

	let first = requests1.recv_timeout(PUSH_TIMEOUT)?;
	assert_eq!(first.head[0], format!("PUT /upload/{} HTTP/1.1", pointer.hex()));
	assert_eq!(first.header("authorization"), Some("Basic dGVzdA=="));
	assert_eq!(first.header("x-test"), Some("yes"));
	assert_eq!(first.header("content-length"), Some(size.to_string().as_str()));
	assert!(first.body == object);

	let second = requests2.recv_timeout(PUSH_TIMEOUT)?;
	assert_eq!(second.head[0], format!("PUT /moved/{} HTTP/1.1", pointer.hex()));
	assert_eq!(
		second.header("authorization"),
		None,
		"Authorization must be stripped across origin/port redirects"
	);
	assert_eq!(second.header("x-test"), Some("yes"));
	assert_eq!(second.header("content-length"), Some(size.to_string().as_str()));
	assert_eq!(second.header("transfer-encoding"), None);
	assert!(second.body == object, "redirected request must re-open and stream the complete file");

	let events = events.lock().unwrap();
	assert_eq!(
		in_flight(&events),
		chunk_ends(size, BODY_CHUNK).repeat(2),
		"redirected resend reports progress from 0 again"
	);
	assert_last_is_final(&events, 1, size);

	Ok(())
}

#[rstest]
#[tokio::test]
async fn reqwest_upload_streams_empty_file(_sandbox: TempDir, #[with(&_sandbox)] repo: git2::Repository) -> anyhow::Result<()> {
	let object: Vec<u8> = vec![];
	let pointer = store(&repo, &object);

	let listener = TcpListener::bind("127.0.0.1:0")?;
	let base = format!("http://{}", listener.local_addr()?);
	let batch = serde_json::json!({
		"objects": [{
			"oid": pointer.hex(),
			"size": 0,
			"actions": {
				"upload": {
					"href": format!("{base}/upload/{}", pointer.hex())
				}
			}
		}]
	});

	let responses = vec![
		response("200 OK", &format!("Content-Type: {MEDIA_TYPE}\r\n"), &batch.to_string()),
		response("200 OK", "", ""),
	];
	let requests = serve(listener, responses);

	let client = ReqwestLfsClient::new(Url::parse(&format!("{base}/repo.git/info/lfs"))?, None);
	let events = Arc::new(Mutex::new(vec![]));
	push(&repo, client, &[pointer], events.clone(), 1).await?;

	let batch_req = requests.recv_timeout(PUSH_TIMEOUT)?;
	assert_eq!(batch_req.head[0], "POST /repo.git/info/lfs/objects/batch HTTP/1.1");

	let upload = requests.recv_timeout(PUSH_TIMEOUT)?;
	assert_eq!(upload.head[0], format!("PUT /upload/{} HTTP/1.1", pointer.hex()));
	assert_eq!(upload.header("content-length"), Some("0"));
	assert_eq!(upload.header("transfer-encoding"), None);
	assert!(upload.body.is_empty());

	let events = events.lock().unwrap();
	assert_last_is_final(&events, 1, 0);

	Ok(())
}

#[rstest]
#[case::lowercase("content-length", "user-agent")]
#[case::titlecase("Content-Length", "User-Agent")]
#[tokio::test]
async fn reqwest_upload_does_not_duplicate_action_content_length_or_user_agent(
	#[case] cl_header: &str,
	#[case] ua_header: &str,
	_sandbox: TempDir,
	#[with(&_sandbox)] repo: git2::Repository,
) -> anyhow::Result<()> {
	let size = 4096;
	let object = content(size, 31);
	let pointer = store(&repo, &object);

	let listener = TcpListener::bind("127.0.0.1:0")?;
	let base = format!("http://{}", listener.local_addr()?);
	let mut action_headers = serde_json::Map::new();
	action_headers.insert(cl_header.to_string(), serde_json::Value::String(size.to_string()));
	action_headers.insert(ua_header.to_string(), serde_json::Value::String("custom-lfs-agent/1.0".to_string()));

	let batch = serde_json::json!({
		"objects": [{
			"oid": pointer.hex(),
			"size": size,
			"actions": {
				"upload": {
					"href": format!("{base}/upload/{}", pointer.hex()),
					"header": action_headers
				}
			}
		}]
	});

	let responses = vec![
		response("200 OK", &format!("Content-Type: {MEDIA_TYPE}\r\n"), &batch.to_string()),
		response("200 OK", "", ""),
	];
	let requests = serve(listener, responses);

	let client = ReqwestLfsClient::new(Url::parse(&format!("{base}/repo.git/info/lfs"))?, None);
	let events = Arc::new(Mutex::new(vec![]));
	push(&repo, client, &[pointer], events, 1).await?;

	let _batch = requests.recv_timeout(PUSH_TIMEOUT)?;
	let upload = requests.recv_timeout(PUSH_TIMEOUT)?;
	assert_eq!(upload.head[0], format!("PUT /upload/{} HTTP/1.1", pointer.hex()));
	assert_eq!(
		upload.headers("content-length"),
		vec![size.to_string().as_str()],
		"must send strictly one Content-Length header on the wire"
	);
	assert_eq!(
		upload.headers("user-agent"),
		vec!["custom-lfs-agent/1.0"],
		"must preserve action User-Agent without appending a duplicate"
	);
	assert!(upload.body == object);

	Ok(())
}
