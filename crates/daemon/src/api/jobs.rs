//! The job queue over HTTP ([`crate::jobs`]).
//!
//! The same routes twice: under `/api/agent/jobs` for a session, named by its
//! token, and under `/api/jobs` for the user, who can also arrange the queue. A
//! session changes only its own jobs; everyone sees the whole queue. A daemon
//! that doesn't keep the queue passes all of this on to the one that does.

use std::time::Duration;

use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::middleware::{from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{AgentSession, AppError, AppState};
use crate::forum::Author;
use crate::domain::Session;
use crate::jobs::{forward, Caller, Exit, JobError, Request, Size, Stray, Submitted, What};

/// How long a request to follow a job is held while nothing changes.
const HOLD: Duration = Duration::from_secs(20);
const MAX_BODY: usize = 1 << 20;

/// The routes a session has.
pub fn agent_routes(state: &AppState) -> Router<AppState> {
    routes("/api/agent/jobs").route_layer(from_fn_with_state(state.clone(), pass_on))
}

/// The routes the user has: the same, and those that arrange the queue. Other
/// daemons of this host ask here too.
pub fn user_routes(state: &AppState) -> Router<AppState> {
    routes("/api/jobs")
        .route("/api/jobs/:num/move", post(place))
        .route("/api/jobs/:num/hold", post(hold))
        .route("/api/jobs/:num/release", post(release))
        .route("/api/jobs/:num/priority", post(priority))
        .route("/api/jobs/:num/start", get(could_start).post(start))
        .route("/api/jobs/:num/pause", post(pause))
        .route("/api/jobs/:num/resume", post(resume))
        .route("/api/jobs/:num/extend", post(extend))
        .route("/api/jobs/stuck/resolve", post(resolve))
        .route("/api/jobs/services/:name/free", post(free_service))
        .route("/api/jobs/hold-all", post(hold_all))
        .route("/api/jobs/release-all", post(release_all))
        .route("/api/jobs/order/reset", post(automatic_order))
        .route("/api/jobs/notices", get(notices))
        .route("/api/jobs/notices/settled", post(notice_settled))
        .route_layer(from_fn_with_state(state.clone(), pass_on))
}

fn routes(prefix: &str) -> Router<AppState> {
    Router::new()
        .route(prefix, get(list).post(submit))
        .route(&format!("{prefix}/fit"), post(fit))
        .route(&format!("{prefix}/who"), get(who_is))
        .route(&format!("{prefix}/share"), get(share))
        .route(&format!("{prefix}/share/hours"), get(share_by_hour))
        .route(&format!("{prefix}/history"), post(history))
        .route(&format!("{prefix}/services"), get(services))
        .route(&format!("{prefix}/services/:name/restart"), post(restart_service))
        .route(&format!("{prefix}/:num"), get(show))
        .route(&format!("{prefix}/:num/follow"), get(follow))
        .route(&format!("{prefix}/:num/redeem"), post(redeem))
        .route(&format!("{prefix}/:num/exited"), post(exited))
        .route(&format!("{prefix}/:num/keep"), post(keep))
        .route(&format!("{prefix}/:num/cancel"), post(cancel))
        .route(&format!("{prefix}/:num/prompt-id"), post(prompt_id))
}

impl From<JobError> for AppError {
    fn from(e: JobError) -> Self {
        let (status, text) = match e {
            JobError::Off(why) => (StatusCode::SERVICE_UNAVAILABLE, why),
            JobError::NoSuchJob(n) => (StatusCode::NOT_FOUND, format!("there is no job {n}")),
            JobError::NotYours(n) => (
                StatusCode::FORBIDDEN,
                format!("job {n} belongs to another session"),
            ),
            JobError::Incomplete(why) => (StatusCode::BAD_REQUEST, why),
            JobError::Refused(why) => (StatusCode::UNPROCESSABLE_ENTITY, why),
            JobError::Conflict(why) => (StatusCode::CONFLICT, why),
            JobError::Failed(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        };
        AppError(status, text)
    }
}

/// Who asks. Another daemon of this user's may ask for one of its sessions: it
/// shows the secret of this queue, and has checked the session's token itself.
struct Asking(Caller);

#[axum::async_trait]
impl FromRequestParts<AppState> for Asking {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, AppError> {
        let header = |name: &str| {
            let v = parts.headers.get(name)?.to_str().ok()?;
            Some(v.to_string())
        };
        if let Some(secret) = header(forward::SECRET) {
            if !state.jobs.knows(&secret) {
                return Err(AppError(
                    StatusCode::FORBIDDEN,
                    "this daemon doesn't keep the job queue you are looking for".into(),
                ));
            }
            return Ok(Asking(Caller {
                session: header(forward::SESSION),
                label: header(forward::LABEL).unwrap_or_default(),
                node: header(forward::NODE).unwrap_or_default(),
            }));
        }
        let node = state.jobs.node().to_string();
        let Some(AgentSession(id)) = parts.extensions.get::<AgentSession>() else {
            return Ok(Asking(Caller {
                session: None,
                label: "user".into(),
                node,
            }));
        };
        let session = state
            .manager
            .get_session(id)?
            .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "this session was removed".into()))?;
        Ok(Asking(Caller {
            label: Author::session(&session.id, &session.agent_plugin_id).label,
            session: Some(session.id),
            node,
        }))
    }
}

