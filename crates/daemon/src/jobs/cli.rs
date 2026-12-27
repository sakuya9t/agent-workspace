//! `asm-daemon job …`: the job queue from inside a session, or from the
//! user's own shell.
//!
//! `job run` stays the command's parent: the command's output, exit code,
//! directory and environment are what they would be without it. What it adds
//! goes to stderr, prefixed `job N:`.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::units::{duration, parse_duration, parse_size, size};
use crate::auth::AGENT_CLAIM_ROUTE;
use crate::forum_cli::local_daemon_url;
use crate::session_manager::{ENV_AGENT_TOKEN, ENV_DAEMON_URL};

const USAGE: &str = "\
usage: asm-daemon job <command>

This machine's memory and GPU are shared by every session. The queue starts a
job when what it needs is free, so jobs don't get each other killed.

  run --ram <peak> [options] -- <command>
                       wait until the command fits, then run it here
  list [--mine]        what runs and what waits, and what is free
  show <N>             job N in full
  keep <N> [--ttl D] [--ram S] [--vram S]
                       job N is still needed: another TTL, and a smaller
                       reservation if you name one
  cancel <N> [--now]   take a waiting job out, or stop a running one
  fit --ram <peak> …   whether such a job would start now
  who <pid>            whose a process is
  help                 this text

Only for the user, from a shell outside every session:
  move <N> <place>     put a waiting job at that place in the line, 1 is first
  move auto            forget every place given by hand
  hold <N>             keep a waiting job back; `release <N>` lets it go on
  hold all             start nothing by itself until `release all`
  priority <N> <P>     0 is normal, higher goes first
  start <N>            start it out of turn, into the reserve if need be

Options of run:
  --ram S       peak RAM, like 13G. Required. A job that grows past it by more
                than 10% (at least 512M) is killed
  --vram S      peak GPU memory. Sets CUDA_VISIBLE_DEVICES
  --gpu exclusive   the GPU to itself; the default is to share it
  --cpus N      CPUs it keeps busy (default 1). A share, not a limit
  --name N      a stable name for jobs of this kind
  --why T       one line for people reading the list
  --ttl D       how long it should take, with some margin (default 2h). When it
                runs out you are asked whether the job is still needed. Nothing
                is killed for it
  --priority N  below 0 for work that can wait. Only the user can go above 0
  --detach      the command exits on purpose and leaves its work running
  --max-wait D  give up when it hasn't started by then (exit code 75)

Declare the peak, not the average. The last line of a job says what it really
used: correct the figure where it is written down. Start `run` in the
background if the wait could outlast a tool timeout. Reserve once, around the
whole script: a `job run` inside a job uses the outer reservation or is refused.

When the TTL runs out, when the command exits but leaves processes behind, or
when the job does nothing for a while, check it and answer with `keep` or
`cancel`. Until then its memory stays reserved and others wait for it.

Exit codes of run: the command's own; 75 when --max-wait ran out; 76 when the
request can never be granted here; 69 when there is no queue to ask.";

const EX_UNAVAILABLE: i32 = 69;
const EX_WAITED: i32 = 75;
const EX_NEVER: i32 = 76;
/// How long one request to follow a job is held open by the daemon.
const POLL: Duration = Duration::from_secs(40);

pub fn run(args: Vec<String>) -> i32 {
    let mut args = args.into_iter();
    let cmd = args.next().unwrap_or_else(|| "help".into());
    let rest: Vec<String> = args.collect();
    // Only what is ours: `job run -- foo --help` asks foo.
    let own = rest.iter().take_while(|a| *a != "--");
    if matches!(cmd.as_str(), "help" | "-h" | "--help") || own.into_iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let client = Client::from_env();
    let out = match cmd.as_str() {
        "run" => return report(run_job(&client, &rest)),
        // Inside a job's scope: `start <N> -- <command>`.
        "start" if rest.iter().any(|a| a == "--") => return report(start(&client, &rest)),
        "start" | "move" | "hold" | "release" | "priority" => arrange(&client, &cmd, &rest),
        "list" | "ls" => list(&client, &rest),
        "show" => number(&rest, &[]).and_then(|(n, _)| Ok(job_text(&client.get(&format!("/{n}"))?["job"]))),
        "keep" => keep(&client, &rest),
        "cancel" | "stop" => cancel(&client, &rest),
        "fit" => fit(&client, &rest),
        "who" => who(&client, &rest),
        other => Err(Failure::usage(format!("unknown command `{other}`"))),
    };
    match out {
        Ok(text) => {
            // A reader that closed the pipe early (`| head`) isn't an error.
            let _ = writeln!(std::io::stdout(), "{}", text.trim_end());
            0
        }
        Err(f) => report(Err(f)),
    }
}

