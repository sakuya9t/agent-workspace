//! The queue itself. One daemon per host owns it: the one that holds the lock
//! on the owner file. A thread looks at the machine and at every job once a
//! second ([`JobQueue::tick`]); the API changes jobs under the same lock and
//! wakes it. Whatever changes is in the journal before anyone is told.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;
use uuid::Uuid;

use super::admit::{self, ceiling, HostNow, Limits, Need, Running, Short, Waiting};
use super::forward::Owner;
use super::host::{GpuUse, Group, Host, Manager};
use super::job::{
    Cause, CpuUse, Exit, Grant, Job, Proc, Request, Review, State, Stop, MEASURED_MS,
};
use super::journal::Journal;
use super::settings::Settings;
use super::units::{duration, size};

const TICK: Duration = Duration::from_secs(1);
/// How long a command's own processes may take to follow it.
const LEFT_AFTER_MS: i64 = 5_000;
/// What a command left behind gets to end by itself when asked.
const SWEEP_MS: i64 = 10_000;
/// A job that vanished may have been taken by the death of the user's systemd
/// manager. This long later the manager's state tells.
const SETTLE_MS: i64 = 2_000;
/// The journal's name for [`Owned::held_all`].
const HELD_ALL: &str = "held_all";
/// A job short of memory that no job holds is the user's to look at after this.
const OUTSIDE_MS: i64 = 60_000;
/// How long systemd may still be making the scope of a grant that was given up.
const UNTAKEN_MS: i64 = 5_000;
/// How long to wait for `job run` to say how the command ended.
const EXIT_REPORT_MS: i64 = 3_000;
/// Under this share of one core a job counts as doing nothing.
const IDLE_CPU: f64 = 0.01;
const MANAGER_EVERY_MS: i64 = 2_000;
const GPU_EVERY_MS: i64 = 3_000;
/// How often to ask the daemon that keeps the queue for notices.
const NOTICES_EVERY_MS: i64 = 5_000;
const NOTICES_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct Paths {
    pub owner: PathBuf,
    pub journal: PathBuf,
    /// Whether this daemon may keep the queue, or only passes requests on to
    /// the one that does.
    pub may_own: bool,
}

/// Who is asking: a session, or the user outside every session.
#[derive(Debug, Clone, PartialEq)]
pub struct Caller {
    pub session: Option<String>,
    pub label: String,
    /// The daemon it asks through, which runs the session.
    pub node: String,
}

#[derive(Debug)]
pub enum JobError {
    /// There is no queue to ask here, and why.
    Off(String),
    NoSuchJob(i64),
    NotYours(i64),
    /// The request is one the queue will never grant.
    Refused(String),
    /// Not in the job's present state.
    Conflict(String),
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for JobError {
    fn from(e: anyhow::Error) -> Self {
        JobError::Failed(e)
    }
}

type Answer<T> = std::result::Result<T, JobError>;

/// What `job run` is told when it submits.
pub enum Submitted {
    Queued(i64),
    /// It was called inside a job that covers it: run under that reservation.
    Inside(i64),
}

/// Something to type into a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToType {
    pub session: String,
    pub text: String,
    pub what: What,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum What {
    Review(i64),
    Letter(i64),
}

pub struct JobQueue {
    host: Option<Box<dyn Host>>,
    paths: Option<Paths>,
    settings: Settings,
    node: String,
    /// What other daemons show to be let in. New with every start.
    secret: String,
    url: Mutex<String>,
    owned: Mutex<Option<Owned>>,
    off: Mutex<String>,
    changed: watch::Sender<u64>,
    poke: (Mutex<bool>, Condvar),
    /// When the queue's owner was last asked for notices.
    asked_at: Mutex<i64>,
    /// Wall clock, in ms. Tests set their own.
    clock: fn() -> i64,
}

/// What the owner of the queue holds.
struct Owned {
    /// Locked for as long as this daemon owns the queue.
    _lock: File,
    journal: Journal,
    jobs: Vec<Job>,
    /// The user holds the whole line: nothing starts by itself.
    held_all: bool,
    live: HashMap<i64, Live>,
    now: HostNow,
    manager: Manager,
    manager_at: i64,
    gpus_at: i64,
    /// The journal's copy, to write only what changed.
    saved: HashMap<i64, String>,
    /// What needed the user at the last look.
    needs: Vec<Needs>,
    /// Scopes of grants that weren't taken up, and since when. One whose
    /// `job run` was killed while systemd made it stays, empty or failed.
    untaken: Vec<(String, i64)>,
}

/// Something that waits for the user.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "kind", content = "num", rename_all = "snake_case")]
pub enum Needs {
    /// The systemd manager jobs run under is down.
    Manager,
    /// Nobody said whether this job is still needed.
    Review(i64),
    /// This job is short of memory that no job holds.
    Outside(i64),
}

/// The queue at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Summary {
    pub running: usize,
    pub waiting: usize,
    pub needs: usize,
}

/// What is measured, not stored.
#[derive(Default, Clone)]
struct Live {
    held: u64,
    vram: u64,
    cpu_us: u64,
    /// When that was.
    measured_at: i64,
    pids: Vec<u32>,
    idle_since: Option<i64>,
    idle_from_us: u64,
    oom: bool,
    gone_at: Option<i64>,
    place: usize,
    waits: Option<(String, String)>,
    /// Nothing runs that could end and make the room it waits for.
    outside: bool,
}

/// What one look at the machine found.
#[derive(Default)]
struct Look {
    groups: HashMap<i64, Option<Group>>,
    memory: Option<(u64, u64)>,
    gpus: Option<(Vec<GpuUse>, Vec<admit::GpuNow>)>,
    manager: Option<Manager>,
}

impl JobQueue {
    pub fn new(
        host: std::result::Result<Box<dyn Host>, String>,
        paths: Option<Paths>,
        settings: Settings,
        node: String,
    ) -> JobQueue {
        let (host, off) = match (host, &paths) {
            (Err(why), _) => (None, format!("the job queue doesn't run here: {why}")),
            (Ok(h), Some(p)) if p.may_own => (Some(h), "the job queue is starting".to_string()),
            (Ok(h), _) => (
                Some(h),
                "no ASM daemon keeps this host's job queue now. This one runs on a data directory \
                 of its own, so it only passes jobs on (ASM_JOBS_DIR gives it a private queue)"
                    .to_string(),
            ),
        };
        JobQueue {
            host,
            paths,
            settings,
            node,
            secret: Uuid::new_v4().simple().to_string(),
            url: Mutex::new(String::new()),
            owned: Mutex::new(None),
            off: Mutex::new(off),
            changed: watch::channel(0).0,
            poke: (Mutex::new(false), Condvar::new()),
            asked_at: Mutex::new(0),
            clock: crate::util::now_millis,
        }
    }

    /// Keep the queue from now on. `url` is where this daemon answers.
    pub fn start(self: &Arc<Self>, url: &str) {
        *self.url.lock() = url.to_string();
        if self.host.is_none() || self.paths.as_ref().is_none_or(|p| !p.may_own) {
            tracing::info!("not keeping a job queue: {}", self.off.lock());
            return;
        }
        // Once here, so the first sessions launched are told of the queue.
        self.tick();
        let this = self.clone();
        let spawned = std::thread::Builder::new()
            .name("jobs".into())
            .spawn(move || loop {
                this.tick();
                let mut poked = this.poke.0.lock();
                if !*poked {
                    this.poke.1.wait_for(&mut poked, TICK);
                }
                *poked = false;
            });
        if let Err(e) = spawned {
            tracing::error!("the job queue has no thread to run on: {e}");
        }
    }