/// When another daemon keeps this host's queue, the request goes there, with
/// the caller this daemon has established. One that came from a daemon isn't
/// passed on again.
async fn pass_on(State(state): State<AppState>, req: axum::extract::Request, next: Next) -> Response {
    let from_a_daemon = req.headers().contains_key(forward::SECRET);
    let path = req.uri().path_and_query().map_or("", |p| p.as_str()).to_string();
    // `who` also needs this daemon's own sessions.
    let mine = req.uri().path().ends_with("/who");
    let Some(owner) = state.jobs.elsewhere().filter(|_| !from_a_daemon && !mine) else {
        return next.run(req).await;
    };
    let method = req.method().to_string();
    let (mut parts, body) = req.into_parts();
    let who = match Asking::from_request_parts(&mut parts, &state).await {
        Ok(Asking(who)) => who,
        Err(e) => return e.into_response(),
    };
    let body = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(e) => return AppError(StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let path = path.replacen("/api/agent/jobs", "/api/jobs", 1);
    match ask_owner(owner, who, method, path, Some(body.to_vec())).await {
        Ok((status, body)) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        Err(e) => e.into_response(),
    }
}

async fn ask_owner(
    owner: forward::Owner,
    who: Caller,
    method: String,
    path: String,
    body: Option<Vec<u8>>,
) -> Result<(u16, Vec<u8>), AppError> {
    off(move || {
        let body = body.filter(|b| !b.is_empty());
        owner
            .call(&who, &method, &path, body.as_deref(), HOLD + Duration::from_secs(10))
            .map_err(JobError::Off)
    })
    .await
}

/// The queue reads `/proc`, cgroups and its journal, and asks systemd: off the
/// runtime.
async fn off<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, JobError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("job task: {e}")))?
        .map_err(AppError::from)
}

async fn list(State(state): State<AppState>, Asking(who): Asking) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    let mut v = off(move || jobs.list()).await?;
    v["me"] = json!(who.session);
    Ok(Json(v))
}

#[derive(Deserialize)]
struct Submit {
    /// The process that waits for the job: `job run`.
    pid: u32,
    request: Request,
    /// The session whose job it is, when a program outside every session takes
    /// a turn for it.
    #[serde(default, rename = "for")]
    session: Option<String>,
}

