//! Best-effort per-session usage reporting.
//!
//! Agents like Claude Code and Codex persist their own per-session transcripts
//! on the host (the same data their `/status` / `/usage` commands surface). The
//! daemon runs on that host, so it can read those files directly and normalize
//! them into [`AgentUsage`] for the client — no TUI scraping, no API proxy.
//!
//! The mapping from an asm session to the agent's own session file is a
//! heuristic (newest transcript under the matching location, written at/after
//! the session started), so callers should treat the result as best-effort.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use super::provider_usage::{self, AccountBalance, AccountUsage};

/// Allow the agent's file mtime to predate our recorded start by this much
/// (clock skew / launch lag) before we consider it too stale to be ours.
pub(crate) const SLACK_MS: i64 = 120_000;

/// Inputs a plugin needs to locate its on-disk session transcript. Shared with
/// [`super::conversation`], which renders the same file as Markdown.
#[derive(Clone)]
pub struct TranscriptContext {
    /// Working directory the session was launched in.
    pub cwd: PathBuf,
    /// Session `created_at` in unix milliseconds.
    pub started_at_ms: i64,
    /// The agent's own persisted conversation id, once the session monitor has
    /// captured it. This is the authoritative transcript binding: cwd/time are
    /// only a launch-time heuristic and stop being unique when several sessions
    /// use the same workspace.
    pub native_session_id: Option<String>,
}

/// Normalized usage snapshot for one session, shaped for the client.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AgentUsage {
    /// Whether usage data was actually found.
    pub available: bool,
    /// Where the numbers came from (transcript path), for the UI + debugging.
    pub source: Option<String>,
    /// Model id as recorded by the agent.
    pub model: Option<String>,
    /// Context-window occupancy for the most recent turn (tokens).
    pub context_tokens: Option<u64>,
    /// Session context budget (reported by Codex, estimated for Claude).
    pub context_window: Option<u64>,
    /// Model maximum from local metadata, distinct from the session budget.
    pub model_max_context_window: Option<u64>,
    /// Cumulative fresh (non-cached) input tokens for the session.
    pub input_tokens: Option<u64>,
    /// Cumulative cached / cache-read input tokens for the session.
    pub cached_input_tokens: Option<u64>,
    /// Cumulative output tokens for the session.
    pub output_tokens: Option<u64>,
    /// Cumulative reasoning output tokens (Codex reports these separately).
    pub reasoning_tokens: Option<u64>,
    /// Cumulative total tokens for the session.
    pub total_tokens: Option<u64>,
    /// Account-wide subscription rate-limit windows (Codex rollouts, Claude OAuth, agy CLI,
    /// or the model provider a pi session uses).
    pub rate_limits: Vec<RateLimitWindow>,
    /// Money left on the account, for a provider that bills by balance (pi only).
    pub balances: Vec<AccountBalance>,
    /// Whose account `rate_limits` and `balances` describe, for an agent that
    /// fronts more than one provider.
    pub provider: Option<String>,
    /// ISO timestamp of the reading we parsed.
    pub updated_at: Option<String>,
    /// Human note about method / caveats.
    pub note: Option<String>,
}

/// One rate-limit window as reported by the agent.
#[derive(Debug, Clone, Serialize)]
pub struct RateLimitWindow {
    /// Human label, e.g. "5-hour" or "weekly".
    pub label: String,
    pub used_percent: f64,
    pub window_minutes: Option<u64>,
    /// Unix seconds at which the window resets.
    pub resets_at: Option<i64>,
}

// ---------- Claude Code ----------

/// Usage for a Claude Code session: per-session tokens from the on-disk
/// transcript, plus account-wide 5-hour/weekly rate-limit windows from the
/// OAuth usage endpoint (the same data `/usage` shows). Rate limits are still
/// returned when the transcript is missing, so a session whose agent hasn't
/// written one yet isn't a blank modal.
pub fn claude_usage(cx: &TranscriptContext) -> Option<AgentUsage> {
    let limits = claude_rate_limits();
    match claude_transcript_usage(cx) {
        Some(mut u) => {
            if !limits.is_empty() {
                u.note = Some(format!(
                    "{} Rate limits are account-wide.",
                    u.note.unwrap_or_default()
                ));
            }
            u.rate_limits = limits;
            Some(u)
        }
        None if !limits.is_empty() => Some(AgentUsage {
            available: true,
            rate_limits: limits,
            note: Some(
                "No transcript found for this session yet; showing account-wide Claude rate \
                 limits only."
                    .into(),
            ),
            ..Default::default()
        }),
        None => None,
    }
}

/// The Claude Code session file this asm session most likely owns:
/// `~/.claude/projects/<encoded cwd>/<uuid>.jsonl`. Subagent transcripts sit in
/// a nested `<uuid>/subagents/` directory, and the scan here is flat, so it
/// always lands on a main-thread file.
pub fn claude_transcript_path(cx: &TranscriptContext) -> Option<PathBuf> {
    let dir = home_dir()?
        .join(".claude")
        .join("projects")
        .join(encode_claude_dir(&cx.cwd));
    if !dir.is_dir() {
        return None;
    }
    newest_jsonl_in(&dir, cx.started_at_ms - SLACK_MS)
}

/// Read per-session token usage from `~/.claude/projects/<cwd>/*.jsonl`.
fn claude_transcript_usage(cx: &TranscriptContext) -> Option<AgentUsage> {
    let file = claude_transcript_path(cx)?;
    let text = fs::read_to_string(&file).ok()?;
    let mut u = parse_claude_text(&text)?;
    u.source = Some(format!("Claude transcript {}", file.display()));
    Some(u)
}

/// Claude encodes a project directory by replacing path punctuation with `-`.
fn encode_claude_dir(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| match c {
            '/' | '\\' | '.' | ':' => '-',
            other => other,
        })
        .collect()
}

