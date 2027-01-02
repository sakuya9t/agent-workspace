//! Links to local files in an agent's replies, for the terminal's host-file
//! links.
//!
//! Codex 0.177 draws a Markdown link to a local file, `[app.py](/abs/app.py:12)`,
//! as its label alone: underlined, with no target and no OSC 8 hyperlink. That
//! holds under every `file_opener` and every terminal it recognizes; only web
//! links get a hyperlink. So the path never reaches the terminal, and the client
//! can't find it on screen the way it finds a printed path
//! (`client/src/terminalPaths.ts`). The agent's own rollout still has it. (0.180
//! does hyperlink the label, to `file://<host>/…`, which the client reads.)
//! This lists the label → target pairs of the latest replies, and the client
//! links underlined text that matches a label (`terminalLinks.ts`).

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use super::usage::{codex_rollout_path, TranscriptContext};

/// How much of the end of a transcript is read. A link the user can still see
/// is in one of the latest replies, and a rollout can run to hundreds of MB.
const TAIL_BYTES: u64 = 4 * 1024 * 1024;

/// Most links returned, newest first.
const MAX_LINKS: usize = 500;

/// One Markdown link to a local file, as an agent wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileLink {
    /// The label as the TUI shows it: emphasis and code marks dropped,
    /// whitespace collapsed.
    pub label: String,
    /// The target without `<…>` or a `:line[:col]` / `#L12` location. Relative
    /// to the session's working directory unless absolute, like any path the
    /// terminal prints.
    pub target: String,
}

/// The file links in a Codex session's latest replies, newest first, one per
/// label. `None` when no rollout can be matched to the session.
pub fn codex_file_links(cx: &TranscriptContext) -> Option<Vec<FileLink>> {
    let path = codex_rollout_path(cx)?;
    let text = read_tail(&path, TAIL_BYTES)?;
    Some(newest_per_label(
        codex_replies(&text).iter().flat_map(|t| markdown_file_links(t)),
    ))
}

/// The last `max` bytes of `path`, from the first whole line in them.
fn read_tail(path: &Path, max: u64) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(max);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    if start == 0 {
        return Some(text);
    }
    // The first line was cut by the seek; drop it.
    Some(text.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or_default())
}

/// The text of every reply in a rollout, in order. Codex records a reply as a
/// `response_item` assistant message; older versions also sent an
/// `agent_message` event with the same text, which only repeats its links.
fn codex_replies(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let p = &v["payload"];
        match (v["type"].as_str(), p["type"].as_str()) {
            (Some("response_item"), Some("message")) if p["role"] == "assistant" => {
                for c in p["content"].as_array().into_iter().flatten() {
                    if let Some(t) = c["text"].as_str() {
                        out.push(t.to_string());
                    }
                }
            }
            (Some("event_msg"), Some("agent_message")) => {
                if let Some(t) = p["message"].as_str() {
                    out.push(t.to_string());
                }
            }
            _ => {}
        }
    }
    out
}

/// Keep the newest link for each label (a label the agent reused names the
/// file it meant most recently), newest first.
fn newest_per_label(links: impl Iterator<Item = FileLink>) -> Vec<FileLink> {
    let all: Vec<FileLink> = links.collect();
    let mut seen = HashSet::new();
    all.into_iter()
        .rev()
        .filter(|l| seen.insert(l.label.clone()))
        .take(MAX_LINKS)
        .collect()
}

/// Every `[label](target)` in `text` whose target is a local path, in order.
/// Web links (`https://…`), mail links and in-page anchors are left out: the
/// TUI gives those a real hyperlink, or they name no file.
pub(crate) fn markdown_file_links(text: &str) -> Vec<FileLink> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(rel) = text[from..].find("](") {
        let close = from + rel;
        from = close + 2;
        let Some(open) = label_start(&text[..close]) else {
            continue;
        };
        let Some((target, len)) = link_target(&text[close + 2..]) else {
            continue;
        };
        from = close + 2 + len;
        let label = clean_label(&text[open + 1..close]);
        if let (false, Some(target)) = (label.is_empty(), local_target(target)) {
            out.push(FileLink { label, target });
        }
    }
    out
}

/// Where the `[` that `]` at the end of `before` closes is, nesting counted.
/// A label stays on one line.
fn label_start(before: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in before.char_indices().rev() {
        match c {
            ']' => depth += 1,
            '[' if depth == 0 => return Some(i),
            '[' => depth -= 1,
            '\n' => return None,
            _ => {}
        }
    }
    None
}

