use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};

use crate::config::Config;
use crate::plugins::{current_platform, AgentPlugin, PluginModels};
use crate::session_manager::{CreateSessionRequest, ForkRequest, SessionManager};
use crate::source_control::SourceControl;
use crate::util::now_millis;

mod auth;
mod copilot;
mod events;
mod forum;
mod fs;
mod host_files;
mod jobs;
pub mod page_preview;
mod paste;
mod scm;
mod startup_config;
pub mod ws;

pub use forum::AgentSession;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Shared application state handed to every handler.
#[derive(Clone)]
pub struct AppState {
    pub manager: Arc<SessionManager>,
    /// The host's job queue, or why there is none here.
    pub jobs: Arc<crate::jobs::JobQueue>,
    pub config: Arc<Config>,
    pub scm: Arc<dyn SourceControl>,
    pub started_at: i64,
    /// This daemon's stable node id (== persisted `server_id`); advertised to
    /// the relay and surfaced on `/health` so a gateway can probe it (R4).
    pub node_id: String,
    /// Human label for this node (`ASM_NODE_LABEL`, default hostname).
    pub node_label: String,
    /// Tracks the single live WS attacher per session (takeover).
    pub attachments: Arc<ws::Attachments>,
    /// The HTML pages clients have opened for preview.
    pub previews: Arc<page_preview::PagePreviews>,
}

pub fn router(state: AppState) -> Router {
    let static_dir = state.config.static_dir.clone();

    let mut app = Router::new()
        .route("/health", get(health))
        .route("/api/auth/status", get(auth::status))
        .route("/api/auth/enroll", post(auth::enroll))
        .route("/api/auth/enrollment-token", get(auth::enrollment_token))
        .route("/api/auth/devices", get(auth::list_devices))
        .route("/api/auth/devices/:id/revoke", post(auth::revoke_device))
        .route(
            "/api/config",
            get(startup_config::get).put(startup_config::put),
        )
        .route("/api/config/apply", post(startup_config::apply))
        .route("/api/fs/list", get(fs::list))
        .route("/api/fs/mkdir", post(fs::mkdir))
        .route("/api/plugins", get(list_plugins))
        .route("/api/plugins/:id/models", get(list_plugin_models))
        .route(
            "/api/plugins/:id/models/refresh",
            post(refresh_plugin_models),
        )
        .route("/api/workspaces", get(list_workspaces).post(add_workspace))
        .route("/api/workspaces/clone", post(clone_workspace))
        .route("/api/workspaces/:id", delete(remove_workspace))
        .route("/api/workspaces/:id/init-git", post(init_workspace_git))
        .route(
            "/api/workspaces/:id/cleanup-worktrees",
            post(cleanup_workspace_worktrees),
        )
        .route("/api/workspaces/:id/branches", get(list_workspace_branches))
        .route("/api/workspaces/:id/forum", get(forum::list))
        .route("/api/workspaces/:id/forum/threads", post(forum::create_thread))
        .route(
            "/api/workspaces/:id/forum/threads/:thread",
            get(forum::thread).delete(forum::delete_thread),
        )
        .route("/api/workspaces/:id/forum/threads/:thread/posts", post(forum::reply))
        .route("/api/workspaces/:id/forum/threads/:thread/notify", post(forum::notify))
        .route(
            "/api/workspaces/:id/forum/threads/:thread/archive",
            post(forum::archive_thread),
        )
        .route("/api/workspaces/:id/forum/agents", get(forum::promptable))
        // Loopback only, no token: how a session process without one gets it.
        .route(crate::auth::AGENT_CLAIM_ROUTE, post(forum::agent_claim))
        // Agent token only (see `crate::auth::require_auth`).
        .route("/api/agent/forum", get(forum::agent_list))
        .route("/api/agent/forum/unread", post(forum::agent_unread))
        .route("/api/agent/forum/who", get(forum::agent_who))
        .route("/api/agent/forum/threads", post(forum::agent_create_thread))
        .route("/api/agent/forum/threads/:thread/read", post(forum::agent_read))
        .route("/api/agent/forum/threads/:thread/posts", post(forum::agent_reply))
        .route("/api/agent/pilot", get(copilot::agent_pilot))
        .merge(jobs::agent_routes(&state))
        .merge(jobs::user_routes(&state))
        .route(
            "/api/workspaces/:id/branches/overview",
            get(workspace_branch_overview),
        )
        // Branch names contain `/` (`asm-session/…`), so the branch travels in the
        // JSON body rather than as a `:name` path segment.
        .route(
            "/api/workspaces/:id/branches/delete",
            post(delete_workspace_branch),
        )
        .route(
            "/api/workspaces/:id/branches/merge",
            post(merge_workspace_branches),
        )
        .route(
            "/api/workspaces/:id/branches/rebase",
            post(rebase_workspace_branches),
        )
        .route("/api/events", get(events::events))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route("/api/sessions/resume-indeterminate", post(resume_indeterminate))
        .route("/api/sessions/:id", get(get_session))
        .route("/api/sessions/:id/summary", get(get_summary))
        .route(
            "/api/sessions/:id/title/regenerate",
            post(regenerate_session_title),
        )
        .route("/api/sessions/:id/transcript", get(get_transcript))
        .route("/api/sessions/:id/usage", get(get_session_usage))
        .route("/api/sessions/:id/workspace", get(get_session_workspace))
        .route("/api/sessions/:id/fork", post(fork_session))
        .route("/api/sessions/:id/copilot", post(copilot::start))
        .route("/api/sessions/:id/stop", post(stop_session))
        .route("/api/sessions/:id/archive", post(archive_session))
        .route("/api/sessions/:id/cleanup", post(cleanup_instance))
        .route("/api/sessions/:id/resize", post(resize_session))
        .route("/api/sessions/:id/clear-history", post(clear_terminal_history))
        .route(
            "/api/sessions/:id/paste",
            // Raw image body; raise the transport limit above the enforced
            // `MAX_PASTE_BYTES` so an oversize upload gets a clean 413 from the
            // handler rather than a truncated-body error from the extractor.
            post(paste::upload)
                .layer(axum::extract::DefaultBodyLimit::max(paste::MAX_PASTE_BYTES + 512 * 1024)),
        )
        .route(
            "/api/sessions/:id/upload",
            // Same two-tier limit as `paste`, for the same reason: the transport
            // cap sits above the enforced one so the handler answers an oversize
            // upload with a clean 413.
            post(paste::upload_workspace)
                .delete(paste::delete_workspace_upload)
                .layer(axum::extract::DefaultBodyLimit::max(paste::MAX_PASTE_BYTES + 512 * 1024)),
        )
        .route("/api/sessions/:id/ack", post(ack_attention))
        .route("/api/sessions/:id/move", post(move_session))
        .route("/api/sessions/:id/deck", get(get_deck_prompt))
        .route(
            "/api/sessions/:id/deck/respond",
            post(respond_to_deck_prompt),
        )
        .route("/api/sessions/:id/vscode-target", get(vscode_target))
        .route("/api/sessions/:id/stream", get(ws::stream))
        .route("/api/sessions/:id/files/stat", post(host_files::stat))
        .route("/api/sessions/:id/files/download", get(host_files::download))
        .route("/api/sessions/:id/files/links", get(host_files::links))
        .route("/api/sessions/:id/files/page", post(page_preview::open))
        // No token: the ticket in the path is the credential.
        .route(
            &format!("{}:ticket/*path", page_preview::ROUTE_PREFIX),
            get(page_preview::serve),
        )
        .route("/api/sessions/:id/scm/status", get(scm::status))
        .route("/api/sessions/:id/scm/discard", post(scm::discard))
        .route("/api/sessions/:id/scm/diff", get(scm::diff))
        .route("/api/sessions/:id/scm/file", get(scm::file))
        .route("/api/sessions/:id/scm/content", get(scm::content))
        .route("/api/sessions/:id/scm/page", post(page_preview::open_version))
        .route("/api/sessions/:id/scm/log", get(scm::log))
        .route("/api/sessions/:id/scm/commit", get(scm::commit))
        .route("/api/sessions/:id/scm/branches", get(scm::branches))
        .route("/api/sessions/:id/scm/fetch", post(scm::fetch))
        .route("/api/sessions/:id/scm/pull", post(scm::pull))
        .route("/api/sessions/:id/scm/push", post(scm::push))
        .route("/api/sessions/:id/scm/detach-branch", post(scm::detach_branch))
        .route("/api/sessions/:id/scm/attach-branch", post(scm::attach_branch))
        .route("/api/sessions/:id/scm/rebase", post(scm::rebase))
        .route("/api/sessions/:id/scm/merge", post(scm::merge));

    // Optionally serve a packaged web client.
    if let Some(dir) = static_dir {
        if dir.is_dir() {
            // `/deck` is a real, bookmarkable client-side route. Serve the SPA
            // entry at that exact path while preserving honest 404s for unknown
            // API paths (a catch-all SPA fallback would answer those with HTML).
            let index = dir.join("index.html");
            app = app
                .route_service("/deck", ServeFile::new(index.clone()))
                .route_service("/deck/", ServeFile::new(index))
                .fallback_service(ServeDir::new(dir));
        }
    }

    // Innermost first: the reconcile gate runs *after* auth (an unauthenticated
    // request must be rejected, not parked), and auth runs inside CORS so
    // preflight is handled before token checks.
    app.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        await_startup_reconcile,
    ))
    .layer(axum::middleware::from_fn_with_state(
        state.clone(),
        crate::auth::require_auth,
    ))
    .layer(CorsLayer::permissive())
    .with_state(state)
}

/// How long a live-session request will wait for the startup reconcile pass
/// before giving up and running anyway. Adoption of a large session set takes
/// seconds; this is the backstop for a holder that never answers, so the request
/// fails its own honest way instead of hanging forever.
const READY_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Session sub-resources that resolve a *live* backend handle, and so mean
/// nothing until the startup reconcile pass has adopted the survivors.
const LIVE_ROUTES: [&str; 5] = ["stream", "stop", "resize", "paste", "deck"];

