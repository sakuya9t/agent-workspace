//! Best-effort human titles for sessions — the "summary" the session list shows
//! instead of a worktree uuid.
//!
//! No summarizer runs here: each agent's own LLM already names the session, and
//! this module only reads what it wrote. Claude Code appends `ai-title` records
//! to its per-session JSONL (last one wins), Codex keeps an id → `thread_name`
//! index at `~/.codex/session_index.jsonl`, and opencode stores a `title`
//! column in its sqlite db, as does Antigravity in the index beside its
//! transcripts. pi is the exception: it never titles a session
//! itself, and records only the name the *user* gave it (`/name`). When the
//! agent hasn't titled the session (yet), the fallback is its first user prompt. All of these are undocumented internals
//! of the CLIs and can shift between versions, so every reader is best-effort:
//! `None` just means "the UI shows workspace/directory naming instead".
//!
//! Titles are cached, because the session list is fetched continuously and a
//! read means a transcript that can run to tens of MB (and, for Codex, a walk
//! of every rollout on the host). Only the first read of a session is paid
//! inside a request: once an entry is older than [`TITLE_TTL`] the stale title
//! is still answered, and one background thread re-reads it — an agent renames
//! its session as it works, but no list request should wait for that. Ended
//! and archived sessions are kept off this path entirely by the list itself
//! (`agent_title` in `api/mod.rs`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use super::conversation::{agy_user_request, claude_title, pi_title, strip_reminders};
use super::usage::{
    claude_transcript_path, codex_file_id, codex_rollout_path, home_dir, locate_agy_conversation,
    pi_session_path, read_head, TranscriptContext, SLACK_MS,
};

const TITLE_TTL: Duration = Duration::from_secs(30);

/// Longest title we synthesize from a first user prompt.
pub(crate) const TITLE_CHARS: usize = 72;

/// (agent id, cwd, started_at, native conversation id) → when computed + what.
/// Both hits and misses are cached: a session with no transcript would otherwise
/// be re-scanned for on every poll tick. Including the native id makes a newly
/// captured authoritative binding supersede an earlier heuristic cache entry.
type TitleCacheKey = (String, String, i64, Option<String>);
type CachedTitle = (Instant, Option<String>);
static CACHE: Mutex<Option<HashMap<TitleCacheKey, CachedTitle>>> = Mutex::new(None);

/// Title of a Claude Code session: the last `ai-title` record in its own
/// transcript, else its first user prompt.
pub fn claude_session_title(cx: &TranscriptContext) -> Option<String> {
    cached("claude", cx, |cx| {
        let path = claude_transcript_path(cx)?;
        let text = fs::read_to_string(&path).ok()?;
        claude_title(&text).or_else(|| claude_first_prompt(&text))
    })
}

/// Title of a Codex session: the `thread_name` its rollout id maps to in
/// `~/.codex/session_index.jsonl`, else the rollout's first user prompt.
pub fn codex_session_title(cx: &TranscriptContext) -> Option<String> {
    cached("codex", cx, |cx| {
        let path = codex_rollout_path(cx)?;
        let named = codex_file_id(&read_head(&path, 64 * 1024)?).and_then(|id| {
            let index = home_dir()?.join(".codex").join("session_index.jsonl");
            codex_index_title(&fs::read_to_string(index).ok()?, &id)
        });
        named.or_else(|| codex_first_prompt(&fs::read_to_string(&path).ok()?))
    })
}