/// The target at the start of `rest` (just after `](`) and how many bytes the
/// link takes from there through its `)`: `<any target>)`, or a target up to
/// whitespace (a title may follow) or the `)` that balances it.
fn link_target(rest: &str) -> Option<(&str, usize)> {
    if let Some(inner) = rest.strip_prefix('<') {
        let end = inner.find(['>', '\n'])?;
        if !inner[end..].starts_with(">)") {
            return None;
        }
        return Some((&inner[..end], end + 3));
    }
    let mut depth = 0usize;
    let mut end = None;
    for (i, c) in rest.char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => {
                let target = &rest[..end.unwrap_or(i)];
                return Some((target, i + 1));
            }
            ')' => depth -= 1,
            '\n' => return None,
            c if c.is_whitespace() && end.is_none() => end = Some(i),
            _ => {}
        }
    }
    None
}

/// The label as the TUI draws it: no `*`/`_` emphasis or code marks around
/// words, whitespace collapsed.
fn clean_label(label: &str) -> String {
    label
        .split_whitespace()
        .map(|w| w.trim_matches(|c| matches!(c, '*' | '`' | '_')))
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A link target that names a local file, without its location, or `None`.
fn local_target(target: &str) -> Option<String> {
    let mut t = target.trim();
    if let Some(rest) = t.strip_prefix("file://") {
        // file:///abs or file://localhost/abs; another host isn't ours.
        t = rest.strip_prefix("localhost").unwrap_or(rest);
        if !t.starts_with('/') {
            return None;
        }
    }
    if t.is_empty() || t.starts_with('#') || t.contains("://") || t.starts_with("mailto:") {
        return None;
    }
    // `#L12` / `#L12-L20`: a place in the file, not part of its name.
    if let Some((name, frag)) = t.rsplit_once('#') {
        if frag.starts_with('L') {
            t = name;
        }
    }
    // `:12` / `:12:5`, as Codex's own instructions spell a line.
    for _ in 0..2 {
        match t.rsplit_once(':') {
            Some((name, n)) if !name.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
                t = name
            }
            _ => break,
        }
    }
    (!t.is_empty()).then(|| t.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(label: &str, target: &str) -> FileLink {
        FileLink {
            label: label.into(),
            target: target.into(),
        }
    }

    #[test]
    fn finds_local_links_and_skips_web_ones() {
        // What Codex wrote in session 66209ac8, plus the forms its own
        // instructions ask for.
        let text = "Use Image to 3D with [Momo’s front reference](assets/momo-vroid-starter-pack/references/momo-front.png). \
            See [app.py](/abs/path/app.py:12), [**My Report.md**](</abs/My Project/My Report.md:3>) and \
            [Tripo API account](https://developers.tripo3d.ai/) or [top](#top) or [mail](mailto:a@b.c).";
        assert_eq!(
            markdown_file_links(text),
            vec![
                link("Momo’s front reference", "assets/momo-vroid-starter-pack/references/momo-front.png"),
                link("app.py", "/abs/path/app.py"),
                link("My Report.md", "/abs/My Project/My Report.md"),
            ]
        );
    }

    #[test]
    fn handles_nesting_titles_and_odd_targets() {
        let text = "[a [b] c](x/(1).md) [t](y.md \"Title\") [l](/f.rs#L4-L9) [u](file:///tmp/u.txt) \
            [h](file://otherhost/x) [broken](no-close [](empty.md) [not a link] (z.md)";
        assert_eq!(
            markdown_file_links(text),
            vec![
                link("a [b] c", "x/(1).md"),
                link("t", "y.md"),
                link("l", "/f.rs"),
                link("u", "/tmp/u.txt"),
            ]
        );
    }

    #[test]
    fn reads_codex_replies_newest_first_one_per_label() {
        let reply = |text: &str| {
            serde_json::json!({
                "type": "response_item",
                "payload": {"type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": text}]}
            })
            .to_string()
        };
        let rollout = [
            reply("old [report](old/report.md) and [a](a.md)"),
            serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "[u](user.md)"}]}})
            .to_string(),
            serde_json::json!({"type": "event_msg", "payload": {"type": "agent_message",
                "message": "[b](b.md)"}})
            .to_string(),
            reply("new [report](new/report.md)"),
        ]
        .join("\n");
        let links = newest_per_label(codex_replies(&rollout).iter().flat_map(|t| markdown_file_links(t)));
        assert_eq!(
            links,
            vec![link("report", "new/report.md"), link("b", "b.md"), link("a", "a.md")]
        );
    }

    #[test]
    fn a_tail_read_starts_at_a_whole_line() {
        let dir = std::env::temp_dir().join(format!("asm-file-links-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("r.jsonl");
        std::fs::write(&path, "first line\nsecond line\nthird\n").unwrap();
        assert_eq!(read_tail(&path, 1000).as_deref(), Some("first line\nsecond line\nthird\n"));
        // 15 bytes from the end land inside "second line".
        assert_eq!(read_tail(&path, 15).as_deref(), Some("third\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
