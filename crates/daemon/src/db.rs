use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use rusqlite::Connection;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;

use crate::domain::{
    AttentionState, Device, Session, SessionStatus, SessionSummary, Workspace, WorkspaceInstance,
};

mod copilot;
pub use copilot::CopilotPair;
pub use forum::PlacedPost;
mod forum;

/// Metadata store plus a handle to the high-volume terminal-event writer.
///
/// Metadata operations go through a single WAL connection guarded by a mutex.
/// Terminal output events are written on a dedicated batching thread so PTY
/// throughput never blocks on metadata locks.
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    events: EventSink,
    /// Bumped by every write the session list shows (see [`Self::subscribe_changes`]).
    changes: Arc<watch::Sender<u64>>,
}

/// A single terminal output event queued for persistence.
pub struct EventMsg {
    pub session_id: String,
    pub seq: u64,
    pub ts_ms: i64,
    pub stream: u8,
    pub bytes: Vec<u8>,
    /// The asmux ring cursor *after* this chunk. Persisted (per batch) as the
    /// session's `backend_cursor` so a cold-stitch adopt can re-attach the ring
    /// tail exactly where cold history ends. 0 for the native backend.
    pub head_cursor: u64,
}

/// Cloneable handle used by session backends to enqueue terminal events.
#[derive(Clone)]
pub struct EventSink {
    tx: UnboundedSender<EventMsg>,
}

impl EventSink {
    pub fn send(&self, msg: EventMsg) {
        // If the writer thread is gone the session is tearing down; drop quietly.
        let _ = self.tx.send(msg);
    }
}

