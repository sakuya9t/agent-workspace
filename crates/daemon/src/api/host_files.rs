//! Files on the daemon host that a session's terminal names, made downloadable.
//!
//! An agent that renders a screenshot or writes a report prints its path
//! (`/tmp/…/shots/menu.png`, `docs/out.pdf`) — a path on *this* host, which a
//! browser on another machine cannot open. The client turns such a path into a
//! link, and these two endpoints are what the link stands on:
//!
//! - [`stat`] (`POST …/files/stat`) — which of a batch of candidate paths are
//!   real files. The client asks before it underlines anything, so prose that
//!   merely looks like a path (`/api/sessions/:id`, `e.g.`) never becomes a link.
//! - [`download`] (`GET …/files/download?path=`) — the file itself, always as an
//!   attachment.
//! - [`links`] (`GET …/files/links`) — the label → path pairs of the Markdown
//!   file links in the agent's latest replies, for a TUI (Codex) that draws
//!   such a link as its label alone. See `plugins/file_links.rs`.
//!
//! An HTML page can also be shown in place, with the files it loads, and a video
//! or sound played there: see `page_preview.rs`.
//!
//! A path is read the way the agent meant it: relative to the session's working
//! directory, `~` as the daemon user's home, and absolute as is. Anything the
//! daemon user can read is reachable, which is deliberate and adds nothing to
//! what a client already holds: the same device token (or loopback trust) that
//! reaches these routes can start a shell session and `cat` the file. See
//! `docs/security-followups.md` → 2.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use super::{AppError, AppState};

/// Most paths one stat request may ask about. A terminal line holds a handful;
/// this only bounds a hostile or buggy client.
pub const MAX_STAT_PATHS: usize = 64;

/// Longest path accepted, in bytes. Linux's `PATH_MAX` is 4096.
const MAX_PATH_LEN: usize = 4096;

/// Why a printed path names no downloadable file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unresolved {
    /// Empty, too long, or holding a NUL — not a path at all.
    Invalid,
    /// Nothing there (or not readable to us).
    Missing,
    /// A directory, socket, FIFO or device: nothing a download could hold.
    NotAFile,
}

impl From<Unresolved> for AppError {
    fn from(e: Unresolved) -> Self {
        match e {
            Unresolved::Invalid => AppError(StatusCode::BAD_REQUEST, "not a path".into()),
            Unresolved::Missing => AppError(StatusCode::NOT_FOUND, "no such file".into()),
            Unresolved::NotAFile => AppError(StatusCode::BAD_REQUEST, "not a regular file".into()),
        }
    }
}

/// A printed path, resolved to a regular file on this host.
#[derive(Debug)]
pub(crate) struct HostFile {
    /// Canonical: symlinks followed, `..` folded away.
    pub path: PathBuf,
    pub size: u64,
}

/// Resolve a path as an agent printed it to the regular file it names.
///
/// `~` and `~/…` are the daemon user's home; a relative path is taken against
/// `cwd`, the session's working directory, which is where the agent itself
/// would resolve it. Only a *regular* file resolves: a FIFO would block the
/// download forever and a device (`/dev/zero`) would never end it.
pub(crate) fn resolve(cwd: &Path, raw: &str) -> Result<HostFile, Unresolved> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > MAX_PATH_LEN || raw.contains('\0') {
        return Err(Unresolved::Invalid);
    }
    let path = match home_relative(raw) {
        Some(rest) => crate::util::home_dir().ok_or(Unresolved::Missing)?.join(rest),
        None => {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                p
            } else {
                cwd.join(p)
            }
        }
    };
    let canonical = crate::util::canonicalize(&path).map_err(|_| Unresolved::Missing)?;
    let meta = std::fs::metadata(&canonical).map_err(|_| Unresolved::Missing)?;
    if !meta.is_file() {
        return Err(Unresolved::NotAFile);
    }
    Ok(HostFile {
        path: canonical,
        size: meta.len(),
    })
}

/// Like [`resolve`], for text that may also be a `file://` URL naming a host.
/// Codex links a file to `file://<this host>/…`; so does `ls --hyperlink`. Only
/// the daemon knows its own name, so the client passes such a URL on as it is. On
/// another host (a program run over ssh) the file isn't ours to open, whatever
/// has the same path here.
fn resolve_printed(cwd: &Path, raw: &str) -> Result<HostFile, Unresolved> {
    match crate::util::split_file_uri(raw.trim()) {
        Some((host, path)) if is_this_host(host) => resolve(cwd, &path),
        Some(_) => Err(Unresolved::Missing),
        None => resolve(cwd, raw),
    }
}

