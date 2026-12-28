//! `GET /api/events` — the daemon's push channel for the session list.
//!
//! The list used to be strictly polled (every 1.5 s per client), so a change
//! showed up only on the next poll that *finished* — and "in use" in particular
//! lagged a whole poll behind the attach that caused it. This socket pushes
//! instead. It carries three things, and deliberately nothing else:
//!
//! - `{"t":"attached","ids":[…]}` — the full set of sessions a client is
//!   attached to, sent on connect and again on every change to it. The badge
//!   reads this directly; nothing has to be re-fetched. Always the whole set
//!   (a few ids), so a client can never apply a stale delta.
//! - `{"t":"sessions"}` — "the session list changed; fetch it again". Fired by
//!   the DB writes the list shows ([`crate::db::Db::subscribe_changes`]):
//!   created, status, attention state, title, workspace instance, workspaces,
//!   copilot pairings.
//!   The list itself is not pushed: it is large and already has an endpoint.
//! - `{"t":"jobs","running":n,"waiting":n,"needs":n,"asks":[…],"sessions":{…}}` —
//!   the host's job queue at a glance, what in it waits for the user, and by
//!   session id what its row shows. Sent on connect and when a job, or what one
//!   waits for, changed: an open Jobs view fetches again. `{"t":"jobs","elsewhere":true}`: another
//!   daemon keeps the queue, so ask instead of waiting. Never sent on a host
//!   without a queue.
//!
//! The first frame is `{"t":"hello","v":1,"attached":[…]}`. A client that does
//! not know a `t` must ignore it, so new frame types can be added without a
//! version bump. Server → client only; anything the client sends is read just
//! as proof of life. Contract: docs/session-events.md.

use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{interval, sleep_until, MissedTickBehavior};

use super::ws::{IDLE_TIMEOUT, PING_INTERVAL};
use super::AppState;

/// Protocol version carried in `hello`. Bump only for a change an old client
/// would misread — a new frame type is not one.
const VERSION: u32 = 1;

/// Shortest gap between two `sessions` hints on one socket. Each hint costs the
/// client a full list fetch, and attention can flip several times a second
/// across a dozen busy agents, so changes inside the window are folded into a
/// single trailing hint. The first change after a quiet spell goes out at once.
const HINT_MIN_GAP: Duration = Duration::from_millis(1000);

pub async fn events(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| run(socket, state))
}

async fn run(socket: WebSocket, state: AppState) {
    let (mut tx, mut rx) = socket.split();
    // Subscribe before reading the current state, so a change landing in
    // between is delivered rather than lost.
    let mut attached_rx = state.attachments.subscribe();
    let mut changes = state.manager.db().subscribe_changes();
    changes.borrow_and_update();
    let mut job_changes = state.jobs.watch();
    job_changes.borrow_and_update();

    let hello = json!({ "t": "hello", "v": VERSION, "attached": state.attachments.attached_ids() });
    if tx.send(Message::Text(hello.to_string())).await.is_err() {
        return;
    }

    let mut ping = interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ping.tick().await; // the first tick is immediate
    let mut last_seen = Instant::now();
    // `sessions` hint pacing: when the next one may go out, and whether a
    // change is waiting for that moment.
    let mut next_hint = Instant::now();
    let mut hint_pending = false;
    // The same for `jobs`. `jobs_sent`: a queue can also appear later on.
    let mut next_jobs = Instant::now();
    let mut jobs_pending = true;
    let mut jobs_sent = false;

    loop {
        tokio::select! {
            r = attached_rx.recv() => {
                match r {
                    // Lagged only means several changes queued up: the frame is
                    // the whole current set either way.
                    Ok(()) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => break,
                }
                while attached_rx.try_recv().is_ok() {}
                let frame = json!({ "t": "attached", "ids": state.attachments.attached_ids() });
                if tx.send(Message::Text(frame.to_string())).await.is_err() {
                    break;
                }
            }
            r = changes.changed() => {
                if r.is_err() {
                    break;
                }
                hint_pending = true;
            }
            _ = sleep_until(next_hint.into()), if hint_pending => {}
            r = job_changes.changed() => {
                if r.is_err() {
                    break;
                }
                jobs_pending = true;
            }
            _ = sleep_until(next_jobs.into()), if jobs_pending => {}
            msg = rx.next() => match msg {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => last_seen = Instant::now(), // pongs included
            },
            _ = ping.tick() => {
                // Same liveness rule as a terminal attach: a client that went
                // silent (slept, lost its network) is dropped rather than held.
                if last_seen.elapsed() >= IDLE_TIMEOUT
                    || tx.send(Message::Ping(Vec::new())).await.is_err()
                {
                    break;
                }
                jobs_pending |= !jobs_sent;
            }
        }
        if jobs_pending && Instant::now() >= next_jobs {
            jobs_pending = false;
            next_jobs = Instant::now() + HINT_MIN_GAP;
            if let Some(frame) = super::jobs::frame(&state).await {
                if tx.send(Message::Text(frame.to_string())).await.is_err() {
                    break;
                }
                jobs_sent = true;
            }
        }
        if hint_pending && Instant::now() >= next_hint {
            hint_pending = false;
            next_hint = Instant::now() + HINT_MIN_GAP;
            if tx
                .send(Message::Text(json!({ "t": "sessions" }).to_string()))
                .await
                .is_err()
            {
                break;
            }
        }
    }
}
