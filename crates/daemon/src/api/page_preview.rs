//! HTML pages on the daemon host, shown in the client with the files around them.
//!
//! An agent's report is rarely one file: it loads images, scripts and videos
//! from its own folder, some by a path a script builds. So a page can't be
//! handed over as a Blob the way an image is; the browser has to be able to ask
//! for each of those files. Nor can those requests carry a device token, since
//! the page makes them, not the client. Hence these endpoints:
//!
//! - [`open`] (`POST /api/sessions/:id/files/page`) — for an authed client:
//!   issue a ticket for one page, good for the files around it.
//! - [`open_version`] (`POST /api/sessions/:id/scm/page`) — the same for one side
//!   of a change in source control. For a commit's version, the files around the
//!   page are that commit's too.
//! - [`serve`] (`GET /api/preview/:ticket/*path`) — a file under that ticket.
//!   The ticket is the credential, so the route is public in `crate::auth`.
//!
//! The client plays a video or sound from such an address too: `<video>` and
//! `<audio>` can't send a token either, and streaming beats fetching the whole
//! file into a Blob first.
//!
//! A page is less trusted than the client that opened it. The agent that wrote
//! one could already do anything on this host, but a page may also have been
//! saved from the web. So:
//!
//! - It runs without an origin of its own (`sandbox` in [`POLICY`], which holds
//!   in a separate tab too), out of reach of the client's storage and tokens.
//! - It can't use the daemon's API, where loopback needs no token:
//!   `crate::auth` refuses requests from a page without an origin.
//! - It reads only what is around it: see [`root_for`], [`resolve_within`] and
//!   [`read_committed`].

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use parking_lot::Mutex;
use serde::Deserialize;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use super::host_files::{resolve, session_cwd, HostFile, Unresolved};
use super::scm::{check_commit, version_of, FileParams, Version};
use super::{AppError, AppState};
use crate::source_control::SourceControl;

/// Where [`serve`] is mounted.
pub const ROUTE_PREFIX: &str = "/api/preview/";

/// How long a ticket lasts after its last use. Long, because a page left open
/// in a tab still loads files when it is used again.
const TICKET_TTL: Duration = Duration::from_secs(12 * 60 * 60);

/// What a previewed page may do. The `sandbox` flags must match the iframe's
/// (client `PagePreviewModal.tsx`); `allow-same-origin` must never be one.
/// Plain `http:` stays closed: it is the local network, not a CDN.
const POLICY: &str = "sandbox allow-scripts allow-forms allow-modals allow-popups \
     allow-popups-to-escape-sandbox allow-downloads allow-pointer-lock; \
     default-src 'self' https: data: blob: 'unsafe-inline' 'unsafe-eval'; \
     form-action 'none'";

/// Largest file served from a commit. Git hands over a blob whole, so it is held
/// in memory; a file on disk is streamed, and may be any size.
const MAX_COMMITTED_BYTES: u64 = 100 * 1024 * 1024;

/// What a ticket opens.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Root {
    /// A folder on disk.
    Folder(PathBuf),
    /// A folder as it was at a commit. `dir` is its path under `cwd`, where git
    /// runs: the folder itself may be gone.
    Commit { cwd: PathBuf, dir: PathBuf, hash: String },
}

struct Ticket {
    root: Root,
    last_used: Instant,
}

/// The tickets issued since the daemon started.
#[derive(Default)]
pub struct PagePreviews {
    tickets: Mutex<HashMap<String, Ticket>>,
}

impl PagePreviews {
    fn issue(&self, root: Root) -> String {
        let id = crate::auth::gen_device_token();
        let mut tickets = self.tickets.lock();
        tickets.retain(|_, t| t.last_used.elapsed() < TICKET_TTL);
        tickets.insert(id.clone(), Ticket { root, last_used: Instant::now() });
        id
    }

    /// The folder a ticket opens, if it is still good.
    fn root(&self, id: &str) -> Option<Root> {
        let mut tickets = self.tickets.lock();
        let ticket = tickets.get_mut(id).filter(|t| t.last_used.elapsed() < TICKET_TTL)?;
        ticket.last_used = Instant::now();
        Some(ticket.root.clone())
    }

    /// Drop every ticket: a revoked device may hold some of them.
    pub fn clear(&self) {
        self.tickets.lock().clear();
    }
}

/// The folder whose files a page may load: the session's directory if the page
/// is in it, so that `../shots/a.png` works, else the page's own folder. Also
/// the latter for a page below a hidden folder, which [`resolve_within`] would
/// refuse from any higher up.
fn root_for(cwd: &Path, page: &Path) -> PathBuf {
    match page.strip_prefix(cwd) {
        Ok(rel) if !has_hidden(rel) => cwd.to_path_buf(),
        _ => page.parent().unwrap_or(page).to_path_buf(),
    }
}

/// The file `rel` names under `root`, symlinks followed. Refuses one that ends
/// up outside, and hidden ones: `.env`, `.git`, `.ssh` under a session in `~`.
fn resolve_within(root: &Path, rel: &str) -> Result<HostFile, Unresolved> {
    let file = resolve(root, rel)?;
    match file.path.strip_prefix(root) {
        Ok(inside) if !has_hidden(inside) => Ok(file),
        _ => Err(Unresolved::Missing),
    }
}

