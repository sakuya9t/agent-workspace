//! `asm-daemon job …`: the job queue from inside a session, or from the
//! user's own shell.
//!
//! `job run` stays the command's parent: the command's output, exit code,
//! directory and environment are what they would be without it. What it adds
//! goes to stderr, prefixed `job N:`.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::sessions::KILL_FIRST;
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
  cancel <N> [--now] [--requeue [--ram S] [--vram S]]
                       take a waiting job out, or stop a running one. With
                       --requeue it lets others go first and runs again, with
                       more memory if you name it
  rerun <N>            run an ended job again, as it was submitted
  history [--name N]   what past runs asked for and took, and what to ask for
  fit --ram <peak> …   whether such a job would start now
  who <pid>            whose a process is
  share [--days N]     how much of what agents use goes through the queue
  service [name]       the shared services jobs can use, and what they do now
  service restart <name>
                       restart one, once nobody uses it, or start one that is down
  prompt-id            inside a job: an id for a prompt it is about to send
  help                 this text

Only for the user, from a shell outside every session:
  move <N> <place>     put a waiting job at that place in the line, 1 is first
  move auto            forget every place given by hand
  hold <N>             keep a waiting job back; `release <N>` lets it go on
  hold all             start nothing by itself until `release all`
  priority <N> <P>     0 is normal, higher goes first
  start <N>            start it out of turn, into the reserve if need be
  pause <N>            freeze a running job; `resume <N>` lets it go on. It
                       keeps the memory it holds
  extend <N> --ram S [--vram S]
                       raise a running job's reservation by that much

Options of run:
  --ram S       peak RAM, like 13G. Without it, what the last run of the same
                job took. A job that asks for less than its last run took gets
                more, and is told
  --vram S      peak GPU memory. Sets CUDA_VISIBLE_DEVICES
  --as-declared this run is smaller than the last: don't raise what I ask for
  --guess       --ram is a guess for the first run. Later ones get what the last
                one took, more or less than that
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
  --for S       only from outside every session: the job is session S's, which
                is asked about it and can stop it. For a program that sessions
                share and that takes turns for them

Options of run, for work that is done by a shared service such as ComfyUI:
  --service N   the command sends its work to service N, one job at a time.
                --ram and --vram are then the service's total size at this
                job's peak, not the command's
  --maintenance the command works on the service itself (new nodes, a new
                version) and needs it unused. The sizes are its own

Options of run, for a job that may have to stop for others:
  --rerun       running it twice does no harm: it may be started over
  --resumable   it saves when asked to stop, and goes on from there next time
  --resume-with C   the command to go on with, if it isn't the same one
  --stop-by file|signal   how it is asked to stop: by a file (the default with
                --resumable) or by SIGTERM (the default without)
  --on-stop C   run C when it is asked to stop, for a program that saves when
                told through an API. C can create $ASM_JOB_SAVED_FILE itself
  --on-stop-ram S   what C may take (default 256M)
  --stop-grace D    time to save before it is killed (default 2m, at most 10m)

A small job doesn't wait in line: one with at most 4 GB of RAM and 4 CPUs, and
without GPU memory or a service. Each session can have one of those running at a
time, and all sessions together 8 GB of them. It starts at once, unless memory is
nearly out. So there is nothing to gain by making work smaller to keep it out of
the queue. Whatever keeps a CPU busy for longer than half a minute belongs in it.

A job that outgrows its --ram gets more while there is room. When there is none
it is paused: it keeps what it holds, stops growing, and goes on by itself when
another job ends. If every running job waits like that, one is stopped. Rather
than wait, you can have it give back what it holds: `cancel <N> --requeue --ram S`
asks it to save, and puts it back in line for that much.

Never send work to a shared service outside a job, and never stop or restart one
directly. In a --service job, send every prompt with $ASM_SERVICE_CLIENT_ID as its
client_id, and with an id from `asm-daemon job prompt-id` as its prompt_id (ask
for one before each prompt). The job is over when its command has ended and each
prompt has: it is done only if all of them succeeded. $ASM_SERVICE_URL is where
the service answers.

A long job should be able to save. It looks for the file named in
$ASM_JOB_STOP_FILE once a step. When that is there, it writes its checkpoint
under another name, renames it into place, creates the file named in
$ASM_JOB_SAVED_FILE, and exits. Creating that file after every checkpoint is
fine too. $ASM_JOB_ATTEMPT is above 1 when it was started before.

Containers that a job starts with `docker run` count towards its --ram. Give each
a --name: then it is also paused and stopped with the job. For `docker run -d` add
--label $ASM_JOB_LABEL (and --detach to `job run`), or it isn't seen as the job's.

