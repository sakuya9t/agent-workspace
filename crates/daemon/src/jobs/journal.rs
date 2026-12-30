//! The queue's records: one file for the host, opened only by the daemon that
//! owns the queue (docs/job-queue.md → Storage and API).
//!
//! A job is one JSON value beside the columns queries need, so a field added
//! later needs no migration.

use std::path::Path;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use super::job::{Job, Request};
use super::queue::share::{Entry, Used};
use crate::copilot::AGENTS;

/// 2: jobs can be frozen. A daemon that doesn't know would leave them so.
const VERSION: i64 = 2;

pub struct Journal {
    conn: Connection,
}

/// Something to type into a session once it is idle.
#[derive(Debug, Clone, PartialEq)]
pub struct Letter {
    pub id: i64,
    pub session: String,
    pub text: String,
}

/// Which rows of `shares` are of agents: only they are told to use the queue. A
/// shell, a custom command and the user are written down too and left out here,
/// so days that were counted before this was so are right as well. A service that
/// was used past the queue stays in: nobody can tell by whom.
fn of_agents() -> String {
    let agents: Vec<String> = AGENTS.iter().map(|a| format!("label LIKE '{a} (%'")).collect();
    format!("who LIKE 'service:%' OR {}", agents.join(" OR "))
}

/// The columns for [`used_at`], twice: what went through the queue, and what
/// didn't. `only` narrows the rows down.
fn both_sums(only: &str) -> String {
    let of = |q: u8| ["cpu", "ram", "vram"].map(|what| format!("total(CASE WHEN queued = {q}{only} THEN {what} END)"));
    [of(1), of(0)].concat().join(", ")
}

fn used_at(r: &rusqlite::Row, at: usize) -> rusqlite::Result<Used> {
    Ok(Used { cpu: r.get(at)?, ram: r.get(at + 1)?, vram: r.get(at + 2)? })
}

impl Journal {
    pub fn open(path: &Path) -> Result<Journal> {
        let conn = Connection::open(path)
            .with_context(|| format!("opening the job journal {}", path.display()))?;
        // Command lines are in it. SQLite gives its side files the same mode.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("making {} private", path.display()))?;
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > VERSION {
            bail!("the job journal is from a newer ASM (version {version}); not touching it");
        }
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS jobs (
                num      INTEGER PRIMARY KEY AUTOINCREMENT,
                id       TEXT NOT NULL UNIQUE,
                ended_at INTEGER,
                data     TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS jobs_ended ON jobs (ended_at);
             CREATE TABLE IF NOT EXISTS flags (name TEXT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS notes (name TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS letters (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                node    TEXT NOT NULL,
                session TEXT NOT NULL,
                text    TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS shares (
                hour   INTEGER NOT NULL,
                who    TEXT NOT NULL,
                queued INTEGER NOT NULL,
                label  TEXT NOT NULL,
                cpu    REAL NOT NULL,
                ram    REAL NOT NULL,
                vram   REAL NOT NULL,
                PRIMARY KEY (hour, who, queued)
             ) WITHOUT ROWID;
             PRAGMA user_version = {VERSION};"
        ))?;
        Ok(Journal { conn })
    }

    /// Write a new job and give it its number.
    pub fn add(&self, job: &mut Job) -> Result<()> {
        self.conn.execute(
            "INSERT INTO jobs (id, ended_at, data) VALUES (?1, NULL, '')",
            params![job.id],
        )?;
        job.num = self.conn.last_insert_rowid();
        self.save(job)
    }

    pub fn save(&self, job: &Job) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET ended_at = ?2, data = ?3 WHERE num = ?1",
            params![job.num, job.ended_at, serde_json::to_string(job)?],
        )?;
        Ok(())
    }

    /// The jobs that haven't ended, oldest first.
    pub fn active(&self) -> Result<Vec<Job>> {
        self.read("SELECT data FROM jobs WHERE ended_at IS NULL AND data <> '' ORDER BY num", [])
    }

    /// The last `n` jobs that ended, newest first.
    pub fn ended(&self, n: usize) -> Result<Vec<Job>> {
        self.read(
            "SELECT data FROM jobs WHERE ended_at IS NOT NULL ORDER BY ended_at DESC LIMIT ?1",
            [n as i64],
        )
    }

