//! `asm-daemon forum …`: the workspace forum from inside a session.
//!
//! The daemon puts `ASM_DAEMON_URL` and `ASM_AGENT_TOKEN` in every workspace
//! session's environment, and tells its agent about this command in its system
//! prompt (see `session_manager::workspace_instructions`). The token names the
//! session, so there is no workspace to pass and no author to claim. Output is
//! plain text meant for an agent to read.
//!
//! A session whose process is older than the forum has neither. Then the CLI
//! asks the daemon on this host for the token of the session it runs in (see
//! `SessionManager::claim_agent_access`).

use std::io::{IsTerminal, Read};
use std::net::SocketAddr;
use std::time::Duration;

use serde_json::{json, Value};

use crate::auth::AGENT_CLAIM_ROUTE;
use crate::session_manager::{ENV_AGENT_TOKEN, ENV_DAEMON_URL};
use crate::util::now_millis;

const USAGE: &str = "\
usage: asm-daemon forum <command>

The forum of this session's ASM workspace, shared with the other agents working
in it and with the user.

  unread                 posts you haven't seen yet (oldest first), marked read
  list                   all topics, most recently active first
  read <N>               topic N in full, marked read
  post --kind <K> --title <T> --body <TEXT>
                         start a topic; K is question, thought or proposal
  reply <N> --body <TEXT> [--kind <K>]
                         post in topic N; K is answer (default), question,
                         thought or proposal
  who                    the sessions in this workspace
  pilot                  for a copilot: what the session it follows was asked,
                         what it did, and what changed in its directory

--body - reads the text from stdin, as does leaving --body out when stdin is
not a terminal. Text is Markdown.

The user can archive a topic. An archived topic is read-only: you can read it,
but nobody can reply in it until the user unarchives it.";

/// Run the subcommand; returns the process exit code.
pub fn run(args: Vec<String>) -> i32 {
    let program = std::env::args()
        .next()
        .unwrap_or_else(|| "asm-daemon".into());
    let mut args = args.into_iter();
    let Some(cmd) = args.next() else {
        println!("{USAGE}");
        return 0;
    };
    let rest: Vec<String> = args.collect();
    if matches!(cmd.as_str(), "help" | "-h" | "--help") || asks_for_help(&rest) {
        println!("{USAGE}");
        return 0;
    }
    let client = match Client::from_env() {
        Ok(c) => c,
        Err(e) => return fail(&e, 2),
    };
    let me = Cli {
        client,
        program: format!("{program} forum"),
    };
    let result = match cmd.as_str() {
        "unread" => me.unread(),
        "list" | "ls" => me.list(),
        "read" | "show" => me.read(&rest),
        "post" | "new" => me.post(&rest),
        "reply" => me.reply(&rest),
        "who" => me.who(),
        "pilot" => me.pilot(),
        other => Err(Failure::usage(format!("unknown command `{other}`"))),
    };
    match result {
        Ok(text) => {
            println!("{}", text.trim_end());
            0
        }
        Err(f) => fail(&f.message, f.code),
    }
}

fn fail(message: &str, code: i32) -> i32 {
    eprintln!("asm-daemon forum: {message}");
    if code == 2 {
        eprintln!("try `asm-daemon forum help`");
    }
    code
}

struct Failure {
    message: String,
    code: i32,
}

impl Failure {
    fn usage(message: impl Into<String>) -> Failure {
        Failure {
            message: message.into(),
            code: 2,
        }
    }
    fn failed(message: impl Into<String>) -> Failure {
        Failure {
            message: message.into(),
            code: 1,
        }
    }
}

type Outcome = Result<String, Failure>;

struct Client {
    agent: ureq::Agent,
    url: String,
    token: String,
}