fn parse_claude_text(text: &str) -> Option<AgentUsage> {
    let mut u = AgentUsage::default();
    let (mut in_sum, mut cr_sum, mut out_sum) = (0u64, 0u64, 0u64);
    let (mut last_in, mut last_cr, mut last_cc) = (0u64, 0u64, 0u64);
    // Largest single-turn prompt we see, used to sanity-check the window below.
    let mut peak_ctx = 0u64;
    let mut found = false;

    for line in text.lines() {
        if !line.contains("\"usage\"") {
            continue;
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let usage = &v["message"]["usage"];
        if !usage.is_object() {
            continue;
        }
        let ii = usage["input_tokens"].as_u64().unwrap_or(0);
        let cr = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
        let cc = usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        let oo = usage["output_tokens"].as_u64().unwrap_or(0);
        in_sum += ii;
        cr_sum += cr;
        out_sum += oo;
        last_in = ii;
        last_cr = cr;
        last_cc = cc;
        // Switching model mid-session (via `/model`) hands the rest of the
        // transcript a different — possibly smaller — window, and Claude compacts
        // context to fit it. Reset the peak on a switch so the window check below
        // only weighs prompts the *current* model actually held; otherwise an
        // 800k Opus run would wrongly inflate a Haiku turn's window to 1M.
        if let Some(m) = v["message"]["model"].as_str() {
            if !m.is_empty() && m != "<synthetic>" && u.model.as_deref() != Some(m) {
                u.model = Some(m.to_string());
                peak_ctx = 0;
            }
        }
        peak_ctx = peak_ctx.max(ii + cr + cc);
        if let Some(ts) = v["timestamp"].as_str() {
            u.updated_at = Some(ts.to_string());
        }
        found = true;
    }

    if !found {
        return None;
    }
    u.available = true;
    u.context_tokens = Some(last_in + last_cr + last_cc);
    u.context_window = u
        .model
        .as_deref()
        .map(|m| claude_context_window(m, peak_ctx));
    u.input_tokens = Some(in_sum);
    u.cached_input_tokens = Some(cr_sum);
    u.output_tokens = Some(out_sum);
    // Deliberately no summed `total`: cumulative cache-reads dwarf everything and
    // a naive sum is misleading. These per-category cumulatives match `/cost`.
    u.note = Some(
        "Cumulative tokens read from the on-disk Claude transcript (matches /cost); the context \
         window is an estimate for the model."
            .into(),
    );
    Some(u)
}

/// Best-effort context window for a Claude session. The transcript records
/// neither the window nor the `[1m]` suffix Claude Code uses for the extended
/// variant, so we estimate from the model id: a 1M window is standard from
/// Claude 4.6 on, and only the models before it are 200k. An id we can't read a
/// version from counts as 1M, which is also what Claude Code assumes. Keep it
/// this way round: the 200k models are a closed set, while a list of the 1M ones
/// is wrong again at every release. `peak_ctx` is the largest prompt we actually
/// observed: a 200k model can never exceed its window, so a peak above 200k is
/// proof of a larger one, such as a 1M-toggled Sonnet 4.5 whose tag was stripped.
fn claude_context_window(model: &str, peak_ctx: u64) -> u64 {
    let m = model.to_lowercase();
    let is_200k = !m.contains("[1m]") && claude_version(&m).is_some_and(|v| v < (4, 6));
    if is_200k && peak_ctx <= 200_000 {
        200_000
    } else {
        1_000_000
    }
}

/// `(major, minor)` from a lowercase Claude model id, in either word order and
/// with whatever a provider puts around it: `claude-opus-4-8`,
/// `claude-3-5-sonnet-20241022`, `us.anthropic.claude-sonnet-4-20250514-v1:0`.
/// `None` when the id isn't a Claude one or names no version.
fn claude_version(model: &str) -> Option<(u32, u32)> {
    let (_, name) = model.split_once("claude")?;
    // A snapshot date is a number too, but far longer than a version part.
    let number = |part: &str| part.parse::<u32>().ok().filter(|_| part.len() <= 2);
    let mut parts = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .skip_while(|part| number(part).is_none());
    let major = number(parts.next()?)?;
    Some((major, parts.next().and_then(number).unwrap_or(0)))
}

// ---------- Claude rate limits (account-wide) ----------

/// The OAuth usage endpoint behind Claude Code's `/usage` command. The
/// transcript never records rate-limit windows, so this is the only source.
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// The endpoint is account-wide, so one short-lived reading serves every
/// session and 5s UI poll tick without hammering the API.
const CLAUDE_RL_CACHE_TTL: Duration = Duration::from_secs(30);

static CLAUDE_RL_CACHE: Mutex<Option<(Instant, Vec<RateLimitWindow>)>> = Mutex::new(None);

/// Account-wide 5-hour/weekly windows for the Claude subscription, fetched
/// with the CLI's own on-disk OAuth token. Best-effort: empty when there are
/// no credentials (API-key auth, macOS keychain), the token is expired, or the
/// endpoint is unreachable — misses are cached too.
fn claude_rate_limits() -> Vec<RateLimitWindow> {
    if let Ok(guard) = CLAUDE_RL_CACHE.lock() {
        if let Some((at, cached)) = guard.as_ref() {
            if at.elapsed() < CLAUDE_RL_CACHE_TTL {
                return cached.clone();
            }
        }
    }
    let fetched = fetch_claude_rate_limits().unwrap_or_default();
    if let Ok(mut guard) = CLAUDE_RL_CACHE.lock() {
        *guard = Some((Instant::now(), fetched.clone()));
    }
    fetched
}

fn fetch_claude_rate_limits() -> Option<Vec<RateLimitWindow>> {
    let creds_path = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(|d| PathBuf::from(d).join(".credentials.json"))
        .or_else(|| home_dir().map(|h| h.join(".claude").join(".credentials.json")))?;
    let creds: Value = serde_json::from_str(&fs::read_to_string(creds_path).ok()?).ok()?;
    let oauth = &creds["claudeAiOauth"];
    let token = oauth["accessToken"].as_str()?;
    if token.is_empty() {
        return None;
    }
    // An expired access token would only earn us a 401; the CLI refreshes it
    // on its own, so just wait for the next cache miss.
    if let Some(exp_ms) = oauth["expiresAt"].as_i64() {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis() as i64;
        if exp_ms <= now_ms {
            return None;
        }
    }
    let body: Value = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(4))
        .build()
        .get(CLAUDE_USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("anthropic-beta", "oauth-2025-04-20")
        .call()
        .ok()?
        .into_json()
        .ok()?;
    Some(parse_claude_rate_limits(&body))
}

/// Map the OAuth usage payload to normalized rows. Newer payloads carry a
/// `limits` array that includes model-scoped weekly windows (what `/usage`
/// renders); prefer it, falling back to the older `five_hour`/`seven_day`
/// top-level objects. Windows the account doesn't have come back null.
pub(super) fn parse_claude_rate_limits(v: &Value) -> Vec<RateLimitWindow> {
    fn reset_secs(w: &Value) -> Option<i64> {
        w["resets_at"]
            .as_i64()
            .or_else(|| w["resets_at"].as_str().and_then(iso8601_to_unix_secs))
    }

    let mut out = Vec::new();
    for l in v["limits"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        let Some(pct) = l["percent"].as_f64() else {
            continue;
        };
        let (label, minutes) = match l["kind"].as_str() {
            Some("session") => ("5-hour".to_string(), 300),
            Some("weekly_all") => ("weekly".to_string(), 10_080),
            Some("weekly_scoped") => {
                let model = l["scope"]["model"]["display_name"]
                    .as_str()
                    .unwrap_or("scoped");
                (format!("weekly ({model})"), 10_080)
            }
            _ => continue,
        };
        out.push(RateLimitWindow {
            label,
            used_percent: pct,
            window_minutes: Some(minutes),
            resets_at: reset_secs(l),
        });
    }
    if !out.is_empty() {
        return out;
    }

    const WINDOWS: &[(&str, &str, u64)] = &[
        ("five_hour", "5-hour", 300),
        ("seven_day", "weekly", 10_080),
        ("seven_day_opus", "weekly (Opus)", 10_080),
        ("seven_day_sonnet", "weekly (Sonnet)", 10_080),
    ];
    for (key, label, minutes) in WINDOWS {
        let w = &v[*key];
        let Some(pct) = w["utilization"].as_f64() else {
            continue;
        };
        out.push(RateLimitWindow {
            label: (*label).to_string(),
            used_percent: pct,
            window_minutes: Some(*minutes),
            resets_at: reset_secs(w),
        });
    }
    out
}

/// Parse an RFC 3339 timestamp (`2026-07-03T04:00:00Z`, optional fractional
/// seconds, `Z` or numeric offset) into unix seconds, without a date crate.
pub(super) fn iso8601_to_unix_secs(s: &str) -> Option<i64> {
    let s = s.trim();
    let num = |r: std::ops::Range<usize>| -> Option<i64> { s.get(r)?.parse::<i64>().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // Skip fractional seconds, then read the offset.
    let mut rest = s.get(19..)?;
    if let Some(frac) = rest.strip_prefix('.') {
        let end = frac
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(frac.len());
        rest = frac.get(end..)?;
    }
    let off_secs = match rest.as_bytes().first() {
        None | Some(b'Z') | Some(b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = match rest.as_bytes().get(3) {
                Some(b':') => rest.get(4..6)?.parse().ok()?,
                Some(_) => rest.get(3..5)?.parse().ok()?,
                None => 0,
            };
            let mag = oh * 3600 + om * 60;
            if *sign == b'-' {
                -mag
            } else {
                mag
            }
        }
        _ => return None,
    };
    // Days since the epoch for a civil date (Howard Hinnant's algorithm).
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + sec - off_secs)
}

// ---------- Codex ----------

/// Codex quota snapshots are account-wide, but a session routed to a
/// model-specific pool can stop receiving updates for the general pool. Merge
/// recent rollout tails so every session sees the freshest snapshot per pool.
const CODEX_RL_CACHE_TTL: Duration = Duration::from_secs(4);
const CODEX_RL_LOOKBACK_MS: i64 = 8 * 24 * 60 * 60 * 1000;
const CODEX_RL_TAIL_BYTES: usize = 256 * 1024;

type CodexRateLimitSnapshots = std::collections::BTreeMap<String, (String, Value)>;

static CODEX_RL_CACHE: Mutex<Option<(Instant, CodexRateLimitSnapshots)>> = Mutex::new(None);

/// The Codex rollout file this asm session most likely owns, from
/// `~/.codex/sessions/**/rollout-*.jsonl`.
pub fn codex_rollout_path(cx: &TranscriptContext) -> Option<PathBuf> {
    let files = codex_rollout_files()?;
    choose_codex_rollout(cx, files)
}

fn codex_rollout_files() -> Option<Vec<(i64, PathBuf)>> {
    let root = home_dir()?.join(".codex").join("sessions");
    if !root.is_dir() {
        return None;
    }
    let mut files = Vec::new();
    collect_jsonl(&root, &mut files, 0);
    Some(files)
}

/// Recover from the old global-newest fallback, which could persist another
/// Codex session's id before this session had created its own rollout. A
/// replacement is returned only when the bound rollout exists and records a
/// different cwd, and an exact-cwd candidate exists for this session.
pub fn codex_replacement_native_id(cx: &TranscriptContext) -> Option<String> {
    codex_replacement_native_id_from(cx, codex_rollout_files()?)
}

fn codex_replacement_native_id_from(
    cx: &TranscriptContext,
    files: Vec<(i64, PathBuf)>,
) -> Option<String> {
    let existing = cx.native_session_id.as_deref()?;
    let want = cx.cwd.to_string_lossy().to_string();
    let belongs_elsewhere = files.iter().any(|(_, path)| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains(existing))
            && read_head(path, 64 * 1024).is_some_and(|head| {
                codex_file_id(&head).as_deref() == Some(existing)
                    && codex_file_cwd(&head)
                        .as_deref()
                        .is_some_and(|cwd| cwd != want.as_str())
            })
    });
    if !belongs_elsewhere {
        return None;
    }

    let unbound = TranscriptContext {
        cwd: cx.cwd.clone(),
        started_at_ms: cx.started_at_ms,
        native_session_id: None,
    };
    let replacement = choose_codex_rollout(&unbound, files)
        .and_then(|path| read_head(&path, 64 * 1024))
        .and_then(|head| codex_file_id(&head))?;
    (replacement != existing).then_some(replacement)
}

fn choose_codex_rollout(
    cx: &TranscriptContext,
    mut files: Vec<(i64, PathBuf)>,
) -> Option<PathBuf> {
    let want = cx.cwd.to_string_lossy().to_string();

    // Once the monitor has captured Codex's id, never re-guess by cwd. A later
    // session in the same worktree otherwise steals this session's title,
    // transcript and usage merely by being written more recently. Codex embeds
    // the id in both the rollout filename and its session_meta header; use the
    // filename to narrow cheaply and the header to verify both the id and cwd.
    // Checking cwd also contains a stale or corrupt binding instead of serving
    // another session's conversation through it.
    if let Some(id) = cx.native_session_id.as_deref() {
        return files
            .iter()
            .find(|(_, path)| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(id))
                    && read_head(path, 64 * 1024).is_some_and(|head| {
                        codex_file_id(&head).as_deref() == Some(id)
                            && codex_file_cwd(&head).as_deref() == Some(want.as_str())
                    })
            })
            .map(|(_, path)| path.clone());
    }

    let min = cx.started_at_ms - SLACK_MS;
    files.retain(|(m, _)| *m >= min);
    files.sort_by_key(|(m, _)| std::cmp::Reverse(*m)); // newest first

    // A rollout from another cwd can be very recent when another Codex session
    // is active. It is never a safe fallback: Codex can create this session's
    // own rollout lazily, so wait for an exact cwd match and let the monitor poll
    // again instead of permanently capturing the unrelated conversation id.
    files
        .iter()
        .find(|(_, path)| {
            read_head(path, 64 * 1024)
                .and_then(|head| codex_file_cwd(&head))
                .as_deref()
                == Some(want.as_str())
        })
        .map(|(_, p)| p.clone())
}

/// Extract Codex's conversation id from the session_meta record that opens a
/// rollout. Reading the record keeps callers independent of filename details.
pub(crate) fn codex_file_id(head: &str) -> Option<String> {
    for line in head.lines() {
        if !line.contains("session_meta") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["type"] == "session_meta" {
            return v["payload"]["id"]
                .as_str()
                .or_else(|| v["payload"]["session_id"].as_str())
                .map(str::to_string);
        }
    }
    None
}