fn is_this_host(host: &str) -> bool {
    host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || crate::util::host_name().is_some_and(|name| host.eq_ignore_ascii_case(&name))
}

/// The part of `~`/`~/rest` after the home directory, or `None` when the path
/// does not start at home. `~user` is not supported: it would need a passwd
/// lookup, and an agent prints its own home as `~` or spells it out.
fn home_relative(raw: &str) -> Option<&str> {
    if raw == "~" {
        return Some("");
    }
    let rest = raw.strip_prefix('~')?;
    let rest = rest
        .strip_prefix('/')
        .or_else(|| cfg!(windows).then(|| rest.strip_prefix('\\')).flatten())?;
    Some(rest)
}

pub(crate) async fn session_cwd(state: &AppState, id: &str) -> Result<PathBuf, AppError> {
    let session = state
        .manager
        .get_session(id)?
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "no such session".into()))?;
    Ok(PathBuf::from(session.working_directory))
}

#[derive(Debug, Deserialize)]
pub struct StatBody {
    paths: Vec<String>,
}

#[derive(Debug, Serialize)]
struct StatEntry {
    /// The path as asked, so the client can key its cache by what it printed.
    path: String,
    /// Where it resolved to — what the download will serve.
    resolved: String,
    size: u64,
}

/// Which of `paths` (or `file://` URLs) name regular files. The answer lines up
/// with the request: entry `i` is `null` when `paths[i]` names no file.
pub async fn stat(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<StatBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    if body.paths.len() > MAX_STAT_PATHS {
        return Err(AppError(
            StatusCode::BAD_REQUEST,
            format!("at most {MAX_STAT_PATHS} paths per request"),
        ));
    }
    let cwd = session_cwd(&state, &id).await?;
    // Filesystem calls can block for as long as the filesystem likes (NFS, a
    // sleeping disk); keep them off the async workers.
    let files = tokio::task::spawn_blocking(move || {
        body.paths
            .into_iter()
            .map(|raw| {
                resolve_printed(&cwd, &raw).ok().map(|f| StatEntry {
                    resolved: f.path.to_string_lossy().into_owned(),
                    size: f.size,
                    path: raw,
                })
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("task join: {e}")))?;
    Ok(Json(serde_json::json!({ "files": files })))
}

/// The Markdown links to local files in the agent's latest replies, newest
/// first: `{"links": [{"label", "target"}]}`, empty for an agent whose TUI
/// prints paths itself or when no transcript is found. The client still asks
/// `stat` about a target before it links anything.
pub async fn links(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let session = state
        .manager
        .get_session(&id)?
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "no such session".into()))?;
    let manager = state.manager.clone();
    // Reads and parses the tail of a transcript: off the async workers.
    let links = tokio::task::spawn_blocking(move || {
        manager
            .registry()
            .get(&session.agent_plugin_id)
            .and_then(|p| {
                p.file_links(&crate::plugins::usage::TranscriptContext {
                    cwd: PathBuf::from(&session.working_directory),
                    started_at_ms: session.created_at,
                    native_session_id: session.agent_session_id.clone(),
                })
            })
            .unwrap_or_default()
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("task join: {e}")))?;
    Ok(Json(serde_json::json!({ "links": links })))
}

#[derive(Debug, Deserialize)]
pub struct DownloadParams {
    path: String,
}

/// Serve the file a printed path names, as an attachment.
///
/// The bytes always go out as `application/octet-stream` with
/// `Content-Disposition: attachment` and `nosniff`, whatever the file is. The
/// client fetches them into a Blob anyway, so the type buys it nothing — but on
/// loopback no token is needed, and a page that *navigated* here must get a
/// download rather than, say, an agent-written `.html` rendered with the
/// daemon's own origin (and its loopback trust).
pub async fn download(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(params): Query<DownloadParams>,
    req: Request,
) -> Result<Response, AppError> {
    let cwd = session_cwd(&state, &id).await?;
    let raw = params.path;
    let file = tokio::task::spawn_blocking(move || resolve(&cwd, &raw))
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("task join: {e}")))??;

    let filename = file
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".into());
    // ServeFile streams the body (nothing is buffered here, whatever the size)
    // and answers HEAD and Range itself; only the headers are ours.
    let mut response = ServeFile::new(&file.path)
        .oneshot(req)
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map(Body::new)
        .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&content_disposition(&filename)) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(response)
}