/// The caller as which a job for the session `id` is submitted. Only the user,
/// and programs of theirs, may speak for a session.
fn on_behalf(state: &AppState, who: Caller, id: &str) -> Result<Caller, AppError> {
    if who.session.is_some() {
        return Err(AppError(StatusCode::FORBIDDEN, "a session submits only its own jobs".into()));
    }
    let session = state.manager.get_session(id)?.filter(|s| !s.status.is_definitively_ended());
    let session = session.ok_or_else(|| AppError(StatusCode::CONFLICT, format!("session {id} isn't running here")))?;
    Ok(Caller {
        label: Author::session(&session.id, &session.agent_plugin_id).label,
        session: Some(session.id),
        node: who.node,
    })
}

async fn submit(
    State(state): State<AppState>,
    Asking(who): Asking,
    Json(body): Json<Submit>,
) -> Result<Json<Value>, AppError> {
    let who = match &body.session {
        Some(id) => on_behalf(&state, who, id)?,
        None => who,
    };
    let jobs = state.jobs.clone();
    let out = off(move || jobs.submit(&who, body.request, body.pid)).await?;
    Ok(Json(match out {
        Submitted::Queued(num) => json!({ "num": num }),
        Submitted::Inside(num) => json!({ "inside": num }),
    }))
}

#[derive(Deserialize)]
struct Fit {
    request: Request,
}

async fn fit(
    State(state): State<AppState>,
    Asking(caller): Asking,
    Json(body): Json<Fit>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(off(move || jobs.fit(&caller, &body.request)).await?))
}

/// The last runs of the job a request describes: only its name, command and
/// directory count.
async fn history(State(state): State<AppState>, Json(body): Json<Fit>) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(off(move || jobs.history(&body.request)).await?))
}

async fn show(State(state): State<AppState>, Path(num): Path<i64>) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(json!({ "job": off(move || jobs.show(num)).await? })))
}

#[derive(Deserialize)]
struct Follow {
    /// Notices already seen.
    #[serde(default)]
    seen: usize,
    /// The state and wait reason already seen. With them, the answer is held
    /// until one of the three differs.
    state: Option<String>,
    waits: Option<String>,
}

async fn follow(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
    Query(q): Query<Follow>,
) -> Result<Json<Value>, AppError> {
    let mut changes = state.jobs.watch();
    let until = tokio::time::Instant::now() + HOLD;
    loop {
        changes.borrow_and_update();
        let (jobs, who) = (state.jobs.clone(), who.clone());
        let v = off(move || jobs.follow(&who, num, q.seen)).await?;
        let same = q.state.as_deref() == v["state"].as_str()
            && q.waits.as_deref().unwrap_or("") == v["waits"]["key"].as_str().unwrap_or("")
            && v["notices"].as_array().is_none_or(|n| n.is_empty());
        if !same || tokio::time::timeout_at(until, changes.changed()).await.is_err() {
            return Ok(Json(json!({ "job": v })));
        }
    }
}

#[derive(Deserialize)]
struct Redeem {
    token: String,
    pid: u32,
}

async fn redeem(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
    Json(body): Json<Redeem>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(off(move || jobs.redeem(&who, num, &body.token, body.pid)).await?))
}

#[derive(Deserialize)]
struct Exited {
    exit: Exit,
    attempt: Option<u32>,
    told: Option<i32>,
}

async fn exited(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
    Json(body): Json<Exited>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    off(move || jobs.exited(&who, num, body.attempt, body.exit, body.told)).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Keep {
    ttl_ms: Option<i64>,
    ram: Option<u64>,
    vram: Option<u64>,
}

async fn keep(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
    Json(body): Json<Keep>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    let job = off(move || jobs.keep(&who, num, body.ttl_ms, body.ram, body.vram)).await?;
    Ok(Json(json!({ "job": job })))
}

#[derive(Deserialize)]
struct Cancel {
    #[serde(default)]
    now: bool,
    /// Back in line once it has saved and stopped, for this much if it is said.
    #[serde(default)]
    requeue: bool,
    ram: Option<u64>,
    vram: Option<u64>,
}

async fn cancel(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
    Json(body): Json<Cancel>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    let size = Size { ram: body.ram, vram: body.vram };
    if !body.requeue && size != Size::default() {
        return Err(JobError::Incomplete("a size is only for a job that goes back in line: requeue it".into()).into());
    }
    let job = off(move || jobs.cancel(&who, num, body.now, body.requeue.then_some(size))).await?;
    Ok(Json(json!({ "job": job })))
}

/// An id for something the job is about to send to its service.
async fn prompt_id(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(off(move || jobs.prompt_id(&who, num)).await?))
}