fn report(out: Result<i32, Failure>) -> i32 {
    out.unwrap_or_else(|f| {
        eprintln!("asm-daemon job: {}", f.message);
        if f.code == 2 {
            eprintln!("try `asm-daemon job help`");
        }
        f.code
    })
}

#[derive(Debug)]
struct Failure {
    message: String,
    code: i32,
    /// The daemon didn't answer. It may be restarting.
    unreachable: bool,
}

impl Failure {
    fn new(code: i32, message: impl Into<String>) -> Failure {
        Failure {
            message: message.into(),
            code,
            unreachable: false,
        }
    }
    fn usage(message: impl Into<String>) -> Failure {
        Failure::new(2, message)
    }
}

type Outcome = Result<String, Failure>;

// ---------- the daemon ----------

struct Client {
    agent: ureq::Agent,
    /// `http://127.0.0.1:4600/api/agent/jobs`, or `/api/jobs` for the user.
    base: String,
    token: Option<String>,
}

impl Client {
    /// A session's process speaks for its session; any other is the user's.
    fn from_env() -> Client {
        let get = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let agent = ureq::AgentBuilder::new().timeout(POLL).build();
        let url = get(ENV_DAEMON_URL).unwrap_or_else(|| local_daemon_url(get("ASM_BIND").as_deref()));
        let url = url.trim_end_matches('/').to_string();
        let token = get(ENV_AGENT_TOKEN).or_else(|| {
            agent
                .post(&format!("{url}{AGENT_CLAIM_ROUTE}"))
                .send_json(json!({ "pid": std::process::id() }))
                .ok()?
                .into_json::<Value>()
                .ok()?["token"]
                .as_str()
                .map(str::to_owned)
        });
        let base = match token {
            Some(_) => format!("{url}/api/agent/jobs"),
            None => format!("{url}/api/jobs"),
        };
        Client { agent, base, token }
    }

    fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, Failure> {
        let mut req = self.agent.request(method, &format!("{}{path}", self.base));
        if let Some(token) = &self.token {
            req = req.set("Authorization", &format!("Bearer {token}"));
        }
        let res = match body {
            Some(body) => req.send_json(body),
            None => req.call(),
        };
        match res {
            Ok(res) => res
                .into_json()
                .map_err(|e| Failure::new(1, format!("unreadable reply from the daemon: {e}"))),
            Err(ureq::Error::Status(status, res)) => {
                let error = res
                    .into_json::<Value>()
                    .ok()
                    .and_then(|v| v["error"].as_str().map(str::to_owned));
                let code = match status {
                    422 => EX_NEVER,
                    503 => EX_UNAVAILABLE,
                    // A daemon older than the queue.
                    404 | 405 if error.is_none() => {
                        return Err(Failure::new(
                            EX_UNAVAILABLE,
                            "the ASM daemon here has no job queue yet",
                        ))
                    }
                    _ => 1,
                };
                Err(Failure::new(code, error.unwrap_or_else(|| format!("HTTP {status}"))))
            }
            Err(e) => Err(Failure {
                unreachable: true,
                ..Failure::new(EX_UNAVAILABLE, format!("can't reach the ASM daemon at {}: {e}", self.base))
            }),
        }
    }

    fn get(&self, path: &str) -> Result<Value, Failure> {
        self.call("GET", path, None)
    }

    fn post(&self, path: &str, body: Value) -> Result<Value, Failure> {
        self.call("POST", path, Some(body))
    }

    /// Keep asking while the daemon is away: it restarts freely, and the queue
    /// is as it was when it is back.
    fn patiently(&self, mut ask: impl FnMut(&Client) -> Result<Value, Failure>, stop: impl Fn() -> bool) -> Result<Value, Failure> {
        let mut told = false;
        let mut pause = Duration::from_millis(250);
        loop {
            match ask(self) {
                Err(f) if (f.unreachable || f.code == EX_UNAVAILABLE) && !stop() => {
                    if !told {
                        eprintln!("asm-daemon job: {}; waiting for it", f.message);
                        told = true;
                    }
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_secs(5));
                }
                out => return out,
            }
        }
    }
}