    /// Whether sessions of this daemon can run jobs.
    pub fn is_reachable(&self) -> bool {
        self.owned.lock().is_some() || self.elsewhere().is_some()
    }

    /// The daemon that keeps the queue, when it is another. Its answers may
    /// still fail to come: the file outlives a daemon that is gone.
    pub fn elsewhere(&self) -> Option<Owner> {
        if self.host.is_none() || self.owned.lock().is_some() {
            return None;
        }
        let owner = Owner::read(&self.paths.as_ref()?.owner)?;
        (owner.secret != self.secret).then_some(owner)
    }

    pub fn node(&self) -> &str {
        &self.node
    }

    /// Whether a request came from another daemon of this user's.
    pub fn knows(&self, secret: &str) -> bool {
        secret == self.secret
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    fn wake(&self) {
        *self.poke.0.lock() = true;
        self.poke.1.notify_one();
    }

    /// Bumped whenever a job, or what a job waits for, changed.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn host(&self) -> Answer<&dyn Host> {
        self.host
            .as_deref()
            .ok_or_else(|| JobError::Off(self.off.lock().clone()))
    }

    /// Look at the machine and move every job on. Blocking.
    pub fn tick(&self) {
        self.pass(false);
    }

    fn pass(&self, look_anyway: bool) {
        let now = self.now();
        let Some(host) = self.host.as_deref() else {
            return;
        };
        // Asked here, where the queue would be taken: requests look too.
        if self.paths.as_ref().is_none_or(|p| !p.may_own) {
            return;
        }
        if let Err(e) = self.take_ownership(host) {
            let mut off = self.off.lock();
            let why = format!("the job queue can't start: {e:#}");
            if *off != why {
                tracing::warn!("{why}");
                *off = why;
            }
            return;
        }
        let Some((cgroups, wants_gpu, wants_manager)) = self.owned.lock().as_ref().and_then(|o| {
            let active = !o.jobs.is_empty() || !o.untaken.is_empty();
            if !active && !look_anyway {
                return None;
            }
            let gpu_jobs = o.jobs.iter().any(|j| need_of(j).gpu());
            let waiting = o.jobs.iter().any(|j| j.state == State::Queued);
            let settling = o.live.values().any(|l| l.gone_at.is_some());
            Some((
                o.jobs
                    .iter()
                    .filter(|j| j.state == State::Running)
                    .filter_map(|j| Some((j.num, j.cgroup.clone()?)))
                    .collect::<Vec<_>>(),
                look_anyway || (gpu_jobs && (waiting || now - o.gpus_at >= GPU_EVERY_MS)),
                look_anyway || waiting || settling || now - o.manager_at >= MANAGER_EVERY_MS,
            ))
        }) else {
            return;
        };

        // What jobs hold is read before what is free. A job that grows in
        // between is then counted twice, never missed.
        let mut look = Look::default();
        for (num, cgroup) in cgroups {
            look.groups.insert(num, host.group(&cgroup));
        }
        if wants_gpu {
            let used = host.gpu_use();
            look.gpus = Some((used, host.gpus()));
        }
        match host.memory() {
            Ok(m) => look.memory = Some(m),
            Err(e) => tracing::warn!("can't read free memory, so no job starts: {e:#}"),
        }
        if wants_manager {
            look.manager = Some(host.manager());
        }

        let mut owned = self.owned.lock();
        let Some(o) = owned.as_mut() else { return };
        let waits_changed = o.step(look, host, &self.settings, now);
        let needs = o.needs(now);
        let needs_changed = needs != o.needs;
        o.needs = needs;
        match o.flush() {
            Ok(changed) => {
                if changed || waits_changed || needs_changed {
                    self.changed.send_modify(|v| *v += 1);
                }
            }
            Err(e) => tracing::error!("the job journal can't be written: {e:#}"),
        }
    }

    /// Become the host's queue owner if nobody is. Kept until this daemon
    /// exits: the lock goes with the process.
    fn take_ownership(&self, host: &dyn Host) -> Result<()> {
        let mut owned = self.owned.lock();
        if owned.is_some() {
            return Ok(());
        }
        let paths = self.paths.as_ref().context("no place to keep the queue")?;
        for p in [&paths.owner, &paths.journal] {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
            }
        }
        let mut options = File::options();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .open(&paths.owner)
            .with_context(|| format!("opening {}", paths.owner.display()))?;
        if file.try_lock().is_err() {
            let whose = Owner::read(&paths.owner).map_or("another address".into(), |o| o.url);
            anyhow::bail!("another ASM daemon keeps this host's queue, at {whose}");
        }
        let me = Owner {
            url: self.url.lock().clone(),
            secret: self.secret.clone(),
            pid: std::process::id(),
        };
        file.set_len(0)?;
        std::io::Write::write_all(&mut file, &serde_json::to_vec(&me)?)?;