/// Read usage for a Codex session from its rollout file.
pub fn codex_usage(cx: &TranscriptContext) -> Option<AgentUsage> {
    let chosen = codex_rollout_path(cx)?;
    let text = fs::read_to_string(&chosen).ok()?;
    let mut u = parse_codex_text(&text)?;
    let mut limits = codex_rate_limit_snapshots_from_text(&text);
    merge_codex_rate_limit_snapshots(&mut limits, codex_account_rate_limit_snapshots());
    u.rate_limits = codex_rate_limit_rows(limits);
    if let Some(model) = u.model.as_deref() {
        let root = std::env::var_os("CODEX_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|p| p.join(".codex")));
        u.model_max_context_window = root
            .and_then(|root| fs::read_to_string(root.join("models_cache.json")).ok())
            .and_then(|text| codex_model_max_context(&text, model));
    }
    u.source = Some(format!("Codex rollout {}", chosen.display()));
    Some(u)
}

fn codex_model_max_context(text: &str, model: &str) -> Option<u64> {
    let cache: Value = serde_json::from_str(text).ok()?;
    cache["models"]
        .as_array()?
        .iter()
        .find(|entry| entry["slug"].as_str() == Some(model))?
        .get("max_context_window")?
        .as_u64()
        .filter(|n| *n > 0)
}

fn parse_codex_text(text: &str) -> Option<AgentUsage> {
    let mut last: Option<Value> = None;
    let mut model: Option<String> = None;
    let mut rate_limits = CodexRateLimitSnapshots::new();

    for line in text.lines() {
        let has_model = line.contains("\"model\"");
        let has_tc = line.contains("token_count");
        if !has_model && !has_tc {
            continue;
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if has_model {
            if let Some(m) = v["payload"]["model"].as_str().or_else(|| v["model"].as_str()) {
                if !m.is_empty() {
                    model = Some(m.to_string());
                }
            }
        }
        if has_tc && v["payload"]["type"] == "token_count" {
            // Rate-limit pools arrive independently, sometimes without token
            // info. Keep the latest snapshot of each pool and token usage.
            record_codex_rate_limit_snapshot(&mut rate_limits, &v);
            if v["payload"]["info"].is_object() {
                last = Some(v);
            }
        }
    }

    if last.is_none() && rate_limits.is_empty() {
        return None;
    }
    let v = last.unwrap_or(Value::Null);
    let info = &v["payload"]["info"];
    let total = &info["total_token_usage"];
    let last_turn = &info["last_token_usage"];

    let mut u = AgentUsage {
        available: true,
        model,
        context_window: info["model_context_window"].as_u64(),
        context_tokens: last_turn["input_tokens"]
            .as_u64()
            .or_else(|| last_turn["total_tokens"].as_u64()),
        input_tokens: total["input_tokens"].as_u64(),
        cached_input_tokens: total["cached_input_tokens"].as_u64(),
        output_tokens: total["output_tokens"].as_u64(),
        reasoning_tokens: total["reasoning_output_tokens"].as_u64(),
        total_tokens: total["total_tokens"].as_u64(),
        updated_at: v["timestamp"].as_str().map(|s| s.to_string()),
        ..Default::default()
    };

    u.rate_limits = codex_rate_limit_rows(rate_limits);
    u.note = Some("Read from the on-disk Codex session rollout.".into());
    Some(u)
}

fn record_codex_rate_limit_snapshot(snapshots: &mut CodexRateLimitSnapshots, event: &Value) {
    let limits = &event["payload"]["rate_limits"];
    if !limits.is_object() {
        return;
    }
    let id = limits["limit_id"].as_str().unwrap_or("codex").to_string();
    let timestamp = event["timestamp"].as_str().unwrap_or("").to_string();
    if snapshots
        .get(&id)
        .is_none_or(|(current, _)| timestamp >= *current)
    {
        snapshots.insert(id, (timestamp, limits.clone()));
    }
}

fn codex_rate_limit_snapshots_from_text(text: &str) -> CodexRateLimitSnapshots {
    let mut snapshots = CodexRateLimitSnapshots::new();
    for line in text.lines().filter(|line| line.contains("token_count")) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if event["payload"]["type"] == "token_count" {
            record_codex_rate_limit_snapshot(&mut snapshots, &event);
        }
    }
    snapshots
}

fn merge_codex_rate_limit_snapshots(
    target: &mut CodexRateLimitSnapshots,
    incoming: CodexRateLimitSnapshots,
) {
    for (id, (timestamp, limits)) in incoming {
        if target
            .get(&id)
            .is_none_or(|(current, _)| timestamp >= *current)
        {
            target.insert(id, (timestamp, limits));
        }
    }
}

fn codex_rate_limit_rows(rate_limits: CodexRateLimitSnapshots) -> Vec<RateLimitWindow> {
    let mut rows = Vec::new();
    for (id, (_, limits)) in rate_limits {
        for key in ["primary", "secondary"] {
            let w = &limits[key];
            if let Some(pct) = w["used_percent"].as_f64() {
                let window_minutes = w["window_minutes"].as_u64();
                rows.push(RateLimitWindow {
                    label: {
                        let window = window_minutes
                            .map(window_label)
                            .unwrap_or_else(|| key.to_string());
                        let pool = limits["limit_name"].as_str().filter(|name| !name.is_empty());
                        match pool.or_else(|| (id != "codex").then_some(id.as_str())) {
                            Some(pool) => format!("{pool} · {window}"),
                            None => window,
                        }
                    },
                    used_percent: pct,
                    window_minutes,
                    resets_at: w["resets_at"].as_i64(),
                });
            }
        }
    }
    rows
}

fn codex_account_rate_limit_snapshots() -> CodexRateLimitSnapshots {
    if let Ok(guard) = CODEX_RL_CACHE.lock() {
        if let Some((at, cached)) = guard.as_ref() {
            if at.elapsed() < CODEX_RL_CACHE_TTL {
                return cached.clone();
            }
        }
    }

    let mut snapshots = CodexRateLimitSnapshots::new();
    if let Some(root) = home_dir().map(|h| h.join(".codex").join("sessions")) {
        let mut files = Vec::new();
        collect_jsonl(&root, &mut files, 0);
        files.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
        if let Some((newest_mtime, _)) = files.first() {
            let cutoff = newest_mtime.saturating_sub(CODEX_RL_LOOKBACK_MS);
            for (_, path) in files.iter().take_while(|(mtime, _)| *mtime >= cutoff) {
                if let Some(tail) = read_tail(path, CODEX_RL_TAIL_BYTES) {
                    merge_codex_rate_limit_snapshots(
                        &mut snapshots,
                        codex_rate_limit_snapshots_from_text(&tail),
                    );
                }
            }
        }
    }

    if let Ok(mut guard) = CODEX_RL_CACHE.lock() {
        *guard = Some((Instant::now(), snapshots.clone()));
    }
    snapshots
}

/// Extract the recorded cwd from the head of a Codex rollout (session_meta /
/// turn_context records carry it).
fn codex_file_cwd(head: &str) -> Option<String> {
    for line in head.lines() {
        if !line.contains("\"cwd\"") {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if let Some(c) = v["payload"]["cwd"].as_str().or_else(|| v["cwd"].as_str()) {
                return Some(c.to_string());
            }
        }
    }
    None
}

/// Human label for a rate-limit window given its length in minutes.
pub(super) fn window_label(minutes: u64) -> String {
    if minutes == 0 {
        "window".to_string()
    } else if minutes.is_multiple_of(1440) {
        let d = minutes / 1440;
        if d == 7 {
            "weekly".to_string()
        } else {
            format!("{d}-day")
        }
    } else if minutes.is_multiple_of(60) {
        format!("{}-hour", minutes / 60)
    } else {
        format!("{minutes}-min")
    }
}

// ---------- pi ----------

/// pi's config directory: `$PI_CODING_AGENT_DIR`, else `~/.pi/agent`.
pub(crate) fn pi_agent_dir() -> Option<PathBuf> {
    match std::env::var("PI_CODING_AGENT_DIR") {
        Ok(d) if !d.trim().is_empty() => Some(PathBuf::from(d)),
        _ => Some(home_dir()?.join(".pi").join("agent")),
    }
}

/// The pi session file this asm session most likely owns:
/// `<agent dir>/sessions/--<encoded cwd>--/<timestamp>_<uuid>.jsonl`.
///
/// `$PI_CODING_AGENT_SESSION_DIR` (and `--session-dir`) can move this elsewhere;
/// we don't chase either, so such a session simply reports no usage rather than
/// picking up an unrelated file.
pub fn pi_session_path(cx: &TranscriptContext) -> Option<PathBuf> {
    let dir = pi_agent_dir()?.join("sessions").join(encode_pi_dir(&cx.cwd));
    if !dir.is_dir() {
        return None;
    }
    newest_jsonl_in(&dir, cx.started_at_ms - SLACK_MS)
}

/// pi keys its session directories by working directory: the leading separator
/// is dropped, the remaining path separators (and a Windows drive colon) become
/// `-`, and the result is wrapped in `--…--`. Unlike Claude's encoder, dots are
/// left alone.
fn encode_pi_dir(cwd: &Path) -> String {
    let path = cwd.to_string_lossy();
    let stripped = path.trim_start_matches(['/', '\\']);
    let body: String = stripped
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '-',
            other => other,
        })
        .collect();
    format!("--{body}--")
}

/// Usage for a pi session: its tokens from pi's own session JSONL, plus what is
/// left on the account of the provider it is using, asked of that provider. The
/// account part stands alone until the session has had a turn.
pub fn pi_usage(cx: &TranscriptContext) -> Option<AgentUsage> {
    let session = pi_session_path(cx).and_then(|f| Some((fs::read_to_string(&f).ok()?, f)));
    let tokens = session.as_ref().and_then(|(text, file)| {
        let mut u = parse_pi_text(text)?;
        u.source = Some(format!("pi session {}", file.display()));
        Some(u)
    });
    let provider = session
        .as_ref()
        .and_then(|(text, _)| pi_session_provider(text))
        .or_else(pi_default_provider);
    let account = provider.map(|p| provider_usage::account_usage(&p));
    with_account_usage(tokens, account)
}

/// Add the provider's account to a session's own token counts, or the reason it
/// is missing to the note.
fn with_account_usage(
    tokens: Option<AgentUsage>,
    account: Option<Result<AccountUsage, String>>,
) -> Option<AgentUsage> {
    let had_tokens = tokens.is_some();
    let mut u = tokens.unwrap_or_default();
    let remark = match account {
        Some(Ok(account)) => {
            u.available = true;
            u.rate_limits = account.windows;
            u.balances = account.balances;
            u.provider = Some(account.provider.to_string());
            if had_tokens {
                "Limits and balances are account-wide.".to_string()
            } else {
                "No turns in this session yet; showing the account-wide limits only.".to_string()
            }
        }
        Some(Err(reason)) => reason,
        None => String::new(),
    };
    if !remark.is_empty() {
        u.note = Some(match u.note.take() {
            Some(note) => format!("{note} {remark}"),
            None => remark,
        });
    }
    (had_tokens || u.note.is_some()).then_some(u)
}

/// The provider a pi session is on now. `/model` can move it mid-session, which
/// pi records as a `model_change` before the new provider has answered anything.
fn pi_session_provider(text: &str) -> Option<String> {
    text.lines()
        .rev()
        .filter(|line| line.contains("\"provider\""))
        .find_map(|line| {
            let v: Value = serde_json::from_str(line).ok()?;
            let entry = match v["type"].as_str()? {
                "model_change" => &v,
                "message" if v["message"]["role"] == "assistant" => &v["message"],
                _ => return None,
            };
            let provider = entry["provider"].as_str()?;
            (!provider.is_empty()).then(|| provider.to_string())
        })
}