/// `attachment` with the name twice: an ASCII `filename=` every client
/// understands, and the exact UTF-8 name as RFC 5987 `filename*=`, which
/// browsers prefer when present.
fn content_disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| {
            if (c.is_ascii_graphic() && c != '"' && c != '\\') || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("asm-host-files-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::util::canonicalize(&dir).unwrap()
    }

    #[test]
    fn resolves_absolute_and_cwd_relative_paths() {
        let dir = scratch("resolve");
        std::fs::create_dir_all(dir.join("shots")).unwrap();
        std::fs::write(dir.join("shots").join("menu.png"), b"png!").unwrap();

        let abs = resolve(Path::new("/nonexistent"), dir.join("shots/menu.png").to_str().unwrap())
            .unwrap();
        assert_eq!(abs.path, dir.join("shots").join("menu.png"));
        assert_eq!(abs.size, 4);

        // Relative paths are the agent's: against the session cwd.
        let rel = resolve(&dir, "shots/menu.png").unwrap();
        assert_eq!(rel.path, dir.join("shots").join("menu.png"));
        let dotted = resolve(&dir.join("shots"), "../shots/./menu.png").unwrap();
        assert_eq!(dotted.path, dir.join("shots").join("menu.png"));
        // Surrounding whitespace is not part of a printed path.
        assert!(resolve(&dir, "  shots/menu.png \n").is_ok());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_url_resolves_only_on_this_host() {
        let dir = scratch("url");
        std::fs::write(dir.join("front view.png"), b"png!").unwrap();
        // As in a URL: `/` between folders, and one before a drive letter.
        let path = dir.to_str().unwrap().replace('\\', "/");
        let url = |host: &str| format!("file://{host}/{}/front%20view.png", path.trim_start_matches('/'));
        let name = crate::util::host_name().expect("this machine has a name");
        for host in ["", "localhost", &name, &name.to_uppercase()] {
            let f = resolve_printed(&dir, &url(host)).unwrap_or_else(|e| panic!("{host}: {e:?}"));
            assert_eq!(f.path, dir.join("front view.png"));
        }
        let other = format!("not-{name}");
        assert_eq!(resolve_printed(&dir, &url(&other)).unwrap_err(), Unresolved::Missing);
        assert_eq!(
            resolve_printed(&dir, &format!("file://{name}/no/such.png")).unwrap_err(),
            Unresolved::Missing
        );
        // Everything else is a path, as before.
        assert!(resolve_printed(&dir, "front view.png").is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn refuses_what_a_download_cannot_hold() {
        let dir = scratch("refuse");
        assert_eq!(resolve(&dir, "missing.png").unwrap_err(), Unresolved::Missing);
        assert_eq!(resolve(&dir, ".").unwrap_err(), Unresolved::NotAFile);
        assert_eq!(resolve(&dir, "").unwrap_err(), Unresolved::Invalid);
        assert_eq!(resolve(&dir, "a\0b").unwrap_err(), Unresolved::Invalid);
        assert_eq!(
            resolve(&dir, &"a".repeat(MAX_PATH_LEN + 1)).unwrap_err(),
            Unresolved::Invalid
        );
        #[cfg(unix)]
        {
            // A device would stream forever; a FIFO would block the read.
            assert_eq!(resolve(&dir, "/dev/null").unwrap_err(), Unresolved::NotAFile);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn follows_symlinks_to_the_real_file() {
        let dir = scratch("symlink");
        std::fs::write(dir.join("real.txt"), b"hello").unwrap();
        std::os::unix::fs::symlink(dir.join("real.txt"), dir.join("link.txt")).unwrap();
        let f = resolve(&dir, "link.txt").unwrap();
        assert_eq!(f.path, dir.join("real.txt"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tilde_means_home() {
        assert_eq!(home_relative("~"), Some(""));
        assert_eq!(home_relative("~/a/b.png"), Some("a/b.png"));
        assert_eq!(home_relative("~user/a"), None);
        assert_eq!(home_relative("/tmp/~/a"), None);
        assert_eq!(home_relative("a~/b"), None);
    }

    #[test]
    fn content_disposition_carries_ascii_and_exact_names() {
        assert_eq!(
            content_disposition("menu.png"),
            "attachment; filename=\"menu.png\"; filename*=UTF-8''menu.png"
        );
        // Quotes can't break out of the quoted ASCII form; the exact name
        // survives percent-encoded.
        assert_eq!(
            content_disposition("a\"b é.txt"),
            "attachment; filename=\"a_b _.txt\"; filename*=UTF-8''a%22b%20%C3%A9.txt"
        );
    }
}