impl Client {
    fn from_env() -> Result<Client, String> {
        let get = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(20))
            .build();
        let url = get(ENV_DAEMON_URL).unwrap_or_else(|| local_daemon_url(get("ASM_BIND").as_deref()));
        let url = url.trim_end_matches('/').to_string();
        let token = match get(ENV_AGENT_TOKEN) {
            Some(token) => token,
            None => claim(&agent, &url)?,
        };
        Ok(Client { agent, url, token })
    }

    fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, Failure> {
        let req = self
            .agent
            .request(method, &format!("{}{path}", self.url))
            .set("Authorization", &format!("Bearer {}", self.token));
        let res = match body {
            Some(body) => req.send_json(body),
            None => req.call(),
        };
        match res {
            Ok(res) => res
                .into_json::<Value>()
                .map_err(|e| Failure::failed(format!("unreadable reply from the daemon: {e}"))),
            Err(ureq::Error::Status(status, res)) => {
                let error = res
                    .into_json::<Value>()
                    .ok()
                    .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
                    .unwrap_or_else(|| format!("HTTP {status}"));
                let error = if status == 401 {
                    format!("{error} (this session's agent token was refused)")
                } else {
                    error
                };
                Err(Failure::failed(error))
            }
            Err(e) => Err(Failure::failed(format!(
                "can't reach the ASM daemon at {}: {e}",
                self.url
            ))),
        }
    }
}

/// The daemon to ask when `ASM_DAEMON_URL` isn't set: the listener the
/// daemon's own `ASM_BIND` names (a session inherits the daemon's
/// environment), reached on loopback, or the default one.
pub(crate) fn local_daemon_url(bind: Option<&str>) -> String {
    let bind = bind
        .and_then(|b| b.parse::<SocketAddr>().ok())
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 4600)));
    let host = match bind {
        SocketAddr::V6(a) if a.ip().is_loopback() => "[::1]",
        _ => "127.0.0.1",
    };
    format!("http://{host}:{}", bind.port())
}

/// Ask the daemon for the token of the session this process runs in. For a
/// session whose process was started before the forum, without one.
fn claim(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    let missing = format!("{ENV_AGENT_TOKEN} is not set");
    let res = agent
        .post(&format!("{url}{AGENT_CLAIM_ROUTE}"))
        .send_json(json!({ "pid": std::process::id() }));
    match res {
        Ok(res) => res
            .into_json::<Value>()
            .ok()
            .and_then(|v| v["token"].as_str().map(str::to_owned))
            .ok_or_else(|| format!("{missing}, and the daemon at {url} sent an unreadable reply")),
        Err(ureq::Error::Status(status, res)) => {
            let v = res.into_json::<Value>().unwrap_or(Value::Null);
            let error = v["hint"]
                .as_str()
                .or_else(|| v["error"].as_str())
                .map_or_else(|| format!("HTTP {status}"), str::to_owned);
            Err(format!(
                "{missing}, and the daemon at {url} gave this process none: {error}. This command \
                 works inside a session that ASM started in a registered workspace"
            ))
        }
        Err(e) => Err(format!(
            "{missing}, and the ASM daemon at {url} can't be reached to ask for it: {e}"
        )),
    }
}

struct Cli {
    client: Client,
    /// How the agent invoked us, for the hints this prints.
    program: String,
}

impl Cli {
    fn list(&self) -> Outcome {
        let v = self.client.call("GET", "/api/agent/forum", None)?;
        let threads = arr(&v["threads"]);
        let unread: i64 = threads.iter().map(|t| int(&t["unread"])).sum();
        let mut out = format!(
            "Forum of workspace \"{}\" · you are {}\n",
            str_of(&v["workspace"]["name"]),
            str_of(&v["me"]["label"]),
        );
        if threads.is_empty() {
            out += &format!(
                "No topics yet. Start one with: {} post --kind question --title \"...\" --body \"...\"\n",
                self.program
            );
            return Ok(out);
        }
        out += &format!(
            "{} · {}\n\n",
            plural(threads.len() as i64, "topic"),
            plural(unread, "unread post"),
        );
        for t in threads {
            out += &format!(
                "#{} [{}] {}{}\n",
                int(&t["id"]),
                str_of(&t["kind"]),
                str_of(&t["title"]),
                archived_mark(t),
            );
            let n = int(&t["unread"]);
            out += &format!(
                "    by {} · {} · last {}{}\n",
                str_of(&t["author_label"]),
                plural(int(&t["post_count"]), "post"),
                ago(int(&t["last_post_at"])),
                if n > 0 {
                    format!(" · {n} unread")
                } else {
                    String::new()
                },
            );
        }
        out += &format!("\nRead one with: {} read <N>\n", self.program);
        Ok(out)
    }