/// Title of an opencode session, from the `session` table of its sqlite db.
/// Older opencode versions kept per-session JSON files instead; those installs
/// simply get no title.
pub fn opencode_session_title(cx: &TranscriptContext) -> Option<String> {
    cached("opencode", cx, |cx| {
        let conn = Connection::open_with_flags(
            opencode_db_path()?,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        opencode_title_from(
            &conn,
            &cx.cwd.to_string_lossy(),
            cx.started_at_ms - SLACK_MS,
        )
    })
}

/// Title of a pi session: the name the user gave it (`/name`, `--name`), else
/// its first prompt. pi never titles a session itself, so the fallback is the
/// usual case here — unlike Claude and Codex, whose own LLMs name theirs.
pub fn pi_session_title(cx: &TranscriptContext) -> Option<String> {
    cached("pi", cx, |cx| {
        let text = fs::read_to_string(pi_session_path(cx)?).ok()?;
        pi_title(&text).or_else(|| pi_first_prompt(&text))
    })
}

/// Title of an Antigravity session: the name agy's own model gave the
/// conversation (the `title` column of its index), else its first prompt.
pub fn agy_session_title(cx: &TranscriptContext) -> Option<String> {
    cached("agy", cx, |cx| {
        let conv = locate_agy_conversation(cx)?;
        clip_title(&conv.title)
            .or_else(|| agy_first_prompt(&fs::read_to_string(&conv.transcript).ok()?))
    })
}

/// How a plugin reads one session's title. A plain `fn`, not a closure, so a
/// stale entry can be re-read later on the refresh thread from an owned context.
type Compute = fn(&TranscriptContext) -> Option<String>;

/// Cache around a title read. A fresh entry is answered as is; a stale one is
/// answered too, and queued for a re-read in the background; only a session
/// never read before is read here, on the caller's thread. The lock is never
/// held across a read; two racing first reads of one key are harmless.
fn cached(agent: &str, cx: &TranscriptContext, compute: Compute) -> Option<String> {
    let key = (
        agent.to_string(),
        cx.cwd.to_string_lossy().into_owned(),
        cx.started_at_ms,
        cx.native_session_id.clone(),
    );
    let stale = match CACHE.lock() {
        Ok(mut guard) => match guard.get_or_insert_with(HashMap::new).get(&key) {
            Some((at, title)) if at.elapsed() < TITLE_TTL => return title.clone(),
            Some((_, title)) => Some(title.clone()),
            None => None,
        },
        Err(_) => None,
    };
    if let Some(title) = stale {
        refresh_later(key, cx.clone(), compute);
        return title;
    }
    let title = compute(cx);
    store(key, title.clone());
    title
}

fn store(key: TitleCacheKey, title: Option<String>) {
    if let Ok(mut guard) = CACHE.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        // Sessions come and go; drop long-expired entries once the map is big
        // enough to matter (a dropped live one is simply read afresh).
        if map.len() > 256 {
            map.retain(|_, (at, _)| at.elapsed() < TITLE_TTL * 4);
        }
        map.insert(key, (Instant::now(), title));
    }
}

type Refresh = (TitleCacheKey, TranscriptContext, Compute);

/// Keys queued on the refresh thread, so a key is re-read at most once per
/// expiry however many list requests see it stale meanwhile.
static QUEUED: Mutex<Option<HashSet<TitleCacheKey>>> = Mutex::new(None);
static REFRESH: OnceLock<Mutex<mpsc::Sender<Refresh>>> = OnceLock::new();

/// Re-read an expired title on the `asm-title-refresh` thread. One thread, so
/// a dozen live sessions expiring together are read one after another rather
/// than all at once.
fn refresh_later(key: TitleCacheKey, cx: TranscriptContext, compute: Compute) {
    if let Ok(mut q) = QUEUED.lock() {
        if !q.get_or_insert_with(HashSet::new).insert(key.clone()) {
            return; // already queued
        }
    }
    let tx = REFRESH.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Refresh>();
        let _ = std::thread::Builder::new()
            .name("asm-title-refresh".into())
            .spawn(move || {
                for (key, cx, compute) in rx {
                    store(key.clone(), compute(&cx));
                    if let Ok(mut q) = QUEUED.lock() {
                        q.get_or_insert_with(HashSet::new).remove(&key);
                    }
                }
            });
        Mutex::new(tx)
    });
    let sent = tx
        .lock()
        .is_ok_and(|tx| tx.send((key.clone(), cx.clone(), compute)).is_ok());
    if !sent {
        // No refresh thread (it could not be spawned): read it here instead.
        store(key.clone(), compute(&cx));
        if let Ok(mut q) = QUEUED.lock() {
            q.get_or_insert_with(HashSet::new).remove(&key);
        }
    }
}

/// First non-empty line of a prompt, clipped to [`TITLE_CHARS`] on a word
/// boundary — a title cut mid-word reads like a bug.
pub(crate) fn clip_title(text: &str) -> Option<String> {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    if first.chars().count() <= TITLE_CHARS {
        return Some(first.to_string());
    }
    let clipped: String = first.chars().take(TITLE_CHARS).collect();
    let cut = clipped
        .rsplit_once(' ')
        .map(|(head, _)| head)
        .unwrap_or(&clipped);
    Some(format!("{}…", cut.trim_end_matches(['.', ',', ';', ':'])))
}

/// First real user prompt in a Claude transcript, for sessions Claude hasn't
/// titled yet. Skips subagent sidechains, `isMeta` plumbing, and user records
/// that only carry tool results.
fn claude_first_prompt(text: &str) -> Option<String> {
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["type"] != "user" || v["isSidechain"] == true || v["isMeta"] == true {
            continue;
        }
        let prompt = match &v["message"]["content"] {
            Value::String(s) => strip_reminders(s),
            Value::Array(blocks) => match blocks
                .iter()
                .find_map(|b| (b["type"] == "text").then(|| b["text"].as_str()).flatten())
            {
                Some(t) => strip_reminders(t),
                None => continue,
            },
            _ => continue,
        };
        if let Some(t) = clip_title(&prompt) {
            return Some(t);
        }
    }
    None
}