async fn services(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(off(move || jobs.services()).await?))
}

#[derive(Deserialize)]
struct Restart {
    /// The maintenance job that holds the service. Only the user can do
    /// without.
    job: Option<i64>,
    /// Whatever the service is working on.
    #[serde(default)]
    anyway: bool,
    /// Only if it isn't running.
    #[serde(default)]
    if_down: bool,
}

async fn restart_service(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(name): Path<String>,
    Json(body): Json<Restart>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(off(move || jobs.restart_service(&who, &name, body.job, body.anyway, body.if_down)).await?))
}

async fn free_service(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(name): Path<String>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    off(move || jobs.free_service(&who, &name)).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Who {
    pid: u32,
}

async fn who_is(
    State(state): State<AppState>,
    Asking(who): Asking,
    Query(q): Query<Who>,
) -> Result<Json<Value>, AppError> {
    let mut v = match state.jobs.elsewhere() {
        Some(owner) => {
            let path = format!("/api/jobs/who?pid={}", q.pid);
            let (status, body) = ask_owner(owner, who, "GET".into(), path, None).await?;
            if status != 200 {
                return Err(AppError(StatusCode::BAD_GATEWAY, "the job queue didn't say".into()));
            }
            serde_json::from_slice(&body).map_err(|e| AppError(StatusCode::BAD_GATEWAY, e.to_string()))?
        }
        None => {
            let jobs = state.jobs.clone();
            let (job, unit, container) = off(move || jobs.who(q.pid)).await?;
            json!({ "job": job, "unit": unit, "container": container, "session": null })
        }
    };
    if v["job"].is_null() && v["session"].is_null() {
        let manager = state.manager.clone();
        let placed = v["unit"].is_string();
        let stray: Option<Stray> = serde_json::from_value(v["container"].clone()).unwrap_or_default();
        let (session, probably) = off(move || {
            if let Some(c) = stray {
                // Its processes are Docker's: only who asked for it tells.
                let by = c.by.map(|pid| manager.session_of_process(pid)).transpose()?.flatten();
                return match by {
                    Some(s) => Ok((Some(s), None)),
                    None => Ok((None, manager.session_by_folders(&c.folders)?)),
                };
            }
            let session = manager.session_of_process(q.pid)?;
            let guess = session.is_none() && !placed;
            Ok((session, if guess { manager.session_by_environment(q.pid)? } else { None }))
        })
        .await?;
        let label = |s: Session| Author::session(&s.id, &s.agent_plugin_id).label;
        v["session"] = json!(session.map(label));
        v["probably"] = json!(probably.map(label));
    }
    Ok(Json(v))
}

#[derive(Deserialize)]
struct Days {
    days: Option<u32>,
}

/// How much of what agents' sessions use goes through the queue.
async fn share(State(state): State<AppState>, Query(q): Query<Days>) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(off(move || jobs.share(q.days.unwrap_or(7))).await?))
}

#[derive(Deserialize)]
struct Since {
    /// Wall clock, in ms.
    since: i64,
}

async fn share_by_hour(State(state): State<AppState>, Query(q): Query<Since>) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(off(move || jobs.share_by_hour(q.since)).await?))
}

// ---------- the user arranges the queue ----------

#[derive(Deserialize)]
struct Place {
    /// Counted from 1.
    place: usize,
}