        let journal = Journal::open(&paths.journal)?;
        let jobs = journal.active()?;
        let (total, free) = host.memory()?;
        tracing::info!(
            active = jobs.len(),
            journal = %paths.journal.display(),
            "this daemon keeps the host's job queue"
        );
        *owned = Some(Owned {
            _lock: file,
            held_all: journal.flag(HELD_ALL)?,
            journal,
            jobs,
            live: HashMap::new(),
            now: HostNow {
                ram_total: total,
                ram_free: free,
                cpus: host.cpus(),
                gpus: host.gpus(),
            },
            manager: host.manager(),
            manager_at: 0,
            gpus_at: 0,
            saved: HashMap::new(),
            needs: Vec::new(),
            untaken: Vec::new(),
        });
        drop(owned);
        self.changed.send_modify(|v| *v += 1);
        Ok(())
    }

    /// Run `f` on the queue and write down what it changed before answering.
    /// If that can't be written, nothing has happened.
    fn change<T>(&self, f: impl FnOnce(&mut Owned, &dyn Host) -> Answer<T>) -> Answer<T> {
        let host = self.host()?;
        let mut owned = self.owned.lock();
        let Some(o) = owned.as_mut() else {
            return Err(JobError::Off(self.off.lock().clone()));
        };
        let before = o.jobs.clone();
        let out = f(o, host);
        match o.flush() {
            Ok(_) => {}
            Err(e) => {
                o.jobs = before;
                return Err(JobError::Failed(e.context("writing the job journal")));
            }
        }
        drop(owned);
        self.changed.send_modify(|v| *v += 1);
        self.wake();
        out
    }

    fn read<T>(&self, f: impl FnOnce(&Owned) -> Answer<T>) -> Answer<T> {
        self.host()?;
        let owned = self.owned.lock();
        match owned.as_ref() {
            Some(o) => f(o),
            None => Err(JobError::Off(self.off.lock().clone())),
        }
    }

    pub fn submit(&self, caller: &Caller, request: Request, cli_pid: u32) -> Answer<Submitted> {
        if request.command.is_empty() {
            return Err(JobError::Refused("there is no command to run".into()));
        }
        if request.ram == 0 {
            return Err(JobError::Refused("say what the job needs at its peak: --ram 13G".into()));
        }
        // Agents may only lower a job's priority: with more, sessions would
        // move themselves to the front.
        let mut request = request;
        if caller.session.is_some() {
            request.priority = request.priority.min(0);
        }
        let set = &self.settings;
        self.change(|o, host| {
            let start = host.started(cli_pid).ok_or_else(|| {
                JobError::Refused(format!("process {cli_pid} isn't running on this host"))
            })?;
            let need = need_for(&request);
            if let Some(outer) = o.enclosing(host, cli_pid) {
                return covers(outer, &request, &need).map(|()| Submitted::Inside(outer.num));
            }
            if let Some(why) = o.now.never(&need, &set.limits) {
                return Err(JobError::Refused(format!("this job can never run here: {why}")));
            }
            let ttl_ms = set.ttl(request.ttl_ms);
            let mut job = Job {
                num: 0,
                id: Uuid::new_v4().simple().to_string(),
                node: caller.node.clone(),
                session: caller.session.clone(),
                owner: caller.label.clone(),
                ram: request.ram,
                vram: request.vram,
                state: State::Queued,
                queued_at: self.now(),
                cli: Proc {
                    pid: cli_pid,
                    start,
                },
                placed: None,
                held: false,
                attempt: 0,
                grant: None,
                gpu: None,
                cgroup: None,
                main: None,
                manager: None,
                started_at: None,
                main_exited_at: None,
                exit: None,
                ended_at: None,
                reason: None,
                ttl_ms,
                ttl_due: None,
                kept: 0,
                review: None,
                idle_asked: false,
                left_asked: false,
                stop: None,
                peak_ram: 0,
                peak_vram: 0,
                cpu: None,
                notices: Vec::new(),
                request,
            };
            if let Some(asked) = job.request.ttl_ms.filter(|&t| t != ttl_ms) {
                job.notices.push(format!(
                    "a TTL of {} isn't allowed here; it is {}",
                    duration(asked),
                    duration(ttl_ms)
                ));
            }
            o.journal.add(&mut job)?;
            let num = job.num;
            tracing::info!("job {} queued: {}", job.in_log(), asks(&job));
            o.jobs.push(job);
            Ok(Submitted::Queued(num))
        })
    }

    /// Whether a job like this would start now, wait, or never run.
    pub fn fit(&self, request: &Request) -> Answer<Value> {
        self.pass(true);
        self.read(|o| {
            let need = need_for(request);
            if let Some(why) = o.now.never(&need, &self.settings.limits) {
                return Ok(json!({ "fit": "never", "why": why }));
            }
            let (short, _) = o.now.shortfall(&need, &o.running(), &self.settings.limits);
            Ok(if short.is_empty() {
                json!({ "fit": "now" })
            } else {
                json!({ "fit": "later", "why": lacks(&short) })
            })
        })
    }

    /// One job, as `job run` follows it: with the grant while it holds one,
    /// and the notices after the first `seen`.
    pub fn follow(&self, caller: &Caller, num: i64, seen: usize) -> Answer<Value> {
        self.read(|o| {
            let job = o.own(caller, num)?;
            let mut v = o.view(&job, self.now());
            v["notices"] = json!(job.notices.iter().skip(seen).collect::<Vec<_>>());
            v["notice_count"] = json!(job.notices.len());
            if let (State::Granted, Some(grant)) = (job.state, &job.grant) {
                v["grant"] = json!({
                    "token": grant.token,
                    "unit": job.unit(),
                    "memory_max": ceiling(job.ram),
                    "cpu_weight": (100 * job.request.cpus.max(1)).min(10_000),
                });
            }
            Ok(v)
        })
    }

    pub fn show(&self, num: i64) -> Answer<Value> {
        self.read(|o| {
            let job = o.find(num)?;
            Ok(o.view(&job, self.now()))
        })
    }

    pub fn summary(&self) -> Answer<Summary> {
        self.read(|o| {
            let waiting = o.jobs.iter().filter(|j| j.state == State::Queued).count();
            Ok(Summary {
                running: o.jobs.len() - waiting,
                waiting,
                needs: o.needs.len(),
            })
        })
    }

    pub fn list(&self) -> Answer<Value> {
        self.pass(true);
        self.read(|o| {
            let now = self.now();
            let limits = &self.settings.limits;
            let mut jobs: Vec<&Job> = o.jobs.iter().collect();
            jobs.sort_by_key(|j| {
                let place = o.live.get(&j.num).map_or(0, |l| l.place);
                (j.state == State::Queued, place, j.num)
            });
            let owed = |ram: bool| -> u64 {
                o.running()
                    .iter()
                    .map(|r| {
                        if ram {
                            r.need.ram.saturating_sub(r.held_ram)
                        } else {
                            r.need.vram.saturating_sub(r.held_vram)
                        }
                    })
                    .sum()
            };
            Ok(json!({
                "node": self.node,
                "host": {
                    "ram_total": o.now.ram_total,
                    "ram_free": o.now.ram_free,
                    "ram_owed": owed(true),
                    "ram_reserve": limits.reserve_ram,
                    "cpus": o.now.cpu_budget(limits),
                    "cpus_asked": o.running().iter().map(|r| r.need.cpus).sum::<u32>(),
                    "vram_owed": owed(false),
                    "vram_reserve": limits.reserve_vram,
                    "gpus": o.now.gpus.iter().map(|g| json!({
                        "uuid": g.uuid, "name": g.name, "total": g.total, "free": g.free,
                        "owed": o.now.vram_owed(&g.uuid, &o.running()),
                    })).collect::<Vec<_>>(),
                },
                "manager": { "up": o.manager.up, "protected": o.manager.protected },
                "held_all": o.held_all,
                "needs": o.needs,
                "ttl_min_ms": self.settings.ttl_min_ms,
                "ttl_max_ms": self.settings.ttl_max_ms,
                "jobs": jobs.iter().map(|j| o.view(j, now)).collect::<Vec<_>>(),
                "ended": o.journal.ended(8)?.iter().map(|j| o.view(j, now)).collect::<Vec<_>>(),
            }))
        })
    }

    /// The job's first process asks to be let through: `job start`, inside the
    /// scope. Only now does the job count as running, and only a grant that
    /// still holds gets there.
    pub fn redeem(&self, caller: &Caller, num: i64, token: &str, pid: u32) -> Answer<Value> {
        let manager = self.host()?.manager();
        self.change(|o, host| {
            let now = self.now();
            let job = o.own_mut(caller, num)?;
            let holds = job.state == State::Granted
                && job.grant.as_ref().is_some_and(|g| g.token == token && now <= g.expires);
            if !holds {
                return Err(JobError::Conflict(format!(
                    "job {num} isn't cleared to start any more"
                )));
            }
            let cgroup = host
                .cgroup_of(pid)
                .filter(|c| c.rsplit('/').next() == Some(&format!("{}.scope", job.unit())))
                .ok_or_else(|| {
                    JobError::Conflict(format!("process {pid} isn't in job {num}'s cgroup"))
                })?;
            let start = host
                .started(pid)
                .ok_or_else(|| JobError::Conflict(format!("process {pid} is gone")))?;
            job.state = State::Running;
            job.grant = None;
            job.cgroup = Some(cgroup);
            job.main = Some(Proc { pid, start });
            job.manager = Some(manager.id);
            job.started_at = Some(now);
            job.ttl_due = Some(now + job.ttl_ms);
            let waited = duration(now - job.queued_at);
            tracing::info!("job {} started after waiting {waited}", job.in_log());
            let mut env = vec![
                json!(["ASM_JOB_ID", num.to_string()]),
                json!(["ASM_JOB_ATTEMPT", job.attempt.to_string()]),
            ];
            if let Some(gpu) = &job.gpu {
                env.push(json!(["CUDA_VISIBLE_DEVICES", gpu]));
            }
            Ok(json!({ "env": env }))
        })
    }

    /// `job run` says how the command ended, or that it never started.
    pub fn exited(&self, caller: &Caller, num: i64, exit: Exit) -> Answer<()> {
        let up = self.host()?.manager().up;
        self.change(|o, _| {
            let Ok(job) = o.own_mut(caller, num) else {
                return Ok(());
            };
            let unit = job.unit();
            let untaken = job.state == State::Granted;
            match job.state {
                State::Running => {
                    job.exit.get_or_insert(exit);
                    job.main_exited_at.get_or_insert(self.now());
                }
                State::Granted if up => {
                    job.exit = Some(exit);
                    end(
                        job,
                        State::Failed,
                        Some("its cgroup couldn't be made, so it never started".into()),
                        self.now(),
                    );
                }
                State::Granted => back_in_line(job, "the user's systemd manager is down"),
                _ => {}
            }
            if untaken {
                o.untaken.push((unit, self.now()));
            }
            Ok(())
        })
    }

    /// The job is still needed: a new TTL, and a smaller reservation if one is
    /// named.
    pub fn keep(
        &self,
        caller: &Caller,
        num: i64,
        ttl_ms: Option<i64>,
        ram: Option<u64>,
        vram: Option<u64>,
    ) -> Answer<Value> {
        let set = &self.settings;
        self.change(|o, host| {
            let now = self.now();
            let held = o.live.get(&num).cloned().unwrap_or_default();
            let job = o.own_mut(caller, num)?;
            if job.state != State::Running {
                return Err(JobError::Conflict(format!(
                    "job {num} is {}, so there is nothing to keep",
                    job.state.as_str()
                )));
            }
            if job.stop.is_some() {
                return Err(JobError::Conflict(format!("job {num} is being stopped")));
            }
            for (what, asked, reserved, holds) in [
                ("RAM", ram, job.ram, held.held),
                ("GPU memory", vram, job.vram, held.vram),
            ] {
                let Some(asked) = asked else { continue };
                if asked > reserved {
                    return Err(JobError::Refused(format!(
                        "`keep` only lowers a reservation, and job {num} has {} of {what}",
                        size(reserved)
                    )));
                }
                if asked < holds {
                    return Err(JobError::Refused(format!(
                        "job {num} holds {} of {what} now, so it can't be cut to {}",
                        size(holds),
                        size(asked)
                    )));
                }
            }
            if let Some(ram) = ram {
                host.set_ceiling(&job.unit(), ceiling(ram))?;
                job.ram = ram;
            }
            if let Some(vram) = vram {
                job.vram = vram;
            }
            if let Some(ttl) = ttl_ms {
                job.ttl_ms = set.ttl(Some(ttl));
            }
            job.ttl_due = Some(now + job.ttl_ms);
            job.kept += 1;
            job.review = None;
            job.idle_asked = false;
            if let Some(l) = o.live.get_mut(&num) {
                l.idle_since = None;
            }
            let job = o.find(num)?;
            Ok(o.view(&job, now))
        })
    }

    /// Take a waiting job out, or stop a running one: asked first, killed
    /// after the grace, or at once with `kill_now`.
    pub fn cancel(&self, caller: &Caller, num: i64, kill_now: bool) -> Answer<Value> {
        let grace = self.settings.stop_grace_ms;
        self.change(|o, host| {
            let now = self.now();
            let pids = o.live.get(&num).map(|l| l.pids.clone()).unwrap_or_default();
            let job = o.own_mut(caller, num)?;
            let mut untaken = None;
            // Worth saying only to someone else.
            let by_user = caller.session.is_none() && job.session.is_some();
            match job.state {
                State::Queued | State::Granted => {
                    if job.state == State::Granted {
                        untaken = Some(job.unit());
                    }
                    let why = by_user.then(|| "the user took it out of the queue".to_string());
                    end(job, State::Cancelled, why, now);
                }
                State::Running => {
                    begin_stop(job, host, &pids, grace, now);
                    if let Some(stop) = job.stop.as_mut().filter(|_| by_user) {
                        stop.by_user = true;
                        job.notices.push("the user is stopping this job".into());
                    }
                    if kill_now {
                        if let (Some(stop), Some(cgroup)) = (&mut job.stop, &job.cgroup) {
                            stop.killed = true;
                            host.kill_group(cgroup);
                        }
                    }
                }
                state => {
                    return Err(JobError::Conflict(format!(
                        "job {num} is already {}",
                        state.as_str()
                    )))
                }
            }
            let job = job.clone();
            o.untaken.extend(untaken.map(|u| (u, now)));
            Ok(o.view(&job, now))
        })
    }

    /// Put a waiting job at `place`, counted from 1. The jobs above it stay
    /// where they are now, so the line the user sees is the line they get.
    pub fn place(&self, caller: &Caller, num: i64, place: usize) -> Answer<Value> {
        by_user(caller)?;
        let limits = &self.settings.limits;
        self.change(|o, _| {
            let now = self.now();
            o.waiting_mut(num)?;
            let mut line: Vec<i64> = admit::order(&o.now, &o.running(), &o.waiting(), limits, now)
                .iter()
                .map(|w| w.num)
                .filter(|&n| n != num)
                .collect();
            let at = place.max(1).min(line.len() + 1);
            line.insert(at - 1, num);
            for (i, n) in line.iter().enumerate() {
                let job = o.waiting_mut(*n)?;
                if i < at || job.placed.is_some() {
                    job.placed = Some(i as i64);
                }
            }
            let job = o.waiting_mut(num)?;
            job.notices.push(format!("the user moved this job to place {at} in the line"));
            let job = job.clone();
            Ok(o.view(&job, now))
        })
    }

    /// Hold a waiting job back, or let it go on.
    pub fn hold(&self, caller: &Caller, num: i64, held: bool) -> Answer<Value> {
        by_user(caller)?;
        self.change(|o, _| {
            let job = o.waiting_mut(num)?;
            if job.held != held {
                job.held = held;
                job.notices.push(if held {
                    "the user holds this job back until they release it".into()
                } else {
                    "the user released this job".into()
                });
            }
            let job = job.clone();
            Ok(o.view(&job, self.now()))
        })
    }

    pub fn set_priority(&self, caller: &Caller, num: i64, priority: i32) -> Answer<Value> {
        by_user(caller)?;
        self.change(|o, _| {
            let job = o.waiting_mut(num)?;
            job.request.priority = priority;
            job.notices.push(format!("the user set this job's priority to {priority}"));
            let job = job.clone();
            Ok(o.view(&job, self.now()))
        })
    }

    /// Start a waiting job out of turn, into the reserve if need be. What
    /// running jobs are owed isn't the user's to give: they can grow into it
    /// faster than anything could stop them.
    pub fn start_now(&self, caller: &Caller, num: i64) -> Answer<Value> {
        by_user(caller)?;
        let set = &self.settings;
        self.change(|o, _| {
            let now = self.now();
            let (gpu, taken) = o.out_of_turn(num, set)?;
            o.live.insert(num, Live::default());
            let job = o.waiting_mut(num)?;
            grant(job, gpu, set, now);
            job.notices.push("the user started this job out of turn".into());
            let job = job.clone();
            let mut v = o.view(&job, now);
            v["from_reserve"] = json!(taken);
            Ok(v)
        })
    }

    /// What [`start_now`](Self::start_now) would take of the reserve, asked
    /// before the user decides. It is worked out again when they do.
    pub fn could_start(&self, num: i64) -> Answer<Value> {
        self.pass(true);
        self.read(|o| match o.out_of_turn(num, &self.settings) {
            Ok((_, taken)) => Ok(json!({ "fits": true, "from_reserve": taken })),
            Err(JobError::Conflict(why)) => Ok(json!({ "fits": false, "why": why })),
            Err(e) => Err(e),
        })
    }

    /// Hold the whole line, or let it go on. Running jobs aren't touched, and
    /// a job the user starts by hand still starts.
    pub fn hold_all(&self, caller: &Caller, held: bool) -> Answer<()> {
        by_user(caller)?;
        let set = &self.settings;
        self.change(|o, _| {
            o.journal.set_flag(HELD_ALL, held)?;
            o.held_all = held;
            o.explain(set, self.now());
            Ok(())
        })
    }

    /// Forget every place the user gave a job.
    pub fn automatic_order(&self, caller: &Caller) -> Answer<()> {
        by_user(caller)?;
        let set = &self.settings;
        self.change(|o, _| {
            for job in o.jobs.iter_mut().filter(|j| j.state == State::Queued) {
                if job.placed.take().is_some() {
                    job.notices.push("the user put the line back into its automatic order".into());
                }
            }
            o.explain(set, self.now());
            Ok(())
        })
    }

    /// The job a process belongs to, and the systemd unit it runs in.
    pub fn who(&self, pid: u32) -> Answer<(Option<Value>, Option<String>)> {
        let cgroup = self.host()?.cgroup_of(pid).unwrap_or_default();
        let unit = cgroup
            .split('/')
            .rev()
            .find(|p| p.ends_with(".service") && !p.starts_with("user@"))
            .map(str::to_owned);
        let job = self.read(|o| {
            Ok(o.jobs
                .iter()
                .find(|j| in_cgroup(&cgroup, j.cgroup.as_deref()))
                .map(|j| o.view(j, self.now())))
        })?;
        Ok((job, unit))
    }

    /// What should be typed into sessions of this daemon once they are idle.
    /// Asks the owner of the queue, now and then, if that is another daemon.
    pub fn to_type(&self) -> Vec<ToType> {
        let Some(owner) = self.elsewhere() else {
            return self.to_type_for(&self.node);
        };
        let now = self.now();
        if now - std::mem::replace(&mut *self.asked_at.lock(), now) < NOTICES_EVERY_MS {
            return Vec::new();
        }
        owner
            .call(&self.itself(), "GET", "/api/jobs/notices", None, NOTICES_TIMEOUT)
            .ok()
            .filter(|(status, _)| *status == 200)
            .and_then(|(_, body)| serde_json::from_slice(&body).ok())
            .unwrap_or_default()
    }

    /// This daemon, asking for itself.
    fn itself(&self) -> Caller {
        Caller {
            session: None,
            label: "daemon".into(),
            node: self.node.clone(),
        }
    }

    pub fn to_type_for(&self, node: &str) -> Vec<ToType> {
        self.read(|o| {
            let mut out: Vec<ToType> = o
                .jobs
                .iter()
                .filter(|j| j.node == node)
                .filter_map(|j| {
                    let r = j.review.as_ref()?;
                    (r.typed_at.is_none() && !r.for_user).then(|| ToType {
                        session: j.session.clone().unwrap_or_default(),
                        text: format!("ASM job queue: {}", r.text),
                        what: What::Review(j.num),
                    })
                })
                .collect();
            out.extend(o.journal.letters(node)?.into_iter().map(|l| ToType {
                session: l.session,
                text: l.text,
                what: What::Letter(l.id),
            }));
            Ok(out)
        })
        .unwrap_or_default()
    }

    /// It is about to be typed: call this first, and type only if it says so. A
    /// notice that is lost is better than one typed again and again.
    pub fn typed(&self, what: What) -> bool {
        self.settle(what, true)
    }

    /// There is no session to type it into: a review is then the user's.
    pub fn nobody_to_ask(&self, what: What) {
        self.settle(what, false);
    }

    fn settle(&self, what: What, typed: bool) -> bool {
        if let Some(owner) = self.elsewhere() {
            let body = json!({ "what": what, "typed": typed }).to_string();
            let path = "/api/jobs/notices/settled";
            let answer = owner.call(&self.itself(), "POST", path, Some(body.as_bytes()), NOTICES_TIMEOUT);
            return matches!(answer, Ok((200, b)) if b == b"true");
        }
        self.settled(what, typed)
    }

    /// Returns whether it was still open. A review may have been answered
    /// since it was read.
    pub fn settled(&self, what: What, typed: bool) -> bool {
        let done = self.change(|o, _| match what {
            What::Letter(id) => Ok(o.journal.drop_letter(id)?),
            What::Review(num) => {
                let now = self.now();
                let review = o.jobs.iter_mut().find(|j| j.num == num).and_then(|j| j.review.as_mut());
                let Some(r) = review.filter(|r| r.typed_at.is_none() && !r.for_user) else {
                    return Ok(false);
                };
                if typed {
                    r.typed_at = Some(now);
                } else {
                    r.for_user = true;
                }
                Ok(true)
            }
        });
        done.unwrap_or_else(|e| {
            tracing::warn!("a job notice stays unsent: {e:?}");
            false
        })
    }
}