// ---------- arguments ----------

struct Flags {
    values: Vec<(String, String)>,
    on: Vec<String>,
    words: Vec<String>,
    command: Vec<String>,
}

impl Flags {
    /// `valued` flags take a value; `plain` ones don't. What follows `--` is
    /// the command.
    fn parse(args: &[String], valued: &[&str], plain: &[&str]) -> Result<Flags, Failure> {
        let mut f = Flags {
            values: Vec::new(),
            on: Vec::new(),
            words: Vec::new(),
            command: Vec::new(),
        };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a == "--" {
                f.command = it.cloned().collect();
                break;
            }
            let Some(flag) = a.strip_prefix("--") else {
                f.words.push(a.clone());
                continue;
            };
            let (name, inline) = match flag.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (flag, None),
            };
            if plain.contains(&name) && inline.is_none() {
                f.on.push(name.into());
            } else if valued.contains(&name) {
                let v = inline
                    .or_else(|| it.next().cloned())
                    .ok_or_else(|| Failure::usage(format!("--{name} needs a value")))?;
                f.values.push((name.into(), v));
            } else {
                return Err(Failure::usage(format!("unknown option `{a}`")));
            }
        }
        Ok(f)
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.values.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    fn read<T>(&self, name: &str, parse: impl Fn(&str) -> Result<T, String>) -> Result<Option<T>, Failure> {
        self.get(name)
            .map(|v| parse(v).map_err(|e| Failure::usage(format!("--{name}: {e}"))))
            .transpose()
    }
}

const RUN_VALUES: &[&str] = &["ram", "vram", "gpu", "cpus", "name", "why", "ttl", "priority", "max-wait"];

fn request(f: &Flags) -> Result<Value, Failure> {
    let ram = f
        .read("ram", parse_size)?
        .ok_or_else(|| Failure::usage("say what the job needs at its peak: --ram 13G"))?;
    let exclusive = match f.get("gpu") {
        None | Some("shared") => false,
        Some("exclusive") => true,
        Some(v) => return Err(Failure::usage(format!("--gpu is shared or exclusive, not `{v}`"))),
    };
    let cwd = std::env::current_dir().map_or_else(|_| "?".into(), |d| d.display().to_string());
    Ok(json!({
        "name": f.get("name"),
        "why": f.get("why"),
        "command": f.command,
        "cwd": cwd,
        "ram": ram,
        "vram": f.read("vram", parse_size)?.unwrap_or(0),
        "cpus": f.read("cpus", |v| v.parse::<u32>().ok().filter(|&n| n > 0).ok_or(format!("`{v}` isn't a number of CPUs")))?.unwrap_or(1),
        "exclusive": exclusive,
        "priority": f.read("priority", |v| v.parse::<i32>().map_err(|_| format!("`{v}` isn't a number")))?.unwrap_or(0),
        "ttl_ms": f.read("ttl", parse_duration)?,
        "detach": f.on.iter().any(|n| n == "detach"),
    }))
}

/// A job number, and the flags that came with it.
fn number(args: &[String], valued: &[&str]) -> Result<(i64, Flags), Failure> {
    let f = Flags::parse(args, valued, &["now"])?;
    let n = f
        .words
        .first()
        .and_then(|w| w.trim_start_matches('#').parse().ok())
        .ok_or_else(|| Failure::usage("name a job by its number, as `job list` shows it"))?;
    Ok((n, f))
}

// ---------- run ----------

/// The last signal this process got, `0` for none. While the command runs it
/// is the command that decides what a Ctrl-C means.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
fn catch_signals(child: Arc<AtomicI32>) {
    use tokio::signal::unix::{signal, SignalKind};
    for kind in [SignalKind::interrupt(), SignalKind::terminate(), SignalKind::hangup()] {
        let Ok(mut s) = signal(kind) else { continue };
        let child = child.clone();
        tokio::spawn(async move {
            while s.recv().await.is_some() {
                let n = kind.as_raw_value();
                SIGNAL.store(n, Ordering::SeqCst);
                let pid = child.load(Ordering::SeqCst);
                // Ctrl-C reaches the whole foreground group by itself. The
                // others are sent to this process alone.
                if kind != SignalKind::interrupt() {
                    pass_signal(pid, n);
                }
            }
        });
    }
}