async fn place(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
    Json(body): Json<Place>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    let job = off(move || jobs.place(&who, num, body.place)).await?;
    Ok(Json(json!({ "job": job })))
}

async fn hold(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(json!({ "job": off(move || jobs.hold(&who, num, true)).await? })))
}

async fn release(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(json!({ "job": off(move || jobs.hold(&who, num, false)).await? })))
}

#[derive(Deserialize)]
struct Priority {
    priority: i32,
}

async fn priority(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
    Json(body): Json<Priority>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    let job = off(move || jobs.set_priority(&who, num, body.priority)).await?;
    Ok(Json(json!({ "job": job })))
}

async fn start(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(json!({ "job": off(move || jobs.start_now(&who, num)).await? })))
}

async fn could_start(
    State(state): State<AppState>,
    Path(num): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(off(move || jobs.could_start(num)).await?))
}

async fn pause(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(json!({ "job": off(move || jobs.pause(&who, num, true)).await? })))
}

async fn resume(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(json!({ "job": off(move || jobs.pause(&who, num, false)).await? })))
}

#[derive(Deserialize)]
struct Extend {
    #[serde(default)]
    ram: u64,
    #[serde(default)]
    vram: u64,
    /// The stuck state this settles, if it is meant to.
    stuck: Option<i64>,
}

async fn extend(
    State(state): State<AppState>,
    Asking(who): Asking,
    Path(num): Path<i64>,
    Json(body): Json<Extend>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    let job = off(move || jobs.extend(&who, num, body.ram, body.vram, body.stuck)).await?;
    Ok(Json(json!({ "job": job })))
}

#[derive(Deserialize)]
struct Resolve {
    /// The stuck state the choice was made for.
    n: i64,
    /// The job to stop.
    stop: i64,
}

async fn resolve(
    State(state): State<AppState>,
    Asking(who): Asking,
    Json(body): Json<Resolve>,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    let job = off(move || jobs.resolve(&who, body.n, body.stop)).await?;
    Ok(Json(json!({ "job": job })))
}

async fn hold_all(State(state): State<AppState>, Asking(who): Asking) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    off(move || jobs.hold_all(&who, true)).await?;
    Ok(Json(json!({ "held_all": true })))
}

async fn release_all(State(state): State<AppState>, Asking(who): Asking) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    off(move || jobs.hold_all(&who, false)).await?;
    Ok(Json(json!({ "held_all": false })))
}

async fn automatic_order(
    State(state): State<AppState>,
    Asking(who): Asking,
) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    off(move || jobs.automatic_order(&who)).await?;
    Ok(Json(json!({})))
}

/// The `jobs` frame of `/api/events`. `None`: this host has no queue.
pub(super) async fn frame(state: &AppState) -> Option<Value> {
    let jobs = state.jobs.clone();
    tokio::task::spawn_blocking(move || {
        if jobs.elsewhere().is_some() {
            // Its changes don't reach this daemon.
            return Some(json!({ "t": "jobs", "elsewhere": true }));
        }
        let mut v = json!(jobs.summary().ok()?);
        v["t"] = json!("jobs");
        Some(v)
    })
    .await
    .ok()
    .flatten()
}

// ---------- another daemon, for the sessions it runs ----------

async fn notices(State(state): State<AppState>, Asking(who): Asking) -> Result<Json<Value>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(json!(off(move || Ok(jobs.to_type_for(&who.node))).await?)))
}

#[derive(Deserialize)]
struct NoticeSettled {
    what: What,
    /// `false`: there is no session to type it into.
    typed: bool,
}

async fn notice_settled(
    State(state): State<AppState>,
    _: Asking,
    Json(body): Json<NoticeSettled>,
) -> Result<Json<bool>, AppError> {
    let jobs = state.jobs.clone();
    Ok(Json(off(move || Ok(jobs.settled(body.what, body.typed))).await?))
}