/// Only the user arranges the queue. With more than its own jobs to keep and
/// cancel, a session would move itself to the front.
fn by_user(caller: &Caller) -> Answer<()> {
    match caller.session {
        None => Ok(()),
        Some(_) => Err(JobError::Refused("only the user can do this".into())),
    }
}

fn grant(job: &mut Job, gpu: Option<String>, set: &Settings, now: i64) {
    job.state = State::Granted;
    job.attempt += 1;
    job.held = false;
    job.gpu = gpu;
    job.grant = Some(Grant {
        token: Uuid::new_v4().simple().to_string(),
        expires: now + set.grant_ms,
    });
}

fn need_for(r: &Request) -> Need {
    Need {
        ram: ceiling(r.ram),
        vram: r.vram,
        cpus: r.cpus,
        exclusive: r.exclusive,
    }
}

fn need_of(j: &Job) -> Need {
    Need {
        ram: ceiling(j.ram),
        vram: j.vram,
        cpus: j.request.cpus,
        exclusive: j.request.exclusive,
    }
}

fn in_cgroup(path: &str, job: Option<&str>) -> bool {
    job.is_some_and(|c| path == c || path.strip_prefix(c).is_some_and(|r| r.starts_with('/')))
}

/// A `job run` inside a job can't queue: it would wait behind its own parent,
/// which waits for it. It runs under the outer reservation or not at all.
fn covers(outer: &Job, r: &Request, need: &Need) -> Answer<()> {
    let have = need_of(outer);
    let mut over = Vec::new();
    if r.ram > outer.ram {
        over.push(format!("{} of RAM", size(r.ram)));
    }
    if need.vram > have.vram {
        over.push(format!("{} of GPU memory", size(need.vram)));
    }
    if need.cpus > have.cpus {
        over.push(format!("{} CPUs", need.cpus));
    }
    if need.exclusive && !have.exclusive {
        over.push("the GPU to itself".into());
    }
    if over.is_empty() {
        return Ok(());
    }
    Err(JobError::Refused(format!(
        "this runs inside job {}, which didn't reserve {}. A job inside a job can't queue: reserve \
         the whole need once, on the outer `job run`",
        outer.title(),
        over.join(", ")
    )))
}

