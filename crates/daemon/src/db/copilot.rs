//! Storage for copilots ([`crate::copilot`]): which session is whose copilot,
//! and the forum topic its reviews go to.

use anyhow::Result;
use rusqlite::{params, OptionalExtension};

use super::Db;

/// One copilot and the session it pairs with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotPair {
    pub copilot_id: String,
    pub main_id: String,
    /// The copilot's agent, on record before its session row is.
    pub agent: String,
    /// The forum topic its reviews are posted in.
    pub thread_id: i64,
    pub created_at: i64,
}

fn row_to_pair(row: &rusqlite::Row<'_>) -> rusqlite::Result<CopilotPair> {
    Ok(CopilotPair {
        copilot_id: row.get(0)?,
        main_id: row.get(1)?,
        agent: row.get(2)?,
        thread_id: row.get(3)?,
        created_at: row.get(4)?,
    })
}

const COLUMNS: &str = "session_id, main_session_id, agent_plugin_id, thread_id, created_at";

impl Db {
    /// Record that `copilot_id` is `main_id`'s copilot. The copilot's session
    /// row may not exist yet: the pair is recorded first so the main session's
    /// launch can already name its copilot.
    pub fn insert_copilot(
        &self,
        copilot_id: &str,
        main_id: &str,
        agent: &str,
        thread_id: i64,
        now: i64,
    ) -> Result<()> {
        self.conn.lock().execute(
            "INSERT INTO copilots (session_id, main_session_id, agent_plugin_id, thread_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![copilot_id, main_id, agent, thread_id, now],
        )?;
        // The list shows the pairing (`copilot_of`), so it is a list change.
        self.touch();
        Ok(())
    }

    pub fn delete_copilot(&self, copilot_id: &str) -> Result<()> {
        self.conn
            .lock()
            .execute("DELETE FROM copilots WHERE session_id = ?1", params![copilot_id])?;
        self.touch();
        Ok(())
    }

    /// The pair `session_id` is the copilot in, if it is one.
    pub fn copilot_seat(&self, session_id: &str) -> Result<Option<CopilotPair>> {
        Ok(self
            .conn
            .lock()
            .query_row(
                &format!("SELECT {COLUMNS} FROM copilots WHERE session_id = ?1"),
                params![session_id],
                row_to_pair,
            )
            .optional()?)
    }

    /// The copilots `main_id` has had, oldest first, whatever their state.
    pub fn copilots_of(&self, main_id: &str) -> Result<Vec<CopilotPair>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM copilots WHERE main_session_id = ?1 ORDER BY created_at, session_id"
        ))?;
        let rows = stmt.query_map(params![main_id], row_to_pair)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every pair on record whose copilot session is live (`starting` or
    /// `running`): what the copilot coordinator looks after.
    pub fn live_copilots(&self) -> Result<Vec<CopilotPair>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT c.session_id, c.main_session_id, c.agent_plugin_id, c.thread_id, c.created_at
             FROM copilots c JOIN sessions s ON s.id = c.session_id
             WHERE s.status IN ('starting', 'running')
             ORDER BY c.created_at, c.session_id",
        )?;
        let rows = stmt.query_map([], row_to_pair)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (Db, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("asm-copilot-db-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Db::open(&dir.join("t.sqlite3")).unwrap(), dir)
    }

    #[test]
    fn a_pair_is_found_from_either_side() {
        let (db, dir) = db();
        db.insert_copilot("cop-1", "main", "codex", 7, 10).unwrap();
        db.insert_copilot("cop-2", "main", "claude", 9, 20).unwrap();

        let seat = db.copilot_seat("cop-2").unwrap().unwrap();
        assert_eq!((seat.main_id.as_str(), seat.agent.as_str(), seat.thread_id), ("main", "claude", 9));
        assert!(db.copilot_seat("main").unwrap().is_none());
        let ids: Vec<_> = db
            .copilots_of("main")
            .unwrap()
            .into_iter()
            .map(|p| p.copilot_id)
            .collect();
        assert_eq!(ids, ["cop-1", "cop-2"]);

        db.delete_copilot("cop-1").unwrap();
        assert_eq!(db.copilots_of("main").unwrap().len(), 1);
        // No session rows exist, so none of them is live.
        assert!(db.live_copilots().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