Declare the peak, not the average. The last line of a job says what it really
used: correct the figure where it is written down. Start `run` in the
background if the wait could outlast a tool timeout. Reserve once, around the
whole script: a `job run` inside a job uses the outer reservation or is refused.
So many small processes together are one job: the script that starts them all.
Work that is done again and again is best started by a script that has `job run`
in it, so that it is queued whoever starts it.

When the TTL runs out, when the command exits but leaves processes behind, or
when the job does nothing for a while, check it and answer with `keep` or
`cancel`. Until then its memory stays reserved and others wait for it. A
--resumable job with a priority below 0 isn't asked while another waits for what
it holds: it saves, lets that one go first, and goes on later.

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
        // Beside a job: `on-stop <file> -- <command>`.
        "on-stop" => return report(on_stop(&rest)),
        "rerun" => return report(rerun(&client, &rest)),
        "start" | "move" | "hold" | "release" | "priority" | "pause" | "resume" | "extend" => {
            arrange(&client, &cmd, &rest)
        }
        "history" => history(&client, &rest),
        "list" | "ls" => list(&client, &rest),
        "show" => number(&rest, &[]).and_then(|(n, _)| Ok(job_text(&client.get(&format!("/{n}"))?["job"]))),
        "keep" => keep(&client, &rest),
        "cancel" | "stop" => cancel(&client, &rest),
        "fit" => fit(&client, &rest),
        "who" => who(&client, &rest),
        "share" => share(&client, &rest),
        "service" | "services" if rest.first().is_some_and(|w| w == "restart") => {
            return report(restart(&client, &rest[1..]))
        }
        "service" | "services" => services(&client, &rest),
        "prompt-id" => prompt_id(&client, &rest),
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