fn not_waiting(job: &Job) -> JobError {
    JobError::Conflict(format!("job {} isn't waiting: it is {}", job.num, job.state.as_str()))
}

fn lacks(short: &[(Short, u64)]) -> String {
    format!("short of {}", amounts(short))
}

fn amounts(short: &[(Short, u64)]) -> String {
    let parts: Vec<String> = short
        .iter()
        .map(|(what, n)| match what {
            Short::Ram => format!("{} of RAM", size(*n)),
            Short::Vram => format!("{} of GPU memory", size(*n)),
            Short::Cpus => format!("{n} CPU{}", if *n == 1 { "" } else { "s" }),
            Short::Gpu => "a place on the GPU".into(),
        })
        .collect();
    parts.join(" and ")
}

fn end(job: &mut Job, state: State, reason: Option<String>, now: i64) {
    job.state = state;
    job.reason = reason;
    job.ended_at = Some(now);
    job.grant = None;
    job.review = None;
    let mut how = state.as_str().to_string();
    if let Some(ran) = job.ran_for(now) {
        how += &format!(" after {ran}");
    }
    if let Some(why) = &job.reason {
        how += &format!(": {why}");
    }
    if let Some(report) = job.report() {
        how += &format!(". {report}");
    }
    tracing::info!("job {} ended: {how}", job.in_log());
}