    /// The last `n` runs of the job `like` is one of, newest first: those with
    /// its name, or its command if it has none, in its directory.
    pub fn runs(&self, like: &Request, n: usize) -> Result<Vec<Job>> {
        let (field, value) = match &like.name {
            Some(name) => ("name", name.clone()),
            None => ("command", serde_json::to_string(&like.command)?),
        };
        let unnamed = if like.name.is_none() {
            "AND json_extract(data, '$.request.name') IS NULL"
        } else {
            ""
        };
        self.read(
            &format!(
                "SELECT data FROM jobs WHERE ended_at IS NOT NULL AND data <> ''
                   AND json_extract(data, '$.request.{field}') = ?1
                   AND json_extract(data, '$.request.cwd') = ?2 {unnamed}
                 ORDER BY ended_at DESC, num DESC LIMIT ?3"
            ),
            params![value, like.cwd, n as i64],
        )
    }

    pub fn get(&self, num: i64) -> Result<Option<Job>> {
        let data: Option<String> = self
            .conn
            .query_row("SELECT data FROM jobs WHERE num = ?1 AND data <> ''", [num], |r| r.get(0))
            .optional()?;
        data.map(|d| parse(&d)).transpose()
    }

    fn read<P: rusqlite::Params>(&self, sql: &str, p: P) -> Result<Vec<Job>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(p, |r| r.get::<_, String>(0))?;
        rows.map(|d| parse(&d?)).collect()
    }

    /// Something that is on for the whole queue.
    pub fn flag(&self, name: &str) -> Result<bool> {
        let n: i64 = self
            .conn
            .query_row("SELECT count(*) FROM flags WHERE name = ?1", [name], |r| r.get(0))?;
        Ok(n > 0)
    }

    pub fn set_flag(&self, name: &str, on: bool) -> Result<()> {
        let sql = if on {
            "INSERT OR IGNORE INTO flags (name) VALUES (?1)"
        } else {
            "DELETE FROM flags WHERE name = ?1"
        };
        self.conn.execute(sql, [name])?;
        Ok(())
    }

    /// Something the queue remembers beside its jobs.
    pub fn note(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM notes WHERE name = ?1", [name], |r| r.get(0))
            .optional()?)
    }

    pub fn set_note(&self, name: &str, value: Option<&str>) -> Result<()> {
        match value {
            Some(v) => self.conn.execute(
                "INSERT INTO notes (name, value) VALUES (?1, ?2)
                 ON CONFLICT (name) DO UPDATE SET value = excluded.value",
                params![name, v],
            )?,
            None => self.conn.execute("DELETE FROM notes WHERE name = ?1", [name])?,
        };
        Ok(())
    }

    /// Add to what was used in each hour, and forget the hours before `keep`.
    pub fn add_shares(&self, rows: &[(i64, Entry)], keep: i64) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        for (hour, e) in rows {
            tx.execute(
                "INSERT INTO shares (hour, who, queued, label, cpu, ram, vram) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (hour, who, queued) DO UPDATE SET label = excluded.label,
                   cpu = cpu + excluded.cpu, ram = ram + excluded.ram, vram = vram + excluded.vram",
                params![hour, e.who, e.queued, e.label, e.used.cpu, e.used.ram, e.used.vram],
            )?;
        }
        tx.execute("DELETE FROM shares WHERE hour < ?1", [keep])?;
        Ok(tx.commit()?)
    }

    /// What each agent used from this hour on, oldest first.
    pub fn shares(&self, from: i64) -> Result<Vec<Entry>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT who, label, queued, cpu, ram, vram FROM shares WHERE hour >= ?1 AND ({}) ORDER BY hour",
            of_agents()
        ))?;
        let rows = stmt.query_map([from], |r| {
            Ok(Entry {
                who: r.get(0)?,
                label: r.get(1)?,
                queued: r.get(2)?,
                used: Used { cpu: r.get(3)?, ram: r.get(4)?, vram: r.get(5)? },
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The last `n` days of this host's calendar on which something of an agent's
    /// was counted, oldest first: through the queue, and outside it.
    pub fn shares_by_day(&self, n: u32) -> Result<Vec<(String, Used, Used)>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT date(hour * 3600, 'unixepoch', 'localtime') AS day, {} FROM shares
             WHERE {} GROUP BY day ORDER BY day DESC LIMIT ?1",
            both_sums(""),
            of_agents()
        ))?;
        let rows = stmt.query_map([n], |r| Ok((r.get(0)?, used_at(r, 1)?, used_at(r, 4)?)))?;
        let mut days: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
        days.reverse();
        Ok(days)
    }

    /// What agents used in each hour from this one on, oldest first: through the
    /// queue, and outside it. An hour in which only others were counted has
    /// nothing, and one in which nothing was counted isn't in it.
    pub fn shares_by_hour(&self, from: i64) -> Result<Vec<(i64, Used, Used)>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT hour, {} FROM shares WHERE hour >= ?1 GROUP BY hour ORDER BY hour",
            both_sums(&format!(" AND ({})", of_agents()))
        ))?;
        let rows = stmt.query_map([from], |r| Ok((r.get(0)?, used_at(r, 1)?, used_at(r, 4)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The first hour that was counted and is still kept.
    pub fn first_share(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row("SELECT min(hour) FROM shares", [], |r| r.get(0))?)
    }

    /// `node`: the daemon that runs the session.
    pub fn post(&self, node: &str, session: &str, text: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO letters (node, session, text) VALUES (?1, ?2, ?3)",
            params![node, session, text],
        )?;
        Ok(())
    }

    pub fn letters(&self, node: &str) -> Result<Vec<Letter>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, session, text FROM letters WHERE node = ?1 ORDER BY id")?;
        let rows = stmt.query_map([node], |r| {
            Ok(Letter {
                id: r.get(0)?,
                session: r.get(1)?,
                text: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Returns whether it was there.
    pub fn drop_letter(&self, id: i64) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM letters WHERE id = ?1", [id])? > 0)
    }
}

fn parse(data: &str) -> Result<Job> {
    serde_json::from_str(data).context("reading a job from the journal")
}

#[cfg(test)]
mod tests {
    use super::super::job::{sample, State};
    use super::*;

    #[test]
    fn jobs_survive_reopening_and_numbers_are_never_reused() {
        let dir = std::env::temp_dir().join(format!("asm-journal-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("jobs.sqlite3");
        let (mut a, mut b) = (sample(0, 1), sample(0, 2));
        b.id = "other".into();
        {
            let j = Journal::open(&path).unwrap();
            j.add(&mut a).unwrap();
            j.add(&mut b).unwrap();
            assert_eq!((a.num, b.num), (1, 2));
            b.state = State::Done;
            b.ended_at = Some(5);
            j.save(&b).unwrap();
            j.post("n1", "s1", "hello").unwrap();
            j.post("n2", "s2", "elsewhere").unwrap();
        }
        let j = Journal::open(&path).unwrap();
        assert_eq!(j.active().unwrap(), [a]);
        assert_eq!(j.ended(5).unwrap(), std::slice::from_ref(&b));
        assert_eq!(j.get(2).unwrap(), Some(b));
        assert_eq!(j.get(9).unwrap(), None);
        let l = j.letters("n1").unwrap();
        assert_eq!((l.len(), l[0].text.as_str()), (1, "hello"));
        assert!(j.drop_letter(l[0].id).unwrap());
        assert!(!j.drop_letter(l[0].id).unwrap());
        assert!(j.letters("n1").unwrap().is_empty());
        assert_eq!(j.letters("n2").unwrap().len(), 1);
        let mut c = sample(0, 3);
        c.id = "third".into();
        c.request.name = Some("render".into());
        c.ended_at = Some(9);
        j.add(&mut c).unwrap();
        assert_eq!(c.num, 3);
        let nums = |r: &Request| -> Vec<i64> { j.runs(r, 5).unwrap().iter().map(|x| x.num).collect() };
        assert_eq!(nums(&c.request), [3], "by its name");
        assert_eq!(nums(&sample(0, 1).request), [2], "by its command, and only without a name");
        c.request.cwd = "/elsewhere".into();
        assert_eq!(nums(&c.request), [0; 0], "another place, another job");
        j.set_note("x", Some("1")).unwrap();
        j.set_note("x", Some("2")).unwrap();
        assert_eq!(j.note("x").unwrap().as_deref(), Some("2"));
        j.set_note("x", None).unwrap();
        assert_eq!(j.note("x").unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
