use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::response::Response;
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::Notify;
use tokio::time::{interval, MissedTickBehavior};

use super::AppState;

/// WebSocket close code sent to a client that was superseded by another one.
/// The client uses it to distinguish a takeover (don't reconnect) from a
/// transient drop (do reconnect).
pub const CLOSE_SUPERSEDED: u16 = 4001;

/// How often the daemon pings an attached client to prove the socket is still
/// live. Browsers auto-answer pings with pongs, so a healthy client keeps its
/// attachment fresh without any app-level cooperation.
pub(super) const PING_INTERVAL: Duration = Duration::from_secs(15);

/// Release the attachment once this long passes with no frame at all from the
/// client (not even a pong). Without it, a client that slept, backgrounded, or
/// dropped its socket without a clean close leaves the session reading as
/// "in use" until OS-level TCP keepalive reaps it — on the order of hours.
pub(super) const IDLE_TIMEOUT: Duration = Duration::from_secs(40);

/// Tracks the single live attacher per session (single-attacher with takeover):
/// a new live attach supersedes the previous one, which is signalled to close.
/// This mirrors the product rule "one session, one active client" at the
/// daemon↔client boundary (asmux enforces the same at its own layer).
///
/// It is also the source of the list's "in use" badge, so every change to the
/// *set* of attached sessions is published on [`Self::subscribe`] — the events
/// socket (`api/events.rs`) pushes it to clients the moment it happens instead
/// of leaving them to notice on their next list poll.
pub struct Attachments {
    map: Mutex<HashMap<String, Attach>>,
    next: AtomicU64,
    changed: broadcast::Sender<()>,
}

struct Attach {
    conn_id: u64,
    cancel: Arc<Notify>,
}

impl Attachments {
    pub fn new() -> Arc<Self> {
        Arc::new(Attachments {
            map: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            // A subscriber only ever needs "it changed" — it re-reads the whole
            // set — so a lagged receiver loses nothing and a small buffer is
            // plenty.
            changed: broadcast::channel(16).0,
        })
    }

    /// Is any client currently attached (live) to this session?
    pub fn is_attached(&self, session_id: &str) -> bool {
        self.map.lock().contains_key(session_id)
    }

    /// Every session a client is attached to right now.
    pub fn attached_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.map.lock().keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Fires whenever a session joins or leaves [`Self::attached_ids`]. A
    /// takeover does not fire: the session stays attached, only the client
    /// holding it changes.
    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changed.subscribe()
    }

    fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// Install `conn_id` as the sole attacher, returning the superseded one's
    /// cancel handle (to notify) if there was one.
    fn attach(&self, session_id: &str, conn_id: u64, cancel: Arc<Notify>) -> Option<Arc<Notify>> {
        let prev = self
            .map
            .lock()
            .insert(session_id.to_string(), Attach { conn_id, cancel })
            .map(|a| a.cancel);
        if prev.is_none() {
            let _ = self.changed.send(()); // no subscribers is fine
        }
        prev
    }

    /// Drop this connection's attachment iff it is still the current one (a
    /// later takeover by another connection must not be cleared by this one).
    fn release(&self, session_id: &str, conn_id: u64) {
        let released = {
            let mut m = self.map.lock();
            if m.get(session_id).map(|a| a.conn_id) == Some(conn_id) {
                m.remove(session_id);
                true
            } else {
                false
            }
        };
        if released {
            let _ = self.changed.send(());
        }
    }
}

/// `data` without the byte Ctrl-Z sends. It can't be part of anything else a
/// client types: UTF-8 uses it for no other character, and no key's escape
/// sequence contains it.
fn without_ctrl_z(data: &[u8]) -> Cow<'_, [u8]> {
    const CTRL_Z: u8 = 0x1a;
    if data.contains(&CTRL_Z) {
        Cow::Owned(data.iter().copied().filter(|&b| b != CTRL_Z).collect())
    } else {
        Cow::Borrowed(data)
    }
}

/// Control messages from the client. Terminal input arrives either as a
/// binary frame (raw bytes) or as a JSON `{"t":"i","d":"..."}` text frame.
#[derive(Debug, Deserialize)]
#[serde(tag = "t")]
enum ClientMsg {
    #[serde(rename = "i")]
    Input { d: String },
    #[serde(rename = "r")]
    Resize { rows: u16, cols: u16 },
}

