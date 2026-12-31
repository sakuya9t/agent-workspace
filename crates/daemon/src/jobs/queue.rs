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
    suggested, suggested_growing, After, AtService, Cause, CpuUse, Exit, Grant, Job, Pause, PauseWhy, Proc,
    Request, Review, Sent, State, Stop, StopBy, StopWhy, MEASURED_MS,
};
use super::journal::Journal;
use super::papers::Papers;
use super::services::{Fate, Maintenance};
use super::sessions::{self, Rules};
use super::settings::{OnStuck, Settings};
use super::units::{duration, size};
pub use containers::Stray;
use room::{Starving, Stuck};
use shared::Shared;
use stops::{begin_stop, carry_on, helper_of, larger, requeue, runs_again, thaw};

mod containers;
mod loose;
mod room;
pub mod share;
mod shared;
mod stops;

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
/// Ended jobs a list shows, the latest first. The journal keeps them all.
const ENDED_SHOWN: usize = 10;
/// How old what a list says of a service may be.
const SERVICE_LIST_MS: i64 = 5_000;
const NOTICES_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct Paths {
    pub owner: PathBuf,
    pub journal: PathBuf,
    /// The services jobs may use, as the user set them up.
    pub services: PathBuf,
    /// Whether this daemon may keep the queue, or only passes requests on to
    /// the one that does.
    pub may_own: bool,
    /// The slice its sessions are put in.
    pub sessions: String,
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
    /// The request leaves out something it must say.
    Incomplete(String),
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
    /// The job is paused; and the stuck state it is in, or 0.
    Paused(i64, i64),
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
    poke_services: (Mutex<bool>, Condvar),
    poke_containers: (Mutex<bool>, Condvar),
    /// Held by whoever looks at the services.
    looking: Mutex<()>,
    /// When the queue's owner was last asked for notices.
    asked_at: Mutex<i64>,
    /// Never locked while `owned` is.
    outside: Mutex<share::Outside>,
    /// Never locked while `owned` is.
    loose: Mutex<loose::Containers>,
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
    /// What each process held of them then.
    gpu_used: Vec<GpuUse>,
    containers: containers::Known,
    tally: share::Tally,
    /// The journal's copy, to write only what changed.
    saved: HashMap<i64, String>,
    /// What needed the user at the last look.
    needs: Vec<Needs>,
    /// Scopes of grants that weren't taken up, and since when. One whose
    /// `job run` was killed while systemd made it stays, empty or failed.
    untaken: Vec<(String, i64)>,
    papers: Papers,
    starving: Starving,
    stuck: Option<Stuck>,
    shared: Shared,
    /// When something was last looked at.
    at: i64,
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
    /// Every running job waits for room: the number of this stuck state.
    Stuck(i64),
    /// This job's command is over, and what it was to send to its service
    /// never turned up.
    Client(i64),
    /// This job takes a service out of use, which only the user may allow.
    Allow(i64),
}

/// The queue at a glance.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Summary {
    pub running: usize,
    pub waiting: usize,
    pub needs: usize,
    /// The same, one by one. A job is there once, however much it needs.
    pub asks: Vec<Wanted>,
    /// Of each session that has jobs.
    pub sessions: BTreeMap<String, SessionJobs>,
}

/// What waits for the user, in enough words to say so outside the Jobs view.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Wanted {
    #[serde(flatten)]
    pub needs: Needs,
    pub job: Option<String>,
    pub service: Option<String>,
    pub session: Option<String>,
}