/// What a job asks for, for the log.
fn asks(job: &Job) -> String {
    let r = &job.request;
    let mut s = format!("{} of RAM", size(r.ram));
    if r.vram > 0 {
        s += &format!(", {} of GPU memory", size(r.vram));
    }
    if r.exclusive {
        s += ", a GPU to itself";
    }
    s + &format!(", {} CPU{}", r.cpus, if r.cpus == 1 { "" } else { "s" })
}

fn back_in_line(job: &mut Job, why: &str) {
    job.state = State::Queued;
    job.grant = None;
    job.gpu = None;
    tracing::info!("job {} not started, back in the queue: {why}", job.in_log());
    job.notices.push(format!("not started: {why}. It keeps its place in the queue"));
}

/// Ask a running job to end. Asking twice changes nothing.
fn begin_stop(job: &mut Job, host: &dyn Host, pids: &[u32], grace: i64, now: i64) {
    if job.stop.is_some() {
        return;
    }
    let main = job
        .main
        .filter(|m| job.main_exited_at.is_none() && host.started(m.pid) == Some(m.start));
    let leftovers = main.is_none() && !job.request.detach;
    match main {
        Some(m) => host.terminate(&[m.pid]),
        None => host.terminate(pids),
    }
    job.review = None;
    job.stop = Some(Stop {
        at: now,
        deadline: now + if leftovers { SWEEP_MS } else { grace },
        leftovers,
        swept: main.is_none(),
        killed: false,
        by_user: false,
    });
}

impl Owned {
    fn find(&self, num: i64) -> Answer<Job> {
        if let Some(j) = self.jobs.iter().find(|j| j.num == num) {
            return Ok(j.clone());
        }
        self.journal.get(num)?.ok_or(JobError::NoSuchJob(num))
    }

    /// The user may touch any job; a session only its own.
    fn own(&self, caller: &Caller, num: i64) -> Answer<Job> {
        let job = self.find(num)?;
        if caller.session.is_some() && caller.session != job.session {
            return Err(JobError::NotYours(num));
        }
        Ok(job)
    }

    fn own_mut(&mut self, caller: &Caller, num: i64) -> Answer<&mut Job> {
        let job = self.own(caller, num)?;
        self.jobs
            .iter_mut()
            .find(|j| j.num == num)
            .ok_or_else(|| JobError::Conflict(format!("job {num} is already {}", job.state.as_str())))
    }

    /// A job that hasn't started, for the user to arrange.
    fn waiting_mut(&mut self, num: i64) -> Answer<&mut Job> {
        let job = self.find(num)?;
        self.jobs
            .iter_mut()
            .find(|j| j.num == num && j.state == State::Queued)
            .ok_or_else(|| not_waiting(&job))
    }

    /// The GPU a waiting job would get if it started now, and what that takes
    /// of the reserve.
    fn out_of_turn(&self, num: i64, set: &Settings) -> Answer<(Option<String>, Option<String>)> {
        let job = self.find(num)?;
        if job.state != State::Queued {
            return Err(not_waiting(&job));
        }
        if !self.manager.up {
            return Err(JobError::Conflict(
                "nothing can start: the user's systemd manager is down".into(),
            ));
        }
        let need = need_of(&job);
        let running = self.running();
        let bare = Limits {
            reserve_ram: 0,
            reserve_vram: 0,
            reserve_cpus: 0,
            ..set.limits.clone()
        };
        let (short, gpu) = self.now.shortfall(&need, &running, &bare);
        if !short.is_empty() {
            return Err(JobError::Conflict(format!(
                "job {num} doesn't fit, not even into the reserve: it is {}. Cancel or wait for \
                 a running job",
                lacks(&short)
            )));
        }
        let (taken, _) = self.now.shortfall(&need, &running, &set.limits);
        Ok((gpu, (!taken.is_empty()).then(|| amounts(&taken))))
    }

    fn needs(&self, now: i64) -> Vec<Needs> {
        let mut out = Vec::new();
        if !self.manager.up {
            out.push(Needs::Manager);
        }
        for j in &self.jobs {
            if j.state == State::Running && j.review.as_ref().is_some_and(|r| r.for_user) {
                out.push(Needs::Review(j.num));
            }
            let outside = self.live.get(&j.num).is_some_and(|l| l.outside);
            if j.state == State::Queued && outside && now - j.queued_at >= OUTSIDE_MS {
                out.push(Needs::Outside(j.num));
            }
        }
        out
    }

    fn enclosing(&self, host: &dyn Host, pid: u32) -> Option<&Job> {
        let path = host.cgroup_of(pid)?;
        self.jobs
            .iter()
            .find(|j| in_cgroup(&path, j.cgroup.as_deref()))
    }

    fn running(&self) -> Vec<Running> {
        self.jobs
            .iter()
            .filter(|j| matches!(j.state, State::Granted | State::Running))
            .map(|j| {
                let live = self.live.get(&j.num);
                Running {
                    session: j.session.clone().unwrap_or_default(),
                    need: need_of(j),
                    held_ram: live.map_or(0, |l| l.held),
                    held_vram: live.map_or(0, |l| l.vram),
                    gpu: j.gpu.clone(),
                }
            })
            .collect()
    }

    /// Write every job that changed. Ended jobs leave the list once written.
    fn flush(&mut self) -> Result<bool> {
        let mut changed = false;
        for job in &self.jobs {
            let text = serde_json::to_string(job)?;
            if self.saved.get(&job.num) != Some(&text) {
                self.journal.save(job)?;
                self.saved.insert(job.num, text);
                changed = true;
            }
        }
        let (saved, live) = (&mut self.saved, &mut self.live);
        self.jobs.retain(|j| {
            if j.state.ended() {
                saved.remove(&j.num);
                live.remove(&j.num);
            }
            !j.state.ended()
        });
        Ok(changed)
    }

