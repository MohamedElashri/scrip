use std::collections::BTreeSet;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use hlatex::model::{BuildError, ErrorCode, Location, Sha256Digest};
use hlatex::profile::Profile;
use hlatex::runner::{Anchor, Cancellation};
use hlatex::service::{HostedFrame, HostedPreviews, PreviewPosition};
use hlatex::snapshot::{Snapshot, SnapshotCache};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Bytes;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;

#[derive(Clone)]
pub struct Connection {
    pub socket: Option<PathBuf>,
    pub profile: Profile,
    startup: Option<Arc<Startup>>,
    host: Option<Arc<HostConfig>>,
}

struct HostConfig {
    archive: PathBuf,
    runsc: PathBuf,
    live_checkpoints: bool,
}

pub struct LocalDraft {
    pub frame: HostedFrame,
    pub title_page: bool,
}

struct Startup {
    start: Mutex<Option<mpsc::Sender<()>>>,
    error: Mutex<Option<String>>,
    previews: Mutex<LocalPreviews>,
}

struct LocalPreviews {
    pending: mpsc::Receiver<HostedPreviews>,
    renderer: Option<HostedPreviews>,
}

pub struct HostedEngine {
    cancellation: Cancellation,
    startup: Arc<Startup>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Connection {
    pub fn external(profile: Profile, socket: Option<PathBuf>) -> Self {
        Self {
            profile,
            socket,
            startup: None,
            host: None,
        }
    }

    pub fn host(
        profile: Profile,
        archive: PathBuf,
        runsc: PathBuf,
        state: Option<PathBuf>,
        live_checkpoints: bool,
    ) -> std::io::Result<(Self, HostedEngine)> {
        let host = Arc::new(HostConfig {
            archive: archive.clone(),
            runsc: runsc.clone(),
            live_checkpoints,
        });
        // A short private path keeps the Unix socket within sockaddr_un's path limit.
        let temporary = state
            .is_none()
            .then(|| {
                tempfile::Builder::new()
                    .permissions(Permissions::from_mode(0o700))
                    .tempdir()
            })
            .transpose()?;
        let directory = state.unwrap_or_else(|| temporary.as_ref().unwrap().path().into());
        let cancellation = Cancellation::default();
        let (start, request) = mpsc::channel();
        let (hosted, pending) = mpsc::channel();
        let startup = Arc::new(Startup {
            start: Mutex::new(Some(start)),
            error: Mutex::new(None),
            previews: Mutex::new(LocalPreviews {
                pending,
                renderer: None,
            }),
        });
        let thread = thread::Builder::new()
            .name("hlatex-service".into())
            .spawn({
                let directory = directory.clone();
                let profile = profile.clone();
                let cancellation = cancellation.clone();
                let startup = startup.clone();
                move || {
                    let _temporary = temporary;
                    if request.recv().is_err() || cancellation.is_cancelled() {
                        return;
                    }
                    let mut preview = hlatex::service::PreviewOptions {
                        combined_renderer: profile.id() != "tl-lua-1",
                        ..Default::default()
                    };
                    if matches!(profile.id(), "tl-xe-1" | "tl-xe-academic-1")
                        && thread::available_parallelism().is_ok_and(|cpus| cpus.get() >= 2)
                    {
                        preview.cpus = 2;
                    }
                    let result = if live_checkpoints {
                        hlatex::service::serve_with_hosted_previews(
                            &profile,
                            &archive,
                            &runsc,
                            &directory,
                            preview,
                            &cancellation,
                            hosted,
                        )
                    } else {
                        hlatex::service::serve_with_preview_options(
                            &profile,
                            &archive,
                            &runsc,
                            &directory,
                            preview,
                            &cancellation,
                        )
                    };
                    let error = result.err().map(|error| error.message);
                    *startup.error.lock().expect("startup state") =
                        error.or_else(|| Some("Engine stopped".into()));
                }
            })?;
        Ok((
            Self {
                socket: Some(directory.join("service.sock")),
                profile,
                startup: Some(startup.clone()),
                host: Some(host),
            },
            HostedEngine {
                cancellation,
                startup,
                thread: Some(thread),
            },
        ))
    }

    pub fn for_project(
        &self,
        options: &crate::project_options::Options,
    ) -> Result<Option<(Self, HostedEngine)>, String> {
        let profile = options.profile.as_deref().unwrap_or(self.profile.id());
        let Some(host) = &self.host else {
            if profile != self.profile.id() && self.socket.is_some() {
                return Err(format!(
                    "This project uses {profile}. The connected service uses {}.",
                    self.profile.id()
                ));
            }
            return Ok(None);
        };
        let archive = options.runtime.as_ref().unwrap_or(&host.archive);
        if profile == self.profile.id() && archive == &host.archive {
            return Ok(None);
        }
        let profile = Profile::resolve(profile).map_err(|error| error.message)?;
        if !archive.is_absolute() || !archive.exists() {
            return Err("Choose an existing pinned runtime directory or archive.".into());
        }
        Self::host(
            profile,
            archive.clone(),
            host.runsc.clone(),
            None,
            host.live_checkpoints,
        )
        .map(Some)
        .map_err(|error| error.to_string())
    }

    pub fn start(&self) {
        if let Some(startup) = &self.startup
            && let Some(start) = startup.start.lock().expect("startup state").take()
        {
            let _ = start.send(());
        }
    }

    pub fn is_hosted(&self) -> bool {
        self.startup.is_some()
    }

    pub fn can_prepare_resident_preview(&self) -> bool {
        cfg!(feature = "texyon-preview")
            && self.profile.id() == "tl-xe-academic-1"
            && self.host.as_ref().is_some_and(|host| host.live_checkpoints)
            && std::env::var("HLATEX_TEXYON_PREVIEW").as_deref() != Ok("0")
    }

    #[cfg(feature = "texyon-preview")]
    pub fn fast_ready(&self, project: &str, chapter: &str) -> bool {
        self.startup.as_ref().is_some_and(|startup| {
            startup.previews.try_lock().is_ok_and(|previews| {
                previews
                    .renderer
                    .as_ref()
                    .is_some_and(|renderer| renderer.fast_ready(project, chapter))
            })
        })
    }

    pub async fn ready(&self) -> Result<&Path, String> {
        let socket = self.socket.as_deref().ok_or_else(|| {
            "Connect an hlatex service with --socket, or start one with --runtime-archive and --runsc.".to_owned()
        })?;
        if let Some(startup) = &self.startup {
            self.start();
            let deadline = Instant::now() + Duration::from_secs(60);
            while Instant::now() < deadline {
                if let Some(error) = startup.error.lock().expect("startup state").clone() {
                    return Err(error);
                }
                if tokio::net::UnixStream::connect(socket).await.is_ok() {
                    return Ok(socket);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            return Err("Timed out waiting for the local LaTeX engine.".into());
        }
        Ok(socket)
    }

    pub async fn page_raster(
        &self,
        project: &str,
        revision: i64,
        snapshot: Sha256Digest,
        page: usize,
        draft: bool,
    ) -> Result<gtk::glib::Bytes, String> {
        let socket = self.ready().await?;
        retry_renderer(|| async {
            if draft {
                draft_raster(socket, project, revision, snapshot, page).await
            } else {
                hlatex::service::client::verified_page(socket, project, revision, snapshot, page)
                    .await
            }
        })
        .await
        .map(gtk::glib::Bytes::from_owned)
    }

    pub async fn verified_source(
        &self,
        project: &str,
        position: PreviewPosition,
    ) -> Result<Option<Location>, String> {
        let socket = self.ready().await?;
        retry_renderer(|| hlatex::service::client::verified_source(socket, project, position)).await
    }

    fn hosted_renderer(&self) -> Option<HostedPreviews> {
        let mut previews = self.startup.as_ref()?.previews.lock().ok()?;
        if previews.renderer.is_none() {
            previews.renderer = previews.pending.try_recv().ok();
        }
        previews.renderer.clone()
    }

    pub async fn prewarm(&self, project: String, snapshot: Snapshot, focus: Anchor) -> bool {
        if self.host.as_ref().is_none_or(|host| !host.live_checkpoints) {
            return false;
        }
        let renderer = if let Some(renderer) = self.hosted_renderer() {
            Some(renderer)
        } else if self.ready().await.is_ok() {
            self.hosted_renderer()
        } else {
            None
        };
        match renderer {
            Some(renderer) => renderer.prewarm_chapter(project, snapshot, focus).await,
            None => false,
        }
    }

    pub async fn local_draft(
        &self,
        project: &str,
        snapshot: &Snapshot,
        focus: Option<&Anchor>,
    ) -> Option<Result<LocalDraft, BuildError>> {
        if self.startup.is_none() {
            return hlatex::service::client::draft_preview(
                self.socket.as_deref()?,
                project,
                snapshot,
                focus,
            )
            .await
            .map(|page| {
                Ok(LocalDraft {
                    frame: page.into(),
                    title_page: focus.is_none(),
                })
            });
        }
        let renderer = if let Some(renderer) = self.hosted_renderer() {
            renderer
        } else {
            self.ready().await.ok()?;
            self.hosted_renderer()?
        };
        if let Some(frame) = renderer
            .draft_frame(project.to_owned(), snapshot.clone(), focus.cloned())
            .await
        {
            return Some(Ok(LocalDraft {
                frame,
                title_page: focus.is_none(),
            }));
        }
        if focus.is_some() {
            return None;
        }
        renderer
            .initial_page(project.to_owned(), snapshot.clone())
            .await
            .map(|result| {
                result.map(|frame| LocalDraft {
                    frame,
                    title_page: false,
                })
            })
    }
}

async fn draft_raster(
    socket: &Path,
    project: &str,
    revision: i64,
    snapshot: Sha256Digest,
    page: usize,
) -> Result<Bytes, BuildError> {
    let failed = |message: String| {
        BuildError::new(
            hlatex::model::Stage::Runner,
            ErrorCode::StorageError,
            message,
        )
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let transport = tokio::net::UnixStream::connect(socket)
            .await
            .map_err(|error| failed(error.to_string()))?;
        let (mut client, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(transport))
                .await
                .map_err(|error| failed(error.to_string()))?;
        tokio::spawn(connection);
        let request = Request::get(format!(
            "/v1/projects/draft-page?revision={revision}&snapshot={snapshot}&page={page}"
        ))
        .header("host", "localhost")
        .header("x-hlatex-project", project)
        .header("connection", "close")
        .body(Empty::<Bytes>::new())
        .map_err(|error| failed(error.to_string()))?;
        let response = client
            .send_request(request)
            .await
            .map_err(|error| failed(error.to_string()))?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            let mut error = BuildError::new(
                hlatex::model::Stage::Runner,
                ErrorCode::ResourceLimit,
                "preview renderer is busy",
            );
            error.retryable = true;
            return Err(error);
        }
        if !response.status().is_success() {
            return Err(failed(format!(
                "Document draft page unavailable ({})",
                response.status()
            )));
        }
        let bytes = Limited::new(response.into_body(), 64 * 1024 * 1024)
            .collect()
            .await
            .map_err(|error| failed(error.to_string()))?
            .to_bytes();
        if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err(failed("Document draft returned an invalid PNG".into()));
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| failed("Document draft page request timed out".into()))?
}

// Page renders and SyncTeX lookups share a renderer. Retry temporary admission failures.
async fn retry_renderer<T, Request>(mut request: impl FnMut() -> Request) -> Result<T, String>
where
    Request: Future<Output = Result<T, BuildError>>,
{
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut delay = Duration::from_millis(40);
    loop {
        match request().await {
            Ok(value) => return Ok(value),
            Err(error)
                if error.code == ErrorCode::ResourceLimit
                    && error.retryable
                    && Instant::now() + delay < deadline =>
            {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_millis(640));
            }
            Err(error) => return Err(error.message),
        }
    }
}

impl Drop for HostedEngine {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.startup.start.lock().expect("startup state").take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone)]
pub struct Project {
    pub directory: PathBuf,
    pub root: String,
    pub scope: String,
    pub excluded: Vec<String>,
    snapshots: Arc<Mutex<SnapshotCache>>,
}

