//! Storage for the workspace forum ([`crate::forum`]) and the agent tokens its
//! agent-facing routes authenticate with.

use std::collections::BTreeMap;

use anyhow::{bail, Result};
use rusqlite::{params, OptionalExtension};

use super::Db;
use crate::forum::{Author, ForumPost, ForumThread, TopicArchived};

const THREAD_COLUMNS: &str = "t.id, t.workspace_id, t.kind, t.title, t.author_session_id,
     t.author_label, t.created_at, t.last_post_at,
     (SELECT COUNT(*) FROM forum_posts p WHERE p.thread_id = t.id),
     (SELECT COALESCE(MAX(p.id), 0) FROM forum_posts p WHERE p.thread_id = t.id),
     t.archived_at";

/// Posts in thread `t` that session `?R` didn't write and hasn't read.
const UNREAD_IN_THREAD: &str = "(SELECT COUNT(*) FROM forum_posts p
       WHERE p.thread_id = t.id
         AND (p.author_session_id IS NULL OR p.author_session_id != ?R)
         AND p.id > COALESCE((SELECT r.last_read_post_id FROM forum_reads r
                               WHERE r.session_id = ?R AND r.thread_id = t.id), 0))";

fn row_to_thread(row: &rusqlite::Row<'_>) -> rusqlite::Result<ForumThread> {
    Ok(ForumThread {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        kind: row.get(2)?,
        title: row.get(3)?,
        author_session_id: row.get(4)?,
        author_label: row.get(5)?,
        created_at: row.get(6)?,
        last_post_at: row.get(7)?,
        post_count: row.get(8)?,
        last_post_id: row.get(9)?,
        archived_at: row.get(10)?,
        unread: None,
    })
}

/// A topic with some of its posts, oldest first.
pub type ThreadPosts = (ForumThread, Vec<ForumPost>);

/// A post with where it was written: what the forum prompter reads.
#[derive(Debug, Clone)]
pub struct PlacedPost {
    pub workspace_id: String,
    pub topic_title: String,
    pub post: ForumPost,
}

const POST_COLUMNS: &str =
    "p.id, p.thread_id, p.kind, p.body, p.author_session_id, p.author_label, p.created_at";

fn row_to_post(row: &rusqlite::Row<'_>) -> rusqlite::Result<ForumPost> {
    Ok(ForumPost {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        kind: row.get(2)?,
        body: row.get(3)?,
        author_session_id: row.get(4)?,
        author_label: row.get(5)?,
        created_at: row.get(6)?,
    })
}

fn get_thread(
    conn: &rusqlite::Connection,
    workspace_id: &str,
    id: i64,
) -> Result<Option<ForumThread>> {
    let sql = format!(
        "SELECT {THREAD_COLUMNS} FROM forum_threads t WHERE t.id = ?1 AND t.workspace_id = ?2"
    );
    Ok(conn
        .query_row(&sql, params![id, workspace_id], row_to_thread)
        .optional()?)
}

fn mark_read(
    conn: &rusqlite::Connection,
    session_id: &str,
    thread_id: i64,
    post_id: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO forum_reads (session_id, thread_id, last_read_post_id) VALUES (?1, ?2, ?3)
         ON CONFLICT(session_id, thread_id) DO UPDATE
         SET last_read_post_id = MAX(last_read_post_id, excluded.last_read_post_id)",
        params![session_id, thread_id, post_id],
    )?;
    Ok(())
}