    /// Move every job on by one look. Returns whether what a job waits for
    /// changed.
    fn step(&mut self, look: Look, host: &dyn Host, set: &Settings, now: i64) -> bool {
        let used = look.gpus.map(|(used, gpus)| {
            self.now.gpus = gpus;
            self.gpus_at = now;
            used
        });
        if let Some(m) = look.manager {
            if self.manager.up != m.up {
                tracing::warn!(up = m.up, "the user's systemd manager changed state");
            }
            self.manager = m;
            self.manager_at = now;
        }
        if let Some((total, free)) = look.memory {
            self.now.ram_total = total;
            self.now.ram_free = free;
        }

        let waiting = self.jobs.iter().filter(|j| j.state == State::Queued).count();
        let cpus = self.now.cpu_budget(&set.limits);
        let mut lost: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        for job in &mut self.jobs {
            match job.state {
                State::Running => {
                    let live = self.live.entry(job.num).or_default();
                    match look.groups.get(&job.num) {
                        None => {}
                        Some(Some(g)) => {
                            measure(job, live, g, used.as_deref(), now);
                            watch_over(job, live, host, set, waiting, now);
                        }
                        Some(None) => {
                            let gone_at = *live.gone_at.get_or_insert(now);
                            job.cpu = cpu_use(job, live, cpus);
                            if finish(job, live, host, &self.manager, gone_at, now) {
                                if let Some(s) = &job.session {
                                    lost.entry((job.node.clone(), s.clone())).or_default().push(job.title());
                                }
                            }
                        }
                    }
                }
                State::Granted if job.grant.as_ref().is_none_or(|g| now > g.expires) => {
                    self.untaken.push((job.unit(), now));
                    back_in_line(job, "its start took too long");
                }
                State::Queued if host.started(job.cli.pid) != Some(job.cli.start) => {
                    let why = "its `job run` was ended while it waited";
                    end(job, State::Cancelled, Some(why.into()), now);
                }
                _ => {}
            }
        }
        // Not at once: systemd may still be about to give up on it.
        self.untaken.retain(|(unit, since)| {
            let wait = now - since < UNTAKEN_MS;
            if !wait {
                host.drop_scope(unit);
            }
            wait
        });
        for ((node, session), jobs) in lost {
            let text = format!(
                "ASM job queue: the user's systemd manager was killed, most likely because this \
                 machine ran out of memory, and {} ended with it: {}. {} not at fault. Nothing \
                 starts until the manager is back. Submit again what you still need.",
                if jobs.len() == 1 { "your job" } else { "your jobs" },
                jobs.join(", "),
                if jobs.len() == 1 { "It was" } else { "They were" },
            );
            if let Err(e) = self.journal.post(&node, &session, &text) {
                tracing::warn!("a session won't hear that its jobs were lost: {e:#}");
            }
        }

        if self.manager.up && !self.held_all && look.memory.is_some() {
            for g in admit::grants(&self.now, &self.running(), &self.waiting(), &set.limits, now) {
                if let Some(job) = self.jobs.iter_mut().find(|j| j.num == g.num) {
                    grant(job, g.gpu, set, now);
                    self.live.insert(g.num, Live::default());
                }
            }
        }
        self.explain(set, now)
    }

    fn waiting(&self) -> Vec<Waiting> {
        self.jobs
            .iter()
            .filter(|j| j.state == State::Queued)
            .map(|j| Waiting {
                num: j.num,
                session: j.session.clone().unwrap_or_default(),
                need: need_of(j),
                priority: j.request.priority,
                queued_at: j.queued_at,
                held: j.held,
                placed: j.placed,
            })
            .collect()
    }

    /// Say what each waiting job waits for, and its place.
    fn explain(&mut self, set: &Settings, now: i64) -> bool {
        let running = self.running();
        let holders: Vec<String> = self
            .jobs
            .iter()
            .filter(|j| matches!(j.state, State::Granted | State::Running))
            .map(|j| j.num.to_string())
            .collect();
        let queue = admit::order(&self.now, &running, &self.waiting(), &set.limits, now);
        let mut changed = false;
        for (i, w) in queue.iter().enumerate() {
            let (short, _) = self.now.shortfall(&w.need, &running, &set.limits);
            let waits = if !self.manager.up {
                (
                    "manager".to_string(),
                    "the user's systemd manager is down, and no job can start without it. The user \
                     can start it with `sudo systemctl start user@$(id -u).service`. Don't run the \
                     command directly instead"
                        .to_string(),
                )
            } else if w.held {
                (
                    "held".to_string(),
                    "the user holds it back".to_string(),
                )
            } else if self.held_all {
                (
                    "all_held".to_string(),
                    "the user holds the whole queue".to_string(),
                )
            } else if short.is_empty() {
                (
                    "turn".to_string(),
                    "it fits, but would delay one ahead of it".to_string(),
                )
            } else {
                let by = if holders.is_empty() {
                    "held outside the queue".to_string()
                } else {
                    format!("running: job {}", holders.join(", "))
                };
                let kinds: Vec<String> = short.iter().map(|(k, _)| format!("{k:?}")).collect();
                (
                    // Goes into a URL as it is.
                    format!("{}:{}", kinds.join("-"), holders.join("-")),
                    format!("{} ({by})", lacks(&short)),
                )
            };
            let live = self.live.entry(w.num).or_default();
            changed |= live.place != i + 1;
            live.place = i + 1;
            live.outside = waits.0.ends_with(':');
            changed |= live.waits.as_ref().map(|(k, _)| k) != Some(&waits.0);
            live.waits = Some(waits);
        }
        changed
    }

    /// A job as the API shows it.
    fn view(&self, j: &Job, now: i64) -> Value {
        let live = self.live.get(&j.num).cloned().unwrap_or_default();
        let running = j.state == State::Running;
        let waits = (j.state == State::Queued)
            .then_some(live.waits)
            .flatten()
            .map(|(key, text)| json!({ "key": key, "text": text, "place": live.place }));
        json!({
            "num": j.num,
            "id": j.id,
            "node": j.node,
            "session": j.session,
            "owner": j.owner,
            "name": j.request.name,
            "why": j.request.why,
            "command": j.request.command,
            "cwd": j.request.cwd,
            "priority": j.request.priority,
            "state": j.state.as_str(),
            "stopping": j.stop.is_some() && running,
            "ram": j.ram,
            "vram": j.vram,
            "cpus": j.request.cpus,
            "exclusive": j.request.exclusive,
            "ceiling": ceiling(j.ram),
            "gpu": j.gpu,
            "held_ram": running.then_some(live.held),
            "held_vram": running.then_some(live.vram),
            "pids": if running { live.pids } else { Vec::new() },
            "peak_ram": j.peak_ram,
            "peak_vram": j.peak_vram,
            "cpus_used": j.cpu.map(|c| c.average),
            "queued_at": j.queued_at,
            "started_at": j.started_at,
            "main_exited_at": j.main_exited_at,
            "ended_at": j.ended_at,
            "ran_for": j.ran_for(now),
            "ran_ms": j.started_at.map(|s| j.ended_at.unwrap_or(now) - s),
            "waited": duration(j.started_at.or(j.ended_at).unwrap_or(now) - j.queued_at),
            "ttl_left_ms": j.ttl_due.filter(|_| running).map(|d| d - now),
            "kept": j.kept,
            "review": j.review.as_ref().filter(|_| running).map(|r| json!({
                "text": r.text, "causes": r.causes, "opened_at": r.opened_at, "for_user": r.for_user,
            })),
            "waits": waits,
            "held": j.held,
            "placed": j.placed.is_some(),
            "exit": j.exit,
            "reason": j.reason,
            "report": j.state.ended().then(|| j.report()).flatten(),
        })
    }
}

/// The CPUs a job kept busy, from its start to the last look at it. Not of one
/// that ended within seconds: starting up says little about the work.
fn cpu_use(job: &Job, live: &Live, budget: u32) -> Option<CpuUse> {
    let ms = live.measured_at - job.started_at?;
    if ms < MEASURED_MS {
        return None;
    }
    // As shown: "used 3 on average" mustn't ask for 4.
    let average = (live.cpu_us as f64 / 100.0 / ms as f64).round() / 10.0;
    Some(CpuUse {
        average,
        ask: (average.ceil() as u32).clamp(1, budget),
    })
}

fn measure(job: &mut Job, live: &mut Live, g: &Group, used: Option<&[GpuUse]>, now: i64) {
    live.held = g.held;
    live.pids = g.pids.clone();
    live.cpu_us = g.cpu_us;
    live.measured_at = now;
    live.oom |= g.oom_kills > 0;
    live.gone_at = None;
    job.peak_ram = job.peak_ram.max(g.held);
    if let Some(used) = used {
        live.vram = used
            .iter()
            .filter(|u| g.pids.contains(&u.pid))
            .map(|u| u.bytes)
            .sum();
        job.peak_vram = job.peak_vram.max(live.vram);
    }
    // Idle for as long as its CPU use since then averages under the line.
    let since = *live.idle_since.get_or_insert_with(|| {
        live.idle_from_us = g.cpu_us;
        now
    });
    let spent = g.cpu_us.saturating_sub(live.idle_from_us) as f64;
    let allowed = 50_000.0 + (now - since) as f64 * 1000.0 * IDLE_CPU;
    if spent > allowed {
        live.idle_since = Some(now);
        live.idle_from_us = g.cpu_us;
    }
}

