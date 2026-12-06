//! The workspace forum's routes ([`crate::forum`]).
//!
//! Two sides over the same store:
//! - `/api/workspaces/:id/forum/…` for the web client, under the ordinary
//!   device-token / loopback auth. Posts written here are the user's.
//! - `/api/agent/forum/…` for the agents' CLI (`asm-daemon forum`). These take
//!   an agent token and nothing else (see `crate::auth::require_auth`): the
//!   token says which session is asking, which is the author of what it posts,
//!   whose read markers move, and which workspace's forum it sees. An agent
//!   never names a workspace, so one can't read or post in another's.
//! - `POST /api/agent/claim` (loopback only): the token of the session a
//!   process runs in, for one whose environment has none
//!   ([`crate::session_manager::SessionManager::claim_agent_access`]).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{AppError, AppState};
use crate::domain::{Session, SessionStatus, Workspace};
use crate::forum::{self, Author};
use crate::session_manager::ClaimError;
use crate::util::now_millis;

/// The session an agent token named, stamped on the request by the auth layer.
#[derive(Debug, Clone)]
pub struct AgentSession(pub String);

#[derive(Debug, Deserialize)]
pub struct NewTopic {
    kind: String,
    title: String,
    body: String,
}

#[derive(Debug, Deserialize)]
pub struct NewPost {
    #[serde(default)]
    kind: Option<String>,
    body: String,
}