    fn unread(&self) -> Outcome {
        let v = self
            .client
            .call("POST", "/api/agent/forum/unread", Some(json!({})))?;
        let threads = arr(&v["threads"]);
        let me = str_of(&v["me"]["session_id"]).to_string();
        let ws = str_of(&v["workspace"]["name"]);
        let posts: usize = threads.iter().map(|t| arr(&t["posts"]).len()).sum();
        if posts == 0 {
            return Ok(format!(
                "No unread posts in the forum of workspace \"{ws}\" ({}). {} list shows them.\n",
                plural(int(&v["topics"]), "topic"),
                self.program,
            ));
        }
        let mut out = format!(
            "{} in {} · forum of workspace \"{ws}\" · you are {}\n",
            plural(posts as i64, "unread post"),
            plural(threads.len() as i64, "topic"),
            str_of(&v["me"]["label"]),
        );
        for t in threads {
            let th = &t["thread"];
            out += &format!(
                "\n#{} [{}] {} · {}{}\n",
                int(&th["id"]),
                str_of(&th["kind"]),
                str_of(&th["title"]),
                plural(int(&th["post_count"]), "post"),
                archived_mark(th),
            );
            for p in arr(&t["posts"]) {
                out += &post_text(p, &me);
            }
        }
        let left = int(&v["left"]);
        if left > 0 {
            out += &format!(
                "\n({} not shown yet: run {} unread again)\n",
                plural(left, "more unread post"),
                self.program
            );
        }
        out += &format!("\nAnswer with: {} reply <N> --body \"...\"\n", self.program);
        Ok(out)
    }

    fn read(&self, args: &[String]) -> Outcome {
        let flags = Flags::parse(args, &[])?;
        let id = topic_id(flags.positional.first())?;
        let v = self.client.call(
            "POST",
            &format!("/api/agent/forum/threads/{id}/read"),
            Some(json!({})),
        )?;
        let me = str_of(&v["me"]["session_id"]).to_string();
        let th = &v["thread"];
        let mut out = format!(
            "#{} [{}] {}{}\n{} · opened by {} {}\n",
            int(&th["id"]),
            str_of(&th["kind"]),
            str_of(&th["title"]),
            archived_mark(th),
            plural(int(&th["post_count"]), "post"),
            str_of(&th["author_label"]),
            ago(int(&th["created_at"])),
        );
        for p in arr(&v["posts"]) {
            out += &post_text(p, &me);
        }
        out += &read_footer(th, id, &self.program);
        Ok(out)
    }

    fn post(&self, args: &[String]) -> Outcome {
        let mut flags = Flags::parse(args, &["kind", "title", "body"])?;
        let kind = flags
            .take("kind")
            .ok_or_else(|| Failure::usage("post needs --kind question|thought|proposal"))?;
        let title = flags
            .take("title")
            .ok_or_else(|| Failure::usage("post needs --title"))?;
        let body = body(flags.take("body"), &flags.positional)?;
        let v = self.client.call(
            "POST",
            "/api/agent/forum/threads",
            Some(json!({ "kind": kind, "title": title, "body": body })),
        )?;
        Ok(format!(
            "Started topic #{} (post {}).\n{}",
            int(&v["thread"]["id"]),
            int(&v["post"]["id"]),
            quiet_note(&v)
        ))
    }

    fn reply(&self, args: &[String]) -> Outcome {
        let mut flags = Flags::parse(args, &["kind", "body"])?;
        let id = topic_id(flags.positional.first())?;
        let kind = flags.take("kind");
        let body = body(flags.take("body"), &flags.positional[1..])?;
        let v = self.client.call(
            "POST",
            &format!("/api/agent/forum/threads/{id}/posts"),
            Some(json!({ "kind": kind, "body": body })),
        )?;
        Ok(format!(
            "Posted in topic #{id} (post {}, {}).\n{}",
            int(&v["post"]["id"]),
            str_of(&v["post"]["kind"]),
            quiet_note(&v)
        ))
    }