/// Control messages to a client that asked for them in its [`StreamQuery`]. On
/// a live socket terminal output is always a binary frame, so a text frame is
/// one of these. A client that doesn't ask gets none, so an older client never
/// writes one into its terminal as text.
#[derive(Debug, Serialize)]
#[serde(tag = "t")]
enum ServerMsg {
    /// Sent once, right after the attach snapshot: how many wheel-up reports
    /// the app is holding, from any client (see
    /// [`crate::session_manager::SessionManager::wheel_owed`]). The client
    /// needs it because a TUI that owns its scroll keeps that position across
    /// attaches, while the screen gives no sign of it.
    #[serde(rename = "wheel")]
    Wheel { up: u32 },
}

/// Stream-socket query. `replay` is the client's terminal-history budget in
/// bytes — how much raw history the attach snapshot (live) or the history
/// frame (ended) may carry. Clamped by [`crate::backend::replay_budget`]; absent
/// means the whole in-memory ring. `wheel=true` asks for [`ServerMsg::Wheel`]
/// after the snapshot. Unknown params (`access_token`, `relay_key`) are ignored
/// here — auth reads them on its own.
#[derive(Debug, Default, Deserialize)]
pub struct StreamQuery {
    replay: Option<usize>,
    #[serde(default)]
    wheel: bool,
}

pub async fn stream(
    ws: WebSocketUpgrade,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
    State(state): State<AppState>,
) -> Response {
    let budget = crate::backend::replay_budget(q.replay);
    ws.on_upgrade(move |socket| handle(socket, id, state, budget, q.wheel))
}

async fn handle(socket: WebSocket, id: String, state: AppState, budget: usize, wheel: bool) {
    match state.manager.live_handle(&id) {
        Some(handle) => handle_live(socket, id, state, handle, budget, wheel).await,
        None => handle_history(socket, id, state, budget).await,
    }
}