/// A running job that still has processes: carry a stop on, or see whether
/// its owner should review it.
fn watch_over(job: &mut Job, live: &Live, host: &dyn Host, set: &Settings, waiting: usize, now: i64) {
    let main_runs = job
        .main
        .is_some_and(|m| live.pids.contains(&m.pid) && host.started(m.pid) == Some(m.start));
    if !main_runs {
        job.main_exited_at.get_or_insert(now);
    }
    if let Some(stop) = &mut job.stop {
        if !main_runs && !stop.swept {
            // The command took its leave; what it started gets the same word.
            stop.swept = true;
            stop.deadline = stop.deadline.min(now + SWEEP_MS);
            host.terminate(&live.pids);
        }
        if now >= stop.deadline && !stop.killed {
            stop.killed = true;
            if let Some(cgroup) = &job.cgroup {
                host.kill_group(cgroup);
            }
        }
        return;
    }

    let mut causes = Vec::new();
    if job.ttl_due.is_some_and(|due| now >= due) {
        causes.push(Cause::Ttl);
    }
    let left = job.main_exited_at.is_some_and(|at| now - at >= LEFT_AFTER_MS);
    if left && !job.request.detach && !job.left_asked {
        job.left_asked = true;
        causes.push(Cause::Left);
    }
    let idle = live.idle_since.is_some_and(|since| now - since >= set.idle_review_ms);
    if idle && !job.idle_asked {
        job.idle_asked = true;
        causes.push(Cause::Idle);
    }
    match &mut job.review {
        Some(r) => {
            for c in causes {
                if !r.causes.contains(&c) {
                    r.causes.push(c);
                }
            }
            if !r.for_user && now - r.opened_at >= set.review_wait_ms {
                r.for_user = true;
                if set.stop_on_no_answer {
                    job.notices.push("nobody answered its review, so it is being stopped".into());
                    begin_stop(job, host, &live.pids, set.stop_grace_ms, now);
                }
            }
        }
        None if causes.is_empty() => {}
        None => {
            let text = review_text(job, live, host, &causes, waiting, now);
            // `job run` puts the job's number in front.
            let bare = text.strip_prefix(&format!("job {} ", job.title())).unwrap_or(&text);
            job.notices.push(format!("it {bare}"));
            tracing::info!("job {} is up for review: {causes:?}", job.in_log());
            job.review = Some(Review {
                opened_at: now,
                causes,
                text,
                typed_at: None,
                for_user: job.session.is_none(),
            });
        }
    }
}

/// What the owner is asked: what the daemon can measure, and how to answer.
/// One line, since it is typed into a session.
fn review_text(
    job: &Job,
    live: &Live,
    host: &dyn Host,
    causes: &[Cause],
    waiting: usize,
    now: i64,
) -> String {
    let num = job.num;
    let ran = job.ran_for(now).unwrap_or_default();
    let mut s = format!("job {} ", job.title());
    s += &if causes.contains(&Cause::Left) {
        let how = match job.exit {
            Some(Exit::Code(c)) => format!(" with {c}"),
            Some(Exit::Signal(n)) => format!(", killed by signal {n}"),
            None => String::new(),
        };
        format!("isn't over: its command has exited{how}, and processes it started are still there.")
    } else if causes.contains(&Cause::Ttl) {
        format!("has run for its TTL of {}.", duration(job.ttl_ms))
    } else {
        format!("has done nothing for {}.", duration(now - live.idle_since.unwrap_or(now)))
    };
    s += &format!(
        " It has run for {ran}, holds {} of RAM and has {} reserved",
        size(live.held),
        size(job.ram)
    );
    if job.vram > 0 {
        s += &format!(", and {} of GPU memory with {} reserved", size(live.vram), size(job.vram));
    }
    s += &match waiting {
        0 => ". No job is waiting.".to_string(),
        1 => ". 1 job is waiting.".to_string(),
        n => format!(". {n} jobs are waiting."),
    };
    if job.main_exited_at.is_some() {
        let left: Vec<String> = live
            .pids
            .iter()
            .filter_map(|&p| host.process(p))
            .take(5)
            .map(|p| {
                let mut cmd: String = p.command.chars().take(60).collect();
                if cmd.len() < p.command.len() {
                    cmd.push('…');
                }
                format!("{} `{cmd}` ({}, {})", p.pid, duration(p.age_ms), size(p.rss))
            })
            .collect();
        s += &format!(" Left: {}.", left.join("; "));
    } else {
        let quiet = live.idle_since.map_or(0, |since| now - since);
        s += &if quiet >= 60_000 {
            format!(" Its command is still running and has used almost no CPU for {}.", duration(quiet))
        } else {
            " Its command is still running and using CPU.".to_string()
        };
        if job.vram > 0 || job.request.exclusive {
            s += " How busy it keeps the GPU isn't known.";
        }
    }
    s += &format!(
        " Check whether it is still needed, then answer: `job keep {num} [--ttl 2h] [--ram 1G]` if \
         it is, `job cancel {num}` if it is over or hung."
    );
    s
}

/// The job's cgroup is empty: settle how it ended. Returns whether it was
/// lost with the user's systemd manager.
fn finish(
    job: &mut Job,
    live: &Live,
    host: &dyn Host,
    manager: &Manager,
    gone_at: i64,
    now: i64,
) -> bool {
    let known = matches!(job.exit, Some(Exit::Code(_)));
    if !known && job.stop.is_none() {
        // Its `job run` may be about to say. And if the manager took the job
        // along, that shows only now.
        let cli_there = host.started(job.cli.pid) == Some(job.cli.start);
        let patience = if job.exit.is_none() && cli_there {
            EXIT_REPORT_MS
        } else {
            SETTLE_MS
        };
        if now - gone_at < patience {
            return false;
        }
    }
    // For every job that ends, however it does: systemd keeps a scope in which
    // the kernel killed anything as failed until this clears it.
    let oom = host.ended_by_oom(&job.unit()) || live.oom;
    if let Some(stop) = &job.stop {
        if !stop.leftovers {
            let how = match (stop.by_user, stop.killed) {
                (false, false) => None,
                (true, false) => Some("the user stopped it".to_string()),
                (false, true) => Some("it had to be killed".to_string()),
                (true, true) => Some("the user stopped it, and it had to be killed".to_string()),
            };
            end(job, State::Cancelled, how, now);
            return false;
        }
    }
    if known && job.exit == Some(Exit::Code(0)) {
        end(job, State::Done, None, now);
        return false;
    }
    if !known && (!manager.up || job.manager.as_deref() != Some(&manager.id)) {
        let why = "the user's systemd manager was killed, and the job with it";
        end(job, State::Failed, Some(why.into()), now);
        return true;
    }
    if oom {
        // It may have grown between two measurements, but it got this far.
        let max = ceiling(job.ram);
        job.peak_ram = job.peak_ram.max(max);
        let why = format!("it reached its hard ceiling of {}", size(max));
        end(job, State::Killed, Some(why), now);
        return false;
    }
    let why = match job.exit {
        Some(Exit::Code(c)) => format!("its command exited with {c}"),
        Some(Exit::Signal(s)) => format!("its command was killed by signal {s}"),
        // Never `done` on a guess.
        None => "its `job run` was gone, so how the command ended isn't known".to_string(),
    };
    end(job, State::Failed, Some(why), now);
    false
}

#[cfg(test)]
mod tests;