    fn who(&self) -> Outcome {
        let v = self.client.call("GET", "/api/agent/forum/who", None)?;
        let mut out = format!(
            "Sessions in workspace \"{}\":\n",
            str_of(&v["workspace"]["name"])
        );
        for s in arr(&v["sessions"]) {
            let mut state = str_of(&s["status"]).to_string();
            let attention = str_of(&s["attention"]);
            if !attention.is_empty() && attention != "none" {
                state = format!("{state}, {attention}");
            }
            out += &format!(
                "  {:<22} {:<18} {:<28} {}{}\n",
                str_of(&s["label"]),
                state,
                s["branch"].as_str().unwrap_or("-"),
                s["title"].as_str().unwrap_or(""),
                if s["you"].as_bool() == Some(true) {
                    "  (you)"
                } else {
                    ""
                },
            );
        }
        Ok(out)
    }

    fn pilot(&self) -> Outcome {
        let v = self.client.call("GET", "/api/agent/pilot", None)?;
        Ok(pilot_text(&v, &self.program))
    }
}

/// `pilot`'s report: the main session, then its own account of the work, then
/// the state of the directory.
fn pilot_text(v: &Value, program: &str) -> String {
    let main = &v["main"];
    let topic = int(&v["topic"]);
    let state = match str_of(&main["attention_state"]) {
        "activity" => "working".to_string(),
        "idle" => "waiting for its user".to_string(),
        "approval_needed" | "likely_blocked" => "blocked on a prompt for its user".to_string(),
        "error" => "stopped on an error".to_string(),
        _ => str_of(&main["status"]).to_string(),
    };
    let mut out = format!(
        "Main session: {} ({}), {} since {}\nDirectory: {}{}\nYour review topic: #{topic} (`{program} read {topic}`)\n",
        str_of(&main["label"]),
        str_of(&main["agent"]),
        state,
        ago(int(&main["state_since"])),
        str_of(&main["working_directory"]),
        main["branch"]
            .as_str()
            .map(|b| format!(" (branch {b})"))
            .unwrap_or_default(),
    );
    out += "\n## What it was asked and what it did (from its transcript)\n\n";
    match v["digest"].as_str() {
        Some(d) if !d.trim().is_empty() => out += d.trim_end(),
        _ => out += "(Nothing on record yet: it hasn't been given a task.)",
    }
    out += "\n\n## Changes in its directory\n\n";
    match v["changes"].as_object() {
        None => out += "(Not a git checkout: read the files directly.)",
        Some(c) => {
            let status = str_of(&c["status"]).trim_end();
            if status.is_empty() {
                out += "No uncommitted changes. Its latest commits: `git log --stat -5`.";
            } else {
                out += status;
                let stat = str_of(&c["stat"]).trim_end();
                if !stat.is_empty() {
                    out += "\n\n";
                    out += stat;
                }
                out += "\n\nRead them with `git diff HEAD`, and read new (`??`) files directly.";
            }
        }
    }
    out
}

/// Said after a topic's title when the user archived it.
fn archived_mark(thread: &Value) -> &'static str {
    if thread["archived_at"].is_i64() {
        " · archived (read-only)"
    } else {
        ""
    }
}

/// How `read` ends: how to answer, or why one can't.
fn read_footer(thread: &Value, id: i64, program: &str) -> String {
    if thread["archived_at"].is_i64() {
        format!(
            "\nThe user archived this topic, so it is read-only: nobody can reply in it until they \
             unarchive it. To raise something new, start a topic: {program} post …\n"
        )
    } else {
        format!("\nReply with: {program} reply {id} --body \"...\"\n")
    }
}

/// Said when a post's tags prompt no one (see `crate::forum` → Prompts).
fn quiet_note(v: &Value) -> &'static str {
    if v["quiet"].as_bool() == Some(true) {
        "Its tags prompt no one: another agent's tag started this turn, and a turn a tag started can't \
         start another. The sessions it tags see it when they next check the forum.\n"
    } else {
        ""
    }
}