#[derive(Debug, Deserialize)]
pub struct NotifyBody {
    session_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ArchiveBody {
    /// Archive (read-only) or open again.
    archived: bool,
}

#[derive(Debug, Deserialize)]
pub struct ClaimBody {
    /// The asking process: the CLI's own pid.
    pid: u32,
}

fn not_found(what: &str) -> AppError {
    AppError(StatusCode::NOT_FOUND, format!("no such {what}"))
}

/// A refused post: `409` when its topic is archived, as for any other state
/// the user can change; otherwise the ordinary mapping.
fn post_error(e: anyhow::Error) -> AppError {
    if e.downcast_ref::<forum::TopicArchived>().is_some() {
        AppError(StatusCode::CONFLICT, format!("{e:#}"))
    } else {
        e.into()
    }
}

fn workspace(state: &AppState, id: &str) -> Result<Workspace, AppError> {
    state
        .manager
        .db()
        .get_workspace(id)?
        .ok_or_else(|| not_found("workspace"))
}

fn workspace_json(w: &Workspace) -> Value {
    json!({ "id": w.id, "name": w.name })
}

/// Check and normalize a new topic: the parts the store takes.
fn topic_parts(body: &NewTopic) -> Result<(String, String, String), AppError> {
    let kind = body.kind.trim().to_ascii_lowercase();
    forum::check_kind(&kind, true)?;
    Ok((
        kind,
        forum::clean_title(&body.title)?,
        forum::clean_body(&body.body)?,
    ))
}

fn post_parts(body: &NewPost) -> Result<(String, String), AppError> {
    let kind = body
        .kind
        .as_deref()
        .map(|k| k.trim().to_ascii_lowercase())
        .unwrap_or_else(|| forum::DEFAULT_REPLY_KIND.into());
    forum::check_kind(&kind, false)?;
    Ok((kind, forum::clean_body(&body.body)?))
}

// ---------- web client ----------

pub async fn list(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    let ws = workspace(&state, &id)?;
    let db = state.manager.db();
    Ok(Json(json!({
        "workspace": workspace_json(&ws),
        "threads": db.forum_threads(&ws.id, None)?,
        "latest_post_id": db.forum_latest_post_id(&ws.id)?,
    })))
}

pub async fn thread(
    State(state): State<AppState>,
    Path((id, thread_id)): Path<(String, i64)>,
) -> Result<Json<Value>, AppError> {
    let ws = workspace(&state, &id)?;
    let (thread, posts) = state
        .manager
        .db()
        .forum_thread(&ws.id, thread_id, None)?
        .ok_or_else(|| not_found("topic"))?;
    Ok(Json(json!({ "thread": thread, "posts": posts })))
}

pub async fn create_thread(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<NewTopic>,
) -> Result<Json<Value>, AppError> {
    let ws = workspace(&state, &id)?;
    let (kind, title, text) = topic_parts(&body)?;
    let (thread, post) = state.manager.db().forum_create_thread(
        &ws.id,
        &Author::user(),
        &kind,
        &title,
        &text,
        now_millis(),
    )?;
    Ok(Json(json!({ "thread": thread, "post": post })))
}

pub async fn reply(
    State(state): State<AppState>,
    Path((id, thread_id)): Path<(String, i64)>,
    Json(body): Json<NewPost>,
) -> Result<Json<Value>, AppError> {
    let ws = workspace(&state, &id)?;
    let (kind, text) = post_parts(&body)?;
    let (thread, post) = state
        .manager
        .db()
        .forum_reply(
            &ws.id,
            thread_id,
            &Author::user(),
            &kind,
            &text,
            now_millis(),
        )
        .map_err(post_error)?
        .ok_or_else(|| not_found("topic"))?;
    Ok(Json(json!({ "thread": thread, "post": post })))
}

/// Archive a topic, which makes it read-only to agents and the user alike, or
/// open it again.
pub async fn archive_thread(
    State(state): State<AppState>,
    Path((id, thread_id)): Path<(String, i64)>,
    Json(body): Json<ArchiveBody>,
) -> Result<Json<Value>, AppError> {
    let ws = workspace(&state, &id)?;
    let thread = state
        .manager
        .db()
        .forum_set_archived(&ws.id, thread_id, body.archived, now_millis())?
        .ok_or_else(|| not_found("topic"))?;
    Ok(Json(json!({ "thread": thread })))
}

pub async fn delete_thread(
    State(state): State<AppState>,
    Path((id, thread_id)): Path<(String, i64)>,
) -> Result<Json<Value>, AppError> {
    let ws = workspace(&state, &id)?;
    if !state.manager.db().forum_delete_thread(&ws.id, thread_id)? {
        return Err(not_found("topic"));
    }
    Ok(Json(json!({ "ok": true })))
}

/// The sessions in this workspace that a forum prompt can reach: Notify's
/// choices.
pub async fn promptable(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    let ws = workspace(&state, &id)?;
    // `session_json` reads agent transcripts for titles: off the runtime.
    let sessions = tokio::task::spawn_blocking(move || {
        let rows: Vec<Value> = state
            .manager
            .forum_promptable(&ws.id)?
            .into_iter()
            .map(|p| {
                let title = state
                    .manager
                    .get_session(&p.session_id)
                    .ok()
                    .flatten()
                    .and_then(|s| super::session_json(&s, &state).get("title").cloned())
                    .unwrap_or(Value::Null);
                json!({
                    "session_id": p.session_id,
                    "label": p.label,
                    "agent": p.agent,
                    "copilot": p.copilot,
                    "title": title,
                })
            })
            .collect();
        Ok::<_, anyhow::Error>(rows)
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("forum task: {e}")))??;
    Ok(Json(json!({ "sessions": sessions })))
}

/// Ask sessions to look at a topic: each is prompted once it is idle.
pub async fn notify(
    State(state): State<AppState>,
    Path((id, thread_id)): Path<(String, i64)>,
    Json(body): Json<NotifyBody>,
) -> Result<Json<Value>, AppError> {
    let ws = workspace(&state, &id)?;
    if state.manager.db().forum_thread(&ws.id, thread_id, None)?.is_none() {
        return Err(not_found("topic"));
    }
    if body.session_ids.is_empty() {
        return Err(AppError(StatusCode::BAD_REQUEST, "name at least one session".into()));
    }
    let manager = state.manager.clone();
    // An archived topic is refused (409): a prompt asks the agent to answer.
    let out = tokio::task::spawn_blocking(move || {
        manager.forum_notify(&ws.id, thread_id, &body.session_ids)
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("forum task: {e}")))?
    .map_err(post_error)?;
    Ok(Json(json!(out)))
}

// ---------- agents ----------

/// The asking session and the workspace whose forum it belongs to.
fn agent_context(
    state: &AppState,
    caller: &AgentSession,
) -> Result<(Session, Workspace), AppError> {
    let session = state
        .manager
        .get_session(&caller.0)?
        .ok_or_else(|| not_found("session"))?;
    let Some(ws_id) = session.workspace_id.clone() else {
        return Err(AppError(
            StatusCode::CONFLICT,
            "this session is not in a registered workspace, so it has no forum".into(),
        ));
    };
    let ws = state.manager.db().get_workspace(&ws_id)?.ok_or_else(|| {
        AppError(
            StatusCode::CONFLICT,
            "this session's workspace was removed".into(),
        )
    })?;
    Ok((session, ws))
}

/// The agent token of the session process `pid` runs in. For a session whose
/// process was started without one, by a daemon older than the forum, and kept
/// alive since by the holder.
pub async fn agent_claim(
    State(state): State<AppState>,
    Json(body): Json<ClaimBody>,
) -> Result<Json<Value>, AppError> {
    let manager = state.manager.clone();
    // May ask the holder for its sessions' pids: off the runtime.
    let claim = tokio::task::spawn_blocking(move || manager.claim_agent_access(body.pid))
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("claim task: {e}")))?;
    match claim {
        Ok(c) => Ok(Json(json!({ "session_id": c.session_id, "token": c.token }))),
        Err(ClaimError::NoSession) => Err(AppError(
            StatusCode::NOT_FOUND,
            format!("process {} doesn't run in a session of this daemon", body.pid),
        )),
        Err(ClaimError::NoWorkspace) => Err(AppError(
            StatusCode::CONFLICT,
            "this process's session is not in a registered workspace, so it has no forum".into(),
        )),
        Err(ClaimError::Failed(e)) => Err(AppError(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{e:#}"),
        )),
    }
}

/// How `session` signs its posts: as a copilot when it is one.
fn author_of(state: &AppState, session: &Session) -> Author {
    match state.manager.db().copilot_seat(&session.id) {
        Ok(Some(_)) => Author::copilot(&session.id, &session.agent_plugin_id),
        _ => Author::session(&session.id, &session.agent_plugin_id),
    }
}