#[cfg(unix)]
fn pass_signal(pid: i32, n: i32) {
    if let (true, Ok(sig)) = (pid > 0, nix::sys::signal::Signal::try_from(n)) {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), sig);
    }
}

#[cfg(not(unix))]
fn catch_signals(_child: Arc<AtomicI32>) {}

#[cfg(not(unix))]
fn pass_signal(_pid: i32, _n: i32) {}

fn run_job(client: &Client, args: &[String]) -> Result<i32, Failure> {
    let flags = Flags::parse(args, RUN_VALUES, &["detach"])?;
    if let Some(w) = flags.words.first() {
        return Err(Failure::usage(format!("`{w}`: put the command after `--`")));
    }
    if flags.command.is_empty() {
        return Err(Failure::usage("there is no command: job run --ram 13G -- <command>"));
    }
    let body = json!({ "pid": std::process::id(), "request": request(&flags)? });
    let max_wait = flags.read("max-wait", parse_duration)?;
    let since = Instant::now();
    let out_of_time = || max_wait.is_some_and(|ms| since.elapsed() >= Duration::from_millis(ms as u64));

    let child_pid = Arc::new(AtomicI32::new(0));
    catch_signals(child_pid.clone());
    let give_up = || out_of_time() || SIGNAL.load(Ordering::SeqCst) != 0;

    let sent = client.patiently(|c| c.post("", body.clone()), give_up)?;
    if let Some(outer) = sent["inside"].as_i64() {
        eprintln!("job {outer}: runs inside it, under its reservation");
        return exec(&flags.command, &[]);
    }
    let num = sent["num"].as_i64().unwrap_or(0);
    let say = |text: &str| eprintln!("job {num}: {text}");

    let mut seen = Follower::default();
    loop {
        // Queued: until it is granted or taken out.
        let grant = loop {
            let v = client.patiently(|c| c.get(&seen.path(num)), give_up)?;
            seen.tell(&v, &say);
            match v["job"]["state"].as_str() {
                Some("queued") => {}
                Some("starting") => break v["job"]["grant"].clone(),
                _ => {
                    say(&ending(&v["job"]));
                    return Ok(1);
                }
            }
            if give_up() {
                let _ = client.post(&format!("/{num}/cancel"), json!({}));
                let signal = SIGNAL.load(Ordering::SeqCst);
                if signal != 0 {
                    return Ok(128 + signal);
                }
                say(&format!("not started within {}; taken out of the queue", duration(max_wait.unwrap_or(0))));
                return Ok(EX_WAITED);
            }
        };

        // A signal from here on is the command's. One that came before there
        // was a command to pass it to ends the job instead.
        let mut child = None;
        if SIGNAL.load(Ordering::SeqCst) == 0 {
            let c = scope(num, &grant, &flags.command)
                .spawn()
                .map_err(|e| Failure::new(EX_UNAVAILABLE, format!("can't run systemd-run: {e}")))?;
            child_pid.store(c.id() as i32, Ordering::SeqCst);
            child = Some(c);
        }
        let early = SIGNAL.load(Ordering::SeqCst);
        if early != 0 {
            pass_signal(child_pid.load(Ordering::SeqCst), early);
        }
        let Some(mut child) = child else {
            let _ = client.post(&format!("/{num}/cancel"), json!({}));
            return Ok(128 + early);
        };

        // Notices, while the command runs.
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|e| Failure::new(1, e.to_string()))? {
                break status;
            }
            seen.glance(client, num, &say);
            std::thread::sleep(Duration::from_millis(50));
        };
        child_pid.store(0, Ordering::SeqCst);
        let (exit, code) = how(status);
        let told = Instant::now();
        let tell = client.patiently(
            |c| c.post(&format!("/{num}/exited"), json!({ "exit": exit })),
            // The command is over. Its exit code is owed to the caller soon.
            || told.elapsed() > Duration::from_secs(20),
        );
        if let Err(f) = tell {
            say(&format!("the queue wasn't told that it ended: {}", f.message));
            return Ok(code);
        }

        // Its last words: the outcome, or that something was left behind.
        let until = Instant::now() + Duration::from_secs(9);
        loop {
            let Ok(v) = client.get(&seen.path(num)) else { return Ok(code) };
            seen.tell(&v, &say);
            let job = &v["job"];
            match job["state"].as_str() {
                // It lost its grant before it could start: once more from the
                // queue, unless the command did run.
                Some("queued") => break,
                Some("running") | Some("starting") => {
                    if !job["review"].is_null() || job["stopping"] == true || Instant::now() >= until {
                        return Ok(code);
                    }
                }
                _ => {
                    say(&ending(job));
                    return Ok(code);
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// What of a job was already printed.
#[derive(Default)]
struct Follower {
    notices: usize,
    waits: String,
    state: String,
    looked: Option<Instant>,
}

impl Follower {
    /// Ask for the job once it differs from what was printed.
    fn path(&self, num: i64) -> String {
        format!(
            "/{num}/follow?seen={}&state={}&waits={}",
            self.notices, self.state, self.waits
        )
    }

    fn tell(&mut self, v: &Value, say: &impl Fn(&str)) {
        let job = &v["job"];
        for n in job["notices"].as_array().into_iter().flatten() {
            say(n.as_str().unwrap_or(""));
        }
        self.notices = job["notice_count"].as_u64().unwrap_or(0) as usize;
        self.state = job["state"].as_str().unwrap_or("").to_string();
        let key = job["waits"]["key"].as_str().unwrap_or("").to_string();
        if !key.is_empty() && key != self.waits {
            say(&format!(
                "waits, number {} in line: {}",
                job["waits"]["place"],
                job["waits"]["text"].as_str().unwrap_or("")
            ));
        }
        self.waits = key;
    }

    /// Look at a running job now and then, without holding anything up.
    fn glance(&mut self, client: &Client, num: i64, say: &impl Fn(&str)) {
        if self.looked.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return;
        }
        self.looked = Some(Instant::now());
        if let Ok(v) = client.get(&format!("/{num}/follow?seen={}", self.notices)) {
            self.tell(&v, say);
        }
    }
}

/// The job's cgroup, with `job start` as its first process.
///
/// This program is named by its process, not its path: a job can wait for
/// hours, and a build that replaces the file meanwhile would leave it a path
/// that no longer exists.
fn scope(num: i64, grant: &Value, command: &[String]) -> Command {
    let me = format!("/proc/{}/exe", std::process::id());
    let mut c = Command::new("systemd-run");
    c.args(["--user", "--scope", "--quiet", "--slice=asm-jobs.slice"])
        .arg(format!("--unit={}", grant["unit"].as_str().unwrap_or("")))
        .arg(format!("--description=ASM job {num}"))
        .args(["-p", &format!("MemoryMax={}", grant["memory_max"])])
        .args(["-p", &format!("CPUWeight={}", grant["cpu_weight"])])
        .arg("--")
        .arg(me)
        .args(["job", "start", &num.to_string(), "--"])
        .args(command)
        .env(ENV_GRANT, grant["token"].as_str().unwrap_or(""))
        .stdin(Stdio::inherit());
    c
}

const ENV_GRANT: &str = "ASM_JOB_GRANT";

/// Inside the scope: ask whether the grant still holds, then become the
/// command. A `job run` that slept past its grant gets no further than this.
fn start(client: &Client, args: &[String]) -> Result<i32, Failure> {
    let (num, flags) = number(args, &[])?;
    let token = std::env::var(ENV_GRANT).unwrap_or_default();
    let body = json!({ "token": token, "pid": std::process::id() });
    let since = Instant::now();
    let v = client.patiently(
        |c| c.post(&format!("/{num}/redeem"), body.clone()),
        || since.elapsed() > Duration::from_secs(25),
    )?;
    let env: Vec<(String, String)> = v["env"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p[0].as_str()?.to_string(), p[1].as_str()?.to_string())))
        .collect();
    exec(&flags.command, &env)
}