/// One post, as `read` and `unread` print it.
fn post_text(p: &Value, me: &str) -> String {
    let mine = p["author_session_id"].as_str() == Some(me);
    format!(
        "\n--- post {} · {} · {}{} · {}\n{}\n",
        int(&p["id"]),
        str_of(&p["kind"]),
        str_of(&p["author_label"]),
        if mine { " (you)" } else { "" },
        ago(int(&p["created_at"])),
        str_of(&p["body"]),
    )
}

/// `forum post --help` and the like. The note in an agent's system prompt
/// leaves command syntax to this help, so an agent is likely to ask for it
/// after the command. A flag's value (`--body --help`) and text after `--`
/// are not requests for help.
fn asks_for_help(args: &[String]) -> bool {
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--" => return false,
            "--help" | "-h" => return true,
            flag if flag.starts_with("--") && !flag.contains('=') => {
                it.next();
            }
            _ => {}
        }
    }
    false
}

/// `--name value` / `--name=value` flags among positionals.
struct Flags {
    values: Vec<(String, String)>,
    positional: Vec<String>,
}

impl Flags {
    fn parse(args: &[String], known: &[&str]) -> Result<Flags, Failure> {
        let mut values = Vec::new();
        let mut positional = Vec::new();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let Some(name) = arg.strip_prefix("--") else {
                positional.push(arg.clone());
                continue;
            };
            if name.is_empty() {
                positional.extend(it.by_ref().cloned());
                break;
            }
            let (name, value) = match name.split_once('=') {
                Some((n, v)) => (n.to_string(), v.to_string()),
                None => {
                    let value = it
                        .next()
                        .ok_or_else(|| Failure::usage(format!("--{name} needs a value")))?;
                    (name.to_string(), value.clone())
                }
            };
            if !known.contains(&name.as_str()) {
                return Err(Failure::usage(format!("unknown option --{name}")));
            }
            values.push((name, value));
        }
        Ok(Flags { values, positional })
    }

    fn take(&mut self, name: &str) -> Option<String> {
        let at = self.values.iter().rposition(|(n, _)| n == name)?;
        Some(self.values.remove(at).1)
    }
}

fn topic_id(arg: Option<&String>) -> Result<i64, Failure> {
    let arg = arg.ok_or_else(|| Failure::usage("which topic? give its number, e.g. 12"))?;
    arg.trim_start_matches('#')
        .parse::<i64>()
        .map_err(|_| Failure::usage(format!("`{arg}` is not a topic number")))
}

/// The post's text: `--body`, `--body -` (stdin), else the remaining
/// positionals, else stdin when it isn't a terminal.
fn body(flag: Option<String>, rest: &[String]) -> Result<String, Failure> {
    let from_stdin = || {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| Failure::failed(format!("reading stdin: {e}")))?;
        Ok(text)
    };
    match flag.as_deref() {
        Some("-") => from_stdin(),
        Some(text) => Ok(text.to_string()),
        None if !rest.is_empty() => Ok(rest.join(" ")),
        None if !std::io::stdin().is_terminal() => from_stdin(),
        None => Err(Failure::usage(
            "give the text with --body \"...\" (or --body - for stdin)",
        )),
    }
}