/// The provider pi starts on when nothing says otherwise.
fn pi_default_provider() -> Option<String> {
    let text = fs::read_to_string(pi_agent_dir()?.join("settings.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let provider = v["defaultProvider"].as_str()?.trim();
    (!provider.is_empty()).then(|| provider.to_string())
}

/// pi records one `usage` object per assistant message — `{input, output,
/// cacheRead, cacheWrite, totalTokens}` — but never the model's context window,
/// so unlike Codex (which reports one) and Claude (whose model id we can
/// estimate from) that field stays empty rather than guessed: pi front-ends
/// dozens of providers, so the model id alone doesn't imply a window.
///
/// The file is a *tree* (`/tree` branches in place), and this walks it linearly,
/// so tokens spent on branches the user later abandoned are still counted. That
/// matches what the session cost you; it is not what the live context holds.
///
/// Only the assistant turns are summed. pi also records usage for work it did
/// *around* the conversation — a compaction or branch summary it generated, and
/// LLM calls nested inside a tool — which its own `/session` total includes and
/// this does not, so these numbers can read a little low on a long session.
fn parse_pi_text(text: &str) -> Option<AgentUsage> {
    let mut u = AgentUsage::default();
    let (mut in_sum, mut out_sum, mut cr_sum, mut cw_sum) = (0u64, 0u64, 0u64, 0u64);
    let (mut last_in, mut last_cr, mut last_cw) = (0u64, 0u64, 0u64);
    let mut found = false;

    for line in text.lines() {
        if !line.contains("\"usage\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let msg = &v["message"];
        if msg["role"] != "assistant" {
            continue;
        }
        let usage = &msg["usage"];
        if !usage.is_object() {
            continue;
        }
        let ii = usage["input"].as_u64().unwrap_or(0);
        let oo = usage["output"].as_u64().unwrap_or(0);
        let cr = usage["cacheRead"].as_u64().unwrap_or(0);
        let cw = usage["cacheWrite"].as_u64().unwrap_or(0);
        in_sum += ii;
        out_sum += oo;
        cr_sum += cr;
        cw_sum += cw;
        last_in = ii;
        last_cr = cr;
        last_cw = cw;
        // `provider/model` is how pi itself names a model (`--model openai/gpt-4o`).
        if let Some(m) = msg["model"].as_str().filter(|m| !m.is_empty()) {
            u.model = Some(match msg["provider"].as_str().filter(|p| !p.is_empty()) {
                Some(p) => format!("{p}/{m}"),
                None => m.to_string(),
            });
        }
        if let Some(ts) = v["timestamp"].as_str() {
            u.updated_at = Some(ts.to_string());
        }
        found = true;
    }

    if !found {
        return None;
    }
    u.available = true;
    u.context_tokens = Some(last_in + last_cr + last_cw);
    u.input_tokens = Some(in_sum);
    // Cache writes are fresh input billed at a premium; pi counts them apart from
    // `input`, and the client has no separate row for them, so they ride along
    // with the cached total they will be read from next turn.
    u.cached_input_tokens = Some(cr_sum + cw_sum);
    u.output_tokens = Some(out_sum);
    u.note = Some(
        "Cumulative tokens read from pi's own session file, summed over its assistant turns; pi \
         records no context-window size, and branches abandoned via /tree are still counted."
            .into(),
    );
    Some(u)
}

// ---------- Antigravity (agy) ----------

/// agy's app data directory: `brain/<conversation id>/` holds each
/// conversation's transcripts, and `conversation_summaries.db` is the index its
/// `/resume` picker reads.
pub(crate) fn agy_data_dir() -> Option<PathBuf> {
    Some(home_dir()?.join(".gemini").join("antigravity-cli"))
}

/// One agy conversation, as its own index records it.
#[derive(Debug, Clone, PartialEq)]
pub struct AgyConversation {
    pub id: String,
    /// The name agy's own model gave it. Empty until generated, and for good in
    /// a `-p` run, which skips titling.
    pub title: String,
    /// The compact transcript, `brain/<id>/.system_generated/logs/transcript.jsonl`.
    /// agy documents this file to its own agent; oversized fields in it are cut
    /// and flagged `truncated_fields`, with the whole step kept in
    /// `transcript_full.jsonl` beside it. Everything read here survives the cut.
    pub transcript: PathBuf,
}

/// The agy conversation this asm session most likely owns.
///
/// agy's transcripts say nothing about where they ran: the working directory
/// lives only in the index, as `file://` URIs in `workspace_uris`, so the match
/// is a SQLite read — the newest top-level conversation in this cwd that was
/// **created** at/after the session started. Creation, not last modification:
/// a conversation created earlier belongs to another session, however recently
/// it was written to (another agy left open in the same checkout), and binding
/// it would serve that session's title, usage and transcript as this one's.
pub fn locate_agy_conversation(cx: &TranscriptContext) -> Option<AgyConversation> {
    let dir = agy_data_dir()?;
    let rows = agy_index(&dir).unwrap_or_default();
    match cx.native_session_id.as_deref() {
        // Once captured, the id is the binding; the index only supplies a title.
        Some(id) => {
            let transcript = agy_transcript_path(&dir, id).filter(|p| p.is_file())?;
            let title = rows
                .into_iter()
                .find(|r| r.id == id)
                .map(|r| r.title)
                .unwrap_or_default();
            Some(AgyConversation {
                id: id.to_string(),
                title,
                transcript,
            })
        }
        None => choose_agy_conversation(&dir, &cx.cwd, cx.started_at_ms - SLACK_MS, rows),
    }
}

/// A row of agy's conversation index.
#[derive(Debug, Clone, PartialEq)]
struct AgyIndexRow {
    id: String,
    title: String,
    workspaces: Vec<String>,
    modified_ms: i64,
}

fn agy_index(dir: &Path) -> Option<Vec<AgyIndexRow>> {
    let conn = rusqlite::Connection::open_with_flags(
        dir.join("conversation_summaries.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(500));
    agy_index_rows(&conn)
}

/// Every top-level conversation in the index. Subagents get conversations of
/// their own (`nesting_depth` > 0) that share their parent's workspace; they
/// are never the session's. A schema this doesn't fit yields `None`.
fn agy_index_rows(conn: &rusqlite::Connection) -> Option<Vec<AgyIndexRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT conversation_id, title, workspace_uris, last_modified_time \
             FROM conversation_summaries WHERE nesting_depth = 0",
        )
        .ok()?;
    let rows = stmt
        .query_map([], |row| {
            let id: String = row.get(0)?;
            let title: Option<String> = row.get(1).ok();
            let uris: Option<String> = row.get(2).ok();
            let modified: Option<String> = row.get(3).ok();
            Ok(AgyIndexRow {
                id,
                title: title.unwrap_or_default(),
                workspaces: uris
                    .and_then(|u| serde_json::from_str(&u).ok())
                    .unwrap_or_default(),
                modified_ms: modified
                    .as_deref()
                    .and_then(iso8601_to_unix_secs)
                    .map_or(0, |s| s * 1000),
            })
        })
        .ok()?;
    Some(rows.flatten().collect())
}

fn choose_agy_conversation(
    dir: &Path,
    cwd: &Path,
    min_created_ms: i64,
    mut rows: Vec<AgyIndexRow>,
) -> Option<AgyConversation> {
    // agy may record the directory it resolved rather than the one it was
    // handed, so a symlinked cwd is compared both ways.
    let real = fs::canonicalize(cwd).ok();
    let here = |uri: &String| {
        file_uri_path(uri).is_some_and(|p| {
            same_dir(&p, cwd) || real.as_deref().is_some_and(|r| same_dir(&p, r))
        })
    };
    rows.sort_by_key(|r| std::cmp::Reverse(r.modified_ms));
    rows.into_iter().find_map(|row| {
        if !row.workspaces.iter().any(here) {
            return None;
        }
        let transcript = agy_transcript_path(dir, &row.id)?;
        // Not written yet (the index can lead the file): skip it this time round.
        let created = agy_created_ms(&transcript)?;
        (created >= min_created_ms).then_some(AgyConversation {
            id: row.id,
            title: row.title,
            transcript,
        })
    })
}

/// `brain/<id>/.system_generated/logs/transcript.jsonl`. The id comes from a
/// database row or a persisted binding, so anything but a plain token (agy's
/// are uuids) is refused rather than joined into a path.
fn agy_transcript_path(dir: &Path, id: &str) -> Option<PathBuf> {
    let plain = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    plain.then(|| {
        dir.join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl")
    })
}

/// When a conversation began: the `created_at` of its first step. Read by
/// string scan from the head of the file, because that first step is the user's
/// opening prompt and can be longer than the head — agy writes `created_at`
/// ahead of `content`, so even a cut-off first line carries it.
fn agy_created_ms(transcript: &Path) -> Option<i64> {
    let head = read_head(transcript, 4096)?;
    let first = head.lines().next()?;
    let after = &first[first.find("\"created_at\"")? + "\"created_at\"".len()..];
    let value = after.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let ts = &value[..value.find('"')?];
    Some(iso8601_to_unix_secs(ts)? * 1000)
}

/// The local path a `file://` URI names, percent-decoded. A Windows drive path
/// comes back without the slash the URI puts in front of it (`/C:/x` → `C:/x`).
fn file_uri_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    // Skip an authority (`file://localhost/x`); the usual form has none.
    let path = percent_decode(&rest[rest.find('/')?..]);
    let b = path.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        return Some(path[1..].to_string());
    }
    Some(path)
}

/// `%XX` → that byte; anything else (including a malformed escape) as written.
fn percent_decode(s: &str) -> String {
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(hi), Some(lo)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether two spellings name the same directory: separators and a trailing
/// slash don't matter, and on Windows neither does case.
fn same_dir(a: &str, b: &Path) -> bool {
    let norm = |p: &str| {
        let p = p.replace('\\', "/");
        let p = p.trim_end_matches('/');
        if cfg!(windows) {
            p.to_lowercase()
        } else {
            p.to_string()
        }
    };
    norm(a) == norm(&b.to_string_lossy())
}

/// Usage for an agy session: per-session tokens from its on-disk transcript,
/// plus account-wide quota windows from `agy usage --json` (the same data
/// `/usage` shows). Rate limits are still returned when the transcript is
/// missing, so a fresh session isn't a blank modal.
pub fn agy_usage(cx: &TranscriptContext) -> Option<AgentUsage> {
    let limits = agy_rate_limits();
    combine_agy_usage(agy_transcript_usage(cx), limits)
}

fn agy_transcript_usage(cx: &TranscriptContext) -> Option<AgentUsage> {
    let conv = locate_agy_conversation(cx)?;
    let text = fs::read_to_string(&conv.transcript).ok()?;
    let mut u = parse_agy_text(&text)?;
    u.source = Some(format!("Antigravity transcript {}", conv.transcript.display()));
    Some(u)
}

fn combine_agy_usage(
    transcript: Option<AgentUsage>,
    limits: Vec<RateLimitWindow>,
) -> Option<AgentUsage> {
    match transcript {
        Some(mut u) => {
            if !limits.is_empty() {
                u.note = Some(format!(
                    "{} Rate limits are account-wide.",
                    u.note.unwrap_or_default()
                ));
            }
            u.rate_limits = limits;
            Some(u)
        }
        None if !limits.is_empty() => Some(AgentUsage {
            available: true,
            rate_limits: limits,
            note: Some(
                "No transcript found for this session yet; showing account-wide Antigravity rate \
                 limits only."
                    .into(),
            ),
            ..Default::default()
        }),
        None => None,
    }
}

/// Account-wide quota is shared across all agy sessions, so one cached CLI
/// reading serves every session and 5s UI poll tick without re-spawning `agy`.
const AGY_RL_CACHE_TTL: Duration = Duration::from_secs(30);
const AGY_USAGE_TIMEOUT: Duration = Duration::from_secs(10);

static AGY_RL_CACHE: Mutex<Option<(Instant, Vec<RateLimitWindow>)>> = Mutex::new(None);
static AGY_RL_FETCH: Mutex<()> = Mutex::new(());

/// Account-wide quota windows for the Antigravity subscription, fetched via
/// `agy usage --json` (added in agy 1.5.22). Best-effort: empty when the binary
/// is absent, predates `agy usage`, is signed out, uses an API key without
/// account quota, or times out — misses are cached too.
fn agy_rate_limits() -> Vec<RateLimitWindow> {
    let cached = || {
        AGY_RL_CACHE.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .filter(|(at, _)| at.elapsed() < AGY_RL_CACHE_TTL)
                .map(|(_, rows)| rows.clone())
        })
    };
    if let Some(hit) = cached() {
        return hit;
    }
    // Coalesce concurrent misses (e.g. multiple sessions or StrictMode
    // double-fetches) so we spawn at most one `agy usage` at a time.
    let _fetch_guard = AGY_RL_FETCH.lock();
    if let Some(hit) = cached() {
        return hit;
    }
    let fetched = fetch_agy_rate_limits().unwrap_or_default();
    if let Ok(mut guard) = AGY_RL_CACHE.lock() {
        *guard = Some((Instant::now(), fetched.clone()));
    }
    fetched
}