/// Replace this process with the command.
#[cfg(unix)]
fn exec(command: &[String], env: &[(String, String)]) -> Result<i32, Failure> {
    use std::os::unix::process::CommandExt;
    let Some((program, args)) = command.split_first() else {
        return Err(Failure::usage("there is no command"));
    };
    let e = Command::new(program)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env_remove(ENV_GRANT)
        .exec();
    let code = if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 };
    Err(Failure::new(code, format!("can't run `{program}`: {e}")))
}

#[cfg(not(unix))]
fn exec(_command: &[String], _env: &[(String, String)]) -> Result<i32, Failure> {
    Err(Failure::new(EX_UNAVAILABLE, "the job queue needs Linux"))
}

/// How the command ended, for the queue and as this process's exit code.
fn how(status: std::process::ExitStatus) -> (Value, i32) {
    #[cfg(unix)]
    if let Some(n) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return (json!({ "signal": n }), 128 + n);
    }
    let code = status.code().unwrap_or(1);
    (json!({ "code": code }), code)
}

fn ending(job: &Value) -> String {
    let mut s = job["state"].as_str().unwrap_or("over").to_string();
    if let Some(ran) = job["ran_for"].as_str() {
        s += &format!(" after {ran}");
    }
    for part in ["reason", "report"] {
        if let Some(t) = job[part].as_str() {
            s += &format!("{} {t}", if part == "reason" { ":" } else { "." });
        }
    }
    s
}