fn needs_live_session(path: &str) -> bool {
    path.strip_prefix("/api/sessions/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(_, sub)| {
            sub.split('/')
                .next()
                .is_some_and(|resource| LIVE_ROUTES.contains(&resource))
        })
}

/// Park requests that need a live session until adoption has run.
///
/// The listener binds before the reconcile pass, so for the first seconds after
/// a restart a surviving session is `running` in the DB but not yet in `live`.
/// Attaching in that window would otherwise be served the read-only history
/// path — a live agent that looks dead. Everything else (`/health`, the session
/// list, auth) answers immediately, which is the whole point of binding early.
async fn await_startup_reconcile(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if needs_live_session(req.uri().path()) && !state.manager.is_ready() {
        tracing::debug!(path = %req.uri().path(), "waiting for startup reconcile");
        if tokio::time::timeout(READY_WAIT, state.manager.wait_until_ready())
            .await
            .is_err()
        {
            tracing::warn!(
                path = %req.uri().path(),
                "startup reconcile still running after {READY_WAIT:?}; serving anyway"
            );
        }
    }
    next.run(req).await
}

// ---------- handlers ----------

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "version": VERSION,
        "hostname": hostname(),
        "node_id": state.node_id,
        "label": state.node_label,
        "platform": current_platform(),
        "uptime_ms": now_millis() - state.started_at,
        "database": "ok",
        "backend": state.manager.backend_id(),
        "active_sessions": state.manager.live_count(),
        // Up and serving, but still adopting the sessions the previous daemon
        // left running — `active_sessions` is still climbing toward the truth.
        "reconciling": !state.manager.is_ready(),
    }))
}

/// Best-effort host name for the pool/host node in the client.
fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_string())
}

async fn list_plugins(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({ "plugins": state.manager.registry().describe() }))
}

/// The models a client can pick for one agent, for the new-session / fork
/// dropdown. Kept off `/api/plugins` because it can be slow — Codex queries its
/// app server and opencode shells out to `opencode models` — so it is only paid
/// when the dialog needs it. Runs on a blocking thread for the same reason.
async fn list_plugin_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    plugin_models(&state, &id, PluginModels::describe).await
}

/// The same answer after the agent's model providers were asked what they offer
/// now, which also updates the list the agent itself stores. A `POST` because of
/// that write. Only worth calling when the list says it is `refreshable`.
async fn refresh_plugin_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    plugin_models(&state, &id, PluginModels::refresh).await
}

async fn plugin_models(
    state: &AppState,
    id: &str,
    read: fn(&dyn AgentPlugin) -> PluginModels,
) -> Result<Json<serde_json::Value>, AppError> {
    let plugin = state
        .manager
        .registry()
        .get(id)
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, format!("unknown agent plugin `{id}`")))?;
    let models = tokio::task::spawn_blocking(move || read(plugin.as_ref()))
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("models task: {e}")))?;
    Ok(Json(json!({ "models": models })))
}

async fn list_workspaces(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, AppError> {
    // Augment each workspace with a live `root_exists` check so the client can
    // flag a workspace whose directory was deleted on the host.
    let workspaces: Vec<serde_json::Value> = state
        .manager
        .list_workspaces()?
        .iter()
        .map(|w| {
            let mut v = serde_json::to_value(w).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert(
                    "root_exists".into(),
                    json!(std::path::Path::new(&w.root_path).is_dir()),
                );
            }
            v
        })
        .collect();
    Ok(Json(json!({ "workspaces": workspaces })))
}

#[derive(Debug, Deserialize)]
struct AddWorkspaceBody {
    name: String,
    root_path: String,
}

async fn add_workspace(
    State(state): State<AppState>,
    Json(body): Json<AddWorkspaceBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let w = state.manager.register_workspace(body.name, body.root_path)?;
    Ok(Json(json!({ "workspace": w })))
}

#[derive(Debug, Deserialize)]
struct CloneWorkspaceBody {
    /// Anything `git clone` accepts: an https/ssh URL, `git@host:owner/repo`,
    /// or a path on the host.
    url: String,
    /// Directory to create the clone in; empty means the daemon user's home.
    #[serde(default)]
    parent: String,
    /// Name of the new folder; empty means the one git would pick from the URL.
    #[serde(default)]
    folder: String,
    /// Workspace name; empty means the folder's name.
    #[serde(default)]
    name: String,
}

/// Clone a remote repository into a new folder on the daemon host and register
/// the folder as a workspace. A clone can take a while, so it runs on a
/// blocking thread; the request answers when the clone is done.
async fn clone_workspace(
    State(state): State<AppState>,
    Json(body): Json<CloneWorkspaceBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let w = tokio::task::spawn_blocking(move || {
        state
            .manager
            .clone_workspace(&body.url, &body.parent, &body.folder, &body.name)
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("task join: {e}")))??;
    Ok(Json(json!({ "workspace": w })))
}

async fn remove_workspace(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    state.manager.remove_workspace(&id)?;
    Ok(Json(json!({ "ok": true })))
}

async fn init_workspace_git(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let w = state.manager.init_workspace_git(&id)?;
    Ok(Json(json!({ "workspace": w })))
}

async fn cleanup_workspace_worktrees(
    State(state): State<AppState>,
    Path(id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<CleanupParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    let report = state.manager.cleanup_orphan_worktrees(&id, params.force)?;
    Ok(Json(json!({ "report": report })))
}

async fn list_workspace_branches(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (branches, head) = state.manager.list_workspace_branches(&id)?;
    Ok(Json(json!({ "branches": branches, "head": head })))
}

/// Rich per-branch overview for the workspace branch-management dialog. Git-heavy
/// (per-branch reflog + rev-list), so it runs on a blocking thread.
async fn workspace_branch_overview(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let overview = tokio::task::spawn_blocking(move || state.manager.workspace_branch_overview(&id))
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("task join: {e}")))??;
    Ok(Json(json!({ "overview": overview })))
}

#[derive(Debug, Deserialize)]
struct DeleteBranchBody {
    branch: String,
    #[serde(default)]
    force: bool,
}