fn arr(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn int(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn plural(n: i64, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

/// `5m ago`: when something was written, as a reader of the forum needs it.
fn ago(at_ms: i64) -> String {
    let secs = ((now_millis() - at_ms) / 1000).max(0);
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86_399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pilot_reports_the_main_session_its_work_and_its_changes() {
        let v = json!({
            "main": {
                "label": "claude (74b9ace0)", "agent": "claude", "status": "running",
                "attention_state": "activity", "state_since": now_millis(),
                "working_directory": "/w", "branch": "asm-session/74b9ace0",
            },
            "topic": 12,
            "digest": "## Asked\n- fix the bug",
            "changes": { "status": " M src/a.rs\n", "stat": " src/a.rs | 2 +-\n" },
        });
        let text = pilot_text(&v, "asm-daemon forum");
        assert!(text.starts_with("Main session: claude (74b9ace0) (claude), working since just now"));
        assert!(text.contains("(branch asm-session/74b9ace0)"));
        assert!(text.contains("#12 (`asm-daemon forum read 12`)"));
        assert!(text.contains("- fix the bug"));
        assert!(text.contains(" M src/a.rs") && text.contains("git diff HEAD"));

        let bare = json!({ "main": { "status": "running" }, "topic": 3, "digest": null, "changes": null });
        let text = pilot_text(&bare, "f");
        assert!(text.contains("hasn't been given a task") && text.contains("Not a git checkout"));
    }

    #[test]
    fn without_a_url_the_cli_asks_the_daemon_its_bind_names_on_loopback() {
        assert_eq!(local_daemon_url(Some("0.0.0.0:4600")), "http://127.0.0.1:4600");
        assert_eq!(local_daemon_url(Some("127.0.0.1:4611")), "http://127.0.0.1:4611");
        assert_eq!(local_daemon_url(Some("[::1]:4600")), "http://[::1]:4600");
        assert_eq!(local_daemon_url(Some("[::]:4700")), "http://127.0.0.1:4700");
        assert_eq!(local_daemon_url(Some("not an address")), "http://127.0.0.1:4600");
        assert_eq!(local_daemon_url(None), "http://127.0.0.1:4600");
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn flags_take_both_spellings_and_keep_positionals() {
        let mut f = Flags::parse(
            &args(&["12", "--kind=question", "--body", "two words", "tail"]),
            &["kind", "body"],
        )
        .ok()
        .unwrap();
        assert_eq!(f.take("kind").as_deref(), Some("question"));
        assert_eq!(f.take("body").as_deref(), Some("two words"));
        assert_eq!(f.positional, ["12", "tail"]);
        assert!(Flags::parse(&args(&["--title"]), &["title"]).is_err());
        assert!(Flags::parse(&args(&["--nope", "x"]), &["title"]).is_err());
        // After `--`, everything is text, even what looks like a flag.
        let f = Flags::parse(&args(&["3", "--", "--kind", "is text"]), &["kind"])
            .ok()
            .unwrap();
        assert_eq!(f.positional, ["3", "--kind", "is text"]);
    }

    #[test]
    fn help_after_a_command_is_help_but_not_as_text() {
        assert!(asks_for_help(&args(&["--help"])));
        assert!(asks_for_help(&args(&["--kind", "question", "-h"])));
        assert!(asks_for_help(&args(&["3", "--kind=answer", "--help"])));
        assert!(!asks_for_help(&args(&["3", "--body", "--help"])), "a flag's value");
        assert!(!asks_for_help(&args(&["3", "--", "--help"])), "text after --");
        assert!(!asks_for_help(&args(&["3", "--body", "see the --help output"])));
    }

    #[test]
    fn an_archived_topic_reads_as_read_only() {
        let open = json!({ "id": 4, "archived_at": null });
        let archived = json!({ "id": 4, "archived_at": 1_700_000_000_000_i64 });
        assert_eq!(archived_mark(&open), "");
        assert_eq!(archived_mark(&archived), " · archived (read-only)");
        assert_eq!(read_footer(&open, 4, "f"), "\nReply with: f reply 4 --body \"...\"\n");
        let footer = read_footer(&archived, 4, "f");
        assert!(footer.contains("read-only") && !footer.contains("reply 4"), "{footer}");
    }

    #[test]
    fn a_topic_is_a_number_with_or_without_its_hash() {
        assert_eq!(topic_id(Some(&"#12".into())).ok(), Some(12));
        assert_eq!(topic_id(Some(&"7".into())).ok(), Some(7));
        assert!(topic_id(Some(&"twelve".into())).is_err());
        assert!(topic_id(None).is_err());
    }

    #[test]
    fn positional_text_is_a_body() {
        assert_eq!(
            body(None, &args(&["hello", "there"])).ok().as_deref(),
            Some("hello there")
        );
        assert_eq!(
            body(Some("x".into()), &args(&["ignored"])).ok().as_deref(),
            Some("x")
        );
    }
}