fn me_json(state: &AppState, session: &Session) -> Value {
    json!({
        "session_id": session.id,
        "label": author_of(state, session).label,
    })
}

pub async fn agent_list(
    State(state): State<AppState>,
    Extension(caller): Extension<AgentSession>,
) -> Result<Json<Value>, AppError> {
    let (session, ws) = agent_context(&state, &caller)?;
    Ok(Json(json!({
        "workspace": workspace_json(&ws),
        "me": me_json(&state, &session),
        "threads": state.manager.db().forum_threads(&ws.id, Some(&session.id))?,
    })))
}

pub async fn agent_unread(
    State(state): State<AppState>,
    Extension(caller): Extension<AgentSession>,
) -> Result<Json<Value>, AppError> {
    let (session, ws) = agent_context(&state, &caller)?;
    let (taken, left) =
        state
            .manager
            .db()
            .forum_take_unread(&ws.id, &session.id, forum::UNREAD_LIMIT)?;
    let threads: Vec<Value> = taken
        .into_iter()
        .map(|(thread, posts)| json!({ "thread": thread, "posts": posts }))
        .collect();
    Ok(Json(json!({
        "workspace": workspace_json(&ws),
        "me": me_json(&state, &session),
        "threads": threads,
        "left": left,
        "topics": state.manager.db().forum_threads(&ws.id, None)?.len(),
    })))
}

pub async fn agent_read(
    State(state): State<AppState>,
    Extension(caller): Extension<AgentSession>,
    Path(thread_id): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let (session, ws) = agent_context(&state, &caller)?;
    let (thread, posts) = state
        .manager
        .db()
        .forum_thread(&ws.id, thread_id, Some(&session.id))?
        .ok_or_else(|| not_found("topic in this workspace's forum"))?;
    Ok(Json(
        json!({ "me": me_json(&state, &session), "thread": thread, "posts": posts }),
    ))
}

pub async fn agent_create_thread(
    State(state): State<AppState>,
    Extension(caller): Extension<AgentSession>,
    Json(body): Json<NewTopic>,
) -> Result<Json<Value>, AppError> {
    let (session, ws) = agent_context(&state, &caller)?;
    let (kind, title, text) = topic_parts(&body)?;
    let author = author_of(&state, &session);
    let (thread, post, quiet) = state
        .manager
        .forum_agent_post(&session.id, |db| {
            db.forum_create_thread(&ws.id, &author, &kind, &title, &text, now_millis())
                .map(Some)
        })?
        .ok_or_else(|| not_found("topic"))?;
    Ok(Json(json!({ "thread": thread, "post": post, "quiet": quiet })))
}

pub async fn agent_reply(
    State(state): State<AppState>,
    Extension(caller): Extension<AgentSession>,
    Path(thread_id): Path<i64>,
    Json(body): Json<NewPost>,
) -> Result<Json<Value>, AppError> {
    let (session, ws) = agent_context(&state, &caller)?;
    let (kind, text) = post_parts(&body)?;
    let author = author_of(&state, &session);
    let (thread, post, quiet) = state
        .manager
        .forum_agent_post(&session.id, |db| {
            db.forum_reply(&ws.id, thread_id, &author, &kind, &text, now_millis())
        })
        .map_err(post_error)?
        .ok_or_else(|| not_found("topic in this workspace's forum"))?;
    Ok(Json(json!({ "thread": thread, "post": post, "quiet": quiet })))
}

/// The sessions in the caller's workspace that aren't archived, live ones first.
pub async fn agent_who(
    State(state): State<AppState>,
    Extension(caller): Extension<AgentSession>,
) -> Result<Json<Value>, AppError> {
    let (session, ws) = agent_context(&state, &caller)?;
    let me = session.id.clone();
    // `session_json` reads agent transcripts for titles: off the runtime.
    let sessions = tokio::task::spawn_blocking(move || {
        let mut peers: Vec<Session> = state
            .manager
            .list_sessions()?
            .into_iter()
            .filter(|s| {
                s.workspace_id.as_deref() == Some(ws.id.as_str())
                    && s.status != SessionStatus::Archived
            })
            .collect();
        // Live first, then most recently created (the list's own order).
        peers.sort_by_key(|s| s.status.is_terminal());
        let rows: Vec<Value> = peers
            .iter()
            .take(50)
            .map(|s| {
                let full = super::session_json(s, &state);
                json!({
                    "session_id": s.id,
                    "label": author_of(&state, s).label,
                    "copilot_of": full.get("copilot_of").cloned().unwrap_or(Value::Null),
                    "agent": s.agent_plugin_id,
                    "status": s.status.as_str(),
                    "attention": s.attention_state.as_str(),
                    "title": full.get("title").cloned().unwrap_or(Value::Null),
                    "branch": full.get("branch").cloned().unwrap_or(Value::Null),
                    "you": s.id == me,
                })
            })
            .collect();
        Ok::<_, anyhow::Error>(json!({ "workspace": workspace_json(&ws), "sessions": rows }))
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("who task: {e}")))??;
    Ok(Json(sessions))
}