async fn delete_workspace_branch(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<DeleteBranchBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let DeleteBranchBody { branch, force } = body;
    let res = tokio::task::spawn_blocking(move || {
        state.manager.delete_workspace_branch(&id, &branch, force)
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("task join: {e}")))?;
    match res {
        Ok(()) => Ok(Json(json!({ "ok": true }))),
        // Unmerged branch: 409 so the client can confirm and retry with force.
        Err(e) if e.downcast_ref::<crate::session_manager::NeedsForce>().is_some() => {
            Err(AppError(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, Deserialize)]
struct MergeBranchesBody {
    source: String,
    target: String,
}

async fn merge_workspace_branches(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<MergeBranchesBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let MergeBranchesBody { source, target } = body;
    let res = tokio::task::spawn_blocking(move || {
        state.manager.merge_workspace_branches(&id, &source, &target)
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("task join: {e}")))?;
    match res {
        Ok(output) => Ok(Json(json!({ "output": output }))),
        // A conflicting merge is aborted; 409 so the client shows "resolve manually".
        Err(e) if e.downcast_ref::<crate::source_control::MergeConflict>().is_some() => {
            Err(AppError(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, Deserialize)]
struct RebaseBranchBody {
    branch: String,
    onto: String,
}

async fn rebase_workspace_branches(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<RebaseBranchBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let RebaseBranchBody { branch, onto } = body;
    let output = tokio::task::spawn_blocking(move || {
        state.manager.rebase_workspace_branch(&id, &branch, &onto)
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("task join: {e}")))??;
    Ok(Json(json!({ "output": output })))
}

async fn get_session_workspace(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let instance = state.manager.get_instance_for_session(&id)?;
    Ok(Json(json!({ "instance": instance })))
}

#[derive(Debug, Deserialize)]
struct CleanupParams {
    #[serde(default)]
    force: bool,
}

async fn cleanup_instance(
    State(state): State<AppState>,
    Path(id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<CleanupParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    state.manager.cleanup_instance(&id, params.force)?;
    Ok(Json(json!({ "ok": true })))
}

async fn list_sessions(State(state): State<AppState>) -> Result<Json<serde_json::Value>, AppError> {
    // `session_json` reads agent files on a title-cache miss — keep the whole
    // enrichment off the async runtime.
    let sessions: Vec<serde_json::Value> = tokio::task::spawn_blocking(move || {
        Ok::<_, anyhow::Error>(
            state
                .manager
                .list_sessions()?
                .iter()
                .map(|s| session_json(s, &state))
                .collect(),
        )
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("list task: {e}")))??;
    Ok(Json(json!({ "sessions": sessions })))
}

/// Serialize a session plus what the list view derives at read time: `attached`
/// (is a live client currently on it? — so the UI can prompt for takeover
/// instead of silently stealing it), the persisted regenerated title or the
/// agent's own `title` for the session, and the `branch` its workspace instance
/// holds. Blocking: a title-cache miss reads the agent's transcript.
fn session_json(s: &crate::domain::Session, state: &AppState) -> serde_json::Value {
    let mut v = serde_json::to_value(s).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("attached".into(), json!(state.attachments.is_attached(&s.id)));
        let title = state
            .manager
            .db()
            .get_session_title(&s.id)
            .ok()
            .flatten()
            .or_else(|| agent_title(s, state));
        // A copilot is paired with its main session, and named after it: its
        // own first prompt is ASM's review request, which makes a poor title.
        let seat = state.manager.db().copilot_seat(&s.id).ok().flatten();
        let title = match &seat {
            Some(seat) if state.manager.db().get_session_title(&s.id).ok().flatten().is_none() => {
                copilot::title(state, &seat.main_id).or(title)
            }
            _ => title,
        };
        obj.insert("title".into(), json!(title));
        obj.insert("copilot_of".into(), json!(seat.as_ref().map(|p| &p.main_id)));
        obj.insert("copilot_thread".into(), json!(seat.as_ref().map(|p| p.thread_id)));
        let branch = state
            .manager
            .get_instance_for_session(&s.id)
            .ok()
            .flatten()
            .and_then(|i| i.branch);
        obj.insert("branch".into(), json!(branch));
        // Whether this session's agent kept a conversation we could resume. A fork
        // that keeps the same agent then carries the whole conversation; anything
        // else carries a written brief. The id itself stays on the host.
        obj.insert(
            "has_agent_conversation".into(),
            json!(s.agent_session_id.is_some()),
        );
    }
    v
}

/// The title the session's agent gave it ([`crate::plugins::title`]). This is
/// the one part of the list that reads agent transcripts — some of them tens
/// of MB — so it is what bounds how fast the list answers:
///
/// - **archived**: never read. Archived sessions are hidden in every view, yet
///   on a long-lived host they are nearly all the rows (394 of 414 on one).
///   Re-reading each one's transcript whenever the plugin cache expired is what
///   made list requests stall for 5–18 s.
/// - **ended**: read once and kept. The process is gone, so the transcript is
///   final. The key carries `updated_at`, which a resume rewrites, so a session
///   that comes back is read afresh.
/// - **live** (and `indeterminate`, which may still be running as an orphan):
///   the plugin's own 30 s TTL, since an agent re-titles as it works.
fn agent_title(s: &crate::domain::Session, state: &AppState) -> Option<String> {
    use crate::domain::SessionStatus;
    type Settled = HashMap<String, (Option<String>, i64, Option<String>)>;
    static SETTLED: parking_lot::Mutex<Option<Settled>> = parking_lot::Mutex::new(None);

    if s.status == SessionStatus::Archived {
        return None;
    }
    let compute = || {
        state.manager.registry().get(&s.agent_plugin_id).and_then(|p| {
            p.title(&crate::plugins::usage::TranscriptContext {
                cwd: std::path::PathBuf::from(&s.working_directory),
                started_at_ms: s.created_at,
                native_session_id: s.agent_session_id.clone(),
            })
        })
    };
    if !s.status.is_definitively_ended() {
        return compute();
    }
    if let Some((native, at, title)) = SETTLED.lock().get_or_insert_with(HashMap::new).get(&s.id) {
        if *native == s.agent_session_id && *at == s.updated_at {
            return title.clone();
        }
    }
    let title = compute(); // file IO: not under the lock
    SETTLED.lock().get_or_insert_with(HashMap::new).insert(
        s.id.clone(),
        (s.agent_session_id.clone(), s.updated_at, title.clone()),
    );
    title
}

#[derive(Debug, Deserialize)]
struct CreateSessionBody {
    agent_plugin_id: String,
    /// Required unless `workspace_id` is provided (then the instance path is used).
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    rows: Option<u16>,
    #[serde(default)]
    cols: Option<u16>,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    approve_custom: bool,
    #[serde(default)]
    direct_checkout: bool,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    create_branch: bool,
    #[serde(default)]
    base_ref: Option<String>,
    #[serde(default)]
    options: HashMap<String, bool>,
    /// Model override; omit to start with the agent's own configured default.
    #[serde(default)]
    model: Option<String>,
    /// Start a copilot beside the session ([`crate::copilot`]).
    #[serde(default)]
    copilot: Option<copilot::CopilotBody>,
}

/// Treat an empty or whitespace-only model string as "no override" — the client's
/// "Default" dropdown entry sends `""`, which must launch with no model flag
/// rather than pass an empty `--model` to the agent.
fn normalize_model(model: Option<String>) -> Option<String> {
    model.map(|m| m.trim().to_string()).filter(|m| !m.is_empty())
}

async fn create_session(
    State(state): State<AppState>,
    Json(body): Json<CreateSessionBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let req = CreateSessionRequest {
        agent_plugin_id: body.agent_plugin_id,
        cwd: body.cwd,
        command: body.command,
        args: body.args,
        env: body.env.into_iter().collect(),
        rows: body.rows.unwrap_or(24),
        cols: body.cols.unwrap_or(80),
        workspace_id: body.workspace_id,
        approve_custom: body.approve_custom,
        direct_checkout: body.direct_checkout,
        branch: body.branch,
        create_branch: body.create_branch,
        base_ref: body.base_ref,
        options: body.options.into_iter().collect(),
        model: normalize_model(body.model),
        fork: None,
        copilot: body.copilot.map(copilot::CopilotBody::spec),
        as_copilot: None,
    };
    let session = state.manager.create_session(req)?;
    Ok(Json(json!({ "session": session })))
}

#[derive(Debug, Deserialize)]
struct ForkSessionBody {
    /// The agent to fork into — the origin's own, or a different one.
    agent_plugin_id: String,
    /// Continue on the origin's branch, in its worktree, instead of branching off
    /// it. Safe once the origin has stopped; while it is still running, this puts
    /// two agents in one directory and the client is expected to have warned.
    #[serde(default)]
    same_branch: bool,
    #[serde(default)]
    options: HashMap<String, bool>,
    /// Model override for the fork; omit to use the target agent's own default.
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    rows: Option<u16>,
    #[serde(default)]
    cols: Option<u16>,
}

/// Fork a session: a new session on the origin's branch (or one off it), carrying
/// the origin's context.
///
/// `spawn_blocking` is not an optimization here. Forking runs `git worktree add`
/// and may run an agent CLI headlessly for tens of seconds to write the handoff
/// brief; on the async runtime that would stall every other request in the daemon
/// for the duration.
async fn fork_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ForkSessionBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let req = ForkRequest {
        agent_plugin_id: body.agent_plugin_id,
        options: body.options.into_iter().collect(),
        model: normalize_model(body.model),
        same_branch: body.same_branch,
        rows: body.rows.unwrap_or(24),
        cols: body.cols.unwrap_or(80),
    };
    let manager = state.manager.clone();
    let session = tokio::task::spawn_blocking(move || manager.fork_session(&id, req))
        .await
        .map_err(|e| anyhow::anyhow!("fork task panicked: {e}"))??;
    Ok(Json(json!({ "session": session })))
}

async fn get_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    // Same blocking enrichment as `list_sessions`.
    let session = tokio::task::spawn_blocking(move || {
        Ok::<_, anyhow::Error>(state.manager.get_session(&id)?.map(|s| session_json(&s, &state)))
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("get task: {e}")))??;
    match session {
        Some(s) => Ok(Json(json!({ "session": s }))),
        None => Err(AppError(StatusCode::NOT_FOUND, "no such session".into())),
    }
}

async fn get_summary(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    match state.manager.get_summary(&id)? {
        Some(s) => Ok(Json(json!({ "summary": s }))),
        None => Err(AppError(StatusCode::NOT_FOUND, "no summary yet".into())),
    }
}

/// Re-name a session from its bound conversation. This deliberately uses the
/// compact deterministic digest rather than feeding a potentially enormous raw
/// transcript to the model. The generated title is persisted by ASM and takes
/// precedence over the agent CLI's own automatic title on future list polls.
async fn regenerate_session_title(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let session = state
        .manager
        .get_session(&id)?
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "no such session".into()))?;
    let manager = state.manager.clone();
    let title = tokio::task::spawn_blocking(move || {
        let plugin = manager
            .registry()
            .get(&session.agent_plugin_id)
            .ok_or_else(|| anyhow::anyhow!("session agent is unavailable"))?;
        let cx = crate::plugins::usage::TranscriptContext {
            cwd: std::path::PathBuf::from(&session.working_directory),
            started_at_ms: session.created_at,
            native_session_id: session.agent_session_id.clone(),
        };
        let digest = plugin
            .digest(&cx)
            .ok_or_else(|| anyhow::anyhow!("this session has no readable conversation digest"))?;
        let title = crate::summarize::session_title(
            manager.registry(),
            &session.agent_plugin_id,
            &digest,
        )
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no installed coding agent could generate a session title"
            )
        })?;
        manager
            .db()
            .set_session_title(&session.id, &title, now_millis())?;
        Ok::<_, anyhow::Error>(title)
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("title task: {e}")))??;

    Ok(Json(json!({ "title": title })))
}

/// Structured approval data for button-based controllers. `prompt: null` means
/// the session needs attention but its current screen cannot be answered safely
/// as numbered buttons; controllers should offer the full terminal instead.
async fn get_deck_prompt(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let prompt = state.manager.deck_prompt(&id)?;
    Ok(Json(json!({ "prompt": prompt })))
}

#[derive(Debug, Deserialize)]
struct DeckResponseBody {
    revision: String,
    option_id: usize,
}