#[derive(Clone)]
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
                    400 => 2,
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

    /// [`Self::patiently`] for a request that the daemon holds open while
    /// nothing changes. `None` as soon as `stop` says so, answer or not: this
    /// thread is woken by the answer, by a signal ([`catch_signals`]), and
    /// when the time `left` is up.
    fn until(
        &self,
        path: String,
        stop: impl Fn() -> bool,
        left: impl Fn() -> Option<Duration>,
    ) -> Result<Option<Value>, Failure> {
        let (answer, answered) = mpsc::channel();
        let given_up = Arc::new(AtomicBool::new(false));
        let (client, over, waiting) = (self.clone(), given_up.clone(), std::thread::current());
        std::thread::spawn(move || {
            let _ = answer.send(client.patiently(|c| c.get(&path), || over.load(Ordering::SeqCst)));
            waiting.unpark();
        });
        loop {
            match answered.try_recv() {
                Ok(out) => return out.map(Some),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(Failure::new(1, "the request to the daemon broke off"));
                }
                Err(mpsc::TryRecvError::Empty) if stop() => {
                    given_up.store(true, Ordering::SeqCst);
                    return Ok(None);
                }
                // A wake-up that comes before this isn't lost: it returns at once.
                Err(mpsc::TryRecvError::Empty) => std::thread::park_timeout(left().unwrap_or(POLL)),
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

const RUN_VALUES: &[&str] = &[
    "ram", "vram", "gpu", "cpus", "name", "why", "ttl", "priority", "max-wait", "resume-with", "stop-by",
    "on-stop", "on-stop-ram", "stop-grace", "service", "for",
];
const RUN_FLAGS: &[&str] = &["detach", "rerun", "resumable", "as-declared", "guess", "maintenance"];

fn request(f: &Flags) -> Result<Value, Failure> {
    let exclusive = match f.get("gpu") {
        None | Some("shared") => false,
        Some("exclusive") => true,
        Some(v) => return Err(Failure::usage(format!("--gpu is shared or exclusive, not `{v}`"))),
    };
    let stop_by = match f.get("stop-by") {
        None | Some("file" | "signal") => f.get("stop-by"),
        Some(v) => return Err(Failure::usage(format!("--stop-by is file or signal, not `{v}`"))),
    };
    let on = |name: &str| f.on.iter().any(|n| n == name);
    if f.get("resume-with").is_some() && !on("resumable") {
        return Err(Failure::usage("--resume-with goes with --resumable"));
    }
    if stop_by == Some("signal") && f.get("on-stop").is_some() {
        return Err(Failure::usage("a job is asked to stop in one way: --stop-by signal or --on-stop"));
    }
    Ok(json!({
        "name": f.get("name"),
        "why": f.get("why"),
        "command": f.command,
        "cwd": here(),
        "ram": f.read("ram", parse_size)?.unwrap_or(0),
        "vram": f.read("vram", parse_size)?.unwrap_or(0),
        "cpus": f.read("cpus", |v| v.parse::<u32>().ok().filter(|&n| n > 0).ok_or(format!("`{v}` isn't a number of CPUs")))?.unwrap_or(1),
        "exclusive": exclusive,
        "priority": f.read("priority", |v| v.parse::<i32>().map_err(|_| format!("`{v}` isn't a number")))?.unwrap_or(0),
        "ttl_ms": f.read("ttl", parse_duration)?,
        "detach": on("detach"),
        "rerun": on("rerun"),
        "resumable": on("resumable"),
        "resume_with": f.get("resume-with"),
        "stop_by": stop_by,
        "on_stop": f.get("on-stop"),
        "on_stop_ram": f.read("on-stop-ram", parse_size)?,
        "stop_grace_ms": f.read("stop-grace", parse_duration)?,
        "as_declared": on("as-declared"),
        "guess": on("guess"),
        "service": f.get("service"),
        "maintenance": on("maintenance"),
    }))
}

fn here() -> String {
    std::env::current_dir().map_or_else(|_| "?".into(), |d| d.display().to_string())
}

/// A job number, and the flags that came with it.
fn number(args: &[String], valued: &[&str]) -> Result<(i64, Flags), Failure> {
    let f = Flags::parse(args, valued, &["now", "requeue"])?;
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

/// Note the signals this process gets, and wake the thread that called this.
#[cfg(unix)]
fn catch_signals(child: Arc<AtomicI32>) {
    use tokio::signal::unix::{signal, SignalKind};
    let caller = std::thread::current();
    for kind in [SignalKind::interrupt(), SignalKind::terminate(), SignalKind::hangup()] {
        let Ok(mut s) = signal(kind) else { continue };
        let (child, caller) = (child.clone(), caller.clone());
        tokio::spawn(async move {
            while s.recv().await.is_some() {
                let n = kind.as_raw_value();
                SIGNAL.store(n, Ordering::SeqCst);
                caller.unpark();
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
    let flags = Flags::parse(args, RUN_VALUES, RUN_FLAGS)?;
    if let Some(w) = flags.words.first() {
        return Err(Failure::usage(format!("`{w}`: put the command after `--`")));
    }
    if flags.command.is_empty() {
        return Err(Failure::usage("there is no command: job run --ram 13G -- <command>"));
    }
    follow_through(client, request(&flags)?, flags.get("for"), &flags.command, flags.read("max-wait", parse_duration)?)
}

/// Run an ended job again: the same command and options, from the start.
fn rerun(client: &Client, args: &[String]) -> Result<i32, Failure> {
    let (num, _) = number(args, &[])?;
    let job = &client.get(&format!("/{num}"))?["job"];
    if job["ended_at"].is_null() {
        return Err(Failure::new(1, format!("job {num} hasn't ended: it is {}", job["state"].as_str().unwrap_or("there"))));
    }
    let request = job["request"].clone();
    let command: Vec<String> = serde_json::from_value(request["command"].clone())
        .map_err(|_| Failure::new(1, "this daemon doesn't say how the job was submitted; submit it again"))?;
    let dir = request["cwd"].as_str().unwrap_or(".").to_string();
    std::env::set_current_dir(&dir).map_err(|e| Failure::new(1, format!("can't go to {dir}: {e}")))?;
    follow_through(client, request, None, &command, None)
}

/// Restart a service, or start it when it is down, as a job of its own: it waits
/// until nobody uses it, and holds it until it answers again.
fn restart(client: &Client, args: &[String]) -> Result<i32, Failure> {
    let f = Flags::parse(args, &["why", "max-wait"], &[])?;
    let [name] = &f.words[..] else {
        return Err(Failure::usage("name the service: job service restart <name>"));
    };
    let seen = client.get("/services")?;
    let down = seen["services"].as_array().into_iter().flatten().any(|s| s["name"] == **name && s["up"] == false);
    let verb = if down { START } else { "restart" };
    let command = vec![verb.to_string(), name.clone()];
    let request = json!({
        "name": format!("{verb}-{name}"),
        "why": f.get("why"),
        "command": command,
        "cwd": here(),
        "ram": 64 << 20,
        "as_declared": true,
        "service": name,
        "restart": true,
    });
    follow_through(client, request, None, &command, f.read("max-wait", parse_duration)?)
}

/// Submit a job, wait for its turn, run it, and stay until it is over.
/// `session`: whose it is, when it isn't the caller's.
fn follow_through(
    client: &Client,
    request: Value,
    session: Option<&str>,
    command: &[String],
    max_wait: Option<i64>,
) -> Result<i32, Failure> {
    let body = json!({ "pid": std::process::id(), "request": request, "for": session });
    let since = Instant::now();
    // Once it has started it is in: a job that lets others go first and runs
    // again isn't held to it.
    let started = std::cell::Cell::new(false);
    let left = || {
        let limit = max_wait.filter(|_| !started.get())?;
        Some(Duration::from_millis(limit as u64).saturating_sub(since.elapsed()))
    };

    let child_pid = Arc::new(AtomicI32::new(0));
    catch_signals(child_pid.clone());
    let give_up = || left() == Some(Duration::ZERO) || SIGNAL.load(Ordering::SeqCst) != 0;

    let sent = client.patiently(|c| c.post("", body.clone()), give_up)?;
    if let Some(outer) = sent["inside"].as_i64() {
        eprintln!("job {outer}: runs inside it, under its reservation");
        return exec(command, &[]);
    }
    let num = sent["num"].as_i64().unwrap_or(0);
    let say = |text: &str| eprintln!("job {num}: {text}");

    let mut seen = Follower::default();
    loop {
        // Queued: until it is granted or taken out.
        let (grant, attempt) = loop {
            let v = client.until(seen.path(num), give_up, left)?;
            if let Some(v) = &v {
                seen.tell(v, &say);
                match v["job"]["state"].as_str() {
                    Some("queued") => {}
                    Some("starting") => break (v["job"]["grant"].clone(), v["job"]["attempt"].clone()),
                    _ => {
                        say(&ending(&v["job"]));
                        return Ok(1);
                    }
                }
            }
            if v.is_none() || give_up() {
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
            // On from a checkpoint it can be another command.
            let resumed: Option<Vec<String>> = serde_json::from_value(grant["command"].clone()).ok();
            if grant["on_stop"].is_object() {
                if let Err(e) = helper(num, &grant["on_stop"]).spawn() {
                    say(&format!("its --on-stop command can't be run: {e}"));
                }
            }
            let c = scope(num, &grant, resumed.as_deref().unwrap_or(command))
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
        started.set(true);
        let (exit, code) = how(status);
        let told_to_end = Some(SIGNAL.load(Ordering::SeqCst)).filter(|n| *n != 0);
        let told = Instant::now();
        let tell = client.patiently(
            |c| c.post(&format!("/{num}/exited"), json!({ "exit": exit, "attempt": attempt, "told": told_to_end })),
            // The command is over. Its exit code is owed to the caller soon.
            || told.elapsed() > Duration::from_secs(20),
        );
        if let Err(f) = tell {
            say(&format!("the queue wasn't told that it ended: {}", f.message));
            return Ok(code);
        }

        // Its last words: the outcome, or that something was left behind.
        let exited = Instant::now();
        let until = exited + Duration::from_secs(9);
        let mut waits_for_service = false;
        loop {
            // Not held open: a Ctrl-C ends the wait for a service.
            let path = format!("/{num}/follow?seen={}", seen.notices);
            // A job that goes back in line is dropped once its `job run` is gone,
            // so a daemon that restarts just now is waited for here too.
            let asked = Instant::now();
            let given_up = || SIGNAL.load(Ordering::SeqCst) != 0 || asked.elapsed() > Duration::from_secs(20);
            let Ok(v) = client.patiently(|c| c.get(&path), given_up) else {
                return Ok(code);
            };
            seen.tell(&v, &say);
            let job = &v["job"];
            // What it sent is still being worked on, or its service comes
            // back up. The outcome of that is this job's.
            let service = job["service"].as_str().filter(|_| {
                job["state"] == "running" && job["client_gone"] != true && job["pids"].as_array().is_none_or(Vec::is_empty)
            });
            if let Some(service) = service {
                let signal = SIGNAL.load(Ordering::SeqCst);
                if signal != 0 {
                    return Ok(128 + signal);
                }
                if !waits_for_service && Instant::now() + Duration::from_secs(7) >= until {
                    waits_for_service = true;
                    say(&format!("its command is over; waiting for {service}"));
                }
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            match job["state"].as_str() {
                // It lost its grant before it could start: once more from the
                // queue, unless the command did run.
                Some("queued") => break,
                Some("starting") if job["attempt"] != attempt => break,
                // It is to run again once what it left behind is gone.
                Some("running") if job["stop"]["again"] == true => {}
                Some("running") | Some("starting") => {
                    // Mostly it is over with its command: then that is said.
                    let stopping = job["stopping"] == true && exited.elapsed() >= Duration::from_secs(1);
                    if !job["review"].is_null() || stopping || Instant::now() >= until {
                        return Ok(code);
                    }
                }
                state => {
                    say(&ending(job));
                    // The command can't know how its prompts ended.
                    let failed = code == 0 && job["service"].is_string() && state != Some("done");
                    return Ok(if failed { 1 } else { code });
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
    let limit = |name: &str| grant[name].as_u64().map_or("infinity".into(), |n| n.to_string());
    let mut c = Command::new("systemd-run");
    c.args(["--user", "--scope", "--quiet", "--slice=asm-jobs.slice"])
        .arg(format!("--unit={}", grant["unit"].as_str().unwrap_or("")))
        .arg(format!("--description=ASM job {num}"))
        .args(["-p", &format!("MemoryHigh={}", limit("memory_high"))])
        .args(["-p", &format!("MemoryMax={}", limit("memory_max"))])
        .args(["-p", &format!("CPUWeight={}", grant["cpu_weight"])])
        .arg("--")
        .arg(me)
        .args(["job", "start", &num.to_string(), "--"])
        .args(command)
        .env(ENV_GRANT, grant["token"].as_str().unwrap_or(""))
        .stdin(Stdio::inherit());
    c
}

/// What runs a job's `--on-stop` command, in a cgroup beside the job's: it isn't
/// frozen with the job, and doesn't go with this process.
fn helper(num: i64, on_stop: &Value) -> Command {
    let mut c = Command::new("systemd-run");
    c.args(["--user", "--scope", "--quiet", "--slice=asm-jobs.slice"])
        .arg(format!("--unit={}", on_stop["unit"].as_str().unwrap_or("")))
        .arg(format!("--description=ASM job {num}, when it is asked to stop"))
        .args(["-p", &format!("MemoryMax={}", on_stop["memory_max"])])
        .arg("--")
        .arg(format!("/proc/{}/exe", std::process::id()))
        .args(["job", "on-stop", on_stop["stop_file"].as_str().unwrap_or(""), "--", "sh", "-c"])
        .arg(on_stop["command"].as_str().unwrap_or(""))
        .env("ASM_JOB_ID", num.to_string())
        .env("ASM_JOB_STOP_FILE", on_stop["stop_file"].as_str().unwrap_or(""))
        .env("ASM_JOB_SAVED_FILE", on_stop["saved_file"].as_str().unwrap_or(""))
        .stdin(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    c
}

/// Wait for the job to be asked to stop, then run the command once. The queue
/// removes the file's directory when the job is over.
fn on_stop(args: &[String]) -> Result<i32, Failure> {
    let f = Flags::parse(args, &[], &[])?;
    let file = f.words.first().map(std::path::PathBuf::from);
    let file = file.ok_or_else(|| Failure::usage("this is run by `job run --on-stop`"))?;
    let since = Instant::now();
    let mut opened = false;
    loop {
        if file.exists() {
            return exec(&f.command, &[]);
        }
        let there = file.parent().is_some_and(std::path::Path::exists);
        opened |= there;
        // It is made when the job starts, just after this.
        if !there && (opened || since.elapsed() > Duration::from_secs(60)) {
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

const ENV_GRANT: &str = "ASM_JOB_GRANT";
/// What a restart of a service that is down amounts to.
const START: &str = "start";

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
    if let Some(service) = v["restart"].as_str() {
        // The daemon does it, from its own settings: what is restarted is what
        // was reserved.
        let slow = Client {
            agent: ureq::AgentBuilder::new().timeout(Duration::from_secs(150)).build(),
            base: client.base.clone(),
            token: client.token.clone(),
        };
        let if_down = flags.command.first().is_some_and(|w| w == START);
        slow.post(&format!("/services/{service}/restart"), json!({ "job": num, "if_down": if_down }))?;
        return Ok(0);
    }
    // From a session near its limit: that is none of the job's.
    let mark = "/proc/self/oom_score_adj";
    if std::fs::read_to_string(mark).is_ok_and(|v| v.trim() == KILL_FIRST) {
        let _ = std::fs::write(mark, "0");
    }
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
    for s in v["services"].as_array().into_iter().flatten() {
        out += &format!("{}\n", service_line(s));
    }
    if let Some(e) = v["services_error"].as_str() {
        out += &format!("jobs.toml can't be read: {}\n", e.trim());
    }
    if v["held_all"] == true {
        out += "The user holds the whole queue: nothing starts by itself until `job release all`.\n";
    }
    if let Some(ways) = v["stuck"]["ways"].as_array() {
        out += "STUCK: every running job is paused and waits for room, so none will end by itself. \
                The user decides which one to stop, in the Jobs view or with `job cancel <N>`.\n";
        for w in ways {
            out += &format!(
                "  stopping {} frees {}; job {} can then grow to {}{}\n",
                w["num"],
                bytes(&w["frees"]),
                w["other"],
                bytes(&w["other_to"]),
                if w["picked"] == true { " (what the queue would do)" } else { "" }
            );
        }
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
    let state = match (j["stopping"] == true, j["paused"]["by"].as_str()) {
        (true, _) => "stopping",
        (_, Some("user")) => "paused by the user",
        (_, Some(_)) => "paused, waits for room",
        _ => j["state"].as_str().unwrap_or(""),
    };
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
    if j["client_gone"] == true {
        s += &format!(
            "    CLIENT GONE: {} prompt(s) it was to send never turned up. `job cancel {}` if nothing was sent\n",
            j["prompts"]["unseen"], j["num"]
        );
    }
    if let Some(why) = j["why"].as_str() {
        s += &format!("    {why}\n");
    }
    s
}

/// `ComfyUI` at a glance: `comfyui: used by job 4 · holds 40 GB of RAM`.
fn service_line(s: &Value) -> String {
    let n = |k: &str| s[k].as_u64().unwrap_or(0);
    let inside = format!("{} running, {} waiting in it", n("running"), n("waiting"));
    let doing = if s["restarting"] == true {
        "is being restarted".into()
    } else if s["up"] == false {
        format!("isn't running ({})", s["unit"].as_str().unwrap_or(""))
    } else if let Some(job) = s["job"].as_i64() {
        format!("used by job {job} ({inside})")
    } else if let Some(problem) = s["problem"].as_str() {
        format!("doesn't answer: {problem}")
    } else if s["outside"] == true {
        format!("in use from outside the queue ({inside})")
    } else {
        "free".into()
    };
    let mut out = format!("Service {}: {doing}", s["name"].as_str().unwrap_or(""));
    if s["up"] == true {
        out += &format!(", holds {} of RAM", bytes(&s["held_ram"]));
        if n("held_vram") > 0 {
            out += &format!(" and {} of GPU memory", bytes(&s["held_vram"]));
        }
    }
    out + "."
}

fn services(client: &Client, args: &[String]) -> Outcome {
    let f = Flags::parse(args, &[], &[])?;
    let v = client.get("/services")?;
    let all: Vec<&Value> = v["services"].as_array().into_iter().flatten().collect();
    let wanted = |s: &&&Value| f.words.first().is_none_or(|w| s["name"] == w.as_str());
    let mut out: String = all.iter().filter(wanted).map(|s| service_line(s) + "\n").collect();
    if let Some(e) = v["error"].as_str() {
        out += &format!("jobs.toml can't be read: {}\n", e.trim());
    }
    if out.is_empty() {
        out = match f.words.first() {
            Some(w) => return Err(Failure::new(1, format!("the queue knows no service `{w}`"))),
            None => "No service is set up here (docs/setup.md, \"Services\").".into(),
        };
    }
    Ok(out)
}

/// Prints nothing but the id: a script puts it into its request.
fn prompt_id(client: &Client, args: &[String]) -> Outcome {
    let n = match args.first() {
        Some(w) => w.trim_start_matches('#').parse::<i64>().ok(),
        None => std::env::var("ASM_JOB_ID").ok().and_then(|v| v.parse().ok()),
    };
    let n = n.ok_or_else(|| Failure::usage("this is for the command of a `job run --service` job"))?;
    let v = client.post(&format!("/{n}/prompt-id"), json!({}))?;
    Ok(v["prompt_id"].as_str().unwrap_or("").into())
}

fn job_text(j: &Value) -> String {
    let mut s = line(j);
    let words: Vec<&str> = j["command"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    s += &format!("  command:   {}\n", words.join(" "));
    s += &format!("  directory: {}\n", j["cwd"].as_str().unwrap_or(""));
    match j["service"].as_str().filter(|_| j["maintenance"] != true) {
        Some(service) => {
            let p = &j["prompts"];
            s += &format!("  service:   {service}");
            if p.is_object() {
                s += &format!(
                    ", prompts: {} done, {} failed, {} in it, {} not seen yet",
                    p["done"], p["failed"], p["there"], p["unseen"]
                );
            }
            s += "\n";
        }
        None => s += &format!("  killed at: {} of RAM\n", bytes(&j["ceiling"])),
    }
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
    let containers: Vec<String> = j["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let not = if c["stopped_with_it"] == false { ", not stopped with it" } else { "" };
            format!("{} ({}{not})", c["name"].as_str().unwrap_or(""), bytes(&c["held"]))
        })
        .collect();
    if !containers.is_empty() {
        s += &format!("  in Docker: {}\n", containers.join(", "));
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
    let (n, f) = number(args, &["ram", "vram"])?;
    let on = |name: &str| f.on.iter().any(|x| x == name);
    let (ram, vram) = (f.read("ram", parse_size)?, f.read("vram", parse_size)?);
    if !on("requeue") && (ram.is_some() || vram.is_some()) {
        return Err(Failure::usage("a size is for the next run of the job: add --requeue"));
    }
    let v = client.post(
        &format!("/{n}/cancel"),
        json!({ "now": on("now"), "requeue": on("requeue"), "ram": ram, "vram": vram }),
    )?;
    Ok(if on("requeue") {
        let mut then = v["job"].clone();
        for (now, next) in [("ram", "next_ram"), ("vram", "next_vram")] {
            if v["job"]["stop"][next].is_u64() {
                then[now] = v["job"]["stop"][next].clone();
            }
        }
        format!("job {n} is asked to stop. It goes back in line for {} and runs again; its `job run` stays.", asks(&then))
    } else if v["job"]["stopping"] == true {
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
    if cmd == "extend" {
        let (n, f) = number(args, &["ram", "vram"])?;
        let (ram, vram) = (f.read("ram", parse_size)?, f.read("vram", parse_size)?);
        if ram.is_none() && vram.is_none() {
            return Err(Failure::usage("say how much more: job extend <N> --ram 4G"));
        }
        let v = client.post(&format!("/{n}/extend"), json!({ "ram": ram.unwrap_or(0), "vram": vram.unwrap_or(0) }))?;
        let taken = v["job"]["from_reserve"].as_str();
        return Ok(format!(
            "job {n} has {} reserved now.{}",
            asks(&v["job"]),
            taken.map_or(String::new(), |t| format!(" That takes {t} of what is kept back."))
        ));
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
        "pause" => format!("job {n} is frozen until `job resume {n}`. It keeps what it holds."),
        "resume" => format!("job {n} goes on."),
        "priority" => format!("job {n} has priority {}.", j["priority"]),
        _ => format!("job {n} is moved. `job list` shows the line."),
    })
}

/// Past runs of a job by its name, or by its command, in this directory.
fn history(client: &Client, args: &[String]) -> Outcome {
    let f = Flags::parse(args, &["name"], &[])?;
    if f.get("name").is_none() && f.command.is_empty() {
        return Err(Failure::usage("name the job: job history --name N, or job history -- <command>"));
    }
    let request = json!({ "name": f.get("name"), "command": f.command, "cwd": here() });
    let v = client.post("/history", json!({ "request": request }))?;
    let mut out = String::new();
    for j in v["runs"].as_array().into_iter().flatten() {
        out += &format!("  {} · {}\n", title(j), ending(j));
    }
    if out.is_empty() {
        return Ok("No run of it is known in this directory.".into());
    }
    if v["ask"].is_object() {
        let vram = v["ask"]["vram"].as_u64().filter(|&n| n > 0);
        out += &format!(
            "Ask for --ram {}{}\n",
            bytes(&v["ask"]["ram"]).replace(' ', "").trim_end_matches('B'),
            vram.map_or(String::new(), |n| format!(" --vram {}", size(n).replace(' ', "").trim_end_matches('B')))
        );
    }
    Ok(out)
}

fn fit(client: &Client, args: &[String]) -> Outcome {
    let f = Flags::parse(args, RUN_VALUES, RUN_FLAGS)?;
    let request = request(&f)?;
    if request["ram"] == 0 {
        return Err(Failure::usage("say what the job needs at its peak: --ram 13G"));
    }
    let v = client.post("/fit", json!({ "request": request }))?;
    let why = v["why"].as_str().unwrap_or("");
    Ok(match v["fit"].as_str() {
        Some("now") => "It would start now, if nothing else waits.".into(),
        Some("never") => format!("Never on this host: {why}."),
        _ => format!("It would wait: {why}."),
    })
}

fn share(client: &Client, args: &[String]) -> Outcome {
    let f = Flags::parse(args, &["days"], &[])?;
    let days = match f.get("days") {
        Some(d) => d.parse::<u32>().ok().filter(|d| (1..=90).contains(d)).ok_or_else(|| Failure::usage("--days takes 1 to 90"))?,
        None => 7,
    };
    Ok(share_text(&client.get(&format!("/share?days={days}"))?))
}

fn share_text(v: &Value) -> String {
    const WHAT: [(&str, &str, &str); 3] = [("cpu", "CPU", "h"), ("ram", "RAM", "GB h"), ("vram", "GPU memory", "GB h")];
    let n = |v: &Value, key: &str| v[key].as_f64().unwrap_or(0.0);
    let part = |v: &Value, key: &str| {
        let (queued, all) = (n(&v["queued"], key), n(&v["queued"], key) + n(&v["outside"], key));
        (all >= 0.05).then(|| (queued / all * 100.0, all))
    };
    let row = |name: &str, v: &Value| {
        let cells = WHAT.map(|(key, _, unit)| match part(v, key) {
            Some((share, all)) => format!("{share:.0}% of {all:.1} {unit}"),
            None => "-".into(),
        });
        format!("  {name:<12}{:<20}{:<20}{}\n", cells[0], cells[1], cells[2])
    };
    let mut out = String::from("How much of the work of agents' sessions goes through the queue. Shells and the agents' own programs don't count.\n\n");
    let none = Vec::new();
    let days = v["days"].as_array().unwrap_or(&none);
    if v["counting"] != true {
        out += "Not counted now: it takes sessions with a limit of their own (docs/setup.md), and a minute after a start.\n\n";
    }
    if days.is_empty() {
        return out + "Nothing was counted yet.";
    }
    out += &format!("  {:<12}{:<20}{:<20}{}\n", "", WHAT[0].1, WHAT[1].1, WHAT[2].1);
    out += &row("last 24 h", &v["last_24h"]);
    for d in days.iter().rev() {
        out += &row(d["day"].as_str().unwrap_or(""), d);
    }
    let who = v["who"].as_array().unwrap_or(&none);
    if !who.is_empty() {
        out += "\nMost outside the queue in the last 24 h:\n";
    }
    for w in who {
        let used: Vec<String> = WHAT
            .iter()
            .filter(|(key, _, _)| n(&w["outside"], key) >= 0.05)
            .map(|(key, what, unit)| {
                let through = part(w, key).map_or(0.0, |(share, _)| share);
                format!("{:.1} {unit} of {what} ({through:.0}% of its {what} is queued)", n(&w["outside"], key))
            })
            .collect();
        if !used.is_empty() {
            out += &format!("  {}: {}\n", w["label"].as_str().unwrap_or(""), used.join(", "));
        }
    }
    out
}

fn who(client: &Client, args: &[String]) -> Outcome {
    let (pid, _) = number(args, &[]).map_err(|_| Failure::usage("name a process: job who <pid>"))?;
    let v = client.get(&format!("/who?pid={pid}"))?;
    if v["job"].is_object() {
        return Ok(format!("{pid} is part of job {}, of {}.", title(&v["job"]), v["job"]["owner"].as_str().unwrap_or("")));
    }
    if let Some(name) = v["container"]["name"].as_str() {
        let whose = match (v["session"].as_str(), v["probably"].as_str()) {
            (Some(s), _) => format!("which {s} started outside the queue."),
            (_, Some(s)) => format!("probably of {s}, outside the queue: it uses that session's folder."),
            _ => "owner unknown. It may well be another session's, so leave it alone.".into(),
        };
        return Ok(format!("{pid} runs in the Docker container {name}, {whose}"));
    }
    if let Some(s) = v["session"].as_str() {
        return Ok(format!("{pid} was started by {s}, outside the queue."));
    }
    if let Some(u) = v["unit"].as_str() {
        return Ok(format!("{pid} runs in {u}, a systemd service that isn't ASM's."));
    }
    if let Some(s) = v["probably"].as_str() {
        return Ok(format!(
            "{pid} was probably started by {s}, outside the queue: it has that session's environment, but it no longer runs under it."
        ));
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
            RUN_FLAGS,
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
    fn the_share_is_told_by_day_and_by_who_goes_past_the_queue() {
        let use_of = |cpu: f64, ram: f64, vram: f64| json!({ "cpu": cpu, "ram": ram, "vram": vram });
        let day = json!({ "day": "2026-12-28", "queued": use_of(56.0, 90.0, 12.0), "outside": use_of(18.7, 10.0, 0.0) });
        let v = json!({
            "counting": true,
            "last_24h": { "queued": use_of(56.0, 90.0, 0.0), "outside": use_of(18.7, 10.0, 0.0) },
            "days": [day],
            "who": [
                { "label": "claude (b)", "queued": use_of(1.0, 0.0, 0.0), "outside": use_of(3.0, 0.04, 0.0) },
                { "label": "claude (c)", "queued": use_of(0.0, 0.0, 0.0), "outside": use_of(0.01, 0.0, 0.0) },
            ],
        });
        let text = share_text(&v);
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        assert_eq!(lines[3], "last 24 h   75% of 74.7 h       90% of 100.0 GB h   -");
        assert_eq!(lines[4], "2026-12-28  75% of 74.7 h       90% of 100.0 GB h   100% of 12.0 GB h");
        assert_eq!(lines[7..], ["claude (b): 3.0 h of CPU (25% of its CPU is queued)"]);
        let none = share_text(&json!({ "counting": false, "last_24h": {}, "days": [], "who": [] }));
        assert!(none.contains("Not counted now") && none.contains("Nothing was counted yet"));
    }

    #[test]
    fn a_mistake_is_named() {
        for (a, says) in [
            ("--ram 1G --stop-by mail -- x", "stop-by"),
            ("--ram 1G --resume-with y -- x", "--resumable"),
            ("--ram 1G --stop-by signal --on-stop y -- x", "one way"),
            ("--ram 13 -- x", "--ram"),
            ("--ram 1G --stop-by=x -- x", "stop-by"),
            ("--ram 1G --gpu both -- x", "both"),
            ("--ram 1G --cpus 0 -- x", "CPUs"),
        ] {
            let f = Flags::parse(&args(a), RUN_VALUES, RUN_FLAGS).unwrap();
            let e = request(&f).unwrap_err();
            assert!(e.code == 2 && e.message.contains(says), "{a}: {}", e.message);
        }
        assert!(Flags::parse(&args("--rma 1G"), RUN_VALUES, &[]).is_err());
        assert!(Flags::parse(&args("--ram"), RUN_VALUES, &[]).is_err());
    }
}