// ---------- the other commands ----------

fn bytes(v: &Value) -> String {
    size(v.as_u64().unwrap_or(0))
}

fn list(client: &Client, args: &[String]) -> Outcome {
    let f = Flags::parse(args, &[], &["mine"])?;
    let mine = f.on.iter().any(|n| n == "mine");
    let v = client.get("")?;
    let h = &v["host"];
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let left = |free: u64, owed: u64, reserve: u64| size(free.saturating_sub(owed).saturating_sub(reserve));
    let mut out = format!(
        "RAM: {} to hand out ({} free, {} owed to running jobs, {} kept back). CPUs: {} of {} asked for.\n",
        left(n(&h["ram_free"]), n(&h["ram_owed"]), n(&h["ram_reserve"])),
        bytes(&h["ram_free"]),
        bytes(&h["ram_owed"]),
        bytes(&h["ram_reserve"]),
        h["cpus_asked"],
        h["cpus"],
    );
    for g in h["gpus"].as_array().into_iter().flatten() {
        out += &format!(
            "GPU {}: {} of memory to hand out ({} free of {}).\n",
            g["name"].as_str().unwrap_or(""),
            left(n(&g["free"]), n(&g["owed"]), n(&h["vram_reserve"])),
            bytes(&g["free"]),
            bytes(&g["total"]),
        );
    }
    if v["manager"]["up"] == false {
        out += "NOTHING STARTS: the user's systemd manager is down. The user can start it with \
                `sudo systemctl start user@$(id -u).service`.\n";
    } else if v["manager"]["protected"] == false {
        out += "Note for the user: the systemd manager that every job runs under isn't protected when \
                memory runs out (docs/job-queue.md, \"Making the manager survive\").\n";
    }
    if v["held_all"] == true {
        out += "The user holds the whole queue: nothing starts by itself until `job release all`.\n";
    }
    let me = v["me"].as_str();
    let shown = |j: &&Value| !mine || j["session"].as_str() == me;
    let jobs: Vec<&Value> = v["jobs"].as_array().into_iter().flatten().filter(shown).collect();
    out += "\n";
    if jobs.is_empty() {
        out += if mine { "You have no jobs.\n" } else { "No jobs.\n" };
    }
    for j in jobs {
        out += &line(j);
    }
    let ended: Vec<&Value> = v["ended"].as_array().into_iter().flatten().filter(shown).collect();
    if !ended.is_empty() {
        out += "\nEnded lately:\n";
        for j in ended {
            out += &format!("  {} · {} · {}\n", title(j), j["owner"].as_str().unwrap_or(""), ending(j));
        }
    }
    Ok(out)
}