fn fetch_agy_rate_limits() -> Option<Vec<RateLimitWindow>> {
    let bin = super::find_in_path("agy")?;
    fetch_agy_rate_limits_from(&bin)
}

fn fetch_agy_rate_limits_from(bin: &str) -> Option<Vec<RateLimitWindow>> {
    let mut cmd = super::agent_command(bin, &["usage".into(), "--json".into()]);
    // If the daemon inherited an outer agy session's environment, keep that
    // language server / CSRF token out of our standalone quota check.
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|k| k.starts_with("ANTIGRAVITY_"))
        {
            cmd.env_remove(&key);
        }
    }
    let stdout = super::builtin::run_capture_ok(cmd, AGY_USAGE_TIMEOUT)?;
    let body: Value = serde_json::from_str(stdout.trim()).ok()?;
    Some(parse_agy_rate_limits(&body))
}

/// Map `agy usage --json` (`command.data.groups[].buckets[]`) to normalized
/// rate-limit rows. agy reports `remaining_fraction` (1.0 = untouched, 0.0 =
/// exhausted), while ASM's modal displays `used_percent` (`(1 - remaining) *
/// 100`). Buckets without `remaining_fraction` (informational groups, missing
/// data, count-only balances) are skipped.
fn parse_agy_rate_limits(v: &Value) -> Vec<RateLimitWindow> {
    if v["status"].as_str().is_some_and(|s| s != "SUCCESS") {
        return Vec::new();
    }
    let command = &v["command"];
    if command["name"].as_str().is_some_and(|n| n != "usage") {
        return Vec::new();
    }
    let Some(groups) = command["data"]["groups"].as_array() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for group in groups {
        let group_name = group["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(buckets) = group["buckets"].as_array() else {
            continue;
        };
        let mut group_rows = Vec::new();
        for bucket in buckets {
            let Some(remaining) = bucket["remaining_fraction"]
                .as_f64()
                .filter(|f| f.is_finite())
            else {
                continue;
            };
            let used_percent = (1.0 - remaining.clamp(0.0, 1.0)) * 100.0;
            let (window_text, window_minutes) = agy_bucket_window(bucket);
            let label = match (group_name, window_text) {
                (Some(g), Some(w)) => format!("{g} · {w}"),
                (Some(g), None) => g.to_string(),
                (None, Some(w)) => w,
                (None, None) => continue,
            };
            let resets_at = bucket["reset_time"]
                .as_i64()
                .or_else(|| bucket["reset_time"].as_str().and_then(iso8601_to_unix_secs));
            group_rows.push(RateLimitWindow {
                label,
                used_percent,
                window_minutes,
                resets_at,
            });
        }
        // Put shorter windows first within each pool (5-hour above weekly),
        // matching Claude and Codex while preserving agy's group order.
        group_rows.sort_by_key(|r| r.window_minutes.unwrap_or(u64::MAX));
        out.extend(group_rows);
    }
    out
}

/// Human label and length in minutes for an `agy usage --json` quota bucket.
fn agy_bucket_window(bucket: &Value) -> (Option<String>, Option<u64>) {
    let raw = bucket["window"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(w) = raw {
        let lower = w.to_ascii_lowercase();
        let minutes = match lower.as_str() {
            "session" | "5-hour" => Some(300),
            "hourly" => Some(60),
            "daily" | "day" => Some(1_440),
            "weekly" | "week" => Some(10_080),
            _ => parse_short_window_minutes(&lower),
        };
        return match minutes {
            Some(m) => (Some(window_label(m)), Some(m)),
            None => (Some(w.to_string()), None),
        };
    }
    let fallback = bucket["name"]
        .as_str()
        .or_else(|| bucket["id"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (fallback, None)
}

/// Parse compact window tags (`5h`, `7d`, `45m`) into minutes.
fn parse_short_window_minutes(s: &str) -> Option<u64> {
    let (num, mult) = if let Some(n) = s.strip_suffix('m') {
        (n, 1u64)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 60u64)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 1_440u64)
    } else {
        return None;
    };
    let n: u64 = num.parse().ok()?;
    (n > 0).then(|| n.checked_mul(mult)).flatten()
}

/// agy records usage on each model turn (`PLANNER_RESPONSE`): fresh
/// `input_tokens`, `cache_read_tokens` and `output_tokens`. Their sums are
/// exactly what `agy -p --output-format json` reports as the run's usage. No
/// context-window size is recorded and the CLI fronts several model families,
/// so — as for pi — the window is left empty rather than guessed. A subagent
/// runs in a conversation of its own, so its tokens aren't in here.
fn parse_agy_text(text: &str) -> Option<AgentUsage> {
    let mut u = AgentUsage::default();
    let (mut in_sum, mut cr_sum, mut out_sum) = (0u64, 0u64, 0u64);
    let (mut last_in, mut last_cr) = (0u64, 0u64);
    let mut found = false;
    for line in text.lines() {
        if !line.contains("PLANNER_RESPONSE") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["type"] != "PLANNER_RESPONSE"
            || (v.get("input_tokens").is_none() && v.get("output_tokens").is_none())
        {
            continue;
        }
        let ii = v["input_tokens"].as_u64().unwrap_or(0);
        let cr = v["cache_read_tokens"].as_u64().unwrap_or(0);
        in_sum += ii;
        cr_sum += cr;
        out_sum += v["output_tokens"].as_u64().unwrap_or(0);
        last_in = ii;
        last_cr = cr;
        if let Some(m) = v["model"].as_str().filter(|m| !m.is_empty()) {
            u.model = Some(m.to_string());
        }
        if let Some(ts) = v["created_at"].as_str() {
            u.updated_at = Some(ts.to_string());
        }
        found = true;
    }
    if !found {
        return None;
    }
    u.available = true;
    u.context_tokens = Some(last_in + last_cr);
    u.input_tokens = Some(in_sum);
    u.cached_input_tokens = Some(cr_sum);
    u.output_tokens = Some(out_sum);
    u.note = Some(
        "Cumulative tokens read from Antigravity's own transcript, summed over its model turns; \
         agy records no context-window size, and subagents keep conversations of their own."
            .into(),
    );
    Some(u)
}

// ---------- shared fs helpers ----------

pub(crate) fn home_dir() -> Option<PathBuf> {
    crate::util::home_dir()
}

fn mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Newest `*.jsonl` in `dir` whose mtime is at least `min_mtime_ms`.
fn newest_jsonl_in(dir: &Path, min_mtime_ms: i64) -> Option<PathBuf> {
    let mut best: Option<(i64, PathBuf)> = None;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let m = entry.metadata().ok().map(|md| mtime_ms(&md)).unwrap_or(0);
        if m < min_mtime_ms {
            continue;
        }
        if best.as_ref().map(|(bm, _)| m > *bm).unwrap_or(true) {
            best = Some((m, path));
        }
    }
    best.map(|(_, p)| p)
}

/// Recursively collect `(mtime_ms, path)` for `*.jsonl` files under `dir`.
fn collect_jsonl(dir: &Path, out: &mut Vec<(i64, PathBuf)>, depth: u32) {
    if depth > 6 {
        return;
    }
    let rd = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let md = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if md.is_dir() {
            collect_jsonl(&path, out, depth + 1);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push((mtime_ms(&md), path));
        }
    }
}

