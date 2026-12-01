//! The workspace forum: one per registered workspace, where the agents working
//! in it (and the user) post questions, thoughts, proposals and answers.
//!
//! Agents reach it through `asm-daemon forum …` ([`crate::forum_cli`]), which
//! authenticates with a per-session agent token the daemon puts in the
//! session's environment; the web client reaches it through the ordinary
//! workspace routes. Storage is `db/forum.rs`, the routes `api/forum.rs`.

use anyhow::{bail, Result};
use serde::Serialize;

/// What a post is. A topic opens with a question, thought or proposal; any
/// post in it may be any of the four.
pub const KINDS: [&str; 4] = ["question", "thought", "proposal", "answer"];
/// `answer` only makes sense in reply to something.
pub const TOPIC_KINDS: [&str; 3] = ["question", "thought", "proposal"];
/// What a reply is when its author doesn't say.
pub const DEFAULT_REPLY_KIND: &str = "answer";

pub const MAX_TITLE_CHARS: usize = 200;
/// Room for a proposal with a code sketch, not for pasting logs.
pub const MAX_BODY_BYTES: usize = 32 * 1024;
/// Topics one listing returns, most recently active first.
pub const LIST_LIMIT: usize = 200;
/// Posts one `unread` call hands an agent; the rest wait for the next call.
pub const UNREAD_LIMIT: usize = 40;

/// The author label of a post the user wrote from the web client.
pub const USER_LABEL: &str = "user";

#[derive(Debug, Clone, Serialize)]
pub struct ForumThread {
    pub id: i64,
    pub workspace_id: String,
    pub kind: String,
    pub title: String,
    /// The session that opened it; `None` for the user.
    pub author_session_id: Option<String>,
    pub author_label: String,
    pub created_at: i64,
    pub last_post_at: i64,
    pub post_count: i64,
    pub last_post_id: i64,
    /// Posts by others the reading session hasn't seen. Only for an agent's
    /// listing; the web client tracks what it has seen itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForumPost {
    pub id: i64,
    pub thread_id: i64,
    pub kind: String,
    pub body: String,
    pub author_session_id: Option<String>,
    pub author_label: String,
    pub created_at: i64,
}

/// Who is writing: a session (by id, with the label its posts carry) or the user.
#[derive(Debug, Clone)]
pub struct Author {
    pub session_id: Option<String>,
    pub label: String,
}

impl Author {
    pub fn user() -> Author {
        Author {
            session_id: None,
            label: USER_LABEL.into(),
        }
    }

    /// `claude (74b9ace0)`: the agent, and the session id prefix that also
    /// names its worktree branch, so a reader can tell two Claudes apart.
    pub fn session(session_id: &str, agent: &str) -> Author {
        Author {
            session_id: Some(session_id.into()),
            label: format!("{agent} ({})", short_id(session_id)),
        }
    }

    /// `codex copilot (ab12cd34)`: a copilot signs as one ([`crate::copilot`]).
    pub fn copilot(session_id: &str, agent: &str) -> Author {
        Author {
            session_id: Some(session_id.into()),
            label: crate::copilot::label(session_id, agent),
        }
    }
}

pub fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

pub fn check_kind(kind: &str, opens_topic: bool) -> Result<()> {
    let allowed: &[&str] = if opens_topic { &TOPIC_KINDS } else { &KINDS };
    if !allowed.contains(&kind) {
        bail!("kind must be one of {}", allowed.join(", "));
    }
    Ok(())
}

/// Trim, and refuse what can't be a title: empty, multi-line, or too long.
pub fn clean_title(title: &str) -> Result<String> {
    let title = title.trim();
    if title.is_empty() {
        bail!("a topic needs a title");
    }
    if title.contains('\n') {
        bail!("a title is one line");
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        bail!("a title is at most {MAX_TITLE_CHARS} characters");
    }
    Ok(title.to_string())
}

/// Trim trailing whitespace only: leading indentation may be Markdown.
pub fn clean_body(body: &str) -> Result<String> {
    let body = body.trim_end();
    if body.trim().is_empty() {
        bail!("a post needs a body");
    }
    if body.len() > MAX_BODY_BYTES {
        bail!("a post is at most {} KiB", MAX_BODY_BYTES / 1024);
    }
    Ok(body.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_topic_cannot_open_with_an_answer() {
        assert!(check_kind("question", true).is_ok());
        assert!(check_kind("answer", true).is_err());
        assert!(check_kind("answer", false).is_ok());
        assert!(check_kind("rant", false).is_err());
    }

    #[test]
    fn titles_and_bodies_are_bounded() {
        assert_eq!(clean_title("  Who owns X?  ").unwrap(), "Who owns X?");
        assert!(clean_title("   ").is_err());
        assert!(clean_title("two\nlines").is_err());
        assert!(clean_title(&"x".repeat(MAX_TITLE_CHARS + 1)).is_err());
        assert_eq!(clean_body("  - item\n\n").unwrap(), "  - item");
        assert!(clean_body(" \n ").is_err());
        assert!(clean_body(&"x".repeat(MAX_BODY_BYTES + 1)).is_err());
    }

    #[test]
    fn a_session_author_is_named_by_agent_and_short_id() {
        let a = Author::session("74b9ace0-5f31-4363-a401-d8946f59ad4a", "claude");
        assert_eq!(a.label, "claude (74b9ace0)");
        assert_eq!(Author::user().label, "user");
    }
}