/// Drive the same arrow+Enter input the terminal menu expects, without opening
/// a WebSocket attachment (and therefore without taking over another viewer).
async fn respond_to_deck_prompt(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<DeckResponseBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    match state
        .manager
        .respond_to_deck_prompt(&id, &body.revision, body.option_id)
    {
        Ok(session) => Ok(Json(json!({ "session": session }))),
        Err(e) if e.downcast_ref::<crate::session_manager::StaleDeckPrompt>().is_some() => {
            Err(AppError(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

/// `?format=raw` opts out of the rendered conversation.
#[derive(Debug, Default, Deserialize)]
struct TranscriptQuery {
    format: Option<String>,
}

/// Download a session's conversation as Markdown, rendered from the agent's own
/// on-disk transcript (see [`crate::plugins::conversation`]).
///
/// This deliberately does *not* serve the recorded PTY stream by default: those
/// bytes are what a TUI sent a terminal — escape sequences and repainted frames,
/// tens of MB of them, which no editor renders and no human can read.
/// `?format=raw` still returns them, because they're the exact bytes replayed on
/// history attach and that's what you want when debugging replay. Raw is also
/// the fallback for agents that keep no transcript of their own (a plain shell),
/// where the PTY bytes *are* the record.
///
/// There is no delta — every call returns everything recorded so far (for a live
/// session, the conversation up to now). Archived sessions have had their bytes
/// discarded, so nothing is offered for them.
async fn get_transcript(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<TranscriptQuery>,
) -> Result<Response, AppError> {
    let s = state
        .manager
        .get_session(&id)?
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "no such session".into()))?;
    if s.status == crate::domain::SessionStatus::Archived {
        return Err(AppError(
            StatusCode::CONFLICT,
            "transcript unavailable for an archived session".into(),
        ));
    }

    if q.format.as_deref() != Some("raw") {
        // Reads and parses an agent file that can run to hundreds of MB — keep
        // it off the async runtime.
        let manager = state.manager.clone();
        let sess = s.clone();
        let rendered = tokio::task::spawn_blocking(move || {
            manager.registry().get(&sess.agent_plugin_id).and_then(|p| {
                p.conversation(&crate::plugins::usage::TranscriptContext {
                    cwd: std::path::PathBuf::from(&sess.working_directory),
                    started_at_ms: sess.created_at,
                    native_session_id: sess.agent_session_id.clone(),
                })
            })
        })
        .await
        .map_err(|e| {
            AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("transcript task: {e}"))
        })?;

        if let Some(markdown) = rendered {
            return Ok(attachment(
                markdown.into_bytes(),
                "text/markdown; charset=utf-8",
                &transcript_filename(&s, "md"),
            ));
        }
    }

    let bytes = state.manager.db().read_events_after(&id, 0)?;
    Ok(attachment(bytes, "text/plain; charset=utf-8", &transcript_filename(&s, "log")))
}

/// A file-download response. `no-store` because a live session's transcript
/// grows under the same URL.
fn attachment(body: Vec<u8>, content_type: &str, filename: &str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        body,
    )
        .into_response()
}

/// A safe download filename for a session's transcript. The session id is a
/// UUID, but the agent plugin id is free-form, so fold anything outside
/// `[A-Za-z0-9._-]` to `_` — this both tidies the name and keeps stray bytes
/// out of the `Content-Disposition` header.
fn transcript_filename(s: &crate::domain::Session, ext: &str) -> String {
    let agent: String = s
        .agent_plugin_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    format!("session-{agent}-{}.{ext}", s.id)
}

/// Best-effort token/context usage for a session, read from the agent's own
/// on-disk transcript (Claude Code / Codex). Returns `available: false` for
/// agents that don't record usage.
async fn get_session_usage(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let s = state
        .manager
        .get_session(&id)?
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "no such session".into()))?;
    // File reads plus a possible (cached) rate-limit HTTP fetch — keep them off
    // the async runtime.
    let manager = state.manager.clone();
    let usage = tokio::task::spawn_blocking(move || {
        manager.registry().get(&s.agent_plugin_id).and_then(|p| {
            p.usage(&crate::plugins::usage::TranscriptContext {
                cwd: std::path::PathBuf::from(&s.working_directory),
                started_at_ms: s.created_at,
                native_session_id: s.agent_session_id.clone(),
            })
        })
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("usage task: {e}")))?
    .unwrap_or_else(|| crate::plugins::usage::AgentUsage {
        note: Some("No usage data available for this agent/session.".into()),
        ..Default::default()
    });
    Ok(Json(json!({ "usage": usage })))
}

#[derive(Deserialize)]
struct ResumeBody {
    ids: Vec<String>,
    confirm_no_orphans: bool,
}

async fn resume_indeterminate(
    State(state): State<AppState>,
    Json(body): Json<ResumeBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    if !body.confirm_no_orphans || body.ids.is_empty() {
        return Err(AppError(
            StatusCode::BAD_REQUEST,
            "select sessions and confirm their old processes are gone".into(),
        ));
    }
    if !state.manager.is_ready() {
        return Err(AppError(StatusCode::SERVICE_UNAVAILABLE, "startup recovery in progress".into()));
    }
    let report = tokio::task::spawn_blocking(move || state.manager.resume_indeterminate(body.ids))
        .await
        .map_err(|e| anyhow::anyhow!("recovery task panicked: {e}"))??;
    Ok(Json(json!(report)))
}