/// Live session: snapshot repaint, then bidirectional streaming. Enforces
/// single-attacher-with-takeover — a new attach supersedes the previous client,
/// which is closed with [`CLOSE_SUPERSEDED`].
async fn handle_live(
    socket: WebSocket,
    id: String,
    state: AppState,
    handle: Arc<dyn crate::backend::BackendSession>,
    budget: usize,
    wheel: bool,
) {
    // Acknowledge attention as soon as a client actually attaches.
    let _ = state.manager.acknowledge_attention(&id);

    // Register as the sole attacher; supersede any previous one.
    let conn_id = state.attachments.next_id();
    let cancel = Arc::new(Notify::new());
    let superseded = state.attachments.attach(&id, conn_id, cancel.clone());
    // The "in use" badge is driven by this attachment, so when it is wrong the
    // only way to tell a late close from a socket that died some other way is a
    // record of when it was taken and why it was given back. Cheap: a handful of
    // lines per attach, and `asm_daemon=debug` is on by default.
    tracing::debug!(
        session = %id,
        conn = conn_id,
        took_over = superseded.is_some(),
        "ws attach"
    );
    if let Some(prev) = superseded {
        prev.notify_one();
    }

    let (snapshot, mut out_rx) = handle.attach(budget);
    let (mut sender, mut receiver) = socket.split();

    // Liveness clock for this attachment. The inbound loop stamps `last_seen`
    // (ms since `start`) on every frame the client sends; the outbound task
    // pings on an interval and tears the socket down once `IDLE_TIMEOUT` passes
    // with no frame. That teardown is what releases the attachment when a client
    // vanishes without a clean close — otherwise the session reads "in use"
    // until TCP keepalive reaps the dead socket hours later.
    let start = Instant::now();
    let last_seen = Arc::new(AtomicU64::new(0));

    // Prime the client with the current terminal screen (ANSI repaint), then,
    // if it asked, with how far back the app on that screen is scrolled. Both go
    // before any live output, so the client acts on the screen it was shown.
    let primed = async {
        sender
            .send(Message::Binary(snapshot.repaint.to_vec()))
            .await?;
        if wheel {
            let up = state.manager.wheel_owed(&id);
            let msg = serde_json::to_string(&ServerMsg::Wheel { up }).unwrap_or_default();
            sender.send(Message::Text(msg)).await?;
        }
        Ok::<_, axum::Error>(())
    }
    .await;
    if primed.is_err() {
        state.attachments.release(&id, conn_id);
        tracing::debug!(
            session = %id,
            conn = conn_id,
            reason = "snapshot send failed",
            held_ms = start.elapsed().as_millis() as u64,
            idle_ms = 0,
            "ws release"
        );
        return;
    }

    // Outbound: forward live output; on lag, resend a fresh snapshot; on
    // takeover, close with the superseded code so the client won't reconnect.
    let handle_out = handle.clone();
    let cancel_out = cancel.clone();
    let last_seen_out = last_seen.clone();
    // Returns why it stopped, so the release log can name the cause rather than
    // just the fact.
    let mut outbound = tokio::spawn(async move {
        let mut ping = interval(PING_INTERVAL);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ping.tick().await; // interval's first tick is immediate — skip it
        loop {
            tokio::select! {
                biased;
                _ = cancel_out.notified() => {
                    let _ = sender
                        .send(Message::Close(Some(CloseFrame {
                            code: CLOSE_SUPERSEDED,
                            reason: "superseded by another client".into(),
                        })))
                        .await;
                    return "superseded";
                }
                _ = ping.tick() => {
                    // A live client refreshes `last_seen` (browsers auto-pong our
                    // ping; input counts too). If nothing has for IDLE_TIMEOUT,
                    // treat the client as gone and drop the socket so the inbound
                    // loop below releases the attachment.
                    let idle = start.elapsed().saturating_sub(Duration::from_millis(
                        last_seen_out.load(Ordering::Relaxed),
                    ));
                    if idle >= IDLE_TIMEOUT {
                        return "idle timeout";
                    }
                    if sender.send(Message::Ping(Vec::new())).await.is_err() {
                        return "ping send failed";
                    }
                }
                recv = out_rx.recv() => {
                    match recv {
                        Ok(bytes) => {
                            if sender.send(Message::Binary(bytes.to_vec())).await.is_err() {
                                return "output send failed";
                            }
                        }
                        Err(RecvError::Lagged(_)) => {
                            let snap = handle_out.snapshot();
                            if sender
                                .send(Message::Binary(snap.repaint.to_vec()))
                                .await
                                .is_err()
                            {
                                return "repaint send failed";
                            }
                        }
                        Err(RecvError::Closed) => return "session output closed",
                    }
                }
            }
        }
    });

    // Ctrl-Z is dropped here, not in a client, so no client can freeze an agent
    // with it: not a phone's Ctrl latch, nor one still running an old bundle.
    let takes_ctrl_z = state.manager.takes_ctrl_z(&id);
    let type_in = |data: &[u8]| {
        let data = if takes_ctrl_z {
            Cow::Borrowed(data)
        } else {
            without_ctrl_z(data)
        };
        if !data.is_empty() {
            let _ = handle.send_input(&data);
            state.manager.note_interaction(&id, &data);
        }
    };

    // Inbound: terminal input and resize from this client.
    let reason: &'static str = loop {
        tokio::select! {
            done = &mut outbound => break match done {
                Ok(r) => r,
                Err(_) => "outbound task died",
            },
            msg = receiver.next() => {
                // Any frame (input, resize, or an auto-pong) proves the client
                // is still there and refreshes the idle deadline above.
                last_seen.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
                match msg {
                    Some(Ok(Message::Binary(b))) => type_in(&b),
                    Some(Ok(Message::Text(t))) => {
                        match serde_json::from_str::<ClientMsg>(&t) {
                            Ok(ClientMsg::Input { d }) => type_in(d.as_bytes()),
                            Ok(ClientMsg::Resize { rows, cols }) => {
                                let _ = state.manager.resize_session(&id, rows, cols);
                            }
                            Err(_) => { /* ignore malformed control frames */ }
                        }
                    }
                    // Split apart deliberately: a close frame means the client
                    // said goodbye, a bare stream end or a recv error means the
                    // socket died under us. Which one it was is the whole
                    // question when a session reads "in use" after the user
                    // already navigated away.
                    Some(Ok(Message::Close(_))) => break "client close frame",
                    None => break "client stream ended",
                    Some(Ok(_)) => { /* ping/pong/other */ }
                    Some(Err(e)) => {
                        tracing::debug!(session = %id, conn = conn_id, error = %e, "ws recv error");
                        break "recv error";
                    }
                }
            }
        }
    };

    outbound.abort();
    let held = start.elapsed();
    // How long the client had been silent when the socket ended. Near zero means
    // it left cleanly; a large value means it had already gone and only the
    // transport noticed later — which is the difference between "the client
    // never told us" and "we were slow to act on being told".
    //
    // Read it against `held_ms`: a client that sends nothing has no `last_seen`
    // until our first ping draws a pong, so on an attachment shorter than
    // PING_INTERVAL the two are equal by construction and `idle_ms` says
    // nothing. It only carries information once `held_ms` exceeds one ping.
    let idle_ms = held
        .saturating_sub(Duration::from_millis(last_seen.load(Ordering::Relaxed)))
        .as_millis() as u64;
    state.attachments.release(&id, conn_id);
    tracing::debug!(
        session = %id,
        conn = conn_id,
        reason,
        held_ms = held.as_millis() as u64,
        idle_ms,
        "ws release"
    );
}