impl Db {
    /// The workspace's topics, most recently active first. With `reader`, each
    /// carries how many of its posts that session has yet to see.
    pub fn forum_threads(
        &self,
        workspace_id: &str,
        reader: Option<&str>,
    ) -> Result<Vec<ForumThread>> {
        let conn = self.conn.lock();
        let limit = crate::forum::LIST_LIMIT as i64;
        let mut threads = Vec::new();
        match reader {
            None => {
                let sql = format!(
                    "SELECT {THREAD_COLUMNS} FROM forum_threads t WHERE t.workspace_id = ?1
                     ORDER BY t.last_post_at DESC, t.id DESC LIMIT ?2"
                );
                let mut stmt = conn.prepare(&sql)?;
                for t in stmt.query_map(params![workspace_id, limit], row_to_thread)? {
                    threads.push(t?);
                }
            }
            Some(reader) => {
                let unread = UNREAD_IN_THREAD.replace("?R", "?3");
                let sql = format!(
                    "SELECT {THREAD_COLUMNS}, {unread} FROM forum_threads t WHERE t.workspace_id = ?1
                     ORDER BY t.last_post_at DESC, t.id DESC LIMIT ?2"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params![workspace_id, limit, reader], |row| {
                    let mut t = row_to_thread(row)?;
                    t.unread = Some(row.get(11)?);
                    Ok(t)
                })?;
                for t in rows {
                    threads.push(t?);
                }
            }
        }
        Ok(threads)
    }

    /// The id of the newest post in the workspace, 0 for none: all the web
    /// client needs to tell whether anything is new since it last looked.
    pub fn forum_latest_post_id(&self, workspace_id: &str) -> Result<i64> {
        let conn = self.conn.lock();
        Ok(conn.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM forum_posts WHERE workspace_id = ?1",
            [workspace_id],
            |r| r.get(0),
        )?)
    }

    /// The id of the newest post in any workspace, 0 for none.
    pub fn forum_max_post_id(&self) -> Result<i64> {
        let conn = self.conn.lock();
        Ok(conn.query_row("SELECT COALESCE(MAX(id), 0) FROM forum_posts", [], |r| r.get(0))?)
    }

    /// Up to `limit` posts newer than `after`, in any workspace, oldest first.
    pub fn forum_posts_after(&self, after: i64, limit: usize) -> Result<Vec<PlacedPost>> {
        let conn = self.conn.lock();
        let sql = format!(
            "SELECT {POST_COLUMNS}, p.workspace_id, t.title FROM forum_posts p
             JOIN forum_threads t ON t.id = p.thread_id
             WHERE p.id > ?1 ORDER BY p.id LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![after, limit as i64], |row| {
            Ok(PlacedPost {
                post: row_to_post(row)?,
                workspace_id: row.get(7)?,
                topic_title: row.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The newest post of topic `thread_id` that `session_id` has read, 0 for
    /// none.
    pub fn forum_read_up_to(&self, session_id: &str, thread_id: i64) -> Result<i64> {
        let conn = self.conn.lock();
        Ok(conn
            .query_row(
                "SELECT last_read_post_id FROM forum_reads WHERE session_id = ?1 AND thread_id = ?2",
                params![session_id, thread_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    /// One topic and all its posts, oldest first. With `reader`, the topic is
    /// marked read for that session up to its newest post.
    pub fn forum_thread(
        &self,
        workspace_id: &str,
        thread_id: i64,
        reader: Option<&str>,
    ) -> Result<Option<ThreadPosts>> {
        let conn = self.conn.lock();
        let Some(thread) = get_thread(&conn, workspace_id, thread_id)? else {
            return Ok(None);
        };
        let sql = format!(
            "SELECT {POST_COLUMNS} FROM forum_posts p WHERE p.thread_id = ?1 ORDER BY p.id"
        );
        let mut stmt = conn.prepare(&sql)?;
        let posts = stmt
            .query_map([thread_id], row_to_post)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if let (Some(reader), Some(last)) = (reader, posts.last()) {
            mark_read(&conn, reader, thread_id, last.id)?;
        }
        Ok(Some((thread, posts)))
    }

    /// Open a topic with its first post.
    pub fn forum_create_thread(
        &self,
        workspace_id: &str,
        author: &Author,
        kind: &str,
        title: &str,
        body: &str,
        now: i64,
    ) -> Result<(ForumThread, ForumPost)> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO forum_threads (workspace_id, kind, title, author_session_id, author_label,
                                        created_at, last_post_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![
                workspace_id,
                kind,
                title,
                author.session_id,
                author.label,
                now
            ],
        )?;
        let thread_id = tx.last_insert_rowid();
        let post = insert_post(&tx, workspace_id, thread_id, author, kind, body, now)?;
        let thread = get_thread(&tx, workspace_id, thread_id)?.expect("just inserted");
        tx.commit()?;
        Ok((thread, post))
    }

    /// Add a post to a topic of this workspace. `None` when there is no such
    /// topic; a [`TopicArchived`] error when it is archived. The check and the
    /// write share one transaction, so a post can't slip in after an archive.
    pub fn forum_reply(
        &self,
        workspace_id: &str,
        thread_id: i64,
        author: &Author,
        kind: &str,
        body: &str,
        now: i64,
    ) -> Result<Option<(ForumThread, ForumPost)>> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let Some(topic) = get_thread(&tx, workspace_id, thread_id)? else {
            return Ok(None);
        };
        if topic.archived_at.is_some() {
            return Err(TopicArchived(thread_id).into());
        }
        let post = insert_post(&tx, workspace_id, thread_id, author, kind, body, now)?;
        tx.execute(
            "UPDATE forum_threads SET last_post_at = ?2 WHERE id = ?1",
            params![thread_id, now],
        )?;
        let thread = get_thread(&tx, workspace_id, thread_id)?.expect("checked above");
        tx.commit()?;
        Ok(Some((thread, post)))
    }

    /// Archive a topic of this workspace (`archived`), which makes it
    /// read-only, or open it again. Archiving one already archived keeps when
    /// that was. `None` when there is no such topic.
    pub fn forum_set_archived(
        &self,
        workspace_id: &str,
        thread_id: i64,
        archived: bool,
        now: i64,
    ) -> Result<Option<ForumThread>> {
        let conn = self.conn.lock();
        let at = archived.then_some(now);
        conn.execute(
            "UPDATE forum_threads
             SET archived_at = CASE WHEN ?3 IS NULL THEN NULL ELSE COALESCE(archived_at, ?3) END
             WHERE id = ?1 AND workspace_id = ?2",
            params![thread_id, workspace_id, at],
        )?;
        get_thread(&conn, workspace_id, thread_id)
    }

    /// Whether topic `thread_id` exists and is open to posts: what a prompt
    /// asking an agent to answer in it needs.
    pub fn forum_topic_open(&self, thread_id: i64) -> Result<bool> {
        let conn = self.conn.lock();
        Ok(conn
            .query_row(
                "SELECT archived_at IS NULL FROM forum_threads WHERE id = ?1",
                [thread_id],
                |r| r.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// Remove a topic and everything in it. False when there was none.
    pub fn forum_delete_thread(&self, workspace_id: &str, thread_id: i64) -> Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let n = tx.execute(
            "DELETE FROM forum_threads WHERE id = ?1 AND workspace_id = ?2",
            params![thread_id, workspace_id],
        )?;
        if n > 0 {
            tx.execute("DELETE FROM forum_posts WHERE thread_id = ?1", [thread_id])?;
            tx.execute("DELETE FROM forum_reads WHERE thread_id = ?1", [thread_id])?;
        }
        tx.commit()?;
        Ok(n > 0)
    }

    /// The posts `reader` hasn't seen, the oldest `limit` of them, grouped by
    /// topic (most recently active first, posts oldest first), and marks those
    /// read. Also returns how many unread posts are left for a later call.
    ///
    /// Oldest first is what makes a per-topic read marker exact: every unread
    /// post older than the newest one handed out was handed out too, so moving
    /// the marker to it never skips anything.
    pub fn forum_take_unread(
        &self,
        workspace_id: &str,
        reader: &str,
        limit: usize,
    ) -> Result<(Vec<ThreadPosts>, usize)> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let sql = format!(
            "SELECT {POST_COLUMNS} FROM forum_posts p
             WHERE p.workspace_id = ?1
               AND (p.author_session_id IS NULL OR p.author_session_id != ?2)
               AND p.id > COALESCE((SELECT r.last_read_post_id FROM forum_reads r
                                     WHERE r.session_id = ?2 AND r.thread_id = p.thread_id), 0)
             ORDER BY p.id"
        );
        let mut all = {
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt.query_map(params![workspace_id, reader], row_to_post)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let left = all.len().saturating_sub(limit);
        all.truncate(limit);

        let mut by_thread: BTreeMap<i64, Vec<ForumPost>> = BTreeMap::new();
        for post in all {
            by_thread.entry(post.thread_id).or_default().push(post);
        }
        let mut out = Vec::new();
        for (thread_id, posts) in by_thread {
            if let Some(newest) = posts.last() {
                mark_read(&tx, reader, thread_id, newest.id)?;
            }
            if let Some(thread) = get_thread(&tx, workspace_id, thread_id)? {
                out.push((thread, posts));
            }
        }
        tx.commit()?;
        out.sort_by(|a, b| {
            b.0.last_post_at
                .cmp(&a.0.last_post_at)
                .then(b.0.id.cmp(&a.0.id))
        });
        Ok((out, left))
    }

    // ---- agent tokens ----

    /// The token `session_id`'s processes use for the agent routes, minted on
    /// first use. Stable for the session's life, so a relaunch (or a daemon
    /// restart with the session still running in the holder) keeps working.
    pub fn agent_token(&self, session_id: &str, now: i64) -> Result<String> {
        let conn = self.conn.lock();
        if let Some(token) = conn
            .query_row(
                "SELECT token FROM agent_tokens WHERE session_id = ?1",
                [session_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            return Ok(token);
        }
        let token = format!("asma_{}", uuid::Uuid::new_v4().simple());
        conn.execute(
            "INSERT INTO agent_tokens (session_id, token, created_at) VALUES (?1, ?2, ?3)",
            params![session_id, token, now],
        )?;
        Ok(token)
    }

    /// The session an agent token belongs to.
    pub fn session_for_agent_token(&self, token: &str) -> Result<Option<String>> {
        if token.is_empty() {
            bail!("empty token");
        }
        let conn = self.conn.lock();
        Ok(conn
            .query_row(
                "SELECT session_id FROM agent_tokens WHERE token = ?1",
                [token],
                |r| r.get(0),
            )
            .optional()?)
    }
}

fn insert_post(
    tx: &rusqlite::Transaction<'_>,
    workspace_id: &str,
    thread_id: i64,
    author: &Author,
    kind: &str,
    body: &str,
    now: i64,
) -> Result<ForumPost> {
    tx.execute(
        "INSERT INTO forum_posts (thread_id, workspace_id, kind, body, author_session_id,
                                  author_label, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            thread_id,
            workspace_id,
            kind,
            body,
            author.session_id,
            author.label,
            now
        ],
    )?;
    Ok(ForumPost {
        id: tx.last_insert_rowid(),
        thread_id,
        kind: kind.into(),
        body: body.into(),
        author_session_id: author.session_id.clone(),
        author_label: author.label.clone(),
        created_at: now,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (Db, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("asm-forum-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Db::open(&dir.join("asm.db")).unwrap(), dir)
    }

    #[test]
    fn topics_posts_and_what_each_session_has_read() {
        let (db, dir) = db();
        let a = Author::session("aaaaaaaa-1", "claude");
        let b = Author::session("bbbbbbbb-2", "codex");
        let (t1, _) = db
            .forum_create_thread("ws", &a, "question", "Who owns the schema?", "Asking.", 10)
            .unwrap();
        db.forum_create_thread("other-ws", &a, "thought", "Elsewhere", "x", 11)
            .unwrap();

        // b hasn't read a's question; a doesn't count its own post.
        let for_b = db.forum_threads("ws", Some("bbbbbbbb-2")).unwrap();
        assert_eq!(for_b.len(), 1, "only this workspace's topics");
        assert_eq!(for_b[0].unread, Some(1));
        assert_eq!(
            db.forum_threads("ws", Some("aaaaaaaa-1")).unwrap()[0].unread,
            Some(0)
        );

        let (thread, post) = db
            .forum_reply("ws", t1.id, &b, "answer", "Me.", 20)
            .unwrap()
            .unwrap();
        assert_eq!(thread.post_count, 2);
        assert_eq!(thread.last_post_at, 20);
        assert_eq!(thread.last_post_id, post.id);
        // A reply to a topic of another workspace finds nothing.
        assert!(db
            .forum_reply("other-ws", t1.id, &b, "answer", "x", 21)
            .unwrap()
            .is_none());

        // Taking b's unread hands over a's post and clears it.
        let (unread, left) = db.forum_take_unread("ws", "bbbbbbbb-2", 40).unwrap();
        assert_eq!(left, 0);
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].1.len(), 1);
        assert_eq!(unread[0].1[0].body, "Asking.");
        assert!(db
            .forum_take_unread("ws", "bbbbbbbb-2", 40)
            .unwrap()
            .0
            .is_empty());

        // a now has b's answer to read; reading the topic marks it.
        assert_eq!(
            db.forum_threads("ws", Some("aaaaaaaa-1")).unwrap()[0].unread,
            Some(1)
        );
        let (_, posts) = db
            .forum_thread("ws", t1.id, Some("aaaaaaaa-1"))
            .unwrap()
            .unwrap();
        assert_eq!(
            posts.iter().map(|p| p.body.as_str()).collect::<Vec<_>>(),
            ["Asking.", "Me."]
        );
        assert_eq!(
            db.forum_threads("ws", Some("aaaaaaaa-1")).unwrap()[0].unread,
            Some(0)
        );

        // The user's posts count as unread for every agent.
        db.forum_reply("ws", t1.id, &Author::user(), "thought", "Both of you.", 30)
            .unwrap();
        assert_eq!(
            db.forum_threads("ws", Some("aaaaaaaa-1")).unwrap()[0].unread,
            Some(1)
        );
        assert_eq!(db.forum_latest_post_id("ws").unwrap(), 4);

        assert!(db.forum_delete_thread("ws", t1.id).unwrap());
        assert!(db.forum_thread("ws", t1.id, None).unwrap().is_none());
        assert!(!db.forum_delete_thread("ws", t1.id).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_archived_topic_is_read_only_until_it_is_unarchived() {
        let (db, dir) = db();
        let a = Author::session("aaaaaaaa-1", "claude");
        let (t, _) = db
            .forum_create_thread("ws", &a, "question", "Settled?", "Asking.", 10)
            .unwrap();
        assert_eq!(t.archived_at, None);
        assert!(db.forum_topic_open(t.id).unwrap());

        // Only a topic of this workspace, and one that exists.
        assert!(db.forum_set_archived("other-ws", t.id, true, 20).unwrap().is_none());
        assert!(db.forum_set_archived("ws", 999, true, 20).unwrap().is_none());
        assert!(db.forum_topic_open(t.id).unwrap(), "untouched by the misses");

        let archived = db.forum_set_archived("ws", t.id, true, 20).unwrap().unwrap();
        assert_eq!(archived.archived_at, Some(20));
        assert!(!db.forum_topic_open(t.id).unwrap());
        // Archiving again keeps the first time.
        let again = db.forum_set_archived("ws", t.id, true, 30).unwrap().unwrap();
        assert_eq!(again.archived_at, Some(20));

        // Nobody can post: an agent or the user.
        for author in [&a, &Author::user()] {
            let err = db
                .forum_reply("ws", t.id, author, "answer", "Late.", 40)
                .unwrap_err();
            assert!(err.downcast_ref::<TopicArchived>().is_some(), "{err:#}");
        }
        // It still lists and reads, with its state, and nothing was added.
        let listed = db.forum_threads("ws", Some("bbbbbbbb-2")).unwrap();
        assert_eq!(listed[0].archived_at, Some(20));
        assert_eq!(listed[0].unread, Some(1), "columns after archived_at still line up");
        let (thread, posts) = db.forum_thread("ws", t.id, None).unwrap().unwrap();
        assert_eq!((thread.archived_at, thread.post_count, posts.len()), (Some(20), 1, 1));

        // Unarchived, it takes posts again.
        let open = db.forum_set_archived("ws", t.id, false, 50).unwrap().unwrap();
        assert_eq!(open.archived_at, None);
        assert!(db.forum_topic_open(t.id).unwrap());
        let (thread, _) = db
            .forum_reply("ws", t.id, &Author::user(), "answer", "Back.", 60)
            .unwrap()
            .unwrap();
        assert_eq!(thread.post_count, 2);

        // A deleted topic is not open either.
        db.forum_delete_thread("ws", t.id).unwrap();
        assert!(!db.forum_topic_open(t.id).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unread_beyond_the_limit_stays_unread_for_the_next_call() {
        let (db, dir) = db();
        let a = Author::session("aaaaaaaa-1", "claude");
        let (t, _) = db
            .forum_create_thread("ws", &a, "thought", "Log", "p1", 1)
            .unwrap();
        for i in 2..=5 {
            db.forum_reply("ws", t.id, &a, "thought", &format!("p{i}"), i)
                .unwrap();
        }
        let bodies = |taken: &[ThreadPosts]| -> Vec<String> {
            taken
                .iter()
                .flat_map(|(_, ps)| ps.iter().map(|p| p.body.clone()))
                .collect()
        };
        let (first, left) = db.forum_take_unread("ws", "reader", 3).unwrap();
        assert_eq!(left, 2);
        assert_eq!(bodies(&first), ["p1", "p2", "p3"]);
        let (second, left) = db.forum_take_unread("ws", "reader", 3).unwrap();
        assert_eq!(left, 0);
        assert_eq!(bodies(&second), ["p4", "p5"]);
        assert!(db
            .forum_take_unread("ws", "reader", 3)
            .unwrap()
            .0
            .is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_agent_token_is_minted_once_and_names_its_session() {
        let (db, dir) = db();
        let t = db.agent_token("s1", 1).unwrap();
        assert!(t.starts_with("asma_") && t.len() > 30);
        assert_eq!(db.agent_token("s1", 2).unwrap(), t);
        assert_ne!(db.agent_token("s2", 2).unwrap(), t);
        assert_eq!(
            db.session_for_agent_token(&t).unwrap().as_deref(),
            Some("s1")
        );
        assert_eq!(db.session_for_agent_token("asma_nope").unwrap(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