/// Stop a session. Refused with `409` while the agent is working or blocked on
/// a prompt — a turn is in flight and killing it loses that work. `?force=true`
/// (the client's "force stop" checkbox) overrides.
async fn stop_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<CleanupParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    match state.manager.stop_session(&id, params.force) {
        Ok(s) => Ok(Json(json!({ "session": s }))),
        Err(e) if e.downcast_ref::<crate::session_manager::SessionBusy>().is_some() => {
            Err(AppError(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

async fn archive_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<CleanupParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    match state.manager.archive_session(&id, params.force) {
        Ok(s) => Ok(Json(json!({ "session": s }))),
        // Archiving would discard uncommitted/unmerged work: 409 so the client
        // can confirm and retry with `?force=true`.
        Err(e) if e.downcast_ref::<crate::session_manager::NeedsForce>().is_some() => {
            Err(AppError(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, Deserialize)]
struct ResizeBody {
    rows: u16,
    cols: u16,
}

async fn resize_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ResizeBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    state.manager.resize_session(&id, body.rows, body.cols)?;
    Ok(Json(json!({ "ok": true })))
}

/// Drop the terminal scrollback a live session replays on attach, keeping its
/// current screen ("Clear history" in the terminal). Only the in-memory replay
/// source shrinks: the recorded output and the agent's transcript — what "Save
/// conversation" exports — keep everything. Ended sessions have no live replay
/// source (their terminal replays a capped tail of the record), so 409.
async fn clear_terminal_history(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    match state.manager.clear_terminal_history(&id) {
        Some(dropped) => Ok(Json(json!({ "dropped_bytes": dropped }))),
        None => Err(AppError(StatusCode::CONFLICT, "session is not live".into())),
    }
}

async fn ack_attention(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let s = state.manager.acknowledge_attention(&id)?;
    Ok(Json(json!({ "session": s })))
}

#[derive(Debug, Deserialize)]
struct MoveSessionBody {
    /// The session of the same workspace it goes right before; `null` is the end.
    before: Option<String>,
}

async fn move_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<MoveSessionBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    state.manager.move_session(&id, body.before.as_deref())?;
    Ok(Json(json!({ "ok": true })))
}

/// Describe where the *client's* VS Code should connect to reach this
/// session's workspace. The daemon never launches an editor itself — the web
/// client turns this into a `vscode://` deep link (local folder when the
/// daemon is on the browser's machine, Remote-SSH otherwise). The path is
/// already the isolated instance (worktree) for isolated sessions.
async fn vscode_target(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let session = state
        .manager
        .get_session(&id)?
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "no such session".into()))?;

    Ok(Json(json!({
        "path": session.working_directory,
        "ssh_user": daemon_user(),
        "hostname": hostname(),
    })))
}

/// User the daemon runs as — the account VS Code Remote-SSH should log in
/// with, since it owns the session worktrees.
fn daemon_user() -> Option<String> {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|s| !s.is_empty())
}

// ---------- error type ----------

pub struct AppError(StatusCode, String);

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for AppError {
    fn from(e: anyhow::Error) -> Self {
        AppError(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::body::{to_bytes, Body};
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use serde_json::Value;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::{needs_live_session, normalize_model, router, AppState};
    use crate::backend::native::NativePtyBackend;
    use crate::config::{BackendKind, Config};
    use crate::db::Db;
    use crate::plugins::PluginRegistry;
    use crate::session_manager::SessionManager;
    use crate::source_control::GitSourceControl;
    use crate::util::now_millis;

    fn test_router() -> (axum::Router, std::path::PathBuf) {
        test_router_with(None)
    }

    fn test_router_with(scripts_dir: Option<std::path::PathBuf>) -> (axum::Router, std::path::PathBuf) {
        let (app, dir, _) = test_router_and_manager(scripts_dir);
        (app, dir)
    }

    fn test_router_and_manager(
        scripts_dir: Option<std::path::PathBuf>,
    ) -> (axum::Router, std::path::PathBuf, Arc<SessionManager>) {
        let dir = std::env::temp_dir().join(format!("asm-api-{}", Uuid::new_v4()));
        let data_dir = dir.join("data");
        let config_dir = dir.join("config");
        let runtime_dir = dir.join("run");
        for path in [&data_dir, &config_dir, &runtime_dir] {
            std::fs::create_dir_all(path).unwrap();
        }
        let config = Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.clone(),
            config_dir,
            runtime_dir: runtime_dir.clone(),
            static_dir: None,
            backend: BackendKind::Native,
            asmux_socket: runtime_dir.join("asmux.sock"),
            asmux_autospawn: false,
            asmux_wait: Duration::from_millis(10),
            asmux_bin: None,
            relay_url: None,
            relay_key: None,
            node_label: "test-node".into(),
            enrollment_token: None,
            scripts_dir,
            relay_downstreams: vec![],
            relay_probe_interval: Duration::from_secs(5),
            jobs: None,
        };
        let db = Db::open(&config.db_path()).unwrap();
        let backend = Arc::new(NativePtyBackend::new(db.events()));
        let manager = Arc::new(SessionManager::new(
            db,
            Arc::new(PluginRegistry::with_builtins()),
            backend,
            data_dir.join("worktrees"),
        ));
        let app = router(AppState {
            manager: manager.clone(),
            config: Arc::new(config),
            scm: Arc::new(GitSourceControl),
            started_at: now_millis(),
            node_id: "test-node-id".into(),
            node_label: "test-node".into(),
            attachments: super::ws::Attachments::new(),
            previews: Default::default(),
            jobs: crate::jobs::none(),
        });
        (app, dir, manager)
    }

    async fn json(response: axum::response::Response) -> Value {
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn normalize_model_treats_blank_as_no_override() {
        // The client's "Default" dropdown entry sends `""`; it must launch with
        // no model flag, not an empty `--model`.
        assert_eq!(normalize_model(None), None);
        assert_eq!(normalize_model(Some("".into())), None);
        assert_eq!(normalize_model(Some("   ".into())), None);
        assert_eq!(normalize_model(Some("  sonnet ".into())).as_deref(), Some("sonnet"));
    }

    #[test]
    fn gates_only_the_routes_that_resolve_a_live_handle() {
        assert!(needs_live_session("/api/sessions/abc/stream"));
        assert!(needs_live_session("/api/sessions/abc/stop"));
        assert!(needs_live_session("/api/sessions/abc/resize"));
        assert!(needs_live_session("/api/sessions/abc/paste"));
        assert!(needs_live_session("/api/sessions/abc/deck"));
        assert!(needs_live_session("/api/sessions/abc/deck/respond"));

        // Pure DB/git reads, and session creation — none of them touch `live`,
        // so they must not wait on adoption.
        assert!(!needs_live_session("/api/sessions"));
        assert!(!needs_live_session("/api/sessions/abc"));
        assert!(!needs_live_session("/api/sessions/abc/transcript"));
        // A workspace upload only reads the session record and writes a file —
        // no `live` handle — so it must not be parked behind adoption either.
        assert!(!needs_live_session("/api/sessions/abc/upload"));
        assert!(!needs_live_session("/api/sessions/abc/scm/status"));
        assert!(!needs_live_session("/health"));
    }

    #[tokio::test]
    async fn router_health_uses_real_app_state() {
        let (app, dir) = test_router();
        let response = app
            .clone()
            .oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = json(response).await;
        assert_eq!(body["status"], "ok");
        assert_eq!(body["node_id"], "test-node-id");
        assert_eq!(body["backend"], "native-pty");
        assert_eq!(body["active_sessions"], 0);

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn router_enforces_auth_and_serves_local_session_list() {
        let (app, dir) = test_router();

        let remote = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(remote.status(), StatusCode::UNAUTHORIZED);

        let mut local_request = Request::builder()
            .uri("/api/sessions")
            .body(Body::empty())
            .unwrap();
        local_request.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
        ));
        let local = app.clone().oneshot(local_request).await.unwrap();
        assert_eq!(local.status(), StatusCode::OK);
        assert_eq!(json(local).await["sessions"], serde_json::json!([]));

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn local(method: &str, uri: &str, body: Option<Value>) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
        ));
        req
    }

    #[tokio::test]
    async fn clone_workspace_clones_and_registers_the_folder() {
        let (app, dir) = test_router();
        let git = |cwd: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        // A remote with one commit, and an empty folder to clone into.
        let seed = dir.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-b", "main"]);
        std::fs::write(seed.join("README.md"), "hi\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-m", "seed"]);
        let remote = dir.join("Remote Repo.git");
        git(&dir, &["clone", "--bare", "seed", "Remote Repo.git"]);
        let parent = dir.join("clones");
        std::fs::create_dir_all(&parent).unwrap();
        let url = remote.to_string_lossy().into_owned();

        // Folder and name both default from the URL.
        let res = app
            .clone()
            .oneshot(local(
                "POST",
                "/api/workspaces/clone",
                Some(serde_json::json!({ "url": url, "parent": parent })),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let ws = json(res).await["workspace"].clone();
        let canonical_parent = crate::util::canonicalize(&parent).unwrap();
        assert_eq!(ws["name"], "Remote Repo");
        assert_eq!(ws["is_git"], true);
        assert_eq!(
            ws["root_path"],
            canonical_parent.join("Remote Repo").to_string_lossy().as_ref()
        );
        assert!(canonical_parent.join("Remote Repo/README.md").is_file());

        // A given folder and name win; the folder must not exist yet.
        let res = app
            .clone()
            .oneshot(local(
                "POST",
                "/api/workspaces/clone",
                Some(serde_json::json!({
                    "url": url, "parent": parent, "folder": "second", "name": "My WS"
                })),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let ws = json(res).await["workspace"].clone();
        assert_eq!(ws["name"], "My WS");
        assert!(canonical_parent.join("second/README.md").is_file());

        let res = app
            .clone()
            .oneshot(local(
                "POST",
                "/api/workspaces/clone",
                Some(serde_json::json!({ "url": url, "parent": parent, "folder": "second" })),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(json(res).await["error"].as_str().unwrap().contains("already exists"));

        // Both clones are registered; the refused one added nothing.
        let res = app
            .clone()
            .oneshot(local("GET", "/api/workspaces", None))
            .await
            .unwrap();
        assert_eq!(json(res).await["workspaces"].as_array().unwrap().len(), 2);

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn startup_config_round_trips_with_write_only_secrets() {
        use crate::startup_config as sc;
        let (app, dir) = test_router();
        let path = dir.join("data").join(sc::FILE_NAME);

        // Remote callers without a device token are refused like any /api call.
        let remote = app
            .clone()
            .oneshot(Request::builder().uri("/api/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(remote.status(), StatusCode::UNAUTHORIZED);

        // Start from a complete (all-default) file so the ambient ASM_* env of
        // whoever runs the tests cannot leak into the expected values.
        let initial = sc::render(&sc::Values::new());
        std::fs::write(&path, &initial).unwrap();
        let got = json(app.clone().oneshot(local("GET", "/api/config", None)).await.unwrap()).await;
        assert_eq!(got["source"], "daemon");
        assert_eq!(got["exists"], true);
        assert_eq!(got["path"], path.display().to_string());
        assert_eq!(got["revision"], sc::revision(&initial));
        assert_eq!(got["pending"], Value::Null);

        let put = app
            .clone()
            .oneshot(local(
                "PUT",
                "/api/config",
                Some(serde_json::json!({
                    "revision": got["revision"],
                    "values": {
                        "ASM_NODE_LABEL": "box",
                        "ASM_RELAY_URL": "ws://relay:4700",
                        "ASM_RELAY_KEY": "s3cret",
                    },
                })),
            ))
            .await
            .unwrap();
        assert_eq!(put.status(), StatusCode::OK);
        let saved = json(put).await;
        assert_eq!(saved["values"]["ASM_NODE_LABEL"], "box");
        assert!(saved["values"].get("ASM_RELAY_KEY").is_none(), "secret must not be echoed");
        assert_eq!(saved["secrets"]["ASM_RELAY_KEY"], true);
        assert_eq!(saved["secrets"]["ASM_UI_DAEMON_TOKEN"], false);
        let on_disk = sc::parse(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(on_disk.get("ASM_RELAY_KEY").unwrap(), "s3cret");

        // A stale revision is a conflict; an invalid value is a 400. Neither writes.
        let stale = app
            .clone()
            .oneshot(local(
                "PUT",
                "/api/config",
                Some(serde_json::json!({ "revision": got["revision"], "values": { "ASM_UI_PORT": "8080" } })),
            ))
            .await
            .unwrap();
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let invalid = app
            .clone()
            .oneshot(local(
                "PUT",
                "/api/config",
                Some(serde_json::json!({ "revision": saved["revision"], "values": { "ASM_BIND": "nowhere" } })),
            ))
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        assert!(json(invalid).await["error"].as_str().unwrap().contains("ASM_BIND"));
        assert_eq!(sc::parse(&std::fs::read_to_string(&path).unwrap()), on_disk);

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn apply_needs_the_scripts_and_runs_them_detached() {
        // A hand-started daemon (no ASM_SCRIPTS_DIR) cannot restart itself.
        let (app, dir) = test_router();
        let refused = app.clone().oneshot(local("POST", "/api/config/apply", None)).await.unwrap();
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let got = json(app.oneshot(local("GET", "/api/config", None)).await.unwrap()).await;
        assert_eq!(got["can_apply"], false);
        assert_eq!(got["apply"], Value::Null);
        let _ = std::fs::remove_dir_all(dir);

        // Started by the scripts: POST launches apply-config.sh (a stub here)
        // with this install's dirs and answers before it finishes.
        let scripts = std::env::temp_dir().join(format!("asm-scripts-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::write(
            scripts.join(crate::startup_config::APPLY_SCRIPT),
            "while [ $# -gt 0 ]; do case \"$1\" in --runtime-dir) r=$2 ;; esac; shift; done\n\
             sleep 0.3\n\
             printf 'state=ok\\npid=%s\\nstarted=1\\nexit=0\\nfinished=2\\n' $$ > \"$r/startup.apply\"\n",
        )
        .unwrap();
        let (app, dir) = test_router_with(Some(scripts.clone()));
        let started = app.clone().oneshot(local("POST", "/api/config/apply", None)).await.unwrap();
        assert_eq!(started.status(), StatusCode::ACCEPTED);
        assert_eq!(json(started).await["apply"]["state"], "running");
        let again = app.clone().oneshot(local("POST", "/api/config/apply", None)).await.unwrap();
        assert_eq!(again.status(), StatusCode::CONFLICT, "one apply at a time");

        let mut state = String::new();
        for _ in 0..50 {
            let got = json(app.clone().oneshot(local("GET", "/api/config", None)).await.unwrap()).await;
            assert_eq!(got["can_apply"], true);
            state = got["apply"]["state"].as_str().unwrap_or("").to_string();
            if state == "ok" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(state, "ok");
        drop(app);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(scripts);
    }

    /// A stored (exited) session whose working directory is `cwd` — all the
    /// host-file routes read is the record's `working_directory`.
    fn insert_session_at(manager: &SessionManager, id: &str, cwd: &std::path::Path) {
        insert_session_in(manager, id, cwd, None, "shell");
    }

    fn insert_session_in(
        manager: &SessionManager,
        id: &str,
        cwd: &std::path::Path,
        workspace_id: Option<&str>,
        agent: &str,
    ) {
        use crate::domain::{AttentionState, Session, SessionStatus};
        let now = now_millis();
        manager
            .db()
            .insert_session(&Session {
                id: id.into(),
                agent_plugin_id: agent.into(),
                command: "sh".into(),
                args: vec![],
                env: vec![],
                working_directory: cwd.to_string_lossy().into_owned(),
                workspace_id: workspace_id.map(str::to_owned),
                status: SessionStatus::Exited,
                rows: 24,
                cols: 80,
                last_event_seq: 0,
                exit_code: Some(0),
                attention_state: AttentionState::None,
                attention_reason: None,
                created_at: now,
                updated_at: now,
                last_activity_at: now,
                risky: false,
                agent_session_id: None,
                forked_from: None,
                state_since: now,
            })
            .unwrap();
    }

    #[tokio::test]
    async fn host_files_stat_and_download_what_a_terminal_printed() {
        let (app, dir, manager) = test_router_and_manager(None);
        let cwd = crate::util::canonicalize(&dir).unwrap().join("work");
        std::fs::create_dir_all(cwd.join("shots")).unwrap();
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];
        std::fs::write(cwd.join("shots").join("menu.png"), png).unwrap();
        // Agent-written HTML must still arrive as a download, never a page.
        std::fs::write(cwd.join("report.html"), "<script>alert(1)</script>").unwrap();
        insert_session_at(&manager, "s1", &cwd);
        let abs = cwd.join("shots").join("menu.png");

        // Like every /api route, these need a token off loopback.
        let remote = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/s1/files/download?path=shots%2Fmenu.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(remote.status(), StatusCode::UNAUTHORIZED);

        // Stat answers in request order; a non-file is null, not an error.
        let stat = app
            .clone()
            .oneshot(local(
                "POST",
                "/api/sessions/s1/files/stat",
                Some(serde_json::json!({
                    "paths": ["shots/menu.png", abs.to_str().unwrap(), "missing.png", "shots", "/api/sessions/:id"],
                })),
            ))
            .await
            .unwrap();
        assert_eq!(stat.status(), StatusCode::OK);
        let files = json(stat).await["files"].clone();
        assert_eq!(files[0]["path"], "shots/menu.png");
        assert_eq!(files[0]["resolved"], abs.to_str().unwrap());
        assert_eq!(files[0]["size"], png.len());
        assert_eq!(files[1]["resolved"], abs.to_str().unwrap());
        assert_eq!(files[2], Value::Null);
        assert_eq!(files[3], Value::Null);
        assert_eq!(files[4], Value::Null);

        let too_many = vec!["x"; super::host_files::MAX_STAT_PATHS + 1];
        let refused = app
            .clone()
            .oneshot(local(
                "POST",
                "/api/sessions/s1/files/stat",
                Some(serde_json::json!({ "paths": too_many })),
            ))
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);

        // The download is the file's exact bytes, labelled as an attachment.
        let got = app
            .clone()
            .oneshot(local("GET", "/api/sessions/s1/files/download?path=shots%2Fmenu.png", None))
            .await
            .unwrap();
        assert_eq!(got.status(), StatusCode::OK);
        let h = got.headers().clone();
        assert_eq!(h["content-type"], "application/octet-stream");
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert_eq!(
            h["content-disposition"],
            "attachment; filename=\"menu.png\"; filename*=UTF-8''menu.png"
        );
        let body = to_bytes(got.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], &png[..]);

        let html = app
            .clone()
            .oneshot(local("GET", "/api/sessions/s1/files/download?path=report.html", None))
            .await
            .unwrap();
        assert_eq!(html.status(), StatusCode::OK);
        assert_eq!(html.headers()["content-type"], "application/octet-stream");
        assert!(html.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment;"));

        for (uri, status) in [
            ("/api/sessions/s1/files/download?path=missing.png", StatusCode::NOT_FOUND),
            ("/api/sessions/s1/files/download?path=shots", StatusCode::BAD_REQUEST),
            ("/api/sessions/nope/files/download?path=shots%2Fmenu.png", StatusCode::NOT_FOUND),
        ] {
            let r = app.clone().oneshot(local("GET", uri, None)).await.unwrap();
            assert_eq!(r.status(), status, "{uri}");
        }

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A page opens with the files around it, for a browser that holds no token,
    /// and gets nothing else.
    #[tokio::test]
    async fn router_serves_a_page_preview_sandboxed_from_the_api() {
        let (app, dir, manager) = test_router_and_manager(None);
        let cwd = crate::util::canonicalize(&dir).unwrap().join("work");
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        std::fs::create_dir_all(cwd.join("shots")).unwrap();
        std::fs::write(cwd.join("docs").join("报告 1.html"), "<h1>hi</h1>").unwrap();
        std::fs::write(cwd.join("shots").join("clip.mp4"), b"0123456789").unwrap();
        std::fs::write(cwd.join("voice.m4a"), b"0123456789").unwrap();
        std::fs::write(cwd.join(".env"), b"SECRET=1").unwrap();
        insert_session_at(&manager, "s1", &cwd);
        let call = |req: Request<Body>| {
            let app = app.clone();
            async move { app.oneshot(req).await.unwrap() }
        };
        // Neither loopback nor a token, as a page's own requests are off-host.
        let anonymous = |uri: String| Request::builder().uri(uri).body(Body::empty()).unwrap();
        let open = |path: &str| {
            local("POST", "/api/sessions/s1/files/page", Some(serde_json::json!({ "path": path })))
        };

        let opened = call(open("docs/报告 1.html")).await;
        assert_eq!(opened.status(), StatusCode::OK);
        let opened = json(opened).await;
        assert_eq!(opened["path"], "docs/报告 1.html");
        let base = opened["base"].as_str().unwrap().to_string();

        let page = call(anonymous(format!("{base}docs/%E6%8A%A5%E5%91%8A%201.html"))).await;
        assert_eq!(page.status(), StatusCode::OK);
        let h = page.headers();
        assert_eq!(h["content-type"], "text/html");
        let policy = h["content-security-policy"].to_str().unwrap();
        assert!(policy.starts_with("sandbox allow-scripts "), "{policy}");
        assert!(!policy.contains("allow-same-origin"), "{policy}");
        assert_eq!(h["referrer-policy"], "no-referrer");

        // A file above the page's folder, in part, as a video player asks.
        let mut part = anonymous(format!("{base}shots/clip.mp4"));
        part.headers_mut().insert("range", "bytes=2-4".parse().unwrap());
        let part = call(part).await;
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.headers()["content-type"], "video/mp4");
        assert_eq!(&to_bytes(part.into_body(), 64).await.unwrap()[..], b"234");
        // By the name browsers know it, or it downloads in a tab of its own.
        let sound = call(anonymous(format!("{base}voice.m4a"))).await;
        assert_eq!(sound.headers()["content-type"], "audio/mp4");

        for uri in [
            format!("{base}.env"),
            format!("{base}%2e%2e/data/asm.sqlite3"),
            format!("{base}/etc/passwd"),
            "/api/preview/nope/docs/a.html".to_string(),
        ] {
            assert_eq!(call(anonymous(uri.clone())).await.status(), StatusCode::NOT_FOUND, "{uri}");
        }
        assert_eq!(call(open("docs/missing.html")).await.status(), StatusCode::NOT_FOUND);

        // Its scripts can't use the API through a trusted loopback connection,
        // but can fetch the page's own files.
        let from_page = |mut req: Request<Body>| {
            req.headers_mut().insert("origin", "null".parse().unwrap());
            req
        };
        for req in [local("GET", "/api/sessions", None), open("docs/报告 1.html")] {
            assert_eq!(call(from_page(req)).await.status(), StatusCode::FORBIDDEN);
        }
        let data = call(from_page(anonymous(format!("{base}shots/clip.mp4")))).await;
        assert_eq!(data.status(), StatusCode::OK);
        assert_eq!(data.headers()["access-control-allow-origin"], "*");

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Either side of a change opens as a preview, and a page from a commit finds
    /// that commit's files around it, whatever is on disk by now.
    #[tokio::test]
    async fn router_previews_both_sides_of_a_change() {
        let (app, dir, manager) = test_router_and_manager(None);
        let cwd = dir.join("work");
        let git = |args: &[&str]| {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            let out = std::process::Command::new("git")
                .args(identity)
                .args(args)
                .current_dir(&cwd)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let write = |path: &str, text: &str| {
            let path = cwd.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("docs/a 1.html", "<h1>old</h1>");
        write("docs/a.css", "old");
        write("clip.mp4", "0123456789");
        write(".out/b.html", "hidden folder");
        write(".env", "SECRET=1");
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "one"]);
        let first = git(&["rev-parse", "HEAD"]);
        write("docs/a 1.html", "<h1>new</h1>");
        write("docs/a.css", "new");
        write("fresh.wav", "sound");
        std::fs::remove_file(cwd.join("clip.mp4")).unwrap();
        std::fs::remove_dir_all(cwd.join(".out")).unwrap();
        insert_session_at(&manager, "s1", &cwd);

        let call = |req: Request<Body>| {
            let app = app.clone();
            async move { app.oneshot(req).await.unwrap() }
        };
        let anonymous = |uri: String| Request::builder().uri(uri).body(Body::empty()).unwrap();
        let open = |body: Value| call(local("POST", "/api/sessions/s1/scm/page", Some(body)));
        let base = |opened: &Value| opened["base"].as_str().unwrap().to_string();
        let text = |r: axum::response::Response| async move {
            assert_eq!(r.status(), StatusCode::OK);
            String::from_utf8(to_bytes(r.into_body(), 1024).await.unwrap().to_vec()).unwrap()
        };

        for (body, version) in [
            (serde_json::json!({ "path": "docs/a 1.html" }), "new"),
            (serde_json::json!({ "path": "docs/a 1.html", "side": "before" }), "old"),
            (serde_json::json!({ "path": "docs/a 1.html", "commit": first.as_str() }), "old"),
        ] {
            let opened = json(open(body).await).await;
            assert_eq!(opened["path"], "docs/a 1.html");
            let page = call(anonymous(format!("{}docs/a%201.html", base(&opened)))).await;
            assert_eq!(page.headers()["content-type"], "text/html");
            let policy = page.headers()["content-security-policy"].to_str().unwrap();
            assert!(policy.starts_with("sandbox allow-scripts "), "{policy}");
            assert_eq!(text(page).await, format!("<h1>{version}</h1>"));
            let css = call(anonymous(format!("{}docs/a.css", base(&opened)))).await;
            assert_eq!(css.headers()["content-type"], "text/css");
            assert_eq!(text(css).await, version);
            for refused in [".env", "%2e%2e/data/asm.sqlite3", "docs/none.css"] {
                let r = call(anonymous(format!("{}{refused}", base(&opened)))).await;
                assert!(r.status().is_client_error(), "{refused}: {}", r.status());
            }
        }

        // A deleted video plays from the commit, a part at a time.
        let clip = open(serde_json::json!({ "path": "clip.mp4", "side": "before" })).await;
        let uri = format!("{}clip.mp4", base(&json(clip).await));
        let mut part = anonymous(uri.clone());
        part.headers_mut().insert("range", "bytes=2-4".parse().unwrap());
        let part = call(part).await;
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.headers()["content-type"], "video/mp4");
        assert_eq!(part.headers()["content-range"], "bytes 2-4/10");
        assert_eq!(part.headers()["content-length"], "3");
        assert_eq!(&to_bytes(part.into_body(), 64).await.unwrap()[..], b"234");
        let whole = call(anonymous(uri)).await;
        assert_eq!(whole.headers()["accept-ranges"], "bytes");
        assert_eq!(text(whole).await, "0123456789");

        // A page in a hidden folder that is gone from disk.
        let hidden = open(serde_json::json!({ "path": ".out/b.html", "side": "before" })).await;
        let hidden = json(hidden).await;
        assert_eq!(hidden["path"], "b.html");
        let page = call(anonymous(format!("{}b.html", base(&hidden)))).await;
        assert_eq!(text(page).await, "hidden folder");

        for (body, status) in [
            (serde_json::json!({ "path": "clip.mp4" }), StatusCode::NOT_FOUND),
            (serde_json::json!({ "path": "fresh.wav", "side": "before" }), StatusCode::NOT_FOUND),
            // The first commit has no parent.
            (
                serde_json::json!({ "path": "clip.mp4", "side": "before", "commit": first.as_str() }),
                StatusCode::NOT_FOUND,
            ),
            (serde_json::json!({ "path": "clip.mp4", "commit": "HEAD~1" }), StatusCode::BAD_REQUEST),
            (serde_json::json!({ "path": "../x.mp4", "side": "before" }), StatusCode::BAD_REQUEST),
        ] {
            assert_eq!(open(body.clone()).await.status(), status, "{body}");
        }

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn agent_call(method: &str, uri: &str, token: Option<&str>, body: Option<Value>) -> Request<Body> {
        let mut req = local(method, uri, body);
        if let Some(token) = token {
            req.headers_mut()
                .insert("authorization", format!("Bearer {token}").parse().unwrap());
        }
        req
    }

    /// A session process with no agent token in its environment (the daemon
    /// here has no agent API, as one older than the forum had none) claims its
    /// own from this host, and nobody claims one from elsewhere.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_process_claims_its_agent_token_from_this_host_only() {
        use crate::domain::Workspace;
        let (app, dir, manager) = test_router_and_manager(None);
        let cwd = crate::util::canonicalize(&dir).unwrap();
        manager
            .db()
            .insert_workspace(&Workspace {
                id: "ws1".into(),
                name: "shared".into(),
                root_path: cwd.to_string_lossy().into_owned(),
                is_git: false,
                created_at: 1,
            })
            .unwrap();
        let res = app
            .clone()
            .oneshot(local(
                "POST",
                "/api/sessions",
                Some(serde_json::json!({
                    "agent_plugin_id": "shell",
                    "cwd": cwd.to_string_lossy(),
                    "workspace_id": "ws1",
                })),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let id = json(res).await["session"]["id"].as_str().unwrap().to_string();
        let handle = manager.live_handle(&id).unwrap();
        let pid = handle.pid().expect("a native session knows its process");
        let claim = |pid: u32| local("POST", crate::auth::AGENT_CLAIM_ROUTE, Some(serde_json::json!({ "pid": pid })));
        let call = |req: Request<Body>| {
            let app = app.clone();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let status = res.status();
                (status, json(res).await)
            }
        };

        // The session's own process gets the session's token, which then
        // works on the forum routes as the session.
        let (status, v) = call(claim(pid)).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["session_id"], id.as_str());
        let token = v["token"].as_str().unwrap().to_string();
        assert_eq!(token, manager.db().agent_token(&id, 0).unwrap());
        let (status, v) = call(agent_call("GET", "/api/agent/forum", Some(&token), None)).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["me"]["session_id"], id.as_str());

        // A process outside every session gets none.
        let (status, _) = call(claim(std::process::id())).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Not from another host, nor through the relay tunnel.
        let mut off_host = claim(pid);
        off_host
            .extensions_mut()
            .insert(ConnectInfo("192.0.2.7:5000".parse::<SocketAddr>().unwrap()));
        assert_eq!(call(off_host).await.0, StatusCode::UNAUTHORIZED);
        let mut tunneled = claim(pid);
        tunneled.extensions_mut().insert(crate::auth::ListenerKind::Tunnel);
        assert_eq!(call(tunneled).await.0, StatusCode::UNAUTHORIZED);

        let _ = handle.stop();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_copilot_follows_its_main_session_and_signs_as_a_copilot() {
        use crate::domain::Workspace;
        let (app, dir, manager) = test_router_and_manager(None);
        let cwd = crate::util::canonicalize(&dir).unwrap();
        manager
            .db()
            .insert_workspace(&Workspace {
                id: "ws1".into(),
                name: "shared".into(),
                root_path: cwd.to_string_lossy().into_owned(),
                is_git: false,
                created_at: 1,
            })
            .unwrap();
        let main_id = "aaaaaaaa-0000-0000-0000-000000000001";
        let cop_id = "cccccccc-0000-0000-0000-000000000003";
        insert_session_in(&manager, main_id, &cwd, Some("ws1"), "claude");
        insert_session_in(&manager, cop_id, &cwd, Some("ws1"), "codex");
        let (thread, _) = manager
            .db()
            .forum_create_thread(
                "ws1",
                &crate::forum::Author::copilot(cop_id, "codex"),
                "thought",
                "Copilot review: claude (aaaaaaaa)",
                "hello",
                1,
            )
            .unwrap();
        manager
            .db()
            .insert_copilot(cop_id, main_id, "codex", thread.id, 1)
            .unwrap();
        let token = |id: &str| manager.db().agent_token(id, 1).unwrap();
        let (main_token, cop_token) = (token(main_id), token(cop_id));
        let call = |req: Request<Body>| {
            let app = app.clone();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let status = res.status();
                (status, json(res).await)
            }
        };

        // The copilot sees whom it follows; nobody else has a `pilot`.
        let (status, v) = call(agent_call("GET", "/api/agent/pilot", Some(&cop_token), None)).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["main"]["label"], "claude (aaaaaaaa)");
        assert_eq!(v["main"]["session_id"], main_id);
        assert_eq!(v["topic"], thread.id);
        assert!(v["changes"].is_null(), "not a git checkout");
        let (status, _) = call(agent_call("GET", "/api/agent/pilot", Some(&main_token), None)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = call(agent_call("GET", "/api/agent/pilot", None, None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // What it posts is signed as a copilot.
        let (status, v) = call(agent_call(
            "POST",
            &format!("/api/agent/forum/threads/{}/posts", thread.id),
            Some(&cop_token),
            Some(serde_json::json!({ "kind": "question", "body": "Is `x` ever None?" })),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["post"]["author_label"], "codex copilot (cccccccc)");

        // The session list pairs it with its main session, and names it so.
        let (_, v) = call(local("GET", "/api/sessions", None)).await;
        let row = |id: &str| {
            v["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["id"] == id)
                .cloned()
                .unwrap()
        };
        let cop = row(cop_id);
        assert_eq!(cop["copilot_of"], main_id);
        assert_eq!(cop["copilot_thread"], thread.id);
        assert_eq!(cop["title"], "Copilot of claude (aaaaaaaa)");
        assert!(row(main_id)["copilot_of"].is_null());

        // A session that has ended can't be given a copilot.
        let (status, v) = call(local(
            "POST",
            &format!("/api/sessions/{main_id}/copilot"),
            Some(serde_json::json!({ "agent_plugin_id": "codex" })),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(v["error"].as_str().unwrap_or_default().contains("isn't running"), "{v}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn workspace_forum_between_agents_and_the_user() {
        use crate::domain::Workspace;
        let (app, dir, manager) = test_router_and_manager(None);
        let cwd = crate::util::canonicalize(&dir).unwrap();
        for (id, name) in [("ws1", "shared"), ("ws2", "elsewhere")] {
            manager
                .db()
                .insert_workspace(&Workspace {
                    id: id.into(),
                    name: name.into(),
                    root_path: cwd.to_string_lossy().into_owned(),
                    is_git: false,
                    created_at: 1,
                })
                .unwrap();
        }
        let a_id = "aaaaaaaa-0000-0000-0000-000000000001";
        let b_id = "bbbbbbbb-0000-0000-0000-000000000002";
        insert_session_in(&manager, a_id, &cwd, Some("ws1"), "claude");
        insert_session_in(&manager, b_id, &cwd, Some("ws1"), "codex");
        insert_session_in(&manager, "loner", &cwd, None, "claude");
        insert_session_in(&manager, "far", &cwd, Some("ws2"), "pi");
        let token = |id: &str| manager.db().agent_token(id, 1).unwrap();
        let (a, b, loner, far) = (token(a_id), token(b_id), token("loner"), token("far"));
        let call = |req: Request<Body>| {
            let app = app.clone();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let status = res.status();
                (status, json(res).await)
            }
        };

        // The agent routes take an agent token and nothing else: not loopback
        // trust, not a device token. And an agent token opens nothing else.
        let (status, _) = call(agent_call("GET", "/api/agent/forum", None, None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = call(agent_call("GET", "/api/agent/forum", Some("asma_forged"), None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let mut off_host = Request::builder()
            .uri("/api/sessions")
            .header("authorization", format!("Bearer {a}"))
            .body(Body::empty())
            .unwrap();
        off_host
            .extensions_mut()
            .insert(ConnectInfo("192.0.2.7:5000".parse::<SocketAddr>().unwrap()));
        assert_eq!(app.clone().oneshot(off_host).await.unwrap().status(), StatusCode::UNAUTHORIZED);

        // Agent A asks; the author is A, whatever the body might claim.
        let (status, v) = call(agent_call(
            "POST",
            "/api/agent/forum/threads",
            Some(&a),
            Some(serde_json::json!({ "kind": "question", "title": "Who owns db.rs?", "body": "Asking before I edit it." })),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let topic = v["thread"]["id"].as_i64().unwrap();
        assert_eq!(v["post"]["author_label"], "claude (aaaaaaaa)");
        assert_eq!(v["post"]["author_session_id"], a_id);
        let (status, v) = call(agent_call(
            "POST",
            "/api/agent/forum/threads",
            Some(&a),
            Some(serde_json::json!({ "kind": "answer", "title": "x", "body": "x" })),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "a topic can't open with an answer: {v}");

        // B sees it unread, takes it, and answers.
        let (_, v) = call(agent_call("GET", "/api/agent/forum", Some(&b), None)).await;
        assert_eq!(v["workspace"]["name"], "shared");
        assert_eq!(v["me"]["label"], "codex (bbbbbbbb)");
        assert_eq!(v["threads"][0]["unread"], 1);
        let (_, v) = call(agent_call("POST", "/api/agent/forum/unread", Some(&b), Some(serde_json::json!({})))).await;
        assert_eq!(v["threads"][0]["posts"][0]["body"], "Asking before I edit it.");
        assert_eq!(v["left"], 0);
        let (_, v) = call(agent_call("POST", "/api/agent/forum/unread", Some(&b), Some(serde_json::json!({})))).await;
        assert_eq!(v["threads"].as_array().unwrap().len(), 0, "taken once");
        let (status, v) = call(agent_call(
            "POST",
            &format!("/api/agent/forum/threads/{topic}/posts"),
            Some(&b),
            Some(serde_json::json!({ "body": "I do; go ahead after 3pm." })),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["post"]["kind"], "answer", "the default reply kind");

        // The user reads the same forum from the web client, and posts as `user`.
        let (status, v) = call(local("GET", "/api/workspaces/ws1/forum", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["threads"][0]["post_count"], 2);
        assert_eq!(v["latest_post_id"], v["threads"][0]["last_post_id"]);
        assert!(v["threads"][0].get("unread").is_none());
        let (status, v) = call(local(
            "POST",
            &format!("/api/workspaces/ws1/forum/threads/{topic}/posts"),
            Some(serde_json::json!({ "kind": "thought", "body": "Both of you: keep the schema stable." })),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["post"]["author_label"], "user");
        assert_eq!(v["post"]["author_session_id"], Value::Null);
        let (_, v) = call(local("GET", &format!("/api/workspaces/ws1/forum/threads/{topic}"), None)).await;
        assert_eq!(v["posts"].as_array().unwrap().len(), 3);

        // A reads the whole topic: B's answer and the user's note are new to it.
        let (_, v) = call(agent_call("GET", "/api/agent/forum", Some(&a), None)).await;
        assert_eq!(v["threads"][0]["unread"], 2);
        let (_, v) = call(agent_call(
            "POST",
            &format!("/api/agent/forum/threads/{topic}/read"),
            Some(&a),
            Some(serde_json::json!({})),
        ))
        .await;
        assert_eq!(v["posts"][2]["body"], "Both of you: keep the schema stable.");
        let (_, v) = call(agent_call("GET", "/api/agent/forum", Some(&a), None)).await;
        assert_eq!(v["threads"][0]["unread"], 0);

        // `who` lists this workspace's sessions, and marks the caller.
        let (status, v) = call(agent_call("GET", "/api/agent/forum/who", Some(&a), None)).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let who = v["sessions"].as_array().unwrap();
        assert_eq!(who.len(), 2, "{v}");
        assert!(who.iter().any(|s| s["session_id"] == a_id && s["you"] == true));
        assert!(who.iter().any(|s| s["session_id"] == b_id && s["you"] == false));

        // Another workspace's agent can't reach this forum's topics, and a
        // session outside any workspace has no forum at all.
        let (status, _) = call(agent_call(
            "POST",
            &format!("/api/agent/forum/threads/{topic}/read"),
            Some(&far),
            Some(serde_json::json!({})),
        ))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, v) = call(agent_call("GET", "/api/agent/forum", Some(&far), None)).await;
        assert_eq!(v["threads"].as_array().unwrap().len(), 0);
        let (status, _) = call(agent_call("GET", "/api/agent/forum", Some(&loner), None)).await;
        assert_eq!(status, StatusCode::CONFLICT);

        // The client side refuses what doesn't belong, and the user can delete.
        let (status, _) = call(local("GET", &format!("/api/workspaces/ws2/forum/threads/{topic}"), None)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(local("GET", "/api/workspaces/nope/forum", None)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(local(
            "POST",
            "/api/workspaces/ws1/forum/threads",
            Some(serde_json::json!({ "kind": "question", "title": "  ", "body": "x" })),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) =
            call(local("DELETE", &format!("/api/workspaces/ws1/forum/threads/{topic}"), None)).await;
        assert_eq!(status, StatusCode::OK);
        let (_, v) = call(local("GET", "/api/workspaces/ws1/forum", None)).await;
        assert_eq!(v["threads"].as_array().unwrap().len(), 0);

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_archived_topic_takes_no_posts_until_the_user_unarchives_it() {
        use crate::domain::Workspace;
        let (app, dir, manager) = test_router_and_manager(None);
        let cwd = crate::util::canonicalize(&dir).unwrap();
        manager
            .db()
            .insert_workspace(&Workspace {
                id: "ws1".into(),
                name: "shared".into(),
                root_path: cwd.to_string_lossy().into_owned(),
                is_git: false,
                created_at: 1,
            })
            .unwrap();
        let a_id = "aaaaaaaa-0000-0000-0000-000000000001";
        insert_session_in(&manager, a_id, &cwd, Some("ws1"), "claude");
        let a = manager.db().agent_token(a_id, 1).unwrap();
        let call = |req: Request<Body>| {
            let app = app.clone();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let status = res.status();
                (status, json(res).await)
            }
        };
        let (_, v) = call(agent_call(
            "POST",
            "/api/agent/forum/threads",
            Some(&a),
            Some(serde_json::json!({ "kind": "proposal", "title": "Split db.rs", "body": "Proposing." })),
        ))
        .await;
        let topic = v["thread"]["id"].as_i64().unwrap();
        assert_eq!(v["thread"]["archived_at"], Value::Null, "{v}");
        let archive = |archived: bool| {
            local(
                "POST",
                &format!("/api/workspaces/ws1/forum/threads/{topic}/archive"),
                Some(serde_json::json!({ "archived": archived })),
            )
        };

        // An agent can't archive: its token opens no client route.
        let mut by_agent = archive(true);
        by_agent
            .headers_mut()
            .insert("authorization", format!("Bearer {a}").parse().unwrap());
        by_agent
            .extensions_mut()
            .insert(ConnectInfo("192.0.2.7:5000".parse::<SocketAddr>().unwrap()));
        assert_eq!(call(by_agent).await.0, StatusCode::UNAUTHORIZED);
        let (status, _) = call(local(
            "POST",
            "/api/workspaces/ws1/forum/threads/999/archive",
            Some(serde_json::json!({ "archived": true })),
        ))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // The user archives it: the listing and the topic say so.
        let (status, v) = call(archive(true)).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert!(v["thread"]["archived_at"].as_i64().is_some(), "{v}");
        let (_, v) = call(local("GET", "/api/workspaces/ws1/forum", None)).await;
        assert!(v["threads"][0]["archived_at"].as_i64().is_some(), "{v}");

        // Nobody can post in it: not the agent, not the user. Notify, which
        // asks agents to answer, is refused too. Reading still works.
        let posts = format!("/api/agent/forum/threads/{topic}/posts");
        let (status, v) = call(agent_call(
            "POST",
            &posts,
            Some(&a),
            Some(serde_json::json!({ "body": "One more thing." })),
        ))
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        assert!(v["error"].as_str().unwrap().contains("archived"), "{v}");
        let user_post = || {
            local(
                "POST",
                &format!("/api/workspaces/ws1/forum/threads/{topic}/posts"),
                Some(serde_json::json!({ "body": "Agreed." })),
            )
        };
        let (status, _) = call(user_post()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = call(local(
            "POST",
            &format!("/api/workspaces/ws1/forum/threads/{topic}/notify"),
            Some(serde_json::json!({ "session_ids": [a_id] })),
        ))
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, v) = call(agent_call(
            "POST",
            &format!("/api/agent/forum/threads/{topic}/read"),
            Some(&a),
            Some(serde_json::json!({})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["posts"].as_array().unwrap().len(), 1, "nothing slipped in");

        // Unarchived, it takes posts again.
        let (status, v) = call(archive(false)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["thread"]["archived_at"], Value::Null);
        let (status, _) = call(user_post()).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(agent_call(
            "POST",
            &posts,
            Some(&a),
            Some(serde_json::json!({ "body": "One more thing." })),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);

        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }
}