/// The file `rel` names under `dir` at commit `hash`, as `resolve_within` would
/// find it on disk. Git's own path handling keeps it inside the repository.
fn read_committed(
    scm: &dyn SourceControl,
    cwd: &Path,
    dir: &Path,
    hash: &str,
    rel: &str,
) -> Result<Vec<u8>, AppError> {
    if has_hidden(Path::new(rel)) {
        return Err(Unresolved::Missing.into());
    }
    scm.file_bytes(cwd, &slashed(&dir.join(rel)), Some(hash), MAX_COMMITTED_BYTES)?
        .ok_or_else(|| Unresolved::Missing.into())
}

/// A relative path with `/` between its components, as URLs and git have it.
fn slashed(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn has_hidden(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(n) if is_hidden(n)))
}

fn is_hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

#[derive(Debug, Deserialize)]
pub struct OpenBody {
    path: String,
}

/// Issue a ticket for the page (or video or sound) at `path`, a path as `files/stat`
/// takes it.
/// Answers `{"base", "path"}`: the page is at `base` + `path`, whose components
/// are separated by `/` and not yet percent-encoded.
pub async fn open(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<OpenBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let cwd = session_cwd(&state, &id).await?;
    let (root, path) = blocking(move || Ok(on_disk(&cwd, &body.path)?)).await?;
    Ok(issue(&state, root, path))
}

/// Issue a ticket for one side of a change in source control, answered as by
/// [`open`]. A side with no such file (a new file's "before") is a 404.
pub async fn open_version(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<FileParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    check_commit(body.commit.as_deref())?;
    let cwd = session_cwd(&state, &id).await?;
    let scm = state.scm.clone();
    let (root, path) = blocking(move || {
        let hash = match version_of(&*scm, &cwd, body.side, body.commit.as_deref())? {
            None => return Err(Unresolved::Missing.into()),
            // `./`: a repository may hold a folder named `~`.
            Some(Version::WorkingTree) => {
                return Ok(on_disk(&cwd, &format!("./{}", body.path))?);
            }
            Some(Version::Commit(hash)) => hash,
        };
        let page = Path::new(&body.path);
        let dir = root_for(Path::new(""), page);
        let path = slashed(page.strip_prefix(&dir).unwrap_or(page));
        // Read now, so that a missing or too large file is this call's error and
        // not a player's or an empty frame's.
        read_committed(&*scm, &cwd, &dir, &hash, &path)?;
        Ok((Root::Commit { cwd, dir, hash }, path))
    })
    .await?;
    Ok(issue(&state, root, path))
}

/// The folder to open for the file `raw` names on disk, and its path in there.
fn on_disk(cwd: &Path, raw: &str) -> Result<(Root, String), Unresolved> {
    let page = resolve(cwd, raw)?.path;
    // Canonical like `page`, or a cwd behind a symlink would never match.
    let cwd = crate::util::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let root = root_for(&cwd, &page);
    let path = slashed(page.strip_prefix(&root).unwrap_or(&page));
    Ok((Root::Folder(root), path))
}

fn issue(state: &AppState, root: Root, path: String) -> Json<serde_json::Value> {
    let ticket = state.previews.issue(root);
    Json(serde_json::json!({
        "base": format!("{ROUTE_PREFIX}{ticket}/"),
        "path": path,
    }))
}