/// First user prompt in a pi session file. `bashExecution` entries (`!cmd`) and
/// tool results are not the user talking, and neither is an extension's
/// `custom` message.
fn pi_first_prompt(text: &str) -> Option<String> {
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["type"] != "message" || v["message"]["role"] != "user" {
            continue;
        }
        let prompt = match &v["message"]["content"] {
            Value::String(s) => s.clone(),
            Value::Array(blocks) => match blocks
                .iter()
                .find_map(|b| (b["type"] == "text").then(|| b["text"].as_str()).flatten())
            {
                Some(t) => t.to_string(),
                None => continue,
            },
            _ => continue,
        };
        if let Some(t) = clip_title(&prompt) {
            return Some(t);
        }
    }
    None
}

/// First thing the user typed in an agy transcript. Only explicit input counts:
/// agy also records implicit user-role steps the harness adds.
fn agy_first_prompt(text: &str) -> Option<String> {
    text.lines()
        .filter(|l| l.contains("USER_INPUT"))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["type"] == "USER_INPUT" && v["source"] == "USER_EXPLICIT")
        .find_map(|v| agy_user_request(v["content"].as_str()?).and_then(|t| clip_title(&t)))
}

/// Codex appends an `{id, thread_name}` record to its index whenever it
/// (re)names a thread, so the last entry for the id wins.
fn codex_index_title(index: &str, id: &str) -> Option<String> {
    let mut name = None;
    for line in index.lines() {
        if !line.contains(id) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["id"] == id {
            if let Some(n) = v["thread_name"].as_str().filter(|n| !n.trim().is_empty()) {
                name = Some(n.to_string());
            }
        }
    }
    name
}

/// First user prompt from a rollout, for sessions missing from the index.
/// Codex wraps harness payloads in tags (`<user_instructions>`,
/// `<environment_context>`); those aren't something the user typed.
fn codex_first_prompt(text: &str) -> Option<String> {
    for line in text.lines() {
        if !line.contains("user_message") && !line.contains("\"role\":\"user\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let prompt = if v["type"] == "event_msg" && v["payload"]["type"] == "user_message" {
            v["payload"]["message"].as_str()
        } else if v["type"] == "response_item"
            && v["payload"]["type"] == "message"
            && v["payload"]["role"] == "user"
        {
            v["payload"]["content"]
                .as_array()
                .and_then(|blocks| {
                    blocks
                        .iter()
                        .find(|block| block["type"] == "input_text")
                })
                .and_then(|block| block["text"].as_str())
        } else {
            None
        };
        if let Some(prompt) = prompt {
            if prompt.trim_start().starts_with('<') {
                continue;
            }
            if let Some(t) = clip_title(prompt) {
                return Some(t);
            }
        }
    }
    None
}

/// opencode's db under its data dir (`$XDG_DATA_HOME` or `~/.local/share`).
fn opencode_db_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".local").join("share")))?;
    let path = base.join("opencode").join("opencode.db");
    path.is_file().then_some(path)
}

