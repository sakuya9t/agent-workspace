//! HTML pages on the daemon host, shown in the client with the files around them.
//!
//! An agent's report is rarely one file: it loads images, scripts and videos
//! from its own folder, some by a path a script builds. So a page can't be
//! handed over as a Blob the way an image is; the browser has to be able to ask
//! for each of those files. Nor can those requests carry a device token, since
//! the page makes them, not the client. Hence two endpoints:
//!
//! - [`open`] (`POST /api/sessions/:id/files/page`) — for an authed client:
//!   issue a ticket for one page, good for the files around it.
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
//! - It reads only what is around it: see [`root_for`] and [`resolve_within`].

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{header, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use parking_lot::Mutex;
use serde::Deserialize;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use super::host_files::{resolve, session_cwd, HostFile, Unresolved};
use super::{AppError, AppState};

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

struct Ticket {
    root: PathBuf,
    last_used: Instant,
}

/// The tickets issued since the daemon started.
#[derive(Default)]
pub struct PagePreviews {
    tickets: Mutex<HashMap<String, Ticket>>,
}

impl PagePreviews {
    fn issue(&self, root: PathBuf) -> String {
        let id = crate::auth::gen_device_token();
        let mut tickets = self.tickets.lock();
        tickets.retain(|_, t| t.last_used.elapsed() < TICKET_TTL);
        tickets.insert(id.clone(), Ticket { root, last_used: Instant::now() });
        id
    }

    /// The folder a ticket opens, if it is still good.
    fn root(&self, id: &str) -> Option<PathBuf> {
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
    let (root, page) = blocking(move || {
        let page = resolve(&cwd, &body.path)?.path;
        // Canonical like `page`, or a cwd behind a symlink would never match.
        let cwd = crate::util::canonicalize(&cwd).unwrap_or(cwd);
        Ok((root_for(&cwd, &page), page))
    })
    .await?;
    let path = page
        .strip_prefix(&root)
        .unwrap_or(&page)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    let ticket = state.previews.issue(root);
    Ok(Json(serde_json::json!({
        "base": format!("{ROUTE_PREFIX}{ticket}/"),
        "path": path,
    })))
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
    let file = blocking(move || resolve_within(&root, &rel)).await?;
    // Streams, and answers HEAD and Range (which a player needs) itself.
    let mut response = ServeFile::new(&file.path)
        .oneshot(req)
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map(Body::new)
        .into_response();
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

/// Run a path lookup off the async workers, as `host_files` does.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, Unresolved> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("task join: {e}")))?
        .map_err(AppError::from)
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
    fn a_ticket_opens_its_folder_until_cleared() {
        let previews = PagePreviews::default();
        let id = previews.issue("/w/repo".into());
        assert_eq!(previews.root(&id), Some("/w/repo".into()));
        assert_eq!(previews.root("nope"), None);
        previews.clear();
        assert_eq!(previews.root(&id), None);
    }
}