pub struct ProjectFiles {
    pub sources: Vec<String>,
    pub directories: BTreeSet<PathBuf>,
}

pub fn indexable_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("tex" | "sty" | "cls" | "bib")
    )
}

impl Project {
    pub fn open(path: &Path, additional_exclusions: &[String]) -> Result<Self, String> {
        let path = path.canonicalize().map_err(|error| error.to_string())?;
        if !path.is_file() {
            return Err("Choose a regular .tex file as the project entry point.".into());
        }
        let root = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| name.ends_with(".tex"))
            .ok_or("Choose the top-level .tex file for the project.")?
            .to_owned();
        let directory = path
            .parent()
            .ok_or("The project needs a parent directory.")?
            .to_owned();
        let mut excluded = vec![".git".into()];
        excluded.extend_from_slice(additional_exclusions);
        match std::fs::read_to_string(directory.join(".hlatexignore")) {
            Ok(text) => excluded.extend(
                text.lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .map(str::to_owned),
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Cannot read .hlatexignore. {error}")),
        }
        let digest =
            hlatex::model::Sha256Digest::of(path.as_os_str().as_encoded_bytes()).to_string();
        let scope = format!("scrip-{}", &digest[..48]);
        Ok(Self {
            directory,
            root,
            scope,
            excluded,
            snapshots: Arc::default(),
        })
    }