/// The newest top-level opencode session created in `cwd` at/after our launch
/// (times in the db are unix ms), mirroring the transcript-matching heuristic
/// the other agents use.
fn opencode_title_from(conn: &Connection, cwd: &str, min_created_ms: i64) -> Option<String> {
    conn.query_row(
        "SELECT title FROM session
         WHERE directory = ?1 AND parent_id IS NULL AND time_created >= ?2
           AND title IS NOT NULL AND trim(title) != ''
         ORDER BY time_updated DESC LIMIT 1",
        rusqlite::params![cwd, min_created_ms],
        |row| row.get(0),
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The list must never wait on a re-read: an expired entry is answered
    /// with what it last said, and the fresh value lands shortly after.
    #[test]
    fn an_expired_title_is_answered_stale_and_refreshed_in_the_background() {
        fn renamed(_: &TranscriptContext) -> Option<String> {
            std::thread::sleep(Duration::from_millis(50)); // a slow transcript
            Some("renamed".into())
        }
        let cx = TranscriptContext {
            cwd: PathBuf::from(format!("/swr-test/{}", uuid::Uuid::new_v4())),
            started_at_ms: 1,
            native_session_id: None,
        };
        let key = ("test".to_string(), cx.cwd.to_string_lossy().into_owned(), 1, None);
        CACHE.lock().unwrap().get_or_insert_with(HashMap::new).insert(
            key,
            (Instant::now() - TITLE_TTL * 2, Some("original".into())),
        );

        let t0 = Instant::now();
        assert_eq!(cached("test", &cx, renamed).as_deref(), Some("original"));
        assert!(t0.elapsed() < Duration::from_millis(50), "answered without the read");

        let deadline = Instant::now() + Duration::from_secs(5);
        while cached("test", &cx, renamed).as_deref() != Some("renamed") {
            assert!(Instant::now() < deadline, "the background re-read never landed");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn clip_title_keeps_short_lines_and_breaks_long_ones_on_a_word() {
        assert_eq!(clip_title("  Fix the bug  ").as_deref(), Some("Fix the bug"));
        assert_eq!(clip_title("\n\nsecond line first\nrest"), Some("second line first".into()));
        let long = "alpha beta gamma ".repeat(10);
        let t = clip_title(&long).unwrap();
        assert!(t.chars().count() <= TITLE_CHARS + 1, "too long: {t}");
        assert!(t.ends_with('…'), "{t}");
        assert!(!t.contains("gam…"), "cut mid-word: {t}");
        assert_eq!(clip_title("   \n  "), None);
    }

    #[test]
    fn claude_first_prompt_skips_plumbing_and_strips_reminders() {
        let text = concat!(
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"meta noise"}}"#,
            "\n",
            r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"subagent"}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"out"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"<system-reminder>x</system-reminder>Fix the login flow"}}"#,
        );
        assert_eq!(claude_first_prompt(text).as_deref(), Some("Fix the login flow"));
        assert_eq!(claude_first_prompt(r#"{"type":"mode","mode":"normal"}"#), None);
    }

    #[test]
    fn codex_session_id_reads_the_meta_record() {
        let head = concat!(
            r#"{"timestamp":"t","type":"session_meta","payload":{"session_id":"abc-123","id":"abc-123","cwd":"/repo"}}"#,
            "\n",
            r#"{"type":"turn_context","payload":{"cwd":"/repo"}}"#,
        );
        assert_eq!(codex_file_id(head).as_deref(), Some("abc-123"));
        assert_eq!(codex_file_id("not json"), None);
    }

    #[test]
    fn codex_index_title_takes_the_last_matching_entry() {
        let index = concat!(
            r#"{"id":"abc-123","thread_name":"First name","updated_at":"t1"}"#,
            "\n",
            r#"{"id":"other","thread_name":"Not ours","updated_at":"t2"}"#,
            "\n",
            r#"{"id":"abc-123","thread_name":"Renamed later","updated_at":"t3"}"#,
        );
        assert_eq!(codex_index_title(index, "abc-123").as_deref(), Some("Renamed later"));
        assert_eq!(codex_index_title(index, "missing"), None);
    }

    #[test]
    fn codex_first_prompt_skips_tagged_harness_payloads() {
        let text = concat!(
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"<environment_context>stuff</environment_context>"}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"Design a button icon."}}"#,
        );
        assert_eq!(codex_first_prompt(text).as_deref(), Some("Design a button icon."));
    }

    #[test]
    fn codex_first_prompt_reads_current_response_items() {
        let text = concat!(
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>noise</environment_context>"}]}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Fix the session title."}]}}"#,
        );
        assert_eq!(
            codex_first_prompt(text).as_deref(),
            Some("Fix the session title.")
        );
    }

    #[test]
    fn opencode_title_matches_directory_and_start_time() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT,
                time_created INTEGER, time_updated INTEGER
            );
            INSERT INTO session VALUES ('old', NULL, '/repo', 'Stale run', 100, 900);
            INSERT INTO session VALUES ('ours', NULL, '/repo', 'Fix the flaky test', 1000, 2000);
            INSERT INTO session VALUES ('child', 'ours', '/repo', 'Subtask', 1100, 2100);
            INSERT INTO session VALUES ('blank', NULL, '/repo', '', 1200, 2200);
            INSERT INTO session VALUES ('elsewhere', NULL, '/other', 'Not ours', 1300, 2300);",
        )
        .unwrap();
        assert_eq!(
            opencode_title_from(&conn, "/repo", 950).as_deref(),
            Some("Fix the flaky test")
        );
        assert_eq!(opencode_title_from(&conn, "/nowhere", 0), None);
        // A schema this query doesn't fit (older opencode) degrades to None.
        let empty = Connection::open_in_memory().unwrap();
        assert_eq!(opencode_title_from(&empty, "/repo", 0), None);
    }

    #[test]
    fn agy_first_prompt_is_the_users_explicit_request() {
        let text = concat!(
            r#"{"step_index":0,"source":"USER_IMPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>harness</USER_REQUEST>"}"#,
            "\n",
            r#"{"step_index":1,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>\nAdd a retry to the uploader\nand log it\n</USER_REQUEST>\n<ADDITIONAL_METADATA>t</ADDITIONAL_METADATA>"}"#,
        );
        assert_eq!(
            agy_first_prompt(text).as_deref(),
            Some("Add a retry to the uploader")
        );
        assert_eq!(agy_first_prompt("not json"), None);
    }
}