/// Read up to `max` bytes from the start of a file (avoids loading huge rollouts
/// just to sniff their cwd).
pub(crate) fn read_head(path: &Path, max: usize) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let mut buf = vec![0u8; max];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Read up to `max` bytes from the end of a file. When seeking into the file,
/// discard the first partial JSONL record before parsing the remainder.
fn read_tail(path: &Path, max: usize) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(max as u64);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.read_to_end(&mut buf).ok()?;
    if start > 0 {
        let newline = buf.iter().position(|b| *b == b'\n')?;
        buf.drain(..=newline);
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_transcript() {
        let text = concat!(
            r#"{"type":"operation","timestamp":"2026-07-02T10:00:00Z","sessionId":"x"}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-07-02T10:00:01Z","message":{"model":"claude-opus-4-8","usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":50}}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-07-02T10:00:05Z","message":{"model":"claude-opus-4-8","usage":{"input_tokens":2,"cache_creation_input_tokens":200,"cache_read_input_tokens":2000,"output_tokens":80}}}"#,
        );
        let u = parse_claude_text(text).expect("usage");
        assert!(u.available);
        assert_eq!(u.model.as_deref(), Some("claude-opus-4-8"));
        // Last turn context = 2 + 200 + 2000.
        assert_eq!(u.context_tokens, Some(2202));
        // Opus 4.8 ships a 1M window as standard.
        assert_eq!(u.context_window, Some(1_000_000));
        // Cumulative output = 50 + 80.
        assert_eq!(u.output_tokens, Some(130));
        assert_eq!(u.updated_at.as_deref(), Some("2026-07-02T10:00:05Z"));
    }

    #[test]
    fn claude_model_switch_uses_current_model_window() {
        // Session runs Opus (1M) up to an 800k prompt, then `/model`-switches to
        // Haiku (200k); Claude compacts context down to fit. The reported window
        // must follow the *current* model — the stale 800k Opus peak must not
        // inflate Haiku's 200k window.
        let text = concat!(
            r#"{"type":"assistant","timestamp":"2026-07-02T10:00:01Z","message":{"model":"claude-opus-4-8","usage":{"input_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":800000,"output_tokens":50}}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-07-02T10:05:00Z","message":{"model":"claude-haiku-4-5","usage":{"input_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":150000,"output_tokens":80}}}"#,
        );
        let u = parse_claude_text(text).expect("usage");
        assert_eq!(u.model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(u.context_tokens, Some(150_000));
        assert_eq!(u.context_window, Some(200_000));
    }

    #[test]
    fn claude_context_window_estimates() {
        // 1M is standard from Claude 4.6 on, whatever the family.
        for model in [
            "claude-opus-4-6",
            "claude-sonnet-4-6",
            "claude-opus-4-8",
            "claude-fable-5",
            "claude-fable-5-2",
            "claude-opus-5-5",
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-haiku-5-5",
            "us.anthropic.claude-opus-5-6",
            "claude-opus-4.8",
        ] {
            assert_eq!(claude_context_window(model, 0), 1_000_000, "{model}");
        }
        // So is a model newer than this code, or one whose id has no version.
        assert_eq!(claude_context_window("claude-opus-7", 0), 1_000_000);
        assert_eq!(claude_context_window("claude-newfamily-6-1", 0), 1_000_000);
        assert_eq!(claude_context_window("claude-sonnet-latest", 0), 1_000_000);
        // Everything before 4.6 is 200k, with or without a snapshot date.
        for model in [
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            "claude-opus-4-5@20251101",
            "claude-opus-4-1-20250805",
            "claude-opus-4-20250514",
            "us.anthropic.claude-sonnet-4-20250514-v1:0",
            "claude-3-5-sonnet-20241022",
            "claude-3-opus-20240229",
        ] {
            assert_eq!(claude_context_window(model, 0), 200_000, "{model}");
        }
        // An explicit tag wins, in case a transcript preserves it.
        assert_eq!(claude_context_window("claude-sonnet-4-5[1m]", 0), 1_000_000);
        // Empirical floor: a prompt bigger than 200k proves a >200k window even
        // when the model id alone would estimate 200k (e.g. a 1M-toggled Sonnet
        // whose `[1m]` tag the transcript strips).
        assert_eq!(claude_context_window("claude-sonnet-4-5", 812_766), 1_000_000);
        // Below the floor, the 200k estimate stands.
        assert_eq!(claude_context_window("claude-sonnet-4-5", 150_000), 200_000);
    }

    #[test]
    fn parses_codex_rollout() {
        let text = concat!(
            r#"{"type":"turn_context","timestamp":"2026-07-02T10:00:00Z","payload":{"cwd":"/home/x/proj","model":"gpt-5-codex"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-07-02T10:01:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":12980,"cached_input_tokens":4992,"output_tokens":3389,"reasoning_output_tokens":1552,"total_tokens":16369},"last_token_usage":{"input_tokens":9000,"total_tokens":10000},"model_context_window":258400},"rate_limits":{"primary":{"used_percent":1.0,"window_minutes":300,"resets_at":1782948446},"secondary":{"used_percent":12.5,"window_minutes":10080,"resets_at":1783000000}}}}"#,
        );
        let u = parse_codex_text(text).expect("usage");
        assert!(u.available);
        assert_eq!(u.model.as_deref(), Some("gpt-5-codex"));
        assert_eq!(u.context_window, Some(258_400));
        assert_eq!(u.context_tokens, Some(9000));
        assert_eq!(u.total_tokens, Some(16369));
        assert_eq!(u.reasoning_tokens, Some(1552));
        assert_eq!(u.rate_limits.len(), 2);
        assert_eq!(u.rate_limits[0].label, "5-hour");
        assert_eq!(u.rate_limits[1].label, "weekly");
    }

    #[test]
    fn codex_model_maximum_is_separate_from_default_budget() {
        let cache = r#"{"models":[{"slug":"gpt-6-astra","context_window":272000,"max_context_window":872000,"effective_context_window_percent":95},{"slug":"unknown-max","context_window":272000}]}"#;
        assert_eq!(codex_model_max_context(cache, "gpt-6-astra"), Some(872000));
        assert_eq!(codex_model_max_context(cache, "unknown-max"), None);
        assert_eq!(codex_model_max_context(cache, "missing"), None);
        assert_eq!(codex_model_max_context("broken", "gpt-6-astra"), None);
    }

    #[test]
    fn codex_preserves_tokens_and_independent_rate_limit_pools() {
        let text = [
            serde_json::json!({"payload": {"type": "token_count", "info": {
                "total_token_usage": {"total_tokens": 12345},
                "last_token_usage": {"input_tokens": 9000},
                "model_context_window": 258400
            }, "rate_limits": {"limit_id": "codex", "primary": {"used_percent": 10.0, "window_minutes": 10080}}}}),
            serde_json::json!({"payload": {"type": "token_count", "info": null,
                "rate_limits": {"limit_id": "codex", "primary": {"used_percent": 16.0, "window_minutes": 10080}}}}),
            serde_json::json!({"payload": {"type": "token_count", "info": null,
                "rate_limits": {"limit_id": "codex_bengalfox", "limit_name": "GPT-5.3-Codex-Spark",
                    "primary": {"used_percent": 0.0, "window_minutes": 300}}}}),
            serde_json::json!({"payload": {"type": "token_count", "info": null, "rate_limits": null}}),
        ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
        let u = parse_codex_text(&text).expect("usage");
        assert_eq!(u.total_tokens, Some(12345));
        assert_eq!(u.context_tokens, Some(9000));
        assert_eq!(u.context_window, Some(258400));
        assert_eq!(u.rate_limits.len(), 2);
        assert_eq!(u.rate_limits[0].label, "weekly");
        assert_eq!(u.rate_limits[0].used_percent, 16.0);
        assert_eq!(u.rate_limits[1].label, "GPT-5.3-Codex-Spark · 5-hour");
        assert_eq!(u.rate_limits[1].used_percent, 0.0);
    }

    #[test]
    fn codex_uses_freshest_account_limit_across_session_rollouts() {
        let routed_session = [
            serde_json::json!({"timestamp": "2026-09-08T14:29:37Z", "payload": {
                "type": "token_count", "rate_limits": {"limit_id": "codex",
                    "primary": {"used_percent": 16.0, "window_minutes": 10080}}
            }}),
            serde_json::json!({"timestamp": "2026-09-11T05:40:46Z", "payload": {
                "type": "token_count", "rate_limits": {"limit_id": "codex_bengalfox",
                    "limit_name": "GPT-5.3-Codex-Spark",
                    "primary": {"used_percent": 0.0, "window_minutes": 300}}
            }}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        let general_session = serde_json::json!({
            "timestamp": "2026-09-11T05:40:45Z", "payload": {
                "type": "token_count", "rate_limits": {"limit_id": "codex",
                    "primary": {"used_percent": 90.0, "window_minutes": 10080}}
            }
        })
        .to_string();

        let mut limits = codex_rate_limit_snapshots_from_text(&routed_session);
        merge_codex_rate_limit_snapshots(
            &mut limits,
            codex_rate_limit_snapshots_from_text(&general_session),
        );
        let rows = codex_rate_limit_rows(limits);

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label, "weekly");
        assert_eq!(rows[0].used_percent, 90.0);
        assert_eq!(rows[1].label, "GPT-5.3-Codex-Spark · 5-hour");
        assert_eq!(rows[1].used_percent, 0.0);
    }

    #[test]
    fn codex_rollout_uses_the_persisted_id_in_a_shared_worktree() {
        let dir = std::env::temp_dir().join(format!(
            "asm-codex-rollout-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let original_id = "11111111-1111-1111-1111-111111111111";
        let later_id = "22222222-2222-2222-2222-222222222222";
        let original = dir.join(format!("rollout-old-{original_id}.jsonl"));
        let later = dir.join(format!("rollout-new-{later_id}.jsonl"));
        fs::write(
            &original,
            format!(
                r#"{{"type":"session_meta","payload":{{"id":"{original_id}","cwd":"/repo"}}}}"#
            ),
        )
        .unwrap();
        fs::write(
            &later,
            format!(
                r#"{{"type":"session_meta","payload":{{"id":"{later_id}","cwd":"/repo"}}}}"#
            ),
        )
        .unwrap();

        let files = vec![(100, original.clone()), (200, later.clone())];
        let bound = TranscriptContext {
            cwd: PathBuf::from("/repo"),
            started_at_ms: 0,
            native_session_id: Some(original_id.into()),
        };
        assert_eq!(choose_codex_rollout(&bound, files.clone()), Some(original));

        let unbound = TranscriptContext {
            cwd: PathBuf::from("/repo"),
            started_at_ms: 0,
            native_session_id: None,
        };
        assert_eq!(choose_codex_rollout(&unbound, files), Some(later));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn codex_rollout_waits_for_its_own_cwd_instead_of_stealing_a_recent_session() {
        let dir = std::env::temp_dir().join(format!(
            "asm-codex-rollout-cwd-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let other_id = "33333333-3333-3333-3333-333333333333";
        let other = dir.join(format!("rollout-new-{other_id}.jsonl"));
        fs::write(
            &other,
            format!(
                r#"{{"type":"session_meta","payload":{{"id":"{other_id}","cwd":"/other-repo"}}}}"#
            ),
        )
        .unwrap();

        let cx = TranscriptContext {
            cwd: PathBuf::from("/our-repo"),
            started_at_ms: 100,
            native_session_id: None,
        };
        assert_eq!(choose_codex_rollout(&cx, vec![(200, other)]), None);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn codex_rollout_rejects_a_persisted_id_from_another_cwd() {
        let dir = std::env::temp_dir().join(format!(
            "asm-codex-rollout-binding-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let other_id = "44444444-4444-4444-4444-444444444444";
        let other = dir.join(format!("rollout-old-{other_id}.jsonl"));
        fs::write(
            &other,
            format!(
                r#"{{"type":"session_meta","payload":{{"id":"{other_id}","cwd":"/other-repo"}}}}"#
            ),
        )
        .unwrap();

        let cx = TranscriptContext {
            cwd: PathBuf::from("/our-repo"),
            started_at_ms: 100,
            native_session_id: Some(other_id.into()),
        };
        assert_eq!(choose_codex_rollout(&cx, vec![(200, other)]), None);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn codex_replaces_a_cross_cwd_duplicate_with_the_exact_cwd_rollout() {
        let dir = std::env::temp_dir().join(format!(
            "asm-codex-rollout-repair-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let wrong_id = "55555555-5555-5555-5555-555555555555";
        let right_id = "66666666-6666-6666-6666-666666666666";
        let wrong = dir.join(format!("rollout-old-{wrong_id}.jsonl"));
        let right = dir.join(format!("rollout-new-{right_id}.jsonl"));
        fs::write(
            &wrong,
            format!(
                r#"{{"type":"session_meta","payload":{{"id":"{wrong_id}","cwd":"/other-repo"}}}}"#
            ),
        )
        .unwrap();
        fs::write(
            &right,
            format!(
                r#"{{"type":"session_meta","payload":{{"id":"{right_id}","cwd":"/our-repo"}}}}"#
            ),
        )
        .unwrap();

        let cx = TranscriptContext {
            cwd: PathBuf::from("/our-repo"),
            started_at_ms: 100,
            native_session_id: Some(wrong_id.into()),
        };
        assert_eq!(
            codex_replacement_native_id_from(&cx, vec![(300, wrong), (200, right)]),
            Some(right_id.into())
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn window_labels() {
        assert_eq!(window_label(300), "5-hour");
        assert_eq!(window_label(10080), "weekly");
        assert_eq!(window_label(1440), "1-day");
        assert_eq!(window_label(45), "45-min");
    }

    #[test]
    fn parses_oauth_rate_limits_from_limits_array() {
        let v: Value = serde_json::from_str(
            r#"{
                "five_hour": {"utilization": 68.0, "resets_at": "2026-07-04T03:59:59.737001+00:00"},
                "seven_day": {"utilization": 30.0, "resets_at": "2026-07-07T02:59:59.737029+00:00"},
                "limits": [
                    {"kind": "session", "group": "session", "percent": 68,
                     "resets_at": "2026-07-04T03:59:59.737001+00:00", "scope": null},
                    {"kind": "weekly_all", "group": "weekly", "percent": 30,
                     "resets_at": "2026-07-07T02:59:59.737029+00:00", "scope": null},
                    {"kind": "weekly_scoped", "group": "weekly", "percent": 31,
                     "resets_at": "2026-07-07T02:59:59.737362+00:00",
                     "scope": {"model": {"id": null, "display_name": "Fable"}}},
                    {"kind": "unknown_future_kind", "percent": 5}
                ]
            }"#,
        )
        .unwrap();
        let rl = parse_claude_rate_limits(&v);
        assert_eq!(rl.len(), 3);
        assert_eq!(rl[0].label, "5-hour");
        assert_eq!(rl[0].used_percent, 68.0);
        assert_eq!(rl[0].window_minutes, Some(300));
        assert_eq!(rl[1].label, "weekly");
        assert_eq!(rl[2].label, "weekly (Fable)");
        assert_eq!(rl[2].used_percent, 31.0);
    }

    #[test]
    fn parses_oauth_rate_limits_legacy_shape() {
        let v: Value = serde_json::from_str(
            r#"{
                "five_hour": {"utilization": 12.5, "resets_at": "2026-07-03T04:00:00Z"},
                "seven_day": {"utilization": 61.0, "resets_at": "2026-01-20T00:00:00+00:00"},
                "seven_day_opus": {"utilization": null, "resets_at": null},
                "extra_usage": {"is_enabled": false}
            }"#,
        )
        .unwrap();
        let rl = parse_claude_rate_limits(&v);
        assert_eq!(rl.len(), 2);
        assert_eq!(rl[0].label, "5-hour");
        assert_eq!(rl[0].used_percent, 12.5);
        assert_eq!(rl[0].window_minutes, Some(300));
        assert_eq!(rl[0].resets_at, Some(1_783_051_200));
        assert_eq!(rl[1].label, "weekly");
        assert_eq!(rl[1].resets_at, Some(1_768_867_200));
    }

    #[test]
    fn iso8601_parsing() {
        assert_eq!(
            iso8601_to_unix_secs("2026-07-03T04:00:00Z"),
            Some(1_783_051_200)
        );
        // Fractional seconds and a positive offset.
        assert_eq!(
            iso8601_to_unix_secs("2026-07-03T04:30:15.123+02:00"),
            Some(1_783_045_815)
        );
        // Pre-epoch dates stay correct (div_euclid, not integer division).
        assert_eq!(iso8601_to_unix_secs("1969-12-31T23:59:59Z"), Some(-1));
        assert_eq!(iso8601_to_unix_secs("garbage"), None);
    }

    #[test]
    fn parses_pi_session() {
        let text = concat!(
            r#"{"type":"session","version":3,"id":"11111111-2222-3333-4444-555555555555","timestamp":"2026-08-20T10:00:00.000Z","cwd":"/home/x/proj"}"#,
            "\n",
            r#"{"type":"message","id":"a1","parentId":null,"timestamp":"2026-08-20T10:00:01.000Z","message":{"role":"user","content":"hi"}}"#,
            "\n",
            r#"{"type":"message","id":"b2","parentId":"a1","timestamp":"2026-08-20T10:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"hello"}],"provider":"anthropic","model":"claude-sonnet-4-5","usage":{"input":10,"output":50,"cacheRead":1000,"cacheWrite":100,"totalTokens":1160},"stopReason":"stop"}}"#,
            "\n",
            r#"{"type":"message","id":"c3","parentId":"b2","timestamp":"2026-08-20T10:00:09.000Z","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"provider":"anthropic","model":"claude-sonnet-4-5","usage":{"input":2,"output":80,"cacheRead":2000,"cacheWrite":0,"totalTokens":2082},"stopReason":"stop"}}"#,
        );
        let u = parse_pi_text(text).expect("usage");
        assert!(u.available);
        // pi names a model `provider/id`, the same form its `--model` flag takes.
        assert_eq!(u.model.as_deref(), Some("anthropic/claude-sonnet-4-5"));
        // Last turn context = 2 + 2000 + 0.
        assert_eq!(u.context_tokens, Some(2002));
        assert_eq!(u.input_tokens, Some(12));
        assert_eq!(u.output_tokens, Some(130));
        // Cache reads and writes share the client's one "cached" row.
        assert_eq!(u.cached_input_tokens, Some(3100));
        // pi records no window, so none is claimed.
        assert_eq!(u.context_window, None);
        assert_eq!(u.updated_at.as_deref(), Some("2026-08-20T10:00:09.000Z"));
    }

    #[test]
    fn pi_session_without_assistant_turn_has_no_usage() {
        // A session whose only entries are the header and the opening prompt has
        // nothing to report — `None`, not a zeroed reading.
        let text = concat!(
            r#"{"type":"session","version":3,"id":"u","cwd":"/home/x/proj"}"#,
            "\n",
            r#"{"type":"message","id":"a1","parentId":null,"message":{"role":"user","content":"hi"}}"#,
        );
        assert!(parse_pi_text(text).is_none());
    }

    #[test]
    fn pi_provider_follows_a_model_switch() {
        let turn = r#"{"type":"message","message":{"role":"assistant","provider":"anthropic","model":"m","usage":{"input":1}}}"#;
        let switch = r#"{"type":"model_change","provider":"ollama-cloud","modelId":"glm-5.4"}"#;
        // Text that merely quotes the key is not an entry about the model.
        let user = r#"{"type":"message","message":{"role":"user","content":"\"provider\"","provider":"x"}}"#;
        let provider = |lines: &[&str]| pi_session_provider(&lines.join("\n"));
        assert_eq!(provider(&[turn, switch, user]).as_deref(), Some("ollama-cloud"));
        assert_eq!(provider(&[switch, turn]).as_deref(), Some("anthropic"));
        assert_eq!(provider(&[user]), None);
    }

    #[test]
    fn pi_account_usage_joins_the_session_or_stands_alone() {
        let account = || AccountUsage {
            provider: "Ollama Cloud",
            windows: vec![RateLimitWindow {
                label: "5-hour".into(),
                used_percent: 1.5,
                window_minutes: Some(300),
                resets_at: None,
            }],
            balances: Vec::new(),
        };
        let tokens = || AgentUsage {
            available: true,
            input_tokens: Some(7),
            note: Some("Tokens.".into()),
            ..Default::default()
        };

        let both = with_account_usage(Some(tokens()), Some(Ok(account()))).unwrap();
        assert_eq!(both.input_tokens, Some(7));
        assert_eq!(both.rate_limits.len(), 1);
        assert_eq!(both.provider.as_deref(), Some("Ollama Cloud"));
        assert!(both.note.unwrap().starts_with("Tokens. "));

        // Before the first turn the limits are shown on their own.
        let early = with_account_usage(None, Some(Ok(account()))).unwrap();
        assert!(early.available);
        assert_eq!(early.input_tokens, None);

        // A provider that can't be read leaves the tokens and says why.
        let failed = with_account_usage(Some(tokens()), Some(Err("No login.".into()))).unwrap();
        assert!(failed.available && failed.rate_limits.is_empty());
        assert_eq!(failed.note.as_deref(), Some("Tokens. No login."));
        let nothing = with_account_usage(None, Some(Err("No login.".into()))).unwrap();
        assert!(!nothing.available);
        assert_eq!(nothing.note.as_deref(), Some("No login."));

        assert!(with_account_usage(None, None).is_none());
    }

    #[test]
    fn pi_dir_encoding() {
        // Leading slash dropped, separators to `-`, wrapped in `--…--`, dots kept.
        assert_eq!(
            encode_pi_dir(Path::new("/home/sakuya/dev/agent.workspace")),
            "--home-sakuya-dev-agent.workspace--"
        );
        // Windows: the drive colon and each separator both become `-`, so the
        // drive letter is followed by two of them.
        assert_eq!(
            encode_pi_dir(Path::new("C:\\Users\\x")),
            "--C--Users-x--"
        );
    }

    #[test]
    fn claude_dir_encoding() {
        assert_eq!(
            encode_claude_dir(Path::new("/home/sakuya/dev/agent-workspace")),
            "-home-sakuya-dev-agent-workspace"
        );
    }

    // ---------- Antigravity (agy) ----------

    /// A user turn, a tool call, its result and the closing reply, as agy 1.5.10
    /// writes them (tool args in the compact transcript are JSON-encoded strings).
    const AGY: &str = concat!(
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-18T07:03:57Z","content":"<USER_REQUEST>\nedit notes\n</USER_REQUEST>"}"#,
        "\n",
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-18T07:03:57Z","model":"gemini-3.8-flash-low","input_tokens":8916,"cache_read_tokens":0,"output_tokens":127,"tool_calls":[{"name":"write_file","args":{"Path":"\"/r/notes.md\""}}]}"#,
        "\n",
        r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-18T07:03:59Z","content":"Created file."}"#,
        "\n",
        r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-18T07:04:00Z","model":"gemini-4-carbon-medium","input_tokens":2359,"cache_read_tokens":7086,"output_tokens":1,"content":"ok"}"#,
    );

    #[test]
    fn parses_agy_transcript() {
        let u = parse_agy_text(AGY).expect("usage");
        assert!(u.available);
        // The same sums `agy -p --output-format json` reports for the run.
        assert_eq!(u.input_tokens, Some(8916 + 2359));
        assert_eq!(u.cached_input_tokens, Some(7086));
        assert_eq!(u.output_tokens, Some(128));
        // Context is the last turn's prompt: fresh plus cached.
        assert_eq!(u.context_tokens, Some(2359 + 7086));
        // The latest model wins (`/model` mid-conversation), and no window is claimed.
        assert_eq!(u.model.as_deref(), Some("gemini-4-carbon-medium"));
        assert_eq!(u.context_window, None);
        assert_eq!(u.updated_at.as_deref(), Some("2026-11-18T07:04:00Z"));
    }

    #[test]
    fn agy_transcript_without_a_model_turn_has_no_usage() {
        let first = AGY.lines().next().unwrap();
        assert!(parse_agy_text(first).is_none());
    }

    #[test]
    fn file_uris_decode_to_local_paths() {
        assert_eq!(
            file_uri_path("file:///home/x/my%20repo%23%E2%82%AC").as_deref(),
            Some("/home/x/my repo#€")
        );
        assert_eq!(file_uri_path("file://localhost/srv/w").as_deref(), Some("/srv/w"));
        assert_eq!(
            file_uri_path("file:///C:/Users/x%20y").as_deref(),
            Some("C:/Users/x y")
        );
        assert_eq!(file_uri_path("https://example.com/x"), None);
        // A stray or truncated escape is kept as written.
        assert_eq!(percent_decode("100%-%4"), "100%-%4");
        assert!(same_dir("/w/repo/", Path::new("/w/repo")));
        assert!(!same_dir("/w/repo2", Path::new("/w/repo")));
    }

    /// agy's index, reduced to the columns read here plus `nesting_depth`.
    fn agy_index_db(rows: &[(&str, &str, &str, &str, i64)]) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id text, title text NOT NULL \
             DEFAULT '', workspace_uris text NOT NULL, last_modified_time datetime NOT NULL, \
             nesting_depth integer NOT NULL DEFAULT 0)",
        )
        .unwrap();
        for (id, title, uris, modified, depth) in rows {
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![id, title, uris, modified, depth],
            )
            .unwrap();
        }
        conn
    }

    fn write_agy_transcript(dir: &Path, id: &str, created: &str) {
        let path = agy_transcript_path(dir, id).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A first line far longer than the head that is sniffed for its time.
        let prompt = "x".repeat(10_000);
        fs::write(
            &path,
            format!(
                r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"{created}","content":"{prompt}"}}"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn agy_index_reads_top_level_conversations_only() {
        let conn = agy_index_db(&[
            ("main", "Fix it", r#"["file:///w"]"#, "2026-11-18 06:52:37.28+00:00", 0),
            ("sub", "", r#"["file:///w"]"#, "2026-11-18 06:53:00+00:00", 1),
        ]);
        let rows = agy_index_rows(&conn).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "main");
        assert_eq!(rows[0].title, "Fix it");
        assert_eq!(rows[0].workspaces, vec!["file:///w".to_string()]);
        assert_eq!(rows[0].modified_ms, 1_794_984_757_000);
        // A schema this doesn't fit (another agy version) degrades to None.
        let other = rusqlite::Connection::open_in_memory().unwrap();
        assert_eq!(agy_index_rows(&other), None);
    }

    #[test]
    fn agy_conversation_is_the_newest_created_here_since_the_session_started() {
        let dir = std::env::temp_dir().join(format!("asm-agy-{}", uuid::Uuid::new_v4()));
        let started = iso8601_to_unix_secs("2026-11-18T07:00:00Z").unwrap() * 1000;
        // Created before the session — however recently modified — is another
        // session's; the session's own two are told apart by modification.
        write_agy_transcript(&dir, "old", "2026-11-18T06:00:00Z");
        write_agy_transcript(&dir, "mine-1", "2026-11-18T07:01:00Z");
        write_agy_transcript(&dir, "mine-2", "2026-11-18T07:02:00Z");
        write_agy_transcript(&dir, "elsewhere", "2026-11-18T07:03:00Z");
        let conn = agy_index_db(&[
            ("old", "", r#"["file:///w/repo"]"#, "2026-11-18 07:09:00+00:00", 0),
            ("mine-1", "First", r#"["file:///w/repo"]"#, "2026-11-18 07:05:00+00:00", 0),
            // A workspace with an extra `--add-dir` folder still matches.
            (
                "mine-2",
                "Second",
                r#"["file:///w/repo","file:///w/.instructions/s"]"#,
                "2026-11-18 07:06:00+00:00",
                0,
            ),
            ("elsewhere", "", r#"["file:///w/other"]"#, "2026-11-18 07:08:00+00:00", 0),
            // In the index, but its transcript hasn't been written yet.
            ("unwritten", "", r#"["file:///w/repo"]"#, "2026-11-18 07:07:00+00:00", 0),
        ]);
        let rows = agy_index_rows(&conn).unwrap();
        let pick = |rows: &[AgyIndexRow], cwd: &str| {
            choose_agy_conversation(&dir, Path::new(cwd), started - SLACK_MS, rows.to_vec())
                .map(|c| (c.id, c.title))
        };
        assert_eq!(
            pick(&rows, "/w/repo"),
            Some(("mine-2".to_string(), "Second".to_string()))
        );
        assert_eq!(pick(&rows, "/w/nothing-here"), None);
        // Only the pre-session conversation exists yet: wait rather than steal it.
        let only_old: Vec<_> = rows.iter().filter(|r| r.id == "old").cloned().collect();
        assert_eq!(pick(&only_old, "/w/repo"), None);
        assert_eq!(agy_transcript_path(&dir, "../escape"), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_agy_rate_limits_from_usage_json() {
        let v: Value = serde_json::from_str(
            r#"{
                "conversation_id": "",
                "status": "SUCCESS",
                "command": {
                    "name": "usage",
                    "data": {
                        "groups": [
                            {
                                "name": "Gemini Models",
                                "buckets": [
                                    {
                                        "id": "gemini-weekly",
                                        "name": "Weekly Limit Remaining",
                                        "window": "weekly",
                                        "remaining_fraction": 0.775,
                                        "reset_time": "2026-12-24T05:44:06Z"
                                    },
                                    {
                                        "id": "gemini-5h",
                                        "name": "Five Hour Limit Remaining",
                                        "window": "5h",
                                        "remaining_fraction": 0.8,
                                        "reset_time": "2026-12-18T08:07:50Z"
                                    }
                                ]
                            },
                            {
                                "name": "Claude and GPT models",
                                "buckets": [
                                    {
                                        "id": "3p-weekly",
                                        "name": "Weekly Limit Remaining",
                                        "window": "weekly",
                                        "remaining_fraction": 1
                                    },
                                    {
                                        "id": "3p-5h",
                                        "name": "Five Hour Limit Remaining",
                                        "window": "5h",
                                        "remaining_fraction": 1
                                    }
                                ]
                            }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();

        let rl = parse_agy_rate_limits(&v);
        assert_eq!(rl.len(), 4);
        // Shorter window first within each pool, keeping agy's group order.
        assert_eq!(rl[0].label, "Gemini Models · 5-hour");
        assert!((rl[0].used_percent - 20.0).abs() < 1e-9);
        assert_eq!(rl[0].window_minutes, Some(300));
        assert_eq!(rl[0].resets_at, iso8601_to_unix_secs("2026-12-18T08:07:50Z"));

        assert_eq!(rl[1].label, "Gemini Models · weekly");
        assert!((rl[1].used_percent - 22.5).abs() < 1e-9);
        assert_eq!(rl[1].window_minutes, Some(10_080));
        assert_eq!(rl[1].resets_at, iso8601_to_unix_secs("2026-12-24T05:44:06Z"));

        assert_eq!(rl[2].label, "Claude and GPT models · 5-hour");
        assert_eq!(rl[2].used_percent, 0.0);
        assert_eq!(rl[2].window_minutes, Some(300));
        assert_eq!(rl[2].resets_at, None);

        assert_eq!(rl[3].label, "Claude and GPT models · weekly");
        assert_eq!(rl[3].used_percent, 0.0);
        assert_eq!(rl[3].window_minutes, Some(10_080));
        assert_eq!(rl[3].resets_at, None);
    }

    #[test]
    fn agy_rate_limits_skips_unmetered_buckets_and_errors() {
        let failed: Value = serde_json::from_str(
            r#"{"status":"ERROR","command":{"name":"usage","data":{"groups":[{"name":"G","buckets":[{"window":"5h","remaining_fraction":0.5}]}]}}}"#,
        )
        .unwrap();
        assert!(parse_agy_rate_limits(&failed).is_empty());

        let other_cmd: Value = serde_json::from_str(
            r#"{"status":"SUCCESS","command":{"name":"models","data":{"groups":[{"name":"G","buckets":[{"window":"5h","remaining_fraction":0.5}]}]}}}"#,
        )
        .unwrap();
        assert!(parse_agy_rate_limits(&other_cmd).is_empty());

        let mixed: Value = serde_json::from_str(
            r#"{
                "status": "SUCCESS",
                "command": {
                    "name": "usage",
                    "data": {
                        "groups": [
                            {"name": "Shared Pool"},
                            {
                                "name": "Custom",
                                "buckets": [
                                    {"id": "missing-frac", "window": "5h"},
                                    {"id": "count-only", "window": "daily", "remaining_amount": 42},
                                    {"id": "clamped-high", "window": "45m", "remaining_fraction": 1.5},
                                    {"id": "clamped-low", "window": "daily", "remaining_fraction": -0.2},
                                    {"id": "fallback-name", "name": "Monthly", "remaining_fraction": 0.25}
                                ]
                            }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
        let rl = parse_agy_rate_limits(&mixed);
        assert_eq!(rl.len(), 3);
        assert_eq!(rl[0].label, "Custom · 45-min");
        assert_eq!(rl[0].used_percent, 0.0);
        assert_eq!(rl[0].window_minutes, Some(45));

        assert_eq!(rl[1].label, "Custom · 1-day");
        assert_eq!(rl[1].used_percent, 100.0);
        assert_eq!(rl[1].window_minutes, Some(1_440));

        assert_eq!(rl[2].label, "Custom · Monthly");
        assert!((rl[2].used_percent - 75.0).abs() < 1e-9);
        assert_eq!(rl[2].window_minutes, None);
    }

    #[test]
    fn combine_agy_usage_merges_transcript_and_account_limits() {
        let limit = || RateLimitWindow {
            label: "Gemini Models · 5-hour".into(),
            used_percent: 25.0,
            window_minutes: Some(300),
            resets_at: Some(1_800_000_000),
        };

        // Transcript + account limits.
        let both = combine_agy_usage(parse_agy_text(AGY), vec![limit()]).expect("usage");
        assert!(both.available);
        assert_eq!(both.input_tokens, Some(8916 + 2359));
        assert_eq!(both.rate_limits.len(), 1);
        assert!(both.note.as_deref().unwrap().contains("Rate limits are account-wide."));

        // Transcript only (e.g. older agy or API key without account quota).
        let transcript_only = combine_agy_usage(parse_agy_text(AGY), vec![]).expect("usage");
        assert!(transcript_only.rate_limits.is_empty());
        assert!(!transcript_only.note.as_deref().unwrap().contains("account-wide"));

        // Fresh session with no transcript yet, but account limits are available.
        let limits_only = combine_agy_usage(None, vec![limit()]).expect("usage");
        assert!(limits_only.available);
        assert_eq!(limits_only.input_tokens, None);
        assert_eq!(limits_only.rate_limits.len(), 1);
        assert!(limits_only.note.as_deref().unwrap().contains("No transcript found"));

        // Neither transcript nor limits.
        assert!(combine_agy_usage(None, vec![]).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn fetch_agy_rate_limits_runs_usage_json_scrubs_env_and_checks_exit_status() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("asm-agy-usage-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let ok_bin = dir.join("agy-ok");
        fs::write(
            &ok_bin,
            r#"#!/bin/sh
[ "$1" = "usage" ] && [ "$2" = "--json" ] || exit 2
[ -z "${ANTIGRAVITY_LS_ADDRESS:-}" ] && [ -z "${ANTIGRAVITY_CSRF_TOKEN:-}" ] || exit 3
printf 'Fetching usage...\n' >&2
printf '%s\n' '{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":0.9,"reset_time":"2026-12-18T08:00:00Z"}]}]}}}'
"#,
        )
        .unwrap();
        let mut perms = fs::metadata(&ok_bin).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&ok_bin, perms).unwrap();

        let fail_bin = dir.join("agy-fail");
        fs::write(
            &fail_bin,
            r#"#!/bin/sh
printf '%s\n' '{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":0.9}]}]}}}'
exit 2
"#,
        )
        .unwrap();
        let mut perms = fs::metadata(&fail_bin).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fail_bin, perms).unwrap();

        let rl = fetch_agy_rate_limits_from(ok_bin.to_str().unwrap()).expect("rate limits");
        assert_eq!(rl.len(), 1);
        assert_eq!(rl[0].label, "Gemini Models · 5-hour");
        assert!((rl[0].used_percent - 10.0).abs() < 1e-9);
        assert_eq!(rl[0].window_minutes, Some(300));
        assert_eq!(rl[0].resets_at, iso8601_to_unix_secs("2026-12-18T08:00:00Z"));

        assert!(fetch_agy_rate_limits_from(fail_bin.to_str().unwrap()).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