    pub fn capture(
        &self,
        profile: &Profile,
        buffers: Vec<(String, Vec<u8>)>,
    ) -> Result<Snapshot, hlatex::model::BuildError> {
        let mut snapshot = self
            .snapshots
            .lock()
            .map_err(|_| {
                hlatex::model::BuildError::new(
                    hlatex::model::Stage::Snapshot,
                    hlatex::model::ErrorCode::StorageError,
                    "project snapshot cache is unavailable",
                )
            })?
            .capture_project(&self.directory, &self.root, profile, &self.excluded)?;
        for (path, contents) in buffers {
            snapshot.replace_file(&path, contents, profile)?;
        }
        Ok(snapshot)
    }

    pub fn includes(&self, path: &Path) -> bool {
        !self
            .excluded
            .iter()
            .any(|excluded| path.starts_with(excluded))
    }

    pub fn files(&self) -> Result<ProjectFiles, String> {
        let mut pending = vec![PathBuf::new()];
        let mut directories = BTreeSet::new();
        let mut sources = vec![self.root.clone()];
        let mut scanned = 0;
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(self.directory.join(&directory))
                .map_err(|error| error.to_string())?
            {
                let entry = entry.map_err(|error| error.to_string())?;
                let path = directory.join(entry.file_name());
                let Some(relative) = path.to_str() else {
                    continue;
                };
                if !self.includes(&path) || relative == self.root {
                    continue;
                }
                scanned += 1;
                if scanned > 10_000 {
                    return Err("The project contains more than 10,000 entries. List generated directories in .hlatexignore.".into());
                }
                let kind = entry.file_type().map_err(|error| error.to_string())?;
                if kind.is_dir() {
                    pending.push(path);
                } else if kind.is_file() && indexable_path(&path) {
                    sources.push(relative.into());
                }
            }
            directories.insert(directory);
        }
        sources[1..].sort_unstable();
        Ok(ProjectFiles {
            sources,
            directories,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn retries_an_admission_failure_when_loading_a_pdf_page() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("engine.sock");
        let snapshot = Sha256Digest::of(b"paper");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let replies: [(&str, &[u8]); 2] = [
                (
                    "429 Too Many Requests",
                    br#"{"error":"preview renderer is busy"}"#,
                ),
                ("200 OK", b"\x89PNG\r\n\x1a\n"),
            ];
            for (status, body) in replies {
                let (mut peer, _) = listener.accept().unwrap();
                peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut reader = BufReader::new(&mut peer);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("GET /v1/projects/page?"));
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                peer.write_all(header.as_bytes()).unwrap();
                peer.write_all(body).unwrap();
            }
        });
        let engine =
            Connection::external(Profile::resolve("tl-xe-academic-1").unwrap(), Some(socket));
        let page = runtime
            .block_on(engine.page_raster("paper", 1, snapshot, 12, false))
            .unwrap();
        assert_eq!(page.as_ref(), b"\x89PNG\r\n\x1a\n");
        server.join().unwrap();
    }
}