/// The session list's order. Sessions that were given a place
/// ([`Db::move_session`]) go by it. The others are newer than the last move in
/// their workspace, or it had none: they come first, newest at the top.
const LIST_ORDER: &str = "position IS NOT NULL, position, created_at DESC";

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        let conn = Connection::open(path)
            .with_context(|| format!("opening sqlite db at {}", path.display()))?;
        configure(&conn)?;
        migrate(&conn)?;

        // Dedicated writer connection for terminal events (batched).
        let writer_conn = Connection::open(path).context("opening event-writer connection")?;
        configure(&writer_conn)?;
        let (tx, rx) = unbounded_channel::<EventMsg>();
        std::thread::Builder::new()
            .name("asm-event-writer".into())
            .spawn(move || event_writer_loop(writer_conn, rx))
            .context("spawning event writer thread")?;

        Ok(Db {
            conn: Arc::new(Mutex::new(conn)),
            events: EventSink { tx },
            changes: Arc::new(watch::channel(0).0),
        })
    }

    pub fn events(&self) -> EventSink {
        self.events.clone()
    }

    /// Wakes whenever something the session list shows has changed: a session
    /// created, its status or attention state, its title or native id, its
    /// workspace instance, a workspace, or a copilot pairing. A `watch`, so a burst of writes reads
    /// as one change —
    /// a subscriber re-fetches the list, it never needs each step. Activity that
    /// leaves the state alone (output timestamps) deliberately does not fire.
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn touch(&self) {
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
    }

    // ---- session metadata ----

    pub fn insert_session(&self, s: &Session) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO sessions (
                id, agent_plugin_id, command, args, env, working_directory, workspace_id,
                status, rows, cols, last_event_seq, exit_code, attention_state, attention_reason,
                created_at, updated_at, last_activity_at, risky, agent_session_id, forked_from,
                state_since, state_kind
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,
                      ?21, ?8 || '/' || ?13)",
            rusqlite::params![
                s.id,
                s.agent_plugin_id,
                s.command,
                serde_json::to_string(&s.args)?,
                serde_json::to_string(&s.env)?,
                s.working_directory,
                s.workspace_id,
                s.status.as_str(),
                s.rows,
                s.cols,
                s.last_event_seq as i64,
                s.exit_code,
                s.attention_state.as_str(),
                s.attention_reason,
                s.created_at,
                s.updated_at,
                s.last_activity_at,
                s.risky as i64,
                s.agent_session_id,
                s.forked_from,
                s.state_since,
            ],
        )?;
        self.touch();
        Ok(())
    }

    /// Record the agent's own conversation id for a live session. Written once —
    /// the first successful unique capture wins, and later ticks must not
    /// overwrite it with a re-derived guess (see [`Session::agent_session_id`]).
    /// The guards make both properties atomic: another ASM session using the
    /// same agent cannot claim an id that is already on record.
    pub fn set_agent_session_id(&self, id: &str, native_id: &str) -> Result<bool> {
        let conn = self.conn.lock();
        let n = conn.execute(
            "UPDATE sessions SET agent_session_id = ?2
             WHERE id = ?1 AND agent_session_id IS NULL
               AND NOT EXISTS (
                 SELECT 1 FROM sessions AS other
                 WHERE other.id != ?1
                   AND other.agent_plugin_id = sessions.agent_plugin_id
                   AND other.agent_session_id = ?2
               )",
            rusqlite::params![id, native_id],
        )?;
        if n > 0 {
            self.touch();
        }
        Ok(n > 0)
    }

    /// Replace a binding that the owning plugin proved belongs to another
    /// session. The compare-and-swap guard prevents a stale repair from
    /// overwriting a newer capture, while the uniqueness guard preserves the
    /// same invariant as [`Self::set_agent_session_id`]. Any generated title was
    /// based on the old conversation and must be discarded with it.
    pub fn replace_agent_session_id(
        &self,
        id: &str,
        previous: &str,
        replacement: &str,
    ) -> Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let n = tx.execute(
            "UPDATE sessions SET agent_session_id = ?3
             WHERE id = ?1 AND agent_session_id = ?2
               AND NOT EXISTS (
                 SELECT 1 FROM sessions AS other
                 WHERE other.id != ?1
                   AND other.agent_plugin_id = sessions.agent_plugin_id
                   AND other.agent_session_id = ?3
               )",
            rusqlite::params![id, previous, replacement],
        )?;
        if n > 0 {
            tx.execute("DELETE FROM session_titles WHERE session_id = ?1", [id])?;
        }
        tx.commit()?;
        if n > 0 {
            self.touch();
        }
        Ok(n > 0)
    }

    /// Persist the user-requested session-list title generated from this
    /// session's conversation. It intentionally lives apart from the agent's
    /// own automatic title so regenerating can replace it without modifying the
    /// agent CLI's private session store.
    pub fn set_session_title(&self, id: &str, title: &str, updated_at: i64) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO session_titles (session_id, title, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id) DO UPDATE
             SET title = excluded.title, updated_at = excluded.updated_at",
            rusqlite::params![id, title, updated_at],
        )?;
        self.touch();
        Ok(())
    }

    pub fn get_session_title(&self, id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT title FROM session_titles WHERE session_id = ?1")?;
        let mut rows = stmt.query_map([id], |row| row.get(0))?;
        rows.next().transpose().map_err(Into::into)
    }

    /// Every session, in the order the session list shows them ([`LIST_ORDER`]).
    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT id, agent_plugin_id, command, args, env, working_directory, workspace_id,
                    status, rows, cols, last_event_seq, exit_code, attention_state, attention_reason,
                    created_at, updated_at, last_activity_at, risky, agent_session_id, forked_from,
                    state_since
             FROM sessions ORDER BY {LIST_ORDER}"
        ))?;
        let rows = stmt.query_map([], row_to_session)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Move a session within its workspace's part of the list: right before the
    /// session `before`, or to the end. Fixes the place of every session the
    /// workspace has at that moment, ended ones included, so that a session
    /// that is resumed comes back where it was.
    pub fn move_session(&self, id: &str, before: Option<&str>) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut order: Vec<String> = tx
            .prepare(&format!(
                "SELECT id FROM sessions
                 WHERE workspace_id = (SELECT workspace_id FROM sessions WHERE id = ?1)
                   AND status != 'archived'
                 ORDER BY {LIST_ORDER}"
            ))?
            .query_map([id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let from = order
            .iter()
            .position(|other| other == id)
            .context("no such session in a workspace")?;
        let moved = order.remove(from);
        let to = match before {
            None => order.len(),
            Some(before) => order
                .iter()
                .position(|other| other == before)
                .context("the session to move it before is not another one of its workspace")?,
        };
        order.insert(to, moved);
        {
            let mut place = tx.prepare("UPDATE sessions SET position = ?2 WHERE id = ?1")?;
            for (position, id) in order.iter().enumerate() {
                place.execute(rusqlite::params![id, position as i64])?;
            }
        }
        tx.commit()?;
        self.touch();
        Ok(())
    }

    pub fn get_session(&self, id: &str) -> Result<Option<Session>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, agent_plugin_id, command, args, env, working_directory, workspace_id,
                    status, rows, cols, last_event_seq, exit_code, attention_state, attention_reason,
                    created_at, updated_at, last_activity_at, risky, agent_session_id, forked_from,
                    state_since
             FROM sessions WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map([id], row_to_session)?;
        rows.next().transpose().map_err(Into::into)
    }

    pub fn update_status(
        &self,
        id: &str,
        status: SessionStatus,
        exit_code: Option<i32>,
        updated_at: i64,
    ) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE sessions
             SET status = ?2, exit_code = ?3, updated_at = ?4,
                 state_since = CASE WHEN state_kind = ?2 || '/' || attention_state
                                    THEN state_since ELSE ?4 END,
                 state_kind = ?2 || '/' || attention_state
             WHERE id = ?1",
            rusqlite::params![id, status.as_str(), exit_code, updated_at],
        )?;
        self.touch();
        Ok(())
    }

    pub fn update_activity(
        &self,
        id: &str,
        last_event_seq: u64,
        last_activity_at: i64,
        attention: AttentionState,
        attention_reason: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock();
        // This runs on every few hundred ms of output, so it only counts as a
        // list change when the state actually moved — which is mostly when the
        // CASE below restamps `state_since` to this write's time. (A previous
        // move in the same millisecond reads as one more change: harmless.)
        //
        // The other move is the *return* after a view: `clear_attention_for_view`
        // sets the shown state to `none` but keeps `state_kind`, so the agent's
        // next classification puts the state back without restamping anything.
        // That write changes what the list shows just as much. Without a hint
        // for it, every client that re-fetched on the clear keeps the cleared
        // row: a working session reads as quiet, a still-blocked one as answered.
        let shown: Option<String> = conn
            .query_row(
                "SELECT attention_state FROM sessions WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })?;
        let moved = conn
            .query_row(
                "UPDATE sessions
                 SET last_event_seq = ?2, last_activity_at = ?3, updated_at = ?3,
                     attention_state = ?4, attention_reason = ?5,
                     state_since = CASE WHEN state_kind = status || '/' || ?4
                                        THEN state_since ELSE ?3 END,
                     state_kind = status || '/' || ?4
                 WHERE id = ?1
                 RETURNING state_since = ?3",
                rusqlite::params![
                    id,
                    last_event_seq as i64,
                    last_activity_at,
                    attention.as_str(),
                    attention_reason,
                ],
                |r| r.get::<_, bool>(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })?;
        let returned = moved.is_some() && shown.as_deref() != Some(attention.as_str());
        if moved == Some(true) || returned {
            self.touch();
        }
        Ok(())
    }

    pub fn set_attention(
        &self,
        id: &str,
        attention: AttentionState,
        reason: Option<&str>,
        updated_at: i64,
    ) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE sessions
             SET attention_state = ?2, attention_reason = ?3, updated_at = ?4,
                 state_since = CASE WHEN state_kind = status || '/' || ?2
                                    THEN state_since ELSE ?4 END,
                 state_kind = status || '/' || ?2
             WHERE id = ?1",
            rusqlite::params![id, attention.as_str(), reason, updated_at],
        )?;
        self.touch();
        Ok(())
    }

    /// Clear the badge because the user *looked* at the session.
    ///
    /// Deliberately the one attention write that leaves `state_since`/`state_kind`
    /// alone: viewing a session doesn't change what it is doing, and the clock the
    /// list shows is meant to answer "how long has it been blocked" — an answer
    /// that must survive being looked at. It also survives the *return* of the
    /// badge a moment later: an agent that is still blocked re-classifies to the
    /// state `state_kind` already records, so the CASE above finds no change and
    /// the original timestamp stands.
    pub fn clear_attention_for_view(&self, id: &str, updated_at: i64) -> Result<()> {
        let conn = self.conn.lock();
        // Every terminal attach lands here, mostly with nothing to clear; only
        // a badge that actually goes away is a change to the list.
        let had_badge: bool = conn
            .query_row(
                "SELECT attention_state != 'none' FROM sessions WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap_or(false);
        conn.execute(
            "UPDATE sessions SET attention_state = 'none', attention_reason = NULL, updated_at = ?2
             WHERE id = ?1",
            rusqlite::params![id, updated_at],
        )?;
        if had_badge {
            self.touch();
        }
        Ok(())
    }

    pub fn set_size(&self, id: &str, rows: u16, cols: u16, updated_at: i64) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE sessions SET rows = ?2, cols = ?3, updated_at = ?4 WHERE id = ?1",
            rusqlite::params![id, rows, cols, updated_at],
        )?;
        Ok(())
    }

    /// Concatenated raw output for a session after `after_seq`. Used for
    /// exited-session history replay (a diagnostic path, not live resume).
    pub fn read_events_after(&self, session_id: &str, after_seq: u64) -> Result<Vec<u8>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT bytes FROM terminal_events WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![session_id, after_seq as i64], |row| {
            row.get::<_, Vec<u8>>(0)
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.extend_from_slice(&r?);
        }
        Ok(out)
    }

    /// The newest recorded output that fits in `max_bytes`, as whole events
    /// (oldest of them first), plus how many older bytes were left out. Always
    /// includes the newest event, even when it alone is over `max_bytes`.
    ///
    /// This is what an ended session's terminal replays: a long session's full
    /// record runs to tens of MB, which a browser terminal cannot take in one
    /// frame. The full record stays available to `read_events_after` (export).
    pub fn read_events_tail(&self, session_id: &str, max_bytes: usize) -> Result<(Vec<u8>, u64)> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT bytes FROM terminal_events WHERE session_id = ?1 ORDER BY seq DESC",
        )?;
        let mut rows = stmt.query(rusqlite::params![session_id])?;
        let mut newest_first: Vec<Vec<u8>> = Vec::new();
        let mut taken = 0usize;
        let mut truncated = false;
        while let Some(row) = rows.next()? {
            let bytes: Vec<u8> = row.get(0)?;
            if !newest_first.is_empty() && taken + bytes.len() > max_bytes {
                truncated = true;
                break;
            }
            taken += bytes.len();
            newest_first.push(bytes);
        }
        drop(rows);
        drop(stmt);
        let omitted = if truncated {
            let total: i64 = conn.query_row(
                "SELECT COALESCE(SUM(length(bytes)), 0) FROM terminal_events WHERE session_id = ?1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )?;
            (total as u64).saturating_sub(taken as u64)
        } else {
            0
        };
        let mut out = Vec::with_capacity(taken);
        for chunk in newest_first.iter().rev() {
            out.extend_from_slice(chunk);
        }
        Ok((out, omitted))
    }

    pub fn insert_summary(&self, s: &SessionSummary) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO session_summaries (
                id, session_id, agent_plugin_id, started_at, ended_at, duration_ms,
                exit_status, terminal_event_start, terminal_event_end
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            rusqlite::params![
                s.id,
                s.session_id,
                s.agent_plugin_id,
                s.started_at,
                s.ended_at,
                s.duration_ms,
                s.exit_status,
                s.terminal_event_start as i64,
                s.terminal_event_end as i64,
            ],
        )?;
        Ok(())
    }

    pub fn get_summary(&self, session_id: &str) -> Result<Option<SessionSummary>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, agent_plugin_id, started_at, ended_at, duration_ms,
                    exit_status, terminal_event_start, terminal_event_end
             FROM session_summaries WHERE session_id = ?1 ORDER BY ended_at DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map([session_id], |row| {
            Ok(SessionSummary {
                id: row.get(0)?,
                session_id: row.get(1)?,
                agent_plugin_id: row.get(2)?,
                started_at: row.get(3)?,
                ended_at: row.get(4)?,
                duration_ms: row.get(5)?,
                exit_status: row.get(6)?,
                terminal_event_start: row.get::<_, i64>(7)? as u64,
                terminal_event_end: row.get::<_, i64>(8)? as u64,
            })
        })?;
        rows.next().transpose().map_err(Into::into)
    }

    // ---- workspaces ----

    pub fn insert_workspace(&self, w: &Workspace) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO workspaces (id, name, root_path, is_git, created_at)
             VALUES (?1,?2,?3,?4,?5)",
            rusqlite::params![w.id, w.name, w.root_path, w.is_git as i64, w.created_at],
        )?;
        self.touch();
        Ok(())
    }

    pub fn list_workspaces(&self) -> Result<Vec<Workspace>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, root_path, is_git, created_at FROM workspaces ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], row_to_workspace)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn get_workspace(&self, id: &str) -> Result<Option<Workspace>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, root_path, is_git, created_at FROM workspaces WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map([id], row_to_workspace)?;
        rows.next().transpose().map_err(Into::into)
    }

    pub fn delete_workspace(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock();
        let n = conn.execute(
            "DELETE FROM workspaces WHERE id = ?1",
            rusqlite::params![id],
        )?;
        if n > 0 {
            self.touch();
        }
        Ok(n > 0)
    }

    pub fn set_workspace_git(&self, id: &str, is_git: bool) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE workspaces SET is_git = ?2 WHERE id = ?1",
            rusqlite::params![id, is_git as i64],
        )?;
        self.touch();
        Ok(())
    }

    // ---- workspace instances ----

    pub fn insert_instance(&self, i: &WorkspaceInstance) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO workspace_instances
                (id, workspace_id, session_id, path, branch, isolation, status, created_at,
                 owns_worktree, owns_branch)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            rusqlite::params![
                i.id,
                i.workspace_id,
                i.session_id,
                i.path,
                i.branch,
                i.isolation,
                i.status,
                i.created_at,
                i.owns_worktree as i64,
                i.owns_branch as i64,
            ],
        )?;
        self.touch();
        Ok(())
    }

    pub fn get_instance_for_session(&self, session_id: &str) -> Result<Option<WorkspaceInstance>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, workspace_id, session_id, path, branch, isolation, status, created_at,
                    owns_worktree, owns_branch
             FROM workspace_instances WHERE session_id = ?1 ORDER BY created_at DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map([session_id], row_to_instance)?;
        rows.next().transpose().map_err(Into::into)
    }

    /// Every active workspace instance for `workspace_id`, newest first. Backs the
    /// workspace branch-overview's session→branch grouping (the sessions table has
    /// no branch column; `workspace_instances.branch` is the sole link). Covered by
    /// `idx_instances_workspace`.
    pub fn list_active_instances_for_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<WorkspaceInstance>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, workspace_id, session_id, path, branch, isolation, status, created_at,
                    owns_worktree, owns_branch
             FROM workspace_instances
             WHERE workspace_id = ?1 AND status = 'active'
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([workspace_id], row_to_instance)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// The `(owns_worktree, owns_branch)` flags recorded for the newest instance
    /// at `path`, or `None` if no session has ever run there. Ownership belongs
    /// to the resource rather than to whoever is currently sharing it, so a
    /// session joining an existing worktree inherits the flags of the instance
    /// that created it — and inherits nothing (`None`) for a worktree we never
    /// made, which is what keeps a user's own checkout safe from archive.
    pub fn instance_ownership_at_path(&self, path: &str) -> Result<Option<(bool, bool)>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT owns_worktree, owns_branch FROM workspace_instances
             WHERE path = ?1 ORDER BY created_at DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map([path], |r| {
            Ok((r.get::<_, i64>(0)? != 0, r.get::<_, i64>(1)? != 0))
        })?;
        rows.next().transpose().map_err(Into::into)
    }

    pub fn set_instance_status(&self, id: &str, status: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE workspace_instances SET status = ?2 WHERE id = ?1",
            rusqlite::params![id, status],
        )?;
        self.touch();
        Ok(())
    }

    /// How many *other* active instances (excluding `exclude_id`) occupy `path`.
    /// A managed worktree shared by several sessions must survive until the last
    /// one leaves, so teardown only reclaims it when this returns 0.
    pub fn count_active_instances_at_path(&self, path: &str, exclude_id: &str) -> Result<usize> {
        let conn = self.conn.lock();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM workspace_instances
             WHERE path = ?1 AND status = 'active' AND id != ?2",
            rusqlite::params![path, exclude_id],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    // ---- auth: server identity + devices ----

    /// Load the server identity, creating it (with a fresh enrollment token)
    /// on first run. Returns (server_id, enrollment_token).
    pub fn get_or_create_identity(
        &self,
        server_id: &str,
        enrollment_token: &str,
        now: i64,
    ) -> Result<(String, String)> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO server_identity (id, server_id, enrollment_token, created_at)
             VALUES (1, ?1, ?2, ?3)",
            rusqlite::params![server_id, enrollment_token, now],
        )?;
        read_identity(&conn)
    }

    /// (server_id, enrollment_token). Identity is created at startup.
    pub fn identity(&self) -> Result<(String, String)> {
        read_identity(&self.conn.lock())
    }

    /// Make `configured` the enrollment token, if it is not already. The
    /// startup config (`ASM_ENROLLMENT_TOKEN`) sets it; without one, the
    /// generated token stands. Enrolled devices keep their own device tokens,
    /// so this only changes what a NEW device must enter. Returns the token now
    /// in effect.
    pub fn apply_enrollment_token(&self, configured: Option<&str>) -> Result<String> {
        let conn = self.conn.lock();
        if let Some(token) = configured {
            conn.execute(
                "UPDATE server_identity SET enrollment_token = ?1 WHERE id = 1",
                rusqlite::params![token],
            )?;
        }
        Ok(read_identity(&conn)?.1)
    }

    pub fn insert_device(&self, d: &Device) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO devices (id, name, token, created_at, last_seen_at, revoked)
             VALUES (?1,?2,?3,?4,?5,?6)",
            rusqlite::params![
                d.id,
                d.name,
                d.token,
                d.created_at,
                d.last_seen_at,
                d.revoked as i64,
            ],
        )?;
        Ok(())
    }

    /// Return a non-revoked device by its bearer token, if any.
    pub fn device_by_token(&self, token: &str) -> Result<Option<Device>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, token, created_at, last_seen_at, revoked
             FROM devices WHERE token = ?1 AND revoked = 0",
        )?;
        let mut rows = stmt.query_map([token], row_to_device)?;
        rows.next().transpose().map_err(Into::into)
    }

    pub fn list_devices(&self) -> Result<Vec<Device>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, token, created_at, last_seen_at, revoked
             FROM devices ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], row_to_device)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn revoke_device(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock();
        let n = conn.execute(
            "UPDATE devices SET revoked = 1 WHERE id = ?1",
            rusqlite::params![id],
        )?;
        Ok(n > 0)
    }

    pub fn touch_device(&self, id: &str, now: i64) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE devices SET last_seen_at = ?2 WHERE id = ?1",
            rusqlite::params![id, now],
        )?;
        Ok(())
    }

    /// The highest terminal-event `seq` persisted for a session (0 if none). A
    /// cold-stitch adopt continues the sequence from here — not the throttled
    /// `last_event_seq`, which can lag and would make new events collide with
    /// already-persisted seqs (dropped by `INSERT OR IGNORE`).
    pub fn max_event_seq(&self, session_id: &str) -> Result<u64> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT COALESCE(MAX(seq), 0) FROM terminal_events WHERE session_id = ?1")?;
        let mut rows = stmt.query_map([session_id], |r| r.get::<_, i64>(0))?;
        match rows.next() {
            Some(r) => Ok(r?.max(0) as u64),
            None => Ok(0),
        }
    }

    /// The persisted `consumed` cursor — the exact end of this session's cold
    /// history (written per batch by the event writer). A cold-stitch adopt seeds
    /// `vt100` from cold history and re-attaches the holder ring
    /// `FromCursor(consumed)` for the un-drained tail.
    pub fn get_backend_cursor(&self, id: &str) -> Result<u64> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT backend_cursor FROM sessions WHERE id = ?1")?;
        let mut rows = stmt.query_map([id], |r| r.get::<_, i64>(0))?;
        match rows.next() {
            Some(r) => Ok(r?.max(0) as u64),
            None => Ok(0),
        }
    }

    /// Start a session's holder stream over. A relaunched process is a fresh
    /// stream in the holder, numbered from 0 again, and `backend_cursor` only
    /// ever advances (`MAX` in the event writer) — left as is, it would point a
    /// later adopt far past the new stream's end.
    pub fn reset_backend_cursor(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute("UPDATE sessions SET backend_cursor = 0 WHERE id = ?1", [id])?;
        Ok(())
    }

    /// The version of the job queue's note this session's agent was given.
    pub fn jobs_note(&self, id: &str) -> Result<i64> {
        let conn = self.conn.lock();
        Ok(conn.query_row("SELECT jobs_note FROM sessions WHERE id = ?1", [id], |r| r.get(0))?)
    }

    pub fn set_jobs_note(&self, id: &str, version: i64) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE sessions SET jobs_note = ?2 WHERE id = ?1",
            rusqlite::params![id, version],
        )?;
        Ok(())
    }

    /// Stamp the host boot a session's process is running in (see `host_boot`).
    pub fn set_boot_id(&self, id: &str, boot_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE sessions SET boot_id = ?2 WHERE id = ?1",
            rusqlite::params![id, boot_id],
        )?;
        Ok(())
    }

    /// Publish the new process and clear the old advisory together. A stop
    /// while the backend was replaying history must win over the relaunch.
    pub fn record_resumed(
        &self,
        id: &str,
        command: &str,
        args: &[String],
        env: &[(String, String)],
        boot_id: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let conn = self.conn.lock();
        let changed = conn.execute(
            "UPDATE sessions SET command = ?2, args = ?3, env = ?4, boot_id = ?5,
                 status = 'running', exit_code = NULL, updated_at = ?6,
                 attention_state = 'none', attention_reason = NULL,
                 state_kind = 'running/none', state_since = ?6
             WHERE id = ?1 AND status = 'indeterminate'",
            rusqlite::params![
                id,
                command,
                serde_json::to_string(args)?,
                serde_json::to_string(env)?,
                boot_id,
                now
            ],
        )?;
        anyhow::ensure!(changed == 1, "session is no longer indeterminate");
        self.touch();
        Ok(())
    }

    /// The host boot a session's process was last started in, if stamped.
    pub fn get_boot_id(&self, id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT boot_id FROM sessions WHERE id = ?1")?;
        let mut rows = stmt.query_map([id], |r| r.get::<_, Option<String>>(0))?;
        match rows.next() {
            Some(r) => Ok(r?),
            None => Ok(None),
        }
    }

    /// Ids of `indeterminate` sessions, oldest first — the candidates for a
    /// relaunch once a reboot has proven their processes gone.
    pub fn indeterminate_session_ids(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id FROM sessions WHERE status = 'indeterminate' ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Ids of sessions currently recorded live (`starting`/`running`) — the
    /// adopt-or-reconcile candidates at startup.
    pub fn live_session_ids(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare("SELECT id FROM sessions WHERE status IN ('starting','running') ORDER BY created_at ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// On startup, any session left in a live state is reconciled: since the
    /// MVP native backend is in-process, a daemon restart means its PTYs are
    /// gone, so those sessions become `failed` (never silently relaunched).
    pub fn reconcile_orphans_on_startup(&self, now: i64) -> Result<usize> {
        let conn = self.conn.lock();
        let n = conn.execute(
            "UPDATE sessions SET status = 'failed', updated_at = ?1,
                 attention_state = 'failed', attention_reason = 'daemon restarted; backend not recovered'
             WHERE status IN ('starting','running')",
            rusqlite::params![now],
        )?;
        if n > 0 {
            self.touch();
        }
        Ok(n)
    }
}

fn read_identity(conn: &Connection) -> Result<(String, String)> {
    let mut stmt =
        conn.prepare("SELECT server_id, enrollment_token FROM server_identity WHERE id = 1")?;
    let row = stmt.query_row([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    Ok(row)
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    let args_json: String = row.get(3)?;
    let env_json: String = row.get(4)?;
    let status_str: String = row.get(7)?;
    let attention_str: String = row.get(12)?;
    Ok(Session {
        id: row.get(0)?,
        agent_plugin_id: row.get(1)?,
        command: row.get(2)?,
        args: serde_json::from_str(&args_json).unwrap_or_default(),
        env: serde_json::from_str(&env_json).unwrap_or_default(),
        working_directory: row.get(5)?,
        workspace_id: row.get(6)?,
        status: SessionStatus::from_str(&status_str),
        rows: row.get(8)?,
        cols: row.get(9)?,
        last_event_seq: row.get::<_, i64>(10)? as u64,
        exit_code: row.get(11)?,
        attention_state: AttentionState::from_str(&attention_str),
        attention_reason: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
        last_activity_at: row.get(16)?,
        risky: row.get::<_, i64>(17)? != 0,
        agent_session_id: row.get(18)?,
        forked_from: row.get(19)?,
        state_since: row.get(20)?,
    })
}

fn row_to_device(row: &rusqlite::Row<'_>) -> rusqlite::Result<Device> {
    Ok(Device {
        id: row.get(0)?,
        name: row.get(1)?,
        token: row.get(2)?,
        created_at: row.get(3)?,
        last_seen_at: row.get(4)?,
        revoked: row.get::<_, i64>(5)? != 0,
    })
}

fn row_to_workspace(row: &rusqlite::Row<'_>) -> rusqlite::Result<Workspace> {
    Ok(Workspace {
        id: row.get(0)?,
        name: row.get(1)?,
        root_path: row.get(2)?,
        is_git: row.get::<_, i64>(3)? != 0,
        created_at: row.get(4)?,
    })
}

fn row_to_instance(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceInstance> {
    Ok(WorkspaceInstance {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        session_id: row.get(2)?,
        path: row.get(3)?,
        branch: row.get(4)?,
        isolation: row.get(5)?,
        status: row.get(6)?,
        created_at: row.get(7)?,
        owns_worktree: row.get::<_, i64>(8)? != 0,
        owns_branch: row.get::<_, i64>(9)? != 0,
    })
}

fn configure(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(())
}

fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version < 1 {
        conn.execute_batch(SCHEMA_V1)?;
        conn.pragma_update(None, "user_version", 1)?;
        tracing::info!("applied schema migration v1");
    }
    if version < 2 {
        conn.execute_batch(SCHEMA_V2)?;
        conn.pragma_update(None, "user_version", 2)?;
        tracing::info!("applied schema migration v2");
    }
    if version < 3 {
        conn.execute_batch(SCHEMA_V3)?;
        conn.pragma_update(None, "user_version", 3)?;
        tracing::info!("applied schema migration v3");
    }
    if version < 4 {
        conn.execute_batch(SCHEMA_V4)?;
        conn.pragma_update(None, "user_version", 4)?;
        tracing::info!("applied schema migration v4");
    }
    if version < 5 {
        conn.execute_batch(SCHEMA_V5)?;
        conn.pragma_update(None, "user_version", 5)?;
        tracing::info!("applied schema migration v5");
    }
    if version < 6 {
        conn.execute_batch(SCHEMA_V6)?;
        conn.pragma_update(None, "user_version", 6)?;
        tracing::info!("applied schema migration v6");
    }
    if version < 7 {
        conn.execute_batch(SCHEMA_V7)?;
        conn.pragma_update(None, "user_version", 7)?;
        tracing::info!("applied schema migration v7");
    }
    if version < 8 {
        conn.execute_batch(SCHEMA_V8)?;
        conn.pragma_update(None, "user_version", 8)?;
        tracing::info!("applied schema migration v8");
    }
    if version < 9 {
        conn.execute_batch(SCHEMA_V9)?;
        conn.pragma_update(None, "user_version", 9)?;
        tracing::info!("applied schema migration v9");
    }
    if version < 10 {
        conn.execute_batch(SCHEMA_V10)?;
        conn.pragma_update(None, "user_version", 10)?;
        tracing::info!("applied schema migration v10");
    }
    if version < 11 {
        conn.execute_batch(SCHEMA_V11)?;
        conn.pragma_update(None, "user_version", 11)?;
        tracing::info!("applied schema migration v11");
    }
    if version < 12 {
        conn.execute_batch(SCHEMA_V12)?;
        conn.pragma_update(None, "user_version", 12)?;
        tracing::info!("applied schema migration v12");
    }
    if version < 13 {
        conn.execute_batch(SCHEMA_V13)?;
        conn.pragma_update(None, "user_version", 13)?;
        tracing::info!("applied schema migration v13");
    }
    if version < 14 {
        conn.execute_batch(SCHEMA_V14)?;
        conn.pragma_update(None, "user_version", 14)?;
        tracing::info!("applied schema migration v14");
    }
    if version < 15 {
        conn.execute_batch(SCHEMA_V15)?;
        conn.pragma_update(None, "user_version", 15)?;
        tracing::info!("applied schema migration v15");
    }
    Ok(())
}

const SCHEMA_V1: &str = r#"
CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    agent_plugin_id TEXT NOT NULL,
    command TEXT NOT NULL,
    args TEXT NOT NULL,
    env TEXT NOT NULL,
    working_directory TEXT NOT NULL,
    workspace_id TEXT,
    status TEXT NOT NULL,
    rows INTEGER NOT NULL,
    cols INTEGER NOT NULL,
    last_event_seq INTEGER NOT NULL DEFAULT 0,
    exit_code INTEGER,
    attention_state TEXT NOT NULL DEFAULT 'none',
    attention_reason TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    last_activity_at INTEGER NOT NULL
);

CREATE TABLE terminal_events (
    session_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    ts_ms INTEGER NOT NULL,
    stream INTEGER NOT NULL,
    bytes BLOB NOT NULL,
    PRIMARY KEY (session_id, seq)
);

CREATE TABLE session_summaries (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    agent_plugin_id TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    ended_at INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    exit_status TEXT NOT NULL,
    terminal_event_start INTEGER NOT NULL,
    terminal_event_end INTEGER NOT NULL
);
"#;

const SCHEMA_V2: &str = r#"
CREATE TABLE workspaces (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    root_path TEXT NOT NULL,
    is_git INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE workspace_instances (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    session_id TEXT,
    path TEXT NOT NULL,
    branch TEXT,
    isolation TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_instances_session ON workspace_instances(session_id);
CREATE INDEX idx_instances_workspace ON workspace_instances(workspace_id);
"#;

const SCHEMA_V3: &str = r#"
CREATE TABLE server_identity (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    server_id TEXT NOT NULL,
    enrollment_token TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE devices (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    token TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL,
    revoked INTEGER NOT NULL DEFAULT 0
);
"#;

const SCHEMA_V4: &str = r#"
ALTER TABLE sessions ADD COLUMN risky INTEGER NOT NULL DEFAULT 0;
"#;

// The asmux ring byte-cursor the daemon has drained + persisted up to
// (`consumed`). On adopt-on-restart the daemon seeds vt100 from its cold history
// and re-attaches the holder ring `FromCursor(backend_cursor)`. 0 = nothing
// drained yet (also the value for native/in-process sessions, which never adopt).
const SCHEMA_V5: &str = r#"
ALTER TABLE sessions ADD COLUMN backend_cursor INTEGER NOT NULL DEFAULT 0;
"#;

// Records what a session's instance actually *created*, so archiving can only
// reclaim what we made. Before this, teardown inferred ownership from
// `isolation` and deleted `branch` for any managed worktree — so a session
// started on an existing branch (`main`, `release`) took that branch down with
// it on archive.
//
// The backfill for pre-existing rows errs toward keeping things: a leaked
// worktree or branch is recoverable (and the orphan sweep collects `asm-session/*`
// leftovers anyway), a deleted `main` is not. So only `asm-session/*` branches —
// the ones only we ever create — are backfilled as owned; a branch the user
// named themselves is left unowned even if we did create it.
const SCHEMA_V6: &str = r#"
ALTER TABLE workspace_instances ADD COLUMN owns_worktree INTEGER NOT NULL DEFAULT 0;
ALTER TABLE workspace_instances ADD COLUMN owns_branch INTEGER NOT NULL DEFAULT 0;

UPDATE workspace_instances SET owns_worktree = 1 WHERE isolation = 'worktree';
UPDATE workspace_instances SET owns_branch = 1
    WHERE isolation = 'worktree' AND branch LIKE 'asm-session/%';
"#;

// Session forking. `agent_session_id` is the agent's own conversation id, written
// once while the session is live (see `Session::agent_session_id` for why it is
// not re-derived at fork time); `forked_from` is the origin's session id.
//
// Both are nullable with no backfill: sessions that predate this migration never
// had their native id captured, so a fork of one falls back to the digest brief.
// Backfilling by re-running the transcript heuristic now would be exactly the
// guess the live capture exists to avoid.
const SCHEMA_V7: &str = r#"
ALTER TABLE sessions ADD COLUMN agent_session_id TEXT;
ALTER TABLE sessions ADD COLUMN forked_from TEXT;
"#;

/// When the session entered the state it is in now, and which state that is.
///
/// `last_activity_at` answers "when did this last print something", which is not
/// what the list's clock is for: a blocked agent redraws its TUI forever, so that
/// timestamp resets every few hundred milliseconds and reads "just now" no matter
/// how long the session has been waiting on you. `state_since` is only moved when
/// `state_kind` — the `status/attention` pair — actually changes.
///
/// Backfilled from `last_activity_at` rather than left at 0, so sessions that
/// predate the column report something plausible instead of 1970.
const SCHEMA_V8: &str = r#"
ALTER TABLE sessions ADD COLUMN state_since INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sessions ADD COLUMN state_kind TEXT NOT NULL DEFAULT '';
UPDATE sessions
   SET state_since = last_activity_at,
       state_kind = status || '/' || attention_state;
"#;

/// User-requested session-list titles. A separate table keeps this optional
/// presentation metadata out of the lifecycle row and lets old sessions gain a
/// generated title without rewriting them.
const SCHEMA_V9: &str = r#"
CREATE TABLE session_titles (
    session_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
"#;

/// The host boot each session's current process was started in (see
/// `host_boot`). A different boot now proves the process is gone, which is what
/// lets startup relaunch a session lost to a reboot instead of leaving it
/// `indeterminate`. Nullable with no backfill: an unstamped row is judged by its
/// `created_at` against the boot time instead.
const SCHEMA_V10: &str = r#"
ALTER TABLE sessions ADD COLUMN boot_id TEXT;
"#;

/// The workspace forum (see `crate::forum`), and the per-session tokens agents
/// reach it with.
///
/// A topic's first post is an ordinary row in `forum_posts`; `forum_threads`
/// holds what belongs to the topic (kind, title, last activity). Authorship is
/// the writing session's id plus a label frozen at write time, so a post keeps
/// saying who wrote it after its session is archived; `NULL` is the user.
/// `forum_reads` is a per-session, per-topic high-water mark.
const SCHEMA_V11: &str = r#"
CREATE TABLE forum_threads (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    workspace_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    author_session_id TEXT,
    author_label TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_post_at INTEGER NOT NULL
);
CREATE INDEX idx_forum_threads_workspace ON forum_threads(workspace_id, last_post_at);

CREATE TABLE forum_posts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id INTEGER NOT NULL,
    workspace_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    author_session_id TEXT,
    author_label TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX idx_forum_posts_thread ON forum_posts(thread_id, id);
CREATE INDEX idx_forum_posts_workspace ON forum_posts(workspace_id, id);

CREATE TABLE forum_reads (
    session_id TEXT NOT NULL,
    thread_id INTEGER NOT NULL,
    last_read_post_id INTEGER NOT NULL,
    PRIMARY KEY (session_id, thread_id)
);

CREATE TABLE agent_tokens (
    session_id TEXT PRIMARY KEY,
    token TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
);
"#;

/// v12: copilots ([`crate::copilot`]). One row per copilot session: the session
/// it pairs with, and the forum topic its reviews go to. Rows are never
/// cascaded from `sessions`, which keeps no foreign keys either; a pair whose
/// sessions are archived stays on record, harmlessly, like their forum posts.
const SCHEMA_V12: &str = r#"
CREATE TABLE IF NOT EXISTS copilots (
    session_id TEXT PRIMARY KEY,
    main_session_id TEXT NOT NULL,
    agent_plugin_id TEXT NOT NULL,
    thread_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS copilots_by_main ON copilots(main_session_id);
"#;

/// v13: a forum topic can be archived ([`crate::forum`] → archived topics).
/// `archived_at` is when, in ms; `NULL` is an open topic, which every existing
/// one is.
const SCHEMA_V13: &str = r#"
ALTER TABLE forum_threads ADD COLUMN archived_at INTEGER;
"#;

/// v14: which version of the job queue's note ([`crate::jobs`]) a session's
/// agent was last given, at launch or typed later. `0`: none, as for every
/// session that predates it.
const SCHEMA_V14: &str = r#"
ALTER TABLE sessions ADD COLUMN jobs_note INTEGER NOT NULL DEFAULT 0;
"#;

/// v15: a session's place among those of its workspace in the session list
/// ([`Db::move_session`]). `NULL`: not placed, as for every session until the
/// user moves one in its workspace.
const SCHEMA_V15: &str = r#"
ALTER TABLE sessions ADD COLUMN position INTEGER;
"#;

/// Batches terminal events into transactions to keep write amplification low.
fn event_writer_loop(mut conn: Connection, mut rx: UnboundedReceiver<EventMsg>) {
    // Block for the first event, then drain whatever else is queued.
    // The loop ends when all senders have been dropped.
    while let Some(first) = rx.blocking_recv() {
        let mut batch = vec![first];
        while let Ok(m) = rx.try_recv() {
            batch.push(m);
            if batch.len() >= 512 {
                break;
            }
        }
        if let Err(e) = write_batch(&mut conn, &batch) {
            tracing::error!("terminal event batch write failed: {e:#}");
        }
    }
}

fn write_batch(conn: &mut Connection, batch: &[EventMsg]) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO terminal_events (session_id, seq, ts_ms, stream, bytes)
             VALUES (?1,?2,?3,?4,?5)",
        )?;
        for m in batch {
            stmt.execute(rusqlite::params![
                m.session_id,
                m.seq as i64,
                m.ts_ms,
                m.stream,
                m.bytes
            ])?;
        }
    }
    // Advance each session's persisted `backend_cursor` to the max ring cursor in
    // this batch (never regressing), atomically with the events it belongs to.
    // This is the exact end-of-cold-history anchor a cold-stitch adopt re-attaches
    // from. Only holder-backed sessions carry a non-zero cursor.
    {
        let mut max_cursor: std::collections::HashMap<&str, u64> = std::collections::HashMap::new();
        for m in batch {
            if m.head_cursor > 0 {
                let e = max_cursor.entry(m.session_id.as_str()).or_insert(0);
                *e = (*e).max(m.head_cursor);
            }
        }
        if !max_cursor.is_empty() {
            let mut stmt = tx.prepare_cached(
                "UPDATE sessions SET backend_cursor = MAX(backend_cursor, ?2) WHERE id = ?1",
            )?;
            for (id, cursor) in max_cursor {
                stmt.execute(rusqlite::params![id, cursor as i64])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{AttentionState, Session, SessionStatus};

    #[test]
    fn a_configured_enrollment_token_replaces_the_generated_one() {
        let (db, dir) = temp_db();
        let (_, generated) = db.get_or_create_identity("sid", "generated-token", 1).unwrap();
        assert_eq!(generated, "generated-token");
        assert_eq!(db.apply_enrollment_token(None).unwrap(), "generated-token");
        assert_eq!(
            db.apply_enrollment_token(Some("configured-token-123")).unwrap(),
            "configured-token-123"
        );
        // It sticks: a later start with no configured token keeps it, and a
        // re-run of identity creation never regenerates it.
        let (sid, token) = db.get_or_create_identity("other", "other-token", 2).unwrap();
        assert_eq!((sid.as_str(), token.as_str()), ("sid", "configured-token-123"));
        assert_eq!(db.apply_enrollment_token(None).unwrap(), "configured-token-123");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn temp_db() -> (Db, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("asm-db-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Db::open(&dir.join("t.sqlite3")).unwrap(), dir)
    }

    #[test]
    fn sessions_are_listed_where_they_were_moved_to_and_new_ones_first() {
        let (db, dir) = temp_db();
        let add = |id: &str, workspace: &str, created_at: i64| {
            seed_session(&db, id);
            db.conn
                .lock()
                .execute(
                    "UPDATE sessions SET workspace_id = ?2, created_at = ?3 WHERE id = ?1",
                    rusqlite::params![id, workspace, created_at],
                )
                .unwrap();
        };
        let listed = |workspace: &str| -> String {
            let all = db.list_sessions().unwrap();
            let mine = all.iter().filter(|s| s.workspace_id.as_deref() == Some(workspace));
            mine.map(|s| s.id.as_str()).collect::<Vec<_>>().join(" ")
        };
        for (i, id) in ["a", "b", "c", "d"].iter().enumerate() {
            add(id, "ws", i as i64);
        }
        add("x", "other", 10);
        add("y", "other", 11);
        assert_eq!(listed("ws"), "d c b a");

        let mut changes = db.subscribe_changes();
        changes.mark_unchanged();
        db.move_session("a", Some("c")).unwrap();
        assert!(changes.has_changed().unwrap(), "clients must be told to fetch the list");
        assert_eq!(listed("ws"), "d a c b");
        db.move_session("d", None).unwrap();
        assert_eq!(listed("ws"), "a c b d");
        assert_eq!(listed("other"), "y x", "another workspace keeps its order");

        // A new session has no place yet, and one that ended keeps its own.
        add("e", "ws", 20);
        db.update_status("c", SessionStatus::Stopped, None, 21).unwrap();
        assert_eq!(listed("ws"), "e a c b d");
        db.move_session("b", Some("e")).unwrap();
        assert_eq!(listed("ws"), "b e a c d");

        // Only within its workspace; a refused move changes nothing.
        for (id, before) in [("a", Some("x")), ("a", Some("a")), ("a", Some("gone")), ("gone", None)] {
            assert!(db.move_session(id, before).is_err(), "{id} before {before:?}");
        }
        assert_eq!(listed("ws"), "b e a c d");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Upgrading an existing install, not just creating a fresh one: a session
    /// row written before the state clock existed must come back with a
    /// plausible timestamp rather than the epoch.
    #[test]
    fn migration_backfills_the_state_clock_for_existing_sessions() {
        let (db, dir) = temp_db();
        let path = dir.join("t.sqlite3");
        seed_session(&db, "old");
        db.update_activity("old", 1, 5_000, AttentionState::Idle, None)
            .unwrap();

        // Rewind the file to exactly what a v7 daemon would have left behind.
        db.conn
            .lock()
            .execute_batch(
                "ALTER TABLE sessions DROP COLUMN state_since;
                 ALTER TABLE sessions DROP COLUMN state_kind;
                 ALTER TABLE sessions DROP COLUMN boot_id;
                 ALTER TABLE sessions DROP COLUMN jobs_note;
                 ALTER TABLE sessions DROP COLUMN position;
                 DROP TABLE session_titles;
                 DROP TABLE forum_threads;
                 DROP TABLE forum_posts;
                 DROP TABLE forum_reads;
                 DROP TABLE agent_tokens;
                 DROP TABLE copilots;
                 PRAGMA user_version = 7;",
            )
            .unwrap();
        drop(db);

        let db = Db::open(&path).unwrap();
        let s = db.get_session("old").unwrap().unwrap();
        assert_eq!(
            s.state_since, 5_000,
            "backfilled from last_activity_at, not left at 0",
        );
        // And the backfilled `state_kind` has to match the row, or the very next
        // write would read as a change and restart a clock that didn't move.
        db.update_activity("old", 2, 9_000, AttentionState::Idle, None)
            .unwrap();
        assert_eq!(db.get_session("old").unwrap().unwrap().state_since, 5_000);

        let _ = std::fs::remove_dir_all(dir);
    }

    fn seed_session(db: &Db, id: &str) {
        db.insert_session(&Session {
            id: id.into(),
            agent_plugin_id: "shell".into(),
            command: "sh".into(),
            args: vec![],
            env: vec![],
            working_directory: "/tmp".into(),
            workspace_id: None,
            status: SessionStatus::Running,
            rows: 24,
            cols: 80,
            last_event_seq: 0,
            exit_code: None,
            attention_state: AttentionState::None,
            attention_reason: None,
            created_at: 1,
            updated_at: 1,
            last_activity_at: 1,
            risky: false,
            agent_session_id: None,
            forked_from: None,
            state_since: 1,
        })
        .unwrap();
    }

    #[test]
    fn a_late_resume_cannot_overwrite_a_stop() {
        let (db, dir) = temp_db();
        seed_session(&db, "s");
        db.update_status("s", SessionStatus::Indeterminate, None, 2).unwrap();
        db.update_status("s", SessionStatus::Stopped, None, 3).unwrap();
        assert!(db.record_resumed("s", "new", &[], &[], Some("boot"), 4).is_err());
        let s = db.get_session("s").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Stopped);
        assert_eq!(s.command, "sh");
        assert_eq!(db.get_boot_id("s").unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The events socket turns these into "re-fetch the list" hints, so they
    /// must fire on what the list shows — and stay quiet on the output stream,
    /// which writes activity every few hundred ms without changing anything
    /// the list would draw differently.
    #[test]
    fn list_visible_writes_signal_a_change_and_plain_activity_does_not() {
        let (db, dir) = temp_db();
        let mut rx = db.subscribe_changes();
        let mut fired = || {
            let changed = rx.has_changed().unwrap();
            rx.borrow_and_update();
            changed
        };

        seed_session(&db, "s1");
        assert!(fired(), "a new session");

        db.update_activity("s1", 1, 10, AttentionState::Activity, None).unwrap();
        assert!(fired(), "none → working is a state change");
        db.update_activity("s1", 2, 20, AttentionState::Activity, None).unwrap();
        db.update_activity("s1", 3, 30, AttentionState::Activity, None).unwrap();
        assert!(!fired(), "more output while still working changes nothing shown");
        db.update_activity("s1", 4, 40, AttentionState::ApprovalNeeded, Some("y/n")).unwrap();
        assert!(fired(), "working → blocked");

        // A view clears the shown state without moving the row's clock, and the
        // agent's next classification puts it back. A client that re-fetched on
        // the clear must hear about the return too, or it keeps the cleared row.
        db.clear_attention_for_view("s1", 41).unwrap();
        assert!(fired(), "a view clears the badge");
        db.update_activity("s1", 5, 42, AttentionState::ApprovalNeeded, Some("y/n")).unwrap();
        assert!(fired(), "an agent still blocked after the view");
        db.update_activity("s1", 6, 43, AttentionState::Activity, None).unwrap();
        fired();
        db.clear_attention_for_view("s1", 44).unwrap();
        assert!(fired(), "a view of a working session");
        db.update_activity("s1", 7, 45, AttentionState::Activity, None).unwrap();
        assert!(fired(), "an agent still working after the view");
        db.update_activity("s1", 8, 46, AttentionState::Activity, None).unwrap();
        assert!(!fired(), "…and only that first write");
        assert_eq!(db.get_session("s1").unwrap().unwrap().state_since, 43, "the clock never moved");

        db.update_activity("missing", 1, 50, AttentionState::Idle, None).unwrap();
        assert!(!fired(), "a write that matched no row");

        db.set_attention("s1", AttentionState::Idle, None, 60).unwrap();
        assert!(fired(), "attention set directly");
        db.set_attention("s1", AttentionState::Idle, None, 65).unwrap();
        fired();
        db.clear_attention_for_view("s1", 70).unwrap();
        assert!(fired(), "attention cleared by a view");
        db.clear_attention_for_view("s1", 75).unwrap();
        assert!(!fired(), "a view with no badge to clear (every terminal attach)");
        db.update_status("s1", SessionStatus::Stopped, None, 80).unwrap();
        assert!(fired(), "status");
        db.set_session_title("s1", "named", 90).unwrap();
        assert!(fired(), "title");
        assert!(db.set_agent_session_id("s1", "native").unwrap());
        assert!(fired(), "native conversation id");
        assert!(!db.set_agent_session_id("s1", "other").unwrap());
        assert!(!fired(), "a refused re-bind writes nothing");

        db.set_size("s1", 30, 100, 100).unwrap();
        assert!(!fired(), "terminal size is not on the list");

        seed_session(&db, "c1");
        fired();
        db.insert_copilot("c1", "s1", "codex", 1, 110).unwrap();
        assert!(fired(), "a copilot pairing (`copilot_of`)");
        db.delete_copilot("c1").unwrap();
        assert!(fired(), "…and its removal");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn regenerated_session_title_is_persisted_and_replaced() {
        let (db, dir) = temp_db();
        seed_session(&db, "s1");
        assert_eq!(db.get_session_title("s1").unwrap(), None);

        db.set_session_title("s1", "First title", 10).unwrap();
        assert_eq!(db.get_session_title("s1").unwrap().as_deref(), Some("First title"));

        db.set_session_title("s1", "Better title", 20).unwrap();
        assert_eq!(db.get_session_title("s1").unwrap().as_deref(), Some("Better title"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn native_id_capture_is_unique_and_repair_discards_the_stale_title() {
        let (db, dir) = temp_db();
        seed_session(&db, "s1");
        seed_session(&db, "s2");

        assert!(db.set_agent_session_id("s1", "native-old").unwrap());
        assert!(!db.set_agent_session_id("s2", "native-old").unwrap());
        assert_eq!(db.get_session("s2").unwrap().unwrap().agent_session_id, None);

        // Simulate a duplicate written by an older daemon, before the unique
        // capture guard existed.
        db.conn
            .lock()
            .execute(
                "UPDATE sessions SET agent_session_id = 'native-old' WHERE id = 's2'",
                [],
            )
            .unwrap();
        db.set_session_title("s2", "Title from the wrong conversation", 10)
            .unwrap();

        assert!(db
            .replace_agent_session_id("s2", "native-old", "native-correct")
            .unwrap());
        assert_eq!(
            db.get_session("s2")
                .unwrap()
                .unwrap()
                .agent_session_id
                .as_deref(),
            Some("native-correct")
        );
        assert_eq!(db.get_session_title("s2").unwrap(), None);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// The exact cold-stitch anchor: after a batch flush, `backend_cursor` equals
    /// the max ring cursor persisted, and `max_event_seq` the max seq — so an
    /// adopt re-attaches from the true end of cold history and continues the
    /// sequence without colliding with existing rows.
    #[test]
    fn backend_cursor_and_max_seq_track_persisted_events() {
        let (db, dir) = temp_db();
        seed_session(&db, "s1");
        let sink = db.events();
        for (seq, cursor) in [(1u64, 100u64), (2, 250), (3, 400)] {
            sink.send(EventMsg {
                session_id: "s1".into(),
                seq,
                ts_ms: 0,
                stream: 0,
                bytes: vec![b'x'; 10],
                head_cursor: cursor,
            });
        }
        // Let the event-writer thread flush the batch.
        std::thread::sleep(std::time::Duration::from_millis(250));

        assert_eq!(db.get_backend_cursor("s1").unwrap(), 400);
        assert_eq!(db.max_event_seq("s1").unwrap(), 3);
        assert_eq!(db.read_events_after("s1", 0).unwrap().len(), 30);
        // A later batch never regresses the cursor.
        sink.send(EventMsg {
            session_id: "s1".into(),
            seq: 4,
            ts_ms: 0,
            stream: 0,
            bytes: vec![b'y'; 5],
            head_cursor: 550,
        });
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert_eq!(db.get_backend_cursor("s1").unwrap(), 550);
        assert_eq!(db.max_event_seq("s1").unwrap(), 4);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// The clock the session list shows: how long the session has been in the
    /// state it is in, not how long since it last printed something.
    #[test]
    fn state_since_holds_through_redraws_and_moves_on_a_real_change() {
        let (db, dir) = temp_db();
        seed_session(&db, "s1");
        let since = || db.get_session("s1").unwrap().unwrap().state_since;

        // Blocked at 1_000. Every redraw after that repeats the same verdict, and
        // the whole point is that they don't restart the clock — otherwise a
        // session that has waited fifteen minutes reads "just now".
        db.update_activity("s1", 1, 1_000, AttentionState::ApprovalNeeded, None)
            .unwrap();
        assert_eq!(since(), 1_000);
        db.update_activity("s1", 2, 5_000, AttentionState::ApprovalNeeded, None)
            .unwrap();
        assert_eq!(since(), 1_000, "a redraw is not a state change");
        assert_eq!(
            db.get_session("s1").unwrap().unwrap().last_activity_at,
            5_000,
            "activity still tracks the last output — only the state clock holds",
        );

        // Viewing clears the badge but must not restart the clock, and neither
        // must the badge coming back when the agent is still blocked.
        db.clear_attention_for_view("s1", 6_000).unwrap();
        assert_eq!(since(), 1_000, "looking at a session is not a state change");
        db.update_activity("s1", 3, 7_000, AttentionState::ApprovalNeeded, None)
            .unwrap();
        assert_eq!(since(), 1_000, "the same block, re-reported after a view");

        // Answering it is a real change; so is exiting.
        db.update_activity("s1", 4, 8_000, AttentionState::Activity, None)
            .unwrap();
        assert_eq!(since(), 8_000);
        db.update_status("s1", SessionStatus::Exited, Some(0), 9_000)
            .unwrap();
        assert_eq!(since(), 9_000, "the lifecycle status counts as state too");

        let _ = std::fs::remove_dir_all(dir);
    }
}