/// Serve one file under a ticket, under its own type and [`POLICY`].
pub async fn serve(
    State(state): State<AppState>,
    UrlPath((ticket, rel)): UrlPath<(String, String)>,
    req: Request,
) -> Result<Response, AppError> {
    let root = state.previews.root(&ticket).ok_or_else(|| {
        AppError(
            StatusCode::NOT_FOUND,
            "this preview has expired; open the page from its session again".into(),
        )
    })?;
    let mut response = match root {
        Root::Folder(root) => {
            let file = blocking(move || Ok(resolve_within(&root, &rel)?)).await?;
            // Streams, and answers HEAD and Range (which a player needs) itself.
            ServeFile::new(&file.path)
                .oneshot(req)
                .await
                .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                .map(Body::new)
                .into_response()
        }
        Root::Commit { cwd, dir, hash } => {
            let scm = state.scm.clone();
            let kind = mime_guess::from_path(&rel).first_or_octet_stream();
            let bytes =
                blocking(move || read_committed(&*scm, &cwd, &dir, &hash, &rel)).await?;
            in_part(bytes, kind.as_ref(), req.headers())
        }
    };
    let headers: [(HeaderName, &'static str); 4] = [
        (header::CONTENT_SECURITY_POLICY, POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        // Agents rewrite the same page.
        (header::CACHE_CONTROL, "no-store"),
        // The address holds the ticket.
        (header::REFERRER_POLICY, "no-referrer"),
    ];
    for (name, value) in headers {
        response.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    // What the extension table calls an `.m4a`. No browser knows that name, and
    // in a tab of its own the file would download instead of play.
    if let Some(kind) = response.headers_mut().get_mut(header::CONTENT_TYPE) {
        if kind == "audio/m4a" {
            *kind = HeaderValue::from_static("audio/mp4");
        }
    }
    Ok(response)
}

/// Answer with `bytes`, or with the part of them a `Range` header asks for.
fn in_part(bytes: Vec<u8>, kind: &str, headers: &HeaderMap) -> Response {
    let len = bytes.len();
    let asked = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let mut response = match asked.and_then(|r| byte_range(r, len)) {
        None => bytes.into_response(),
        Some(Err(())) => {
            let whole = [(header::CONTENT_RANGE, format!("bytes */{len}"))];
            (StatusCode::RANGE_NOT_SATISFIABLE, whole).into_response()
        }
        Some(Ok((first, last))) => {
            let part = [(header::CONTENT_RANGE, format!("bytes {first}-{last}/{len}"))];
            let body = Bytes::from(bytes).slice(first..=last);
            (StatusCode::PARTIAL_CONTENT, part, body).into_response()
        }
    };
    let headers = response.headers_mut();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(kind) = HeaderValue::from_str(kind) {
        headers.insert(header::CONTENT_TYPE, kind);
    }
    response
}

/// The first and last byte that `range` asks for of `len`; `Err` if it starts
/// past the end. `None` for what isn't one plain range, which a server may
/// answer with the whole file.
fn byte_range(range: &str, len: usize) -> Option<Result<(usize, usize), ()>> {
    let (first, last) = range.strip_prefix("bytes=")?.split_once('-')?;
    let (first, last) = if first.is_empty() {
        // The last so many bytes.
        let n: usize = last.parse().ok()?;
        (if n == 0 { len } else { len.saturating_sub(n) }, len)
    } else {
        let last = if last.is_empty() { len } else { last.parse().ok()? };
        (first.parse().ok()?, last)
    };
    if last < first {
        return None;
    }
    Some(if first < len { Ok((first, last.min(len - 1))) } else { Err(()) })
}

/// Run a lookup off the async workers, as `host_files` does.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("task join: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("asm-page-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::util::canonicalize(&dir).unwrap()
    }

    #[test]
    fn a_page_reaches_the_session_directory_or_else_its_own_folder() {
        let cwd = Path::new("/w/repo");
        assert_eq!(root_for(cwd, Path::new("/w/repo/docs/a.html")), cwd);
        assert_eq!(root_for(cwd, Path::new("/tmp/out/a.html")), Path::new("/tmp/out"));
        assert_eq!(
            root_for(cwd, Path::new("/w/repo/.cache/out/a.html")),
            Path::new("/w/repo/.cache/out")
        );
        // The root's own path may be hidden: ASM's worktrees live in ~/.local.
        let hidden = Path::new("/home/u/.local/wt");
        assert_eq!(root_for(hidden, Path::new("/home/u/.local/wt/a.html")), hidden);
    }

    #[test]
    fn refuses_files_outside_the_root_and_hidden_ones() {
        let dir = scratch("within");
        let root = dir.join("root");
        std::fs::create_dir_all(root.join("img")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        for f in ["root/img/a.png", "root/.env", "root/.git/config", "secret"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let missing = |rel: &str| {
            assert_eq!(resolve_within(&root, rel).unwrap_err(), Unresolved::Missing, "{rel}");
        };
        assert_eq!(resolve_within(&root, "img/a.png").unwrap().path, root.join("img/a.png"));
        assert_eq!(resolve_within(&root, "img/../img/a.png").unwrap().size, 1);
        missing("../secret");
        missing(dir.join("secret").to_str().unwrap());
        missing(".env");
        missing(".git/config");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("secret"), root.join("out.txt")).unwrap();
            std::os::unix::fs::symlink(root.join(".env"), root.join("env.txt")).unwrap();
            missing("out.txt");
            missing("env.txt");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reads_the_part_a_range_asks_for() {
        for (range, part) in [
            ("bytes=0-", Some(Ok((0, 9)))),
            ("bytes=2-4", Some(Ok((2, 4)))),
            ("bytes=8-99", Some(Ok((8, 9)))),
            ("bytes=-3", Some(Ok((7, 9)))),
            ("bytes=-99", Some(Ok((0, 9)))),
            ("bytes=10-", Some(Err(()))),
            ("bytes=-0", Some(Err(()))),
            ("bytes=4-2", None),
            ("bytes=0-1,4-5", None),
            ("bytes=-", None),
            ("lines=0-1", None),
        ] {
            assert_eq!(byte_range(range, 10), part, "{range}");
        }
        assert_eq!(byte_range("bytes=0-", 0), Some(Err(())));
    }

    #[test]
    fn a_ticket_opens_its_folder_until_cleared() {
        let previews = PagePreviews::default();
        let root = Root::Folder("/w/repo".into());
        let id = previews.issue(root.clone());
        assert_eq!(previews.root(&id), Some(root));
        assert_eq!(previews.root("nope"), None);
        previews.clear();
        assert_eq!(previews.root(&id), None);
    }
}
