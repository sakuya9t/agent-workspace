//! Copilot routes ([`crate::copilot`]).
//!
//! - `POST /api/sessions/:id/copilot` (web client): give a running session a
//!   copilot. Starting a session *with* one goes through `POST /api/sessions`
//!   with a `copilot` field.
//! - `GET /api/agent/pilot` (agent token): what a copilot's main session is
//!   doing, for `asm-daemon forum pilot`. The token names the copilot, and the
//!   pair names the only session it can ask about.

use std::collections::HashMap;
use std::path::PathBuf;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use super::forum::AgentSession;
use super::{AppError, AppState};
use crate::forum::Author;
use crate::plugins::usage::TranscriptContext;
use crate::session_manager::CopilotSpec;

#[derive(Debug, Deserialize)]
pub struct CopilotBody {
    agent_plugin_id: String,
    /// Model override; omit (or send `""`) for the agent's own default.
    #[serde(default)]
    model: Option<String>,
    /// The copilot agent's option toggles (`AgentPlugin::options`), such as
    /// skipping its permission prompts.
    #[serde(default)]
    options: HashMap<String, bool>,
}

impl CopilotBody {
    pub fn spec(self) -> CopilotSpec {
        CopilotSpec {
            agent_plugin_id: self.agent_plugin_id,
            model: super::normalize_model(self.model),
            options: self.options.into_iter().collect(),
        }
    }
}

/// `Copilot of claude (74b9ace0)`: a copilot's title in the session list.
pub fn title(state: &AppState, main_id: &str) -> Option<String> {
    let main = state.manager.get_session(main_id).ok().flatten()?;
    Some(format!(
        "Copilot of {}",
        Author::session(&main.id, &main.agent_plugin_id).label
    ))
}

pub async fn start(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<CopilotBody>,
) -> Result<Json<Value>, AppError> {
    let manager = state.manager.clone();
    // Validating launches the agent's binary lookup, and a same-agent copilot
    // is handed to a background thread: keep it all off the async runtime.
    let pair = tokio::task::spawn_blocking(move || manager.start_copilot(&id, body.spec()))
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("copilot task: {e}")))??;
    Ok(Json(json!({
        "copilot_id": pair.copilot_id,
        "thread_id": pair.thread_id,
    })))
}

pub async fn agent_pilot(
    State(state): State<AppState>,
    Extension(caller): Extension<AgentSession>,
) -> Result<Json<Value>, AppError> {
    // Reads the main agent's transcript and runs git.
    tokio::task::spawn_blocking(move || pilot(&state, &caller.0))
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("pilot task: {e}")))?
        .map(Json)
}

fn pilot(state: &AppState, copilot_id: &str) -> Result<Value, AppError> {
    let db = state.manager.db();
    let seat = db.copilot_seat(copilot_id)?.ok_or_else(|| {
        AppError(
            StatusCode::CONFLICT,
            "this session is not a copilot, so it has no main session to follow".into(),
        )
    })?;
    let main = state.manager.get_session(&seat.main_id)?.ok_or_else(|| {
        AppError(
            StatusCode::NOT_FOUND,
            "the session this copilot follows no longer exists".into(),
        )
    })?;
    let digest = state
        .manager
        .registry()
        .get(&main.agent_plugin_id)
        .and_then(|p| {
            p.digest(&TranscriptContext {
                cwd: PathBuf::from(&main.working_directory),
                started_at_ms: main.created_at,
                native_session_id: main.agent_session_id.clone(),
            })
        });
    let changes = crate::copilot::changes(std::path::Path::new(&main.working_directory));
    let branch = state
        .manager
        .get_instance_for_session(&main.id)
        .ok()
        .flatten()
        .and_then(|i| i.branch);
    Ok(json!({
        "main": {
            "session_id": main.id,
            "label": Author::session(&main.id, &main.agent_plugin_id).label,
            "agent": main.agent_plugin_id,
            "status": main.status.as_str(),
            "attention_state": main.attention_state.as_str(),
            "state_since": main.state_since,
            "working_directory": main.working_directory,
            "branch": branch,
        },
        "topic": seat.thread_id,
        "digest": digest,
        "changes": changes.map(|(status, stat)| json!({ "status": status, "stat": stat })),
    }))
}