/// One session's jobs, for its row in the session list.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SessionJobs {
    /// Paused ones included.
    pub running: usize,
    pub paused: usize,
    pub waiting: usize,
    /// RAM reserved by those that run, and asked for by those that wait.
    pub ram: u64,
    pub ram_asked: u64,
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
    /// The GPU it was last seen on.
    gpu: Option<String>,
    frozen: bool,
    /// By id. What they hold is in `held`; their processes aren't in `pids`.
    containers: HashMap<String, containers::Measured>,
    containers_told_at: i64,
    /// Without its containers.
    own_cpu_us: u64,
    /// Its command, not only something it left behind.
    main_runs: bool,
    /// The room and the request of its stop are in place.
    stop_ready: bool,
    /// Its service works for it now.
    mine: bool,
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
    services: HashMap<String, Option<Group>>,
    cgroups: HashMap<i64, String>,
    containers: containers::Found,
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
            poke_services: (Mutex::new(false), Condvar::new()),
            poke_containers: (Mutex::new(false), Condvar::new()),
            looking: Mutex::new(()),
            asked_at: Mutex::new(0),
            outside: Mutex::default(),
            loose: Mutex::default(),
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
        self.every_second("jobs", |q| q.tick(), |q| &q.poke);
        self.every_second("job-services", |q| q.look_at_services(false), |q| &q.poke_services);
        // Apart, since Docker may take its time to answer.
        self.every_second("containers", |q| q.watch_containers(), |q| &q.poke_containers);
    }

    /// Do `work` once a second, and sooner when poked.
    fn every_second(
        self: &Arc<Self>,
        name: &str,
        work: impl Fn(&JobQueue) + Send + 'static,
        poke: impl Fn(&JobQueue) -> &(Mutex<bool>, Condvar) + Send + 'static,
    ) {
        let this = self.clone();
        let spawned = std::thread::Builder::new().name(name.into()).spawn(move || loop {
            work(&this);
            let (flag, bell) = poke(&this);
            let mut poked = flag.lock();
            if !*poked {
                bell.wait_for(&mut poked, TICK);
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

    /// How much RAM a session may hold outside the queue before its agent is
    /// told of it. 0: however much.
    pub fn unqueued_limit(&self) -> u64 {
        self.settings.unqueued_ram
    }

    /// The most RAM and CPUs of a job that starts past the line, if any does.
    pub fn small_jobs(&self) -> Option<(u64, u32)> {
        let s = &self.settings.limits.small;
        (s.ram > 0 && s.cpus > 0).then_some((s.ram, s.cpus))
    }

    /// What sessions may hold outside the queue, as things are now. Whether they
    /// may be moved is asked apart, since it takes a program to. `None` for a
    /// daemon that doesn't keep the queue: it can't tell what jobs are owed, and
    /// its sessions count to whatever it was started in.
    pub fn session_rules(&self) -> Option<Rules> {
        let owed: u64 = {
            let o = self.owned.lock();
            o.as_ref()?.running().iter().map(|r| r.need.ram.saturating_sub(r.held_ram)).sum()
        };
        let (total, free) = self.host.as_deref()?.memory().ok()?;
        let (one, all) = sessions::limits(total, self.settings.session_ram, self.settings.all_sessions_ram);
        let spare = free.saturating_sub(owed + self.settings.floor);
        Some(Rules { slice: self.paths.as_ref()?.sessions.clone(), one, all, spare, may_move: false })
    }

    /// Whether what is under the user's systemd manager outlives a shortage of
    /// memory.
    pub fn manager_is_protected(&self) -> bool {
        self.host.as_deref().map(|h| h.manager()).is_some_and(|m| m.up && m.protected)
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
        self.poke_tick();
        *self.poke_services.0.lock() = true;
        self.poke_services.1.notify_one();
    }

    fn poke_tick(&self) {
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
        let Some((cgroups, services, (with_containers, known), wants_gpu, wants_manager)) = self.owned.lock().as_ref().and_then(|o| {
            let active = !o.jobs.is_empty() || !o.untaken.is_empty();
            if !active && !look_anyway {
                return None;
            }
            let gpu_jobs = o.jobs.iter().any(|j| need_of(j).gpu());
            let waiting = o.jobs.iter().any(|j| j.state == State::Queued);
            // Also of a job that declared no GPU memory and takes some.
            let running = o.jobs.iter().any(|j| j.state == State::Running);
            let settling = o.live.values().any(|l| l.gone_at.is_some());
            Some((
                o.jobs
                    .iter()
                    .filter(|j| j.state == State::Running)
                    .filter_map(|j| Some((j.num, j.cgroup.clone()?)))
                    .collect::<Vec<_>>(),
                o.shared
                    .known
                    .iter()
                    .filter_map(|(name, s)| Some((name.clone(), s.unit.as_ref()?.cgroup.clone())))
                    .collect::<Vec<_>>(),
                o.with_containers(),
                look_anyway || ((gpu_jobs || running) && ((gpu_jobs && waiting) || now - o.gpus_at >= GPU_EVERY_MS)),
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
            look.cgroups.insert(num, cgroup);
        }
        look.containers = containers::find(host, with_containers, &look.groups, known, now);
        for (name, cgroup) in services {
            look.services.insert(name, host.group(&cgroup));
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
        // A stop that was decided just now is carried out by the next look,
        // once it is written down.
        let more = o.jobs.iter().any(|j| j.stop.as_ref().is_some_and(|s| !s.asked));
        let needs = o.needs(now);
        let needs_changed = needs != o.needs;
        o.needs = needs;
        self.write_down(o, waits_changed || needs_changed);
        drop(owned);
        if more {
            self.wake();
        }
    }

    /// Write down what changed, and tell those who follow the queue. `news`:
    /// something changed that isn't written down.
    fn write_down(&self, o: &mut Owned, news: bool) {
        match o.flush() {
            Ok(changed) => {
                if changed || news {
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
        let papers = Papers::new(paths.owner.with_file_name("jobs.d"));
        papers.keep_only(&jobs.iter().map(Job::unit).collect());
        let (total, free) = host.memory()?;
        // Before a job is looked at: one whose service isn't known has nothing
        // left to wait for.
        let mut shared = Shared::remember(&journal);
        shared.reread(std::fs::read_to_string(&paths.services).unwrap_or_default());
        tracing::info!(
            active = jobs.len(),
            journal = %paths.journal.display(),
            "this daemon keeps the host's job queue"
        );
        *owned = Some(Owned {
            _lock: file,
            held_all: journal.flag(HELD_ALL)?,
            stuck: Owned::stuck_as_noted(&journal),
            shared,
            at: 0,
            papers,
            starving: Starving::default(),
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
            gpu_used: Vec::new(),
            containers: containers::Known::default(),
            tally: share::Tally::of(self.node.clone()),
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
        if request.service.is_none() && (request.maintenance || request.restart) {
            return Err(JobError::Refused("maintenance of what? Name it: --service <name>".into()));
        }
        if request.service.is_some() {
            // It may have been set up, or have become free, a moment ago.
            self.look_at_services(true);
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
            request.on_stop_ram = request.on_stop.as_ref().map(|_| request.on_stop_ram.unwrap_or(set.on_stop_ram));
            if let Some(outer) = o.enclosing(host, cli_pid) {
                return covers(outer, &request, &need_for(&request)).map(|()| Submitted::Inside(outer.num));
            }
            if let Some(name) = &request.service {
                request.service = Some(o.shared.pick(name)?);
                request.maintenance |= request.restart;
            }
            let known = o.known(&request)?;
            let (ram, vram, mut notices) = sized(&request, known.as_ref(), &set.limits, &o.now)?;
            // Left to the queue, that is what it declared.
            request.ram = if request.ram == 0 || request.guess { ram } else { request.ram };
            let mut need = Need {
                vram,
                ..need_for(&Request { ram, ..request.clone() })
            };
            need.on = o.beside(&request, need.clone()).on;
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
                ram,
                vram,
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
                told: None,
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
                pause: None,
                paused_ms: 0,
                pause_told: None,
                ram_told: 0,
                saved_at: None,
                resuming: false,
                after: o.after_as_before(&request)?,
                at_service: None,
                lost_before: false,
                gave_way_unsaved: false,
                outgrew: false,
                containers: Vec::new(),
                containers_cpu_us: 0,
                peak_ram: 0,
                peak_vram: 0,
                cpu: None,
                notices: Vec::new(),
                request,
            };
            // It would start now if it asked for what it took last time.
            if let Some(k) = known.filter(|k| !k.growing && suggested(k.ram) < ram && job.request.service.is_none()) {
                let running = o.running();
                let less = Need { ram: ceiling(suggested(k.ram)), ..need.clone() };
                if !o.now.shortfall(&need, &running, &set.limits).0.is_empty()
                    && o.now.shortfall(&less, &running, &set.limits).0.is_empty()
                {
                    notices.push(format!(
                        "with {} of RAM it would start now, and the last run took {}",
                        size(suggested(k.ram)),
                        size(k.ram)
                    ));
                }
            }
            job.notices = notices;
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
    pub fn fit(&self, caller: &Caller, request: &Request) -> Answer<Value> {
        self.look_at_services(request.service.is_some());
        self.pass(true);
        self.read(|o| {
            let mut request = request.clone();
            if let Some(name) = &request.service {
                request.service = Some(o.shared.pick(name)?);
            }
            let need = need_for(&request);
            let need = Need { on: o.beside(&request, need.clone()).on, ..need };
            if let Some(why) = o.now.never(&need, &self.settings.limits) {
                return Ok(json!({ "fit": "never", "why": why }));
            }
            let (limits, running) = (&self.settings.limits, o.running());
            let w = Waiting {
                num: 0,
                session: caller.session.clone().unwrap_or_default(),
                need: o.beside(&request, need),
                priority: 0,
                queued_at: 0,
                held: false,
                placed: None,
                declared: declared(&request, request.ram),
            };
            let (short, _) = o.now.shortfall(&w.need, &running, limits);
            let now = short.is_empty() || admit::past_the_line(&o.now, &w, &running, &[], limits);
            Ok(match o.slot(&request, None) {
                Some(taken) => json!({ "fit": "later", "why": taken.text }),
                None if now => json!({ "fit": "now" }),
                None => json!({ "fit": "later", "why": lacks(&short) }),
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
                    // Another command than the one submitted, when it goes on
                    // from a checkpoint.
                    "command": job.request.resume_with.as_ref().filter(|_| job.resuming)
                        .map(|c| ["sh", "-c", c]),
                    "on_stop": job.request.on_stop.as_ref().map(|c| json!({
                        "command": c,
                        "unit": helper_of(&job.unit()),
                        "memory_max": job.request.on_stop_ram,
                        "stop_file": o.papers.stop_file(&job.unit()),
                        "saved_file": o.papers.saved_file(&job.unit()),
                    })),
                    // No limit on a client: what it reserves is its service's.
                    "memory_high": job.request.in_service().is_none().then_some(job.ram),
                    "memory_max": job.request.in_service().is_none().then(|| ceiling(job.ram)),
                    "cpu_weight": (100 * job.request.cpus.max(1)).min(10_000),
                });
            }
            Ok(v)
        })
    }

    pub fn show(&self, num: i64) -> Answer<Value> {
        self.read(|o| {
            let job = o.find(num)?;
            let mut v = o.view(&job, self.now());
            // All that `job rerun` needs.
            v["request"] = json!(job.request);
            Ok(v)
        })
    }

    pub fn summary(&self) -> Answer<Summary> {
        self.read(|o| {
            let waiting = o.jobs.iter().filter(|j| j.state == State::Queued).count();
            let mut sessions: BTreeMap<String, SessionJobs> = BTreeMap::new();
            for j in &o.jobs {
                let Some(id) = &j.session else { continue };
                let s = sessions.entry(id.clone()).or_default();
                if j.state == State::Queued {
                    s.waiting += 1;
                    s.ram_asked += j.ram;
                } else {
                    s.running += 1;
                    s.paused += usize::from(j.pause.is_some());
                    s.ram += j.ram;
                }
            }
            let mut asks: Vec<Wanted> = Vec::new();
            for &needs in &o.needs {
                let num = match needs {
                    Needs::Review(n) | Needs::Outside(n) | Needs::Client(n) | Needs::Allow(n) => Some(n),
                    Needs::Manager | Needs::Stuck(_) => None,
                };
                let job = num.and_then(|n| o.jobs.iter().find(|j| j.num == n));
                let title = job.map(Job::title);
                if title.is_none() || asks.iter().all(|a| a.job != title) {
                    asks.push(Wanted {
                        needs,
                        job: title,
                        service: job.and_then(|j| j.request.service.clone()),
                        session: job.and_then(|j| j.session.clone()),
                    });
                }
            }
            Ok(Summary {
                running: o.jobs.len() - waiting,
                waiting,
                needs: o.needs.len(),
                asks,
                sessions,
            })
        })
    }

    pub fn list(&self) -> Answer<Value> {
        let now = self.now();
        let old = |o: &Owned| o.shared.known.values().any(|s| now - s.at > SERVICE_LIST_MS);
        if self.owned.lock().as_ref().is_some_and(old) {
            self.look_at_services(true);
        }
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
                "services": o.services_view(),
                "services_error": o.shared.error,
                "needs": o.needs,
                "ttl_min_ms": self.settings.ttl_min_ms,
                "ttl_max_ms": self.settings.ttl_max_ms,
                "stuck": o.stuck.map(|s| json!({
                    "n": s.n,
                    "since": s.since,
                    // When the queue decides by itself.
                    "acts_in_ms": (self.settings.on_stuck == OnStuck::AskThenStop)
                        .then(|| (s.since + self.settings.stuck_wait_ms - now).max(0)),
                    "ways": o.ways(&self.settings),
                })),
                "jobs": jobs.iter().map(|j| o.view(j, now)).collect::<Vec<_>>(),
                "ended": o.journal.ended(ENDED_SHOWN)?.iter().map(|j| o.view(j, now)).collect::<Vec<_>>(),
            }))
        })
    }

    /// The job's first process asks to be let through: `job start`, inside the
    /// scope. Only now does the job count as running, and only a grant that
    /// still holds gets there.
    pub fn redeem(&self, caller: &Caller, num: i64, token: &str, pid: u32) -> Answer<Value> {
        let manager = self.host()?.manager();
        // Asked as late as can be. The rest of the gap stays open: a service
        // takes work from anyone.
        let slipped = self.slipped_in(num);
        self.change(|o, host| {
            let now = self.now();
            let seen = o.find(num)?.request.service.and_then(|n| {
                let s = o.shared.known.get(&n)?;
                Some((s.unit.as_ref().map(|u| u.run.clone()), s.held, s.vram, s.entry.url.clone()))
            });
            let job = o.own_mut(caller, num)?;
            if let (Some(why), State::Granted) = (slipped, job.state) {
                let unit = job.unit();
                back_in_line(job, &why);
                o.untaken.push((unit, now));
                return Err(JobError::Conflict(format!("job {num} isn't cleared to start: {why}")));
            }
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
            job.after = None;
            let mut service = Vec::new();
            if let (Some(name), Some((run, held, vram, url))) = (&job.request.service, seen) {
                service.push(json!(["ASM_SERVICE", name]));
                service.push(json!(["ASM_SERVICE_URL", url]));
                if !job.request.maintenance {
                    service.push(json!(["ASM_SERVICE_CLIENT_ID", job.unit()]));
                }
                job.at_service = Some(AtService {
                    run,
                    base_ram: held,
                    base_vram: vram,
                    ..Default::default()
                });
            }
            let (restart, in_service) = (job.request.restart, job.request.in_service().is_some());
            let service_name = job.request.service.clone();
            let waited = duration(now - job.queued_at);
            tracing::info!("job {} started after waiting {waited}", job.in_log());
            let (unit, gpu, attempt) = (job.unit(), job.gpu.clone(), job.attempt);
            if let Err(e) = o.papers.open(&unit) {
                tracing::warn!("job {num} can't confirm that it saved: {e:#}");
            }
            let mut env = vec![
                json!(["ASM_JOB_ID", num.to_string()]),
                json!(["ASM_JOB_ATTEMPT", attempt.to_string()]),
                json!(["ASM_JOB_LABEL", format!("{}={unit}", super::docker::LABEL)]),
                json!(["ASM_JOB_STOP_FILE", o.papers.stop_file(&unit)]),
                json!(["ASM_JOB_SAVED_FILE", o.papers.saved_file(&unit)]),
            ];
            if let Some(gpu) = gpu.as_ref().filter(|_| !in_service) {
                env.push(json!(["CUDA_VISIBLE_DEVICES", gpu]));
            }
            env.extend(service);
            Ok(json!({ "env": env, "restart": service_name.filter(|_| restart) }))
        })
    }

    /// `job run` says how the command ended, or that it never started, and at
    /// which start. The queue may have seen the end first and be starting the
    /// job again by now: that this one is over says nothing about the next.
    /// A `job run` from before starts were told apart names none. `told` is the
    /// signal by which `job run` itself was told to end.
    pub fn exited(&self, caller: &Caller, num: i64, attempt: Option<u32>, exit: Exit, told: Option<i32>) -> Answer<()> {
        let up = self.host()?.manager().up;
        self.change(|o, _| {
            let Ok(job) = o.own_mut(caller, num) else {
                return Ok(());
            };
            if attempt.is_some_and(|a| a != job.attempt) {
                return Ok(());
            }
            let unit = job.unit();
            let untaken = job.state == State::Granted;
            match job.state {
                State::Running => {
                    job.exit.get_or_insert(exit);
                    job.told = job.told.or(told);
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
                // What a service holds isn't all this job's.
                if asked < holds && job.request.in_service().is_none() {
                    return Err(JobError::Refused(format!(
                        "job {num} holds {} of {what} now, so it can't be cut to {}",
                        size(holds),
                        size(asked)
                    )));
                }
            }
            if let Some(ram) = ram {
                limit(host, job, ram)?;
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
    /// after the grace, or at once with `kill_now`. With `again` it goes back in
    /// line afterwards, for that much.
    pub fn cancel(&self, caller: &Caller, num: i64, kill_now: bool, again: Option<Size>) -> Answer<Value> {
        let set = &self.settings;
        self.change(|o, host| {
            let now = self.now();
            let lend = o.to_lend(set);
            let next = match again {
                Some(asked) => o.next_size(&o.own(caller, num)?, asked, &set.limits)?,
                None => Size::default(),
            };
            let job = o.own_mut(caller, num)?;
            let main_runs = main_there(job, host);
            if let Some(asked) = again {
                if job.state != State::Running {
                    return Err(JobError::Conflict(format!(
                        "job {num} is {}, so there is nothing to put back in the queue",
                        job.state.as_str()
                    )));
                }
                if !main_runs {
                    return Err(JobError::Conflict(format!(
                        "job {num}'s command has exited, so it can't run again: cancel it"
                    )));
                }
                if host.started(job.cli.pid) != Some(job.cli.start) {
                    return Err(JobError::Conflict(format!(
                        "the `job run` of job {num} is gone, so nothing could start it again. Cancel it, \
                         and `job rerun {num}`"
                    )));
                }
                // That is what its owner says it needs from now on.
                job.request.ram = asked.ram.unwrap_or(job.request.ram);
                job.request.vram = asked.vram.unwrap_or(job.request.vram);
            }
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
                    let why = if by_user { StopWhy::User } else { StopWhy::Owner };
                    begin_stop(job, main_runs, why, again.is_some(), lend, set, now);
                    if let Some(stop) = job.stop.as_mut() {
                        (stop.next_ram, stop.next_vram) = (next.ram, next.vram);
                        if kill_now {
                            stop.deadline = now;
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
            grant(job, gpu, true, set, now);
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

    /// Freeze a running job, or let one the user froze go on. It keeps what it
    /// holds.
    pub fn pause(&self, caller: &Caller, num: i64, on: bool) -> Answer<Value> {
        by_user(caller)?;
        self.change(|o, host| {
            let now = self.now();
            let job = o.own_mut(caller, num)?;
            let cgroup = job.cgroup.clone().filter(|_| job.state == State::Running && job.stop.is_none());
            let Some(cgroup) = cgroup else {
                return Err(JobError::Conflict(format!("job {num} isn't running, or is being stopped")));
            };
            if let Some(service) = job.request.in_service() {
                return Err(JobError::Conflict(format!(
                    "job {num} can't be paused: its work is done in {service}. Cancel it instead"
                )));
            }
            match (&mut job.pause, on) {
                (Some(p), true) => p.why = PauseWhy::User,
                (None, true) => {
                    host.freeze(&cgroup, true)?;
                    job.pause = Some(Pause { at: now, why: PauseWhy::User });
                    job.notices.push("the user paused this job. It keeps what it holds".into());
                }
                (Some(p), false) if p.why == PauseWhy::User => {
                    let mut live = o.live.remove(&num).unwrap_or_default();
                    let job = o.own_mut(caller, num)?;
                    thaw(job, &mut live, host, &cgroup, now);
                    job.notices.push("the user let this job go on".into());
                    o.live.insert(num, live);
                }
                (Some(_), false) => {
                    return Err(JobError::Conflict(format!(
                        "job {num} waits for room and goes on by itself when there is some. Give it room, \
                         or stop another job"
                    )))
                }
                (None, false) => {}
            }
            let job = o.find(num)?;
            Ok(o.view(&job, now))
        })
    }

    /// Raise a running job's reservation, out of free memory or the reserve.
    /// Never out of what another job is owed. `stuck`: this is the answer to
    /// that stuck state, and to no later one.
    pub fn extend(&self, caller: &Caller, num: i64, ram: u64, vram: u64, stuck: Option<i64>) -> Answer<Value> {
        by_user(caller)?;
        let set = &self.settings;
        self.change(|o, host| {
            let now = self.now();
            if stuck.is_some() && o.stuck.map(|s| s.n) != stuck {
                return Err(settled());
            }
            let running = o.running();
            let job = o.find(num)?;
            if job.state != State::Running || job.stop.is_some() {
                return Err(JobError::Conflict(format!("job {num} isn't running, or is being stopped")));
            }
            let (new_ram, new_vram) = (job.ram + ram, job.vram + vram);
            let more = Need {
                ram: job.request.most(new_ram) - job.request.most(job.ram),
                ..Default::default()
            };
            let mut short = o.now.shortfall(&more, &running, &set.limits.bare()).0;
            let mut taken = o.now.shortfall(&more, &running, &set.limits).0;
            if vram > 0 {
                let gpu = o.now.gpus.iter().find(|g| Some(&g.uuid) == job.gpu.as_ref());
                let gpu = gpu.ok_or_else(|| JobError::Conflict(format!("job {num} has no GPU")))?;
                for (l, out) in [(set.limits.bare(), &mut short), (set.limits.clone(), &mut taken)] {
                    let lack = vram.saturating_sub(o.now.vram_room(gpu, &running, &l));
                    if lack > 0 {
                        out.push((Short::Vram, lack));
                    }
                }
            }
            if !short.is_empty() {
                return Err(JobError::Conflict(format!(
                    "there isn't that much, not even in the reserve: {}",
                    lacks(&short)
                )));
            }
            if ram > 0 {
                limit(host, &job, new_ram)?;
            }
            let mut live = o.live.remove(&num).unwrap_or_default();
            let job = o.own_mut(caller, num)?;
            (job.ram, job.vram) = (new_ram, new_vram);
            job.notices.push(format!("the user raised its reservation to {}", reserved(job)));
            if let (Some(cgroup), true) = (
                job.cgroup.clone(),
                matches!(&job.pause, Some(p) if p.why != PauseWhy::User),
            ) {
                if live.held <= new_ram && live.vram <= new_vram {
                    thaw(job, &mut live, host, &cgroup, now);
                }
            }
            o.live.insert(num, live);
            let job = o.find(num)?;
            let mut v = o.view(&job, now);
            v["from_reserve"] = json!((!taken.is_empty()).then(|| amounts(&taken)));
            if stuck.is_some() {
                o.stuck = None;
            }
            Ok(v)
        })
    }

    /// The user picks the job to stop when every one waits for room. `n` is the
    /// stuck state they were shown: a choice for one that is over does nothing,
    /// so two people deciding at once stop one job, not two.
    pub fn resolve(&self, caller: &Caller, n: i64, num: i64) -> Answer<Value> {
        by_user(caller)?;
        let set = &self.settings;
        self.change(|o, _| {
            let now = self.now();
            let way = o
                .stuck
                .filter(|s| s.n == n)
                .and_then(|_| o.ways(set).into_iter().find(|w| w.num == num))
                .ok_or_else(settled)?;
            o.make_way(num, way.other, StopWhy::Stuck(way.other), set, now);
            // Over with the choice, not with the next look.
            o.stuck = None;
            let job = o.find(num)?;
            Ok(o.view(&job, now))
        })
    }

    /// The last runs of a kind of job, and what to ask for next time.
    pub fn history(&self, like: &Request) -> Answer<Value> {
        self.read(|o| {
            let now = self.now();
            let known = o.known(like)?;
            Ok(json!({
                "runs": o.journal.runs(like, 10)?.iter().map(|j| o.view(j, now)).collect::<Vec<_>>(),
                "ask": known.map(|k| json!({ "ram": k.ask_ram(), "vram": k.ask_vram() })),
            }))
        })
    }

    /// The job a process belongs to, the systemd unit it runs in, and the
    /// container of no job.
    pub fn who(&self, pid: u32) -> Answer<(Option<Value>, Option<String>, Option<Stray>)> {
        let host = self.host()?;
        let cgroup = host.cgroup_of(pid).unwrap_or_default();
        let unit = cgroup
            .split('/')
            .rev()
            .find(|p| p.ends_with(".service") && !p.starts_with("user@"))
            .map(str::to_owned);
        let job = self.read(|o| {
            Ok(o.jobs
                .iter()
                .find(|j| {
                    let boxes = j.containers.iter().map(|c| c.cgroup.as_str());
                    boxes.chain(j.cgroup.as_deref()).any(|c| in_cgroup(&cgroup, Some(c)))
                })
                .map(|j| o.view(j, self.now())))
        })?;
        let stray = if job.is_none() { containers::stray(host, &cgroup) } else { None };
        Ok((job, unit, stray))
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
            out.extend(o.jobs.iter().filter(|j| j.node == node).filter_map(|j| {
                let (text, n) = o.pause_text(j, &self.settings, self.now())?;
                Some(ToType {
                    session: j.session.clone()?,
                    text: format!("ASM job queue: {text}"),
                    what: What::Paused(j.num, n),
                })
            }));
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
            What::Paused(num, n) => {
                let job = o.jobs.iter_mut().find(|j| j.num == num && j.pause.is_some());
                Ok(job.is_some_and(|j| j.pause_told.replace(n) != Some(n)))
            }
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

/// Hold a job to `ram`. A job in a service has nothing to hold: the memory is
/// the service's, and that is never capped.
fn limit(host: &dyn Host, job: &Job, ram: u64) -> Result<()> {
    if job.request.in_service().is_some() {
        return Ok(());
    }
    host.set_limits(&job.unit(), ram, ceiling(ram))
}

fn grant(job: &mut Job, gpu: Option<String>, forced: bool, set: &Settings, now: i64) {
    job.state = State::Granted;
    job.attempt += 1;
    job.held = false;
    job.gpu = gpu;
    job.grant = Some(Grant {
        token: Uuid::new_v4().simple().to_string(),
        expires: now + set.grant_ms,
        forced,
    });
}

fn need_for(r: &Request) -> Need {
    Need {
        ram: r.most(r.ram) + r.on_stop_ram.unwrap_or(0),
        vram: r.vram,
        cpus: r.cpus,
        exclusive: r.exclusive,
        on: None,
    }
}

/// The RAM of a job that isn't a service's.
fn declared(r: &Request, ram: u64) -> Option<u64> {
    r.service.is_none().then_some(ram)
}

fn need_of(j: &Job) -> Need {
    Need {
        ram: j.most_ram() + j.request.on_stop_ram.unwrap_or(0),
        vram: j.vram,
        cpus: j.request.cpus,
        exclusive: j.request.exclusive,
        on: None,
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
    match (&r.service, &outer.request.service) {
        (Some(s), theirs) if theirs.as_ref() != Some(s) || r.maintenance != outer.request.maintenance => {
            over.push(s.clone());
        }
        // What the outer one reserved is the service's.
        (None, _) if outer.request.in_service().is_some() => over.push("memory of its own".into()),
        _ => {}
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

fn main_there(job: &Job, host: &dyn Host) -> bool {
    job.main_exited_at.is_none() && job.main.is_some_and(|m| host.started(m.pid) == Some(m.start))
}

/// A choice for a stuck state that is over.
fn settled() -> JobError {
    JobError::Conflict("that was settled already: look at the jobs again".into())
}

/// `20 GB of RAM and 6 GB of GPU memory`.
fn reserved(job: &Job) -> String {
    let mut s = format!("{} of RAM", size(job.ram));
    if job.vram > 0 {
        s += &format!(" and {} of GPU memory", size(job.vram));
    }
    s
}

/// What a job goes back in line for. `None`: as much as it has.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Size {
    pub ram: Option<u64>,
    pub vram: Option<u64>,
}

/// What the last run of a job took.
#[derive(Debug, Clone, PartialEq)]
struct Known {
    num: i64,
    ram: u64,
    vram: u64,
    /// It was stopped or killed for its size, so it may need more than that.
    growing: bool,
}

impl Size {
    /// The job as it will be then.
    fn of(&self, job: &Job) -> Job {
        Job { ram: self.ram.unwrap_or(job.ram), vram: self.vram.unwrap_or(job.vram), ..job.clone() }
    }
}

impl Known {
    fn ask_ram(&self) -> u64 {
        if self.growing {
            suggested_growing(self.ram)
        } else {
            suggested(self.ram)
        }
    }
    fn ask_vram(&self) -> u64 {
        if self.vram == 0 {
            0
        } else {
            suggested(self.vram)
        }
    }
}

/// The size to reserve, and what to say about it. A job that asks for less than
/// it is known to need gets more: whoever submits it read the old figure from
/// where it was written down.
fn sized(r: &Request, known: Option<&Known>, limits: &Limits, host: &HostNow) -> Answer<(u64, u64, Vec<String>)> {
    let Some(k) = known.filter(|_| !r.as_declared) else {
        if r.ram == 0 {
            return Err(JobError::Incomplete(
                "say what the job needs at its peak: --ram 13G. No earlier run of it is known".into(),
            ));
        }
        return Ok((r.ram, r.vram, Vec::new()));
    };
    let took = |n: u64| {
        let reached = if k.growing { "reached" } else { "took" };
        format!("the last run (job {}) {reached} {}", k.num, size(n))
    };
    // What is known is better than a guess.
    let asked = if r.guess { 0 } else { r.ram };
    let mut notices = Vec::new();
    let most = host.ram_total.saturating_sub(limits.reserve_ram) / 11 * 10;
    let mut ram = asked;
    if asked == 0 {
        ram = k.ask_ram().min(most);
        notices.push(format!("{} of RAM; reserving {}", took(k.ram), size(ram)));
    } else if asked < k.ram || (k.growing && asked <= k.ram) {
        let more = k.ask_ram().min(most);
        if more > ram {
            ram = more;
            notices.push(format!(
                "you asked for {} of RAM, and {}; reserving {}. If a script or a note has the old \
                 figure, change it there. `--as-declared` if this run is smaller",
                size(asked),
                took(k.ram),
                size(ram)
            ));
        }
    }
    let mut vram = r.vram;
    let gpu = host.gpus.iter().map(|g| g.total.saturating_sub(limits.reserve_vram)).max().unwrap_or(0);
    if r.vram < k.vram && k.ask_vram().min(gpu) > r.vram {
        vram = k.ask_vram().min(gpu);
        notices.push(format!(
            "you asked for {} of GPU memory, and the last run (job {}) took {}; reserving {}",
            size(r.vram),
            k.num,
            size(k.vram),
            size(vram)
        ));
    }
    Ok((ram, vram, notices))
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

    /// What a running job goes back in line for when `asked` was said. One that
    /// outgrew its size and says nothing gets what the queue would give it.
    fn next_size(&self, job: &Job, asked: Size, limits: &Limits) -> Answer<Size> {
        if job.state != State::Running {
            return Ok(asked);
        }
        let num = job.num;
        for (what, asked, peak) in [("RAM", asked.ram, job.peak_ram), ("GPU memory", asked.vram, job.peak_vram)] {
            // What a service holds isn't all this job's.
            if asked.is_some_and(|n| n < peak) && job.request.in_service().is_none() {
                return Err(JobError::Refused(format!(
                    "job {num} has taken {} of {what} already, so {} isn't enough. If it will need less from \
                     now on, cancel it and submit it with that size",
                    size(peak),
                    size(asked.unwrap_or(0))
                )));
            }
        }
        let (mut ram, mut vram) = match job.pause.as_ref().map(|p| p.why) {
            Some(PauseWhy::Room { ram, vram }) => (ram, vram),
            _ => (false, false),
        };
        ram |= matches!(job.stop.as_ref().map(|s| s.why), Some(StopWhy::Stuck(_)));
        ram &= asked.ram.is_none();
        vram &= asked.vram.is_none();
        let gpu = self.now.gpus.iter().map(|g| g.total.saturating_sub(limits.reserve_vram)).max().unwrap_or(0);
        let next = Size {
            ram: if ram { Some(larger(job.peak_ram, limits, self.now.ram_total).max(job.ram)) } else { asked.ram },
            vram: if vram {
                Some(suggested_growing(job.peak_vram).min(gpu).max(job.vram))
            } else {
                asked.vram
            },
        };
        if asked != Size::default() {
            let then = next.of(job);
            let mut need = need_of(&then);
            need.on = self.beside(&job.request, need.clone()).on;
            if let Some(why) = self.now.never(&need, limits) {
                return Err(JobError::Refused(format!("job {num} could never run here with that: {why}")));
            }
        }
        Ok(next)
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
        if let Some(taken) = self.slot(&job.request, None).filter(|t| !t.soft) {
            return Err(JobError::Conflict(format!("job {num} can't start: {}", taken.text)));
        }
        let need = self.beside(&job.request, need_of(&job));
        let running = self.running();
        let bare = set.limits.bare();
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
            // It waits alone: only something outside the queue can make room.
            let paused = j.pause.as_ref().filter(|p| p.why != PauseWhy::User && j.stop.is_none());
            let alone = self.jobs.iter().filter(|o| o.state != State::Queued).count() == 1;
            if alone && paused.is_some_and(|p| now - p.at >= OUTSIDE_MS) {
                out.push(Needs::Outside(j.num));
            }
        }
        for j in &self.jobs {
            let unseen = |a: &AtService| a.told_gone && a.count(|f| f == Fate::Unknown) > 0;
            if j.state == State::Running && j.stop.is_none() && j.at_service.as_ref().is_some_and(unseen) {
                out.push(Needs::Client(j.num));
            }
            let service = j.request.service.as_ref().and_then(|n| self.shared.known.get(n));
            let asks = j.request.maintenance && service.is_some_and(|s| s.entry.maintenance == Maintenance::User);
            if j.state == State::Queued && asks && !j.held {
                out.push(Needs::Allow(j.num));
            }
        }
        out.extend(self.stuck.map(|s| Needs::Stuck(s.n)));
        out
    }

    /// What the last run of a job like this took, if one tells: it got done, or
    /// was ended for its size.
    fn known(&self, like: &Request) -> Result<Option<Known>> {
        let runs = self.journal.runs(like, 10)?;
        Ok(runs.iter().find_map(|j| {
            let same = (&j.request.service, j.request.maintenance) == (&like.service, like.maintenance);
            let growing = j.outgrew || j.state == State::Killed;
            let long = matches!((j.started_at, j.ended_at), (Some(s), Some(e)) if e - s >= MEASURED_MS);
            (same && j.peak_ram > 0 && (growing || (long && j.state == State::Done))).then_some(Known {
                num: j.num,
                ram: j.peak_ram,
                // A service takes what GPU memory is free, whatever the job
                // needs.
                vram: if j.request.in_service().is_some() { 0 } else { j.peak_vram },
                growing,
            })
        }))
    }

    /// A job that was stopped for another and is submitted again waits as it
    /// would have: started sooner, it would meet the other at the same point.
    fn after_as_before(&self, like: &Request) -> Result<Option<After>> {
        let last = self.journal.runs(like, 1)?.pop();
        let after = last.filter(|j| j.state == State::Stopped).and_then(|j| stops::made_way(&j));
        Ok(after.filter(|a| self.keeps_out(a)))
    }

    fn keeps_out(&self, a: &After) -> bool {
        let there = self.jobs.iter().find(|j| j.num == a.num);
        there.is_some_and(|j| a.ended || !matches!(j.state, State::Running))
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
                // From the grant on: what the service holds is there already.
                let service = j.request.in_service().and_then(|n| self.shared.known.get(n));
                Running {
                    num: j.num,
                    session: j.session.clone().unwrap_or_default(),
                    need: need_of(j),
                    declared: declared(&j.request, j.ram),
                    held_ram: service.map_or(live.map_or(0, |l| l.held), |s| s.held),
                    held_vram: service.map_or(live.map_or(0, |l| l.vram), |s| s.vram),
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
    fn step(&mut self, mut look: Look, host: &dyn Host, set: &Settings, now: i64) -> bool {
        self.at = now;
        let used = look.gpus.map(|(used, gpus)| {
            self.now.gpus = gpus;
            self.gpus_at = now;
            self.gpu_used.clone_from(&used);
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

        self.shared.measure(&look.services, used.as_deref());
        if let Some(known) = look.containers.known() {
            self.containers = known;
        }

        let waiting = self.jobs.iter().filter(|j| j.state == State::Queued).count();
        let cpus = self.now.cpu_budget(&set.limits);
        let lend = self.to_lend(set);
        let yields = self.yields(set, now);
        let mut lost: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        let mut letters: Vec<(String, String, String)> = Vec::new();
        let mut over: Vec<Job> = Vec::new();
        for job in &mut self.jobs {
            match job.state {
                State::Running => {
                    let live = self.live.entry(job.num).or_default();
                    let service = job.request.service.as_ref().and_then(|n| self.shared.known.get(n));
                    let with_manager = self.manager.up && job.manager.as_deref() == Some(&self.manager.id);
                    // Its own processes are gone, and its work isn't over.
                    let none = Group::default();
                    let seen = look.groups.remove(&job.num).map(|own| look.containers.add_to(job, live, own));
                    let group = match &seen {
                        Some(None) if with_manager && {
                            job.main_exited_at.get_or_insert(now);
                            shared::holds_on(job, service, now)
                        } => {
                            if let (Some(text), Some(s)) = (shared::client_gone(job, now), &job.session) {
                                letters.push((job.node.clone(), s.clone(), text));
                            }
                            Some(Some(&none))
                        }
                        Some(g) => Some(g.as_ref()),
                        None => None,
                    };
                    match group {
                        None => {}
                        Some(Some(g)) => {
                            let before = (live.measured_at, live.cpu_us);
                            match service.filter(|_| job.request.in_service().is_some()) {
                                Some(s) => {
                                    let g = Group { cpu_us: g.cpu_us + s.cpu_us, ..g.clone() };
                                    let peak = job.peak_ram;
                                    measure(job, live, &g, None, now);
                                    job.peak_ram = peak;
                                    shared::charge(job, live, s);
                                }
                                None => measure(job, live, g, used.as_deref(), now),
                            }
                            self.tally.job(job, live, before, now);
                            if let Some(at) = self.papers.saved_at(&job.unit()) {
                                job.saved_at = Some(at);
                            }
                            live.main_runs = main_there(job, host)
                                && job.main.is_some_and(|m| live.pids.contains(&m.pid));
                            // As the journal has it, whatever was done before
                            // this daemon took over.
                            if job.stop.is_none() && live.frozen != job.pause.is_some() {
                                if let Some(cgroup) = &job.cgroup {
                                    let _ = host.freeze(cgroup, job.pause.is_some());
                                }
                            }
                            if job.stop.is_none() {
                                containers::follow_pause(job, host, job.pause.is_some());
                            }
                            if let Some(&other) = yields.get(&job.num) {
                                begin_stop(job, live.main_runs, StopWhy::GiveWay(other), true, lend, set, now);
                            }
                            watch_over(job, live, host, &self.papers, set, waiting, lend, now);
                        }
                        Some(None) => {
                            let gone_at = *live.gone_at.get_or_insert(now);
                            job.cpu = cpu_use(job, live, cpus);
                            let unit = job.unit();
                            let was = job.clone();
                            let ending = finish(job, live, host, &self.papers, &self.manager, set, self.now.ram_total, gone_at, now);
                            if job.state != State::Running {
                                self.papers.close(&unit);
                                let helped = look.cgroups.get(&job.num).filter(|_| job.request.on_stop.is_some());
                                if let Some(cgroup) = helped {
                                    host.kill_group(&helper_of(cgroup));
                                }
                                *live = Live::default();
                                if with_manager && job.request.in_service().is_some() {
                                    over.push(was);
                                }
                            }
                            match (ending, &job.session) {
                                (Ending::Lost, Some(s)) => {
                                    let again = if job.state == State::Queued { " (it runs again)" } else { "" };
                                    let title = format!("{}{again}", job.title());
                                    lost.entry((job.node.clone(), s.clone())).or_default().push(title);
                                }
                                (Ending::Tell(text), Some(s)) => letters.push((job.node.clone(), s.clone(), text)),
                                _ => {}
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
        if over.iter().any(|j| j.at_service.as_ref().is_some_and(|a| a.count(Fate::open) > 0)) {
            self.watch_for(over);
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

        for (node, session, text) in letters {
            if let Err(e) = self.journal.post(&node, &session, &format!("ASM job queue: {text}")) {
                tracing::warn!("a session won't hear that its job was stopped: {e:#}");
            }
        }

        if look.memory.is_some() {
            // Before anything new starts: what runs comes first.
            self.settle_overruns(host, set, now);
            self.look_for_stuck(set, now);
        }
        let growing = self.growing(&set.limits).filter(|_| self.manager.up && !self.held_all && look.memory.is_some());
        if let Some(growing) = growing {
            let mut left = self.now.clone();
            for g in &mut left.gpus {
                if self.starving.vram.iter().any(|(uuid, _)| *uuid == g.uuid) {
                    g.free = 0;
                }
            }
            for g in admit::grants(&growing, &left, &self.running(), &self.waiting(), &set.limits, now) {
                // Two jobs for one service may both have fit.
                let Some(request) = self.jobs.iter().find(|j| j.num == g.num).map(|j| j.request.clone()) else {
                    continue;
                };
                if self.slot(&request, None).is_some() {
                    continue;
                }
                if let Some(job) = self.jobs.iter_mut().find(|j| j.num == g.num) {
                    grant(job, g.gpu, false, set, now);
                    self.live.insert(g.num, Live::default());
                }
            }
        }
        if look.memory.is_some() {
            self.reclaim(set, now);
        }
        self.explain(set, now)
    }

    fn waiting(&self) -> Vec<Waiting> {
        self.waiting_but(None)
    }

    /// The jobs in line, as if job `but` had left its service.
    fn waiting_but(&self, but: Option<i64>) -> Vec<Waiting> {
        self.jobs
            .iter()
            .filter(|j| j.state == State::Queued)
            .map(|j| Waiting {
                num: j.num,
                session: j.session.clone().unwrap_or_default(),
                need: self.beside(&j.request, need_of(j)),
                priority: j.request.priority,
                queued_at: j.queued_at,
                // One that waits for its service holds nothing back for itself.
                held: j.held
                    || j.after.is_some_and(|a| self.keeps_out(&a))
                    || self.slot(&j.request, but).is_some(),
                placed: j.placed,
                declared: declared(&j.request, j.ram),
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
            let job = self.jobs.iter().find(|j| j.num == w.num);
            let after = job.filter(|j| !j.held).and_then(|j| j.after);
            let taken = job.filter(|j| !j.held).and_then(|j| self.slot(&j.request, None));
            let starving = self.starving.ram.first().copied().or_else(|| {
                let first = self.starving.vram.first().map(|(_, n)| *n);
                first.filter(|_| w.need.gpu())
            });
            let (short, _) = self.now.shortfall(&w.need, &running, &set.limits);
            let waits = if !self.manager.up {
                (
                    "manager".to_string(),
                    "the user's systemd manager is down, and no job can start without it. The user \
                     can start it with `sudo systemctl start user@$(id -u).service`. Don't run the \
                     command directly instead"
                        .to_string(),
                )
            } else if let Some(a) = after.filter(|a| w.held && self.keeps_out(a)) {
                (
                    format!("after{}", a.num),
                    format!(
                        "it made way for job {}, and waits until that has {}",
                        a.num,
                        if a.ended { "ended" } else { "started" }
                    ),
                )
            } else if let Some(t) = taken {
                (t.key, t.text)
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
            } else if let Some(n) = starving {
                (
                    format!("room{n}"),
                    format!("job {n} outgrew its reservation and gets the next room"),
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
            // Why a small job waits all the same.
            let small = |declared, need| set.limits.small.size(declared, need).is_some();
            let own = running.iter().find(|r| r.session == w.session && small(r.declared, &r.need));
            let waits = match own {
                Some(r) if !w.held && self.manager.up && !self.held_all && small(w.declared, &w.need) => (
                    format!("{}/{}", waits.0, r.num),
                    format!(
                        "{}. Past the line a session has one small job at a time, and job {} is that",
                        waits.1, r.num
                    ),
                ),
                _ => waits,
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
        let mut v = json!({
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
            "ceiling": j.most_ram(),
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
        });
        let more = json!({
            "service": j.request.service,
            "maintenance": j.request.maintenance,
            "containers": running.then(|| j.containers.iter().map(|c| json!({
                "name": c.name,
                "held": live.containers.get(&c.id).map(|m| m.held),
                "stopped_with_it": c.sure,
            })).collect::<Vec<_>>()),
            "prompts": j.at_service.as_ref().filter(|_| !j.request.maintenance).map(|a| json!({
                "done": a.done,
                "failed": a.sent.iter().filter(|s| !(s.fate.open() || running && s.client_knows(j.main_exited_at))).count(),
                "there": a.count(|f| f == Fate::Accepted),
                "unseen": a.count(|f| f == Fate::Unknown),
            })),
            "client_gone": running && j.at_service.as_ref().is_some_and(|a| a.told_gone),
            "asked_ram": j.request.ram,
            "asked_vram": j.request.vram,
            "attempt": j.attempt,
            "rerun": j.request.rerun,
            "resumable": j.request.resumable,
            "saves": j.request.can_save(),
            "saved_ago_ms": j.saved_at.map(|at| (now - at).max(0)),
            "stop": j.stop.as_ref().filter(|_| running).map(|s| json!({
                "again": s.again && (!s.why.by_queue() || runs_again(j) || j.request.resumable),
                "deadline": s.deadline,
                "by_queue": s.why.by_queue(),
                "next_ram": s.next_ram,
                "next_vram": s.next_vram,
            })),
            "paused": j.pause.as_ref().filter(|_| running).map(|p| json!({
                "at": p.at,
                "for": duration(now - p.at),
                "by": if p.why == PauseWhy::User { "user" } else { "room" },
            })),
        });
        if let (Value::Object(v), Value::Object(more)) = (&mut v, more) {
            v.extend(more);
        }
        v
    }
}

/// The CPUs a job kept busy, from its start to the last look at it. Not of one
/// that ended within seconds: starting up says little about the work.
fn cpu_use(job: &Job, live: &Live, budget: u32) -> Option<CpuUse> {
    let ms = job.worked_ms(live.measured_at);
    // What a service uses isn't counted from this job's start.
    if ms < MEASURED_MS || job.request.in_service().is_some() {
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
    live.frozen = g.frozen;
    let elsewhere = |p: &u32| live.containers.values().any(|c| c.pids.contains(p));
    live.pids = g.pids.iter().copied().filter(|p| !elsewhere(p)).collect();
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
        live.gpu = used.iter().find(|u| g.pids.contains(&u.pid)).map(|u| u.gpu.clone()).or(live.gpu.take());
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
#[allow(clippy::too_many_arguments)]
fn watch_over(
    job: &mut Job,
    live: &mut Live,
    host: &dyn Host,
    papers: &Papers,
    set: &Settings,
    waiting: usize,
    lend: u64,
    now: i64,
) {
    if !live.main_runs {
        job.main_exited_at.get_or_insert(now);
    }
    if job.stop.is_some() {
        carry_on(job, live, live.main_runs, host, papers, now);
        return;
    }
    // It stands still because it was made to.
    if job.pause.is_some() {
        return;
    }

    let mut causes = Vec::new();
    if job.ttl_due.is_some_and(|due| now >= due) {
        causes.push(Cause::Ttl);
    }
    let left = job.main_exited_at.is_some_and(|at| now - at >= LEFT_AFTER_MS);
    let left = left && (!live.pids.is_empty() || !job.containers.is_empty());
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
                    begin_stop(job, live.main_runs, StopWhy::NoAnswer, false, lend, set, now);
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
        let what = if live.pids.is_empty() { "containers" } else { "processes" };
        format!("isn't over: its command has exited{how}, and {what} it started are still there.")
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
    if let (Some(_), true, Some(service)) = (job.main_exited_at, live.pids.is_empty(), &job.request.service) {
        s += &match shared::verdict(job) {
            Some(how) => format!(" Its command has exited: {how}."),
            None => format!(" Its command has exited, and {service} doesn't answer."),
        };
    } else if job.main_exited_at.is_some() {
        let mut left: Vec<String> = live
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
        if !job.containers.is_empty() {
            left.push(format!("in Docker: {}", containers::listed(job, live)));
        }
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
    if waiting > 0 && live.main_runs {
        s += &format!(" `job cancel {num} --requeue` lets others go first and runs it again");
        s += if job.request.resumable && job.saved_at.is_some() {
            " from its checkpoint."
        } else {
            " from the start."
        };
    }
    s
}

enum Ending {
    NotYet,
    Over,
    /// It was lost with the user's systemd manager.
    Lost,
    /// The queue ended it, and its session should hear why.
    Tell(String),
}

/// The job's cgroup is empty: settle how it ended, or put it back in line.
#[allow(clippy::too_many_arguments)]
fn finish(
    job: &mut Job,
    live: &Live,
    host: &dyn Host,
    papers: &Papers,
    manager: &Manager,
    set: &Settings,
    total: u64,
    gone_at: i64,
    now: i64,
) -> Ending {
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
            return Ending::NotYet;
        }
    }
    // For every job that ends, however it does: systemd keeps a scope in which
    // the kernel killed anything as failed until this clears it.
    let oom = host.ended_by_oom(&job.unit()) || live.oom;
    if let Some(at) = papers.saved_at(&job.unit()) {
        job.saved_at = Some(at);
    }
    if job.stop.as_ref().is_some_and(|s| !s.leftovers) {
        return match stops::settle(job, host, papers, &set.limits, total, now) {
            Some(text) => Ending::Tell(text),
            None => Ending::Over,
        };
    }
    if known && job.exit == Some(Exit::Code(0)) {
        shared::believe(job);
        let but = shared::verdict(job);
        end(job, if but.is_some() { State::Failed } else { State::Done }, but, now);
        return Ending::Over;
    }
    if !known && (!manager.up || job.manager.as_deref() != Some(&manager.id)) {
        let why = "the user's systemd manager was killed, and the job with it";
        // Once: a job that is lost twice may be what brings the machine down.
        if runs_again(job) && !job.lost_before && host.started(job.cli.pid) == Some(job.cli.start) {
            job.lost_before = true;
            requeue(job, None, now);
            job.notices.push(format!("{why}. It is back in the queue, to run again"));
        } else {
            end(job, State::Failed, Some(why.into()), now);
        }
        return Ending::Lost;
    }
    if oom {
        // It may have grown between two measurements, but it got this far.
        let max = job.most_ram();
        job.outgrew = true;
        job.peak_ram = job.peak_ram.max(max);
        let why = format!("it reached its hard ceiling of {}", size(max));
        end(job, State::Killed, Some(why), now);
        return Ending::Over;
    }
    // Whoever sent that wanted it to end, as with `job cancel`.
    let asked = job.told.and_then(asks_to_end).or(match job.exit {
        Some(Exit::Signal(s)) => asks_to_end(s),
        _ => None,
    });
    let why = match (asked, job.exit) {
        (Some(name), Some(Exit::Code(c))) => {
            format!("it was told to stop by {name}, not by the queue, and exited with {c}")
        }
        (Some(name), _) => format!("it was told to stop by {name}, not by the queue"),
        (None, Some(Exit::Code(c))) => format!("its command exited with {c}"),
        (None, Some(Exit::Signal(s))) => format!("its command was killed by signal {s}"),
        // Never `done` on a guess.
        (None, None) => "its `job run` was gone, so how the command ended isn't known".to_string(),
    };
    let why = shared::verdict(job).map_or(why.clone(), |how| format!("{why}, and {how}"));
    end(job, if asked.is_some() { State::Cancelled } else { State::Failed }, Some(why), now);
    Ending::Over
}

/// The signals that ask a program to end. `SIGKILL` isn't one: the kernel sends
/// it too, and what a crash sends says nothing of anybody's wish.
fn asks_to_end(signal: i32) -> Option<&'static str> {
    match signal {
        1 => Some("SIGHUP"),
        2 => Some("SIGINT"),
        15 => Some("SIGTERM"),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