/// Exited session: replay persisted output as a diagnostic history frame.
///
/// Only the newest `budget` bytes are sent. A long session's full record runs
/// to tens of MB (a week of claude repaints is 40 MB), and one frame that size
/// stalls or crashes the browser tab while xterm.js parses it — and past 50 MB
/// xterm.js drops the excess anyway. When older output is left out, the replay
/// starts from a clean terminal and says so; the full record is still what
/// "Save conversation" exports.
async fn handle_history(socket: WebSocket, id: String, state: AppState, budget: usize) {
    let (mut sender, mut receiver) = socket.split();

    let db = state.manager.db().clone();
    let read = tokio::task::spawn_blocking(move || db.read_events_tail(&id, budget))
        .await
        .map_err(|e| anyhow::anyhow!("history task: {e}"))
        .and_then(|r| r);
    match read {
        Ok((bytes, omitted)) if !bytes.is_empty() => {
            let frame = if omitted > 0 {
                let mut f = crate::backend::RAW_REPLAY_PREAMBLE.to_vec();
                f.extend_from_slice(trimmed_history_marker(omitted).as_bytes());
                f.extend_from_slice(&bytes);
                f
            } else {
                bytes
            };
            let _ = sender.send(Message::Binary(frame)).await;
        }
        Ok(_) => {
            let _ = sender
                .send(Message::Text(
                    "\r\n[session has no recorded output]\r\n".into(),
                ))
                .await;
        }
        Err(e) => {
            let _ = sender
                .send(Message::Text(format!("\r\n[history unavailable: {e}]\r\n")))
                .await;
        }
    }

    // Keep the socket open until the client leaves so the frame is delivered.
    while let Some(Ok(msg)) = receiver.next().await {
        if matches!(msg, Message::Close(_)) {
            break;
        }
    }
}

/// The dim notice an ended session's capped replay opens with.
fn trimmed_history_marker(omitted: u64) -> String {
    format!(
        "\x1b[2m[asm: {:.1} MB of earlier output is not shown here. \
         Save conversation exports all of it.]\x1b[m\r\n",
        omitted as f64 / (1024.0 * 1024.0)
    )
}

#[cfg(test)]
mod tests {
    use super::{without_ctrl_z, Attachments};
    use futures::FutureExt;
    use std::sync::Arc;
    use tokio::sync::Notify;

    #[test]
    fn takeover_keeps_only_the_new_attachment() {
        let attachments = Attachments::new();
        let first = Arc::new(Notify::new());
        let second = Arc::new(Notify::new());

        assert!(attachments.attach("session", 1, first).is_none());
        let superseded = attachments
            .attach("session", 2, second)
            .expect("the first connection is superseded");
        assert!(attachments.is_attached("session"));

        // A late close from the superseded connection must not erase the new
        // owner. Only releasing the current connection clears the badge.
        attachments.release("session", 1);
        assert!(attachments.is_attached("session"));
        attachments.release("session", 2);
        assert!(!attachments.is_attached("session"));

        // The takeover path returns the exact cancellation handle installed by
        // the first connection.
        superseded.notify_one();
        assert!(superseded.notified().now_or_never().is_some());
    }

    #[test]
    fn publishes_changes_to_the_attached_set_but_not_takeovers() {
        let attachments = Attachments::new();
        let mut rx = attachments.subscribe();
        let fired = |rx: &mut tokio::sync::broadcast::Receiver<()>| {
            let mut n = 0;
            while rx.try_recv().is_ok() {
                n += 1;
            }
            n
        };

        attachments.attach("a", 1, Arc::new(Notify::new()));
        assert_eq!(fired(&mut rx), 1, "a session became attached");
        assert_eq!(attachments.attached_ids(), vec!["a".to_string()]);

        attachments.attach("a", 2, Arc::new(Notify::new()));
        assert_eq!(fired(&mut rx), 0, "a takeover leaves the set as it was");

        attachments.release("a", 1);
        assert_eq!(fired(&mut rx), 0, "a superseded client's late release changes nothing");

        attachments.release("a", 2);
        assert_eq!(fired(&mut rx), 1, "the session is no longer attached");
        assert!(attachments.attached_ids().is_empty());
    }

    #[test]
    fn attachment_ids_are_monotonic() {
        let attachments = Attachments::new();
        assert_eq!(attachments.next_id(), 1);
        assert_eq!(attachments.next_id(), 2);
        assert_eq!(attachments.next_id(), 3);
    }

    #[test]
    fn ctrl_z_is_dropped_and_the_rest_of_the_input_kept() {
        assert!(without_ctrl_z(b"\x1a").is_empty());
        assert_eq!(&*without_ctrl_z(b"a\x1ab\x1a\r"), b"ab\r");
        let other = "\x03\x1b[A\x1b\r撤销".as_bytes();
        assert_eq!(&*without_ctrl_z(other), other);
    }
}