fn title(j: &Value) -> String {
    match j["name"].as_str() {
        Some(name) => format!("{} {name}", j["num"]),
        None => {
            let words: Vec<&str> = j["command"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let cmd = words.join(" ");
            let short: String = cmd.chars().take(60).collect();
            let dots = if short.len() < cmd.len() { "…" } else { "" };
            format!("{} `{short}{dots}`", j["num"])
        }
    }
}

fn asks(j: &Value) -> String {
    let mut s = format!("{} RAM", bytes(&j["ram"]));
    if j["vram"].as_u64().unwrap_or(0) > 0 {
        s += &format!(", {} GPU memory", bytes(&j["vram"]));
    }
    if j["exclusive"] == true {
        s += ", the GPU alone";
    }
    if j["cpus"].as_u64().unwrap_or(1) > 1 {
        s += &format!(", {} CPUs", j["cpus"]);
    }
    s
}

fn line(j: &Value) -> String {
    let state = if j["stopping"] == true { "stopping" } else { j["state"].as_str().unwrap_or("") };
    let mut s = format!("{} · {} · {state}", title(j), j["owner"].as_str().unwrap_or(""));
    match j["ran_for"].as_str() {
        Some(ran) => s += &format!(" for {ran} · holds {} of {}", bytes(&j["held_ram"]), asks(j)),
        None => s += &format!(" for {} · asks {}", j["waited"].as_str().unwrap_or(""), asks(j)),
    }
    s += "\n";
    if let Some(text) = j["waits"]["text"].as_str() {
        s += &format!("    number {} in line: {text}\n", j["waits"]["place"]);
    }
    if j["review"].is_object() {
        s += if j["review"]["for_user"] == true {
            "    UNANSWERED REVIEW: is it still needed? "
        } else {
            "    its owner is asked whether it is still needed. "
        };
        s += &format!("`job keep {0}` or `job cancel {0}`\n", j["num"]);
    }
    if let Some(why) = j["why"].as_str() {
        s += &format!("    {why}\n");
    }
    s
}

fn job_text(j: &Value) -> String {
    let mut s = line(j);
    let words: Vec<&str> = j["command"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    s += &format!("  command:   {}\n", words.join(" "));
    s += &format!("  directory: {}\n", j["cwd"].as_str().unwrap_or(""));
    s += &format!("  killed at: {} of RAM\n", bytes(&j["ceiling"]));
    if let Some(ms) = j["ttl_left_ms"].as_i64() {
        s += &format!(
            "  TTL:       {}, kept {} times\n",
            if ms > 0 { format!("{} left", duration(ms)) } else { "ran out".into() },
            j["kept"]
        );
    }
    if j["peak_ram"].as_u64().unwrap_or(0) > 0 {
        s += &format!("  peak:      {} of RAM", bytes(&j["peak_ram"]));
        if j["peak_vram"].as_u64().unwrap_or(0) > 0 {
            s += &format!(", {} of GPU memory", bytes(&j["peak_vram"]));
        }
        s += "\n";
    }
    if let Some(used) = j["cpus_used"].as_f64() {
        s += &format!("  CPUs:      declared {}, used {used} on average\n", j["cpus"]);
    }
    let pids: Vec<String> = j["pids"].as_array().into_iter().flatten().map(Value::to_string).collect();
    if !pids.is_empty() {
        s += &format!("  processes: {}\n", pids.join(" "));
    }
    if let Some(text) = j["review"]["text"].as_str() {
        s += &format!("  review:    {text}\n");
    }
    if j["ended_at"].is_number() {
        s += &format!("  ended:     {}\n", ending(j));
    }
    s
}

fn keep(client: &Client, args: &[String]) -> Outcome {
    let (n, f) = number(args, &["ttl", "ram", "vram"])?;
    let v = client.post(
        &format!("/{n}/keep"),
        json!({
            "ttl_ms": f.read("ttl", parse_duration)?,
            "ram": f.read("ram", parse_size)?,
            "vram": f.read("vram", parse_size)?,
        }),
    )?;
    let j = &v["job"];
    Ok(format!(
        "job {n} is kept: {} reserved, and its next review is in {}.",
        asks(j),
        duration(j["ttl_left_ms"].as_i64().unwrap_or(0))
    ))
}

fn cancel(client: &Client, args: &[String]) -> Outcome {
    let (n, f) = number(args, &[])?;
    let now = f.on.iter().any(|x| x == "now");
    let v = client.post(&format!("/{n}/cancel"), json!({ "now": now }))?;
    Ok(if v["job"]["stopping"] == true {
        format!("job {n} is being stopped. What it holds is free once its processes are gone.")
    } else {
        format!("job {n} is {}.", v["job"]["state"].as_str().unwrap_or("over"))
    })
}

/// What only the user may do to a waiting job.
fn arrange(client: &Client, cmd: &str, args: &[String]) -> Outcome {
    if client.token.is_some() {
        return Err(Failure::new(1, format!("only the user can `{cmd}` a job, from outside every session")));
    }
    let whole = match (cmd, args.first().map(String::as_str)) {
        ("hold", Some("all")) => Some(("/hold-all", "nothing starts by itself until `job release all`.")),
        ("release", Some("all")) => Some(("/release-all", "the line goes on.")),
        ("move", Some("auto")) => Some(("/order/reset", "the line is in its automatic order.")),
        _ => None,
    };
    if let Some((path, done)) = whole {
        client.post(path, json!({}))?;
        return Ok(done.into());
    }
    // By hand: a priority may be negative.
    let word = |i: usize, what: &str| -> Result<i64, Failure> {
        args.get(i)
            .and_then(|w| w.trim_start_matches('#').parse().ok())
            .ok_or_else(|| Failure::usage(format!("job {cmd}: {what}")))
    };
    let n = word(0, "name a job by its number")?;
    let body = match cmd {
        "move" => json!({ "place": word(1, "say which place, 1 is first")?.max(1) }),
        "priority" => json!({ "priority": word(1, "say which priority, 0 is normal")? }),
        _ => json!({}),
    };
    let v = client.post(&format!("/{n}/{cmd}"), body)?;
    let j = &v["job"];
    Ok(match cmd {
        "start" => match j["from_reserve"].as_str() {
            Some(taken) => format!("job {n} starts now. It takes {taken} of what is kept back."),
            None => format!("job {n} starts now."),
        },
        "hold" => format!("job {n} is held back until `job release {n}`."),
        "release" => format!("job {n} is back in the line."),
        "priority" => format!("job {n} has priority {}.", j["priority"]),
        _ => format!("job {n} is moved. `job list` shows the line."),
    })
}

fn fit(client: &Client, args: &[String]) -> Outcome {
    let f = Flags::parse(args, RUN_VALUES, &["detach"])?;
    let v = client.post("/fit", json!({ "request": request(&f)? }))?;
    let why = v["why"].as_str().unwrap_or("");
    Ok(match v["fit"].as_str() {
        Some("now") => "It would start now, if nothing else waits.".into(),
        Some("never") => format!("Never on this host: {why}."),
        _ => format!("It would wait: {why}."),
    })
}

fn who(client: &Client, args: &[String]) -> Outcome {
    let (pid, _) = number(args, &[]).map_err(|_| Failure::usage("name a process: job who <pid>"))?;
    let v = client.get(&format!("/who?pid={pid}"))?;
    if v["job"].is_object() {
        return Ok(format!("{pid} is part of job {}, of {}.", title(&v["job"]), v["job"]["owner"].as_str().unwrap_or("")));
    }
    if let Some(s) = v["session"].as_str() {
        return Ok(format!("{pid} was started by {s}, outside the queue."));
    }
    if let Some(u) = v["unit"].as_str() {
        return Ok(format!("{pid} runs in {u}, a systemd service that isn't ASM's."));
    }
    Ok(format!(
        "{pid}: owner unknown. It may well be another session's, so leave it alone."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn a_request_is_read_and_the_command_is_left_alone() {
        let f = Flags::parse(
            &args("--ram 13G --vram=6G --cpus 8 --ttl 6h --priority -1 --detach -- train --ram 5 -- x"),
            RUN_VALUES,
            &["detach"],
        )
        .unwrap();
        let r = request(&f).unwrap();
        assert_eq!(r["ram"], 13u64 << 30);
        assert_eq!(r["vram"], 6u64 << 30);
        assert_eq!(r["cpus"], 8);
        assert_eq!(r["ttl_ms"], 21_600_000);
        assert_eq!(r["priority"], -1);
        assert_eq!(r["detach"], true);
        assert_eq!(r["command"], json!(["train", "--ram", "5", "--", "x"]));
        // The daemon reads exactly this.
        let parsed: super::super::Request = serde_json::from_value(r).unwrap();
        assert_eq!(parsed.cpus, 8);
    }

    #[test]
    fn a_mistake_is_named() {
        for (a, says) in [
            ("--vram 1G -- x", "--ram"),
            ("--ram 13 -- x", "--ram"),
            ("--ram 1G --gpu both -- x", "both"),
            ("--ram 1G --cpus 0 -- x", "CPUs"),
        ] {
            let f = Flags::parse(&args(a), RUN_VALUES, &["detach"]).unwrap();
            let e = request(&f).unwrap_err();
            assert!(e.code == 2 && e.message.contains(says), "{a}: {}", e.message);
        }
        assert!(Flags::parse(&args("--rma 1G"), RUN_VALUES, &[]).is_err());
        assert!(Flags::parse(&args("--ram"), RUN_VALUES, &[]).is_err());
    }
}
