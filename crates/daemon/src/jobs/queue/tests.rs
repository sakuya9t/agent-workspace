//! The queue against a made-up machine and clock.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

use super::super::docker::{Container, DockerCommand, Tell};
use super::super::host::{ProcInfo, ProcUse, Unit};
use super::share::Placed;
use super::*;

const GB: u64 = 1 << 30;
const MIN: i64 = 60_000;

thread_local!(static CLOCK: Cell<i64> = const { Cell::new(1_000_000) });

fn clock() -> i64 {
    CLOCK.with(Cell::get)
}

#[derive(Default)]
struct Machine {
    free: u64,
    /// Processes by pid: their cgroup.
    procs: HashMap<u32, String>,
    held: HashMap<String, u64>,
    cpu_us: HashMap<String, u64>,
    /// Of single processes. Any other started with the machine and takes nothing.
    uses: HashMap<u32, ProcUse>,
    /// What single processes hold.
    holds: HashMap<u32, u64>,
    manager: Manager,
    oom: bool,
    terminated: Vec<u32>,
    killed: Vec<String>,
    limits: Vec<(u64, u64)>,
    frozen: Vec<String>,
    /// GPU memory by pid, and what is free.
    vram: HashMap<u32, u64>,
    vram_free: u64,
    /// Units whose failed state was cleared away.
    cleared: Vec<String>,
    dropped: Vec<String>,
    /// The ComfyUI at `c.service`, if it runs.
    comfy: Option<Comfy>,
    restarts: u32,
    /// What the user's shell was given, and whether that starts the ComfyUI.
    shell: Vec<String>,
    starts: bool,
    /// Docker's, in `/docker/<id>`.
    containers: Vec<Container>,
    commands: Vec<DockerCommand>,
    told: Vec<(String, Tell)>,
    docker_asked: u32,
    docker_silent: bool,
    /// The limits of containers, by id, and how often one was set.
    boxed: HashMap<String, u64>,
    boxings: u32,
    /// Processes the kernel killed, by cgroup.
    oom_kills: HashMap<String, u64>,
    /// Docker's own record of that: the container and when.
    ran_out: Vec<(String, i64)>,
}

#[derive(Default)]
struct Comfy {
    run: String,
    /// Id and client of each prompt.
    running: Vec<(String, String)>,
    pending: Vec<(String, String)>,
    history: HashMap<String, bool>,
    silent: bool,
    freed: u32,
    /// Prompts it was told to interrupt.
    interrupted: Vec<String>,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Machine>>);

impl Host for Fake {
    fn memory(&self) -> Result<(u64, u64)> {
        Ok((92 * GB, self.0.lock().free))
    }
    fn cpus(&self) -> u32 {
        32
    }
    fn gpus(&self) -> Vec<admit::GpuNow> {
        vec![admit::GpuNow {
            uuid: "GPU-0".into(),
            name: "fake".into(),
            total: 12 * GB,
            free: self.0.lock().vram_free,
        }]
    }
    fn gpu_use(&self) -> Vec<GpuUse> {
        let m = self.0.lock();
        m.vram
            .iter()
            .map(|(&pid, &bytes)| GpuUse { pid, bytes, gpu: "GPU-0".into() })
            .collect()
    }
    fn manager(&self) -> Manager {
        self.0.lock().manager.clone()
    }
    fn cgroup_of(&self, pid: u32) -> Option<String> {
        self.0.lock().procs.get(&pid).cloned()
    }
    fn group(&self, cgroup: &str) -> Option<Group> {
        let m = self.0.lock();
        let pids: Vec<u32> = m.procs.iter().filter(|(_, c)| *c == cgroup).map(|(p, _)| *p).collect();
        (!pids.is_empty()).then(|| Group {
            pids,
            held: m.held.get(cgroup).copied().unwrap_or(0),
            cpu_us: m.cpu_us.get(cgroup).copied().unwrap_or(0),
            oom_kills: m.oom_kills.get(cgroup).copied().unwrap_or(0),
            frozen: m.frozen.iter().any(|c| c == cgroup),
        })
    }
    fn started(&self, pid: u32) -> Option<u64> {
        self.0.lock().procs.contains_key(&pid).then_some(u64::from(pid))
    }
    fn process(&self, pid: u32) -> Option<ProcInfo> {
        self.started(pid).map(|_| ProcInfo {
            pid,
            command: "server".into(),
            age_ms: 1000,
            rss: GB,
        })
    }
    fn process_use(&self, pid: u32) -> Option<ProcUse> {
        let m = self.0.lock();
        m.procs.contains_key(&pid).then(|| m.uses.get(&pid).copied().unwrap_or_default())
    }
    fn process_held(&self, pid: u32) -> u64 {
        self.0.lock().holds.get(&pid).copied().unwrap_or(0)
    }
    fn terminate(&self, pids: &[u32]) {
        self.0.lock().terminated.extend(pids);
    }
    fn kill_group(&self, cgroup: &str) {
        let mut m = self.0.lock();
        m.killed.push(cgroup.into());
        m.procs.retain(|_, c| c != cgroup);
    }
    fn set_limits(&self, _unit: &str, high: u64, max: u64) -> Result<()> {
        self.0.lock().limits.push((high, max));
        Ok(())
    }
    fn freeze(&self, cgroup: &str, on: bool) -> Result<()> {
        let mut m = self.0.lock();
        m.frozen.retain(|c| c != cgroup);
        if on {
            m.frozen.push(cgroup.into());
        }
        Ok(())
    }
    fn ended_by_oom(&self, unit: &str) -> bool {
        let mut m = self.0.lock();
        m.cleared.push(unit.into());
        m.oom
    }
    fn drop_scope(&self, unit: &str) {
        self.0.lock().dropped.push(unit.into());
    }
    fn unit(&self, _name: &str) -> Result<Option<Unit>> {
        let m = self.0.lock();
        Ok(m.comfy.as_ref().map(|c| Unit { cgroup: "/comfy".into(), run: c.run.clone() }))
    }
    fn restart_unit(&self, _name: &str) -> Result<()> {
        let mut m = self.0.lock();
        // It is a transient unit: once it has ended, systemd knows none.
        anyhow::ensure!(m.comfy.is_some(), "Unit c.service not found");
        m.restarts += 1;
        m.comfy = Some(Comfy { run: format!("again{}", m.restarts), silent: true, ..Default::default() });
        Ok(())
    }
    fn shell(&self, command: &str) -> Result<()> {
        let mut m = self.0.lock();
        m.shell.push(command.into());
        anyhow::ensure!(m.starts, "no such file");
        m.comfy = Some(Comfy { run: "started".into(), silent: true, ..Default::default() });
        Ok(())
    }
    fn docker_commands(&self, pids: Option<&[u32]>) -> Vec<DockerCommand> {
        let m = self.0.lock();
        let there = m.commands.iter().filter(|c| m.procs.contains_key(&c.pid));
        there.filter(|c| pids.is_none_or(|p| p.contains(&c.pid))).cloned().collect()
    }
    fn containers_there(&self) -> Vec<(String, String)> {
        self.0.lock().containers.iter().map(|c| (c.id.clone(), format!("/docker/{}", c.id))).collect()
    }
    fn containers(&self) -> Result<Vec<Container>> {
        let mut m = self.0.lock();
        m.docker_asked += 1;
        anyhow::ensure!(!m.docker_silent, "timed out");
        Ok(m.containers.clone())
    }
    fn tell_container(&self, id: &str, what: Tell) -> Result<()> {
        let mut m = self.0.lock();
        m.told.push((id.into(), what));
        if what == Tell::Kill {
            m.containers.retain(|c| c.id != id);
            m.procs.retain(|_, c| *c != format!("/docker/{id}"));
        }
        Ok(())
    }
    fn container_limit(&self, cgroup: &str) -> Option<u64> {
        self.0.lock().boxed.get(cgroup.strip_prefix("/docker/").unwrap()).copied()
    }
    fn limit_container(&self, id: &str, max: u64) -> Result<()> {
        let mut m = self.0.lock();
        m.boxings += 1;
        anyhow::ensure!(!m.docker_silent, "timed out");
        m.boxed.insert(id.into(), max);
        Ok(())
    }
    fn container_ran_out(&self, id: &str, since_ms: i64) -> bool {
        self.0.lock().ran_out.iter().any(|(c, at)| c == id && *at >= since_ms)
    }
    fn http(&self, method: &str, url: &str, body: Option<&Value>) -> Result<(u16, Vec<u8>)> {
        let mut m = self.0.lock();
        let c = m.comfy.as_mut().filter(|c| !c.silent).context("connection refused")?;
        let path = url.strip_prefix("http://comfy").unwrap();
        let ids = |v: &Value| -> Vec<String> { serde_json::from_value(v.clone()).unwrap_or_default() };
        let items = |l: &[(String, String)]| -> Vec<Value> {
            l.iter().map(|(id, client)| json!([1, id, {}, { "client_id": client }, []])).collect()
        };
        let answer = match (method, path) {
            ("GET", "/queue") => json!({ "queue_running": items(&c.running), "queue_pending": items(&c.pending) }),
            ("POST", "/queue") => {
                let out = ids(&body.unwrap()["delete"]);
                c.pending.retain(|(id, _)| !out.contains(id));
                json!({})
            }
            ("POST", "/interrupt") => {
                let id = body.unwrap()["prompt_id"].as_str().expect("never without an id").to_string();
                if c.running.iter().any(|(r, _)| *r == id) {
                    c.running.clear();
                    c.history.insert(id.clone(), false);
                    c.interrupted.push(id);
                }
                json!({})
            }
            ("POST", "/free") => {
                c.freed += 1;
                json!({})
            }
            _ => {
                let id = path.strip_prefix("/history/").unwrap();
                match c.history.get(id) {
                    Some(ok) => json!({ id: { "status": { "status_str": if *ok { "success" } else { "error" } } } }),
                    None => json!({}),
                }
            }
        };
        Ok((200, serde_json::to_vec(&answer)?))
    }
}

struct Rig {
    host: Fake,
    dir: PathBuf,
    q: Arc<JobQueue>,
    next_pid: Cell<u32>,
}

impl Rig {
    fn new() -> Rig {
        Rig::with(Settings::default())
    }

    fn with(settings: Settings) -> Rig {
        CLOCK.with(|c| c.set(1_000_000));
        let host = Fake(Arc::new(Mutex::new(Machine {
            free: 60 * GB,
            vram_free: 12 * GB,
            manager: Manager {
                up: true,
                id: "m1".into(),
                protected: true,
            },
            ..Default::default()
        })));
        let dir = std::env::temp_dir().join(format!("asm-jobs-{}", Uuid::new_v4()));
        let q = open(&host, &dir, settings);
        q.tick();
        Rig {
            host,
            dir,
            q,
            next_pid: Cell::new(100),
        }
    }

    /// The daemon goes, and another takes over from the journal.
    fn restart(&mut self) {
        self.q = Arc::new(JobQueue::new(Err("gone".into()), None, Settings::default(), String::new()));
        self.q = open(&self.host, &self.dir, Settings::default());
        self.q.tick();
    }

    fn pass(&self, ms: i64) {
        CLOCK.with(|c| c.set(c.get() + ms));
        self.q.tick();
    }

    fn pid(&self, cgroup: &str) -> u32 {
        let pid = self.next_pid.get();
        self.next_pid.set(pid + 1);
        self.host.0.lock().procs.insert(pid, cgroup.into());
        pid
    }

    fn submit(&self, who: &Caller, r: Request) -> i64 {
        let cli = self.pid("/session");
        match self.q.submit(who, r, cli) {
            Ok(Submitted::Queued(n)) => n,
            Ok(Submitted::Inside(n)) => panic!("inside {n}"),
            Err(e) => panic!("{e:?}"),
        }
    }

    fn state(&self, n: i64) -> String {
        self.q.show(n).unwrap()["state"].as_str().unwrap().to_string()
    }

    fn cgroup(&self, who: &Caller, n: i64) -> (String, String) {
        let v = self.q.follow(who, n, 0).unwrap();
        let grant = &v["grant"];
        (
            format!("/user/asm-jobs.slice/{}.scope", grant["unit"].as_str().unwrap()),
            grant["token"].as_str().unwrap().to_string(),
        )
    }

    /// Submit a job and have its first process redeem the grant.
    fn running(&self, who: &Caller, r: Request) -> (i64, String, u32) {
        let n = self.submit(who, r);
        self.q.tick();
        assert_eq!(self.state(n), "starting");
        let (cgroup, token) = self.cgroup(who, n);
        let pid = self.pid(&cgroup);
        self.q.redeem(who, n, &token, pid).unwrap();
        self.q.tick();
        assert_eq!(self.state(n), "running");
        (n, cgroup, pid)
    }

    /// The queue's thread acts on a change at once.
    fn cancel(&self, who: &Caller, n: i64, now: bool) {
        self.q.cancel(who, n, now, None).unwrap();
        self.q.tick();
    }

    fn gone(&self, pid: u32) {
        self.host.0.lock().procs.remove(&pid);
    }

    /// Keep a job from counting as idle.
    fn work(&self, cgroup: &str) {
        *self.host.0.lock().cpu_us.entry(cgroup.into()).or_default() += 3_600_000_000;
    }

    fn typed_texts(&self) -> Vec<String> {
        let notes = self.q.to_type();
        for n in &notes {
            self.q.typed(n.what);
        }
        notes.into_iter().map(|n| n.text).collect()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open(host: &Fake, dir: &std::path::Path, settings: Settings) -> Arc<JobQueue> {
    let paths = Paths {
        owner: dir.join("jobs.owner"),
        journal: dir.join("jobs.sqlite3"),
        services: dir.join("jobs.toml"),
        may_own: true,
        sessions: "asm-sessions.slice".into(),
    };
    let mut q = JobQueue::new(Ok(Box::new(host.clone())), Some(paths), settings, "node".into());
    q.clock = clock;
    Arc::new(q)
}

fn session(id: &str) -> Caller {
    Caller {
        session: Some(id.into()),
        label: format!("claude ({id})"),
        node: "node".into(),
    }
}

fn user() -> Caller {
    Caller {
        session: None,
        label: "user".into(),
        node: "node".into(),
    }
}

fn ask(ram_gb: u64) -> Request {
    Request {
        name: None,
        why: None,
        command: vec!["work".into()],
        cwd: "/".into(),
        ram: ram_gb * GB,
        vram: 0,
        cpus: 1,
        exclusive: false,
        priority: 0,
        ttl_ms: None,
        ..Request::default()
    }
}

fn refused<T>(r: Answer<T>) -> String {
    match r {
        Err(JobError::Refused(s) | JobError::Conflict(s) | JobError::Incomplete(s)) => s,
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("it was allowed"),
    }
}

#[test]
fn a_job_runs_and_what_it_held_is_free_for_the_next() {
    let r = Rig::new();
    let a = session("a");
    let (n, cgroup, pid) = r.running(&a, ask(40));
    r.host.0.lock().held.insert(cgroup, 30 * GB);
    r.host.0.lock().free = 30 * GB;
    let next = r.submit(&a, ask(40));
    r.pass(1000);
    assert_eq!(r.state(next), "queued", "a new job queues again");
    assert!(r.q.show(next).unwrap()["waits"]["text"].as_str().unwrap().contains("running: job 1"));

    r.q.exited(&a, n, None, Exit::Code(0), None).unwrap();
    r.gone(pid);
    r.host.0.lock().free = 60 * GB;
    r.pass(1000);
    assert_eq!(r.state(n), "done");
    let v = r.q.show(n).unwrap();
    assert_eq!(v["peak_ram"], 30 * GB);
    assert_eq!(r.state(next), "starting");
}

#[test]
fn a_grant_is_good_once_for_its_own_cgroup_and_not_for_long() {
    let r = Rig::new();
    let a = session("a");
    let n = r.submit(&a, ask(10));
    r.q.tick();
    let (cgroup, token) = r.cgroup(&a, n);
    let stray = r.pid("/session");
    refused(r.q.redeem(&a, n, &token, stray));
    let pid = r.pid(&cgroup);
    refused(r.q.redeem(&a, n, "wrong", pid));
    CLOCK.with(|c| c.set(c.get() + 31_000));
    refused(r.q.redeem(&a, n, &token, pid));
    // The queue takes it back and gives a new one.
    r.q.tick();
    let (cgroup, fresh) = r.cgroup(&a, n);
    assert_ne!(fresh, token);
    let pid = r.pid(&cgroup);
    refused(r.q.redeem(&a, n, &token, pid));
    r.q.redeem(&a, n, &fresh, pid).unwrap();
    refused(r.q.redeem(&a, n, &fresh, pid));
}

#[test]
fn a_waiting_job_goes_with_its_job_run() {
    let r = Rig::new();
    let a = session("a");
    r.host.0.lock().free = 10 * GB;
    let n = r.submit(&a, ask(40));
    r.pass(1000);
    assert_eq!(r.state(n), "queued");
    r.gone(r.next_pid.get() - 1);
    r.pass(1000);
    assert_eq!(r.state(n), "cancelled");
}

#[test]
fn a_job_inside_a_job_is_covered_or_refused_and_never_queues() {
    let r = Rig::new();
    let a = session("a");
    let (n, cgroup, _) = r.running(&a, ask(20));
    let inner = r.pid(&format!("{cgroup}/deeper"));
    assert!(matches!(r.q.submit(&a, ask(20), inner), Ok(Submitted::Inside(m)) if m == n));
    let why = refused(r.q.submit(&a, ask(21), inner));
    assert!(why.contains("21 GB of RAM") && why.contains("outer"), "{why}");
    let mut gpu = ask(1);
    gpu.vram = GB;
    refused(r.q.submit(&a, gpu, inner));
}

#[test]
fn what_can_never_fit_is_refused_when_it_is_asked() {
    let r = Rig::new();
    let pid = r.pid("/session");
    let why = refused(r.q.submit(&session("a"), ask(90), pid));
    assert!(why.contains("never run here"), "{why}");
    refused(r.q.submit(&session("a"), ask(0), pid));
}

#[test]
fn when_the_ttl_runs_out_the_owner_is_asked_once_until_it_answers() {
    let mut r = Rig::new();
    let a = session("a");
    let mut long = ask(20);
    long.ttl_ms = Some(30 * MIN);
    let (n, cgroup, _) = r.running(&a, long);
    r.work(&cgroup);
    r.pass(29 * MIN);
    assert!(r.q.to_type().is_empty());
    r.work(&cgroup);
    r.pass(MIN);
    let texts = r.typed_texts();
    assert_eq!(texts.len(), 1);
    assert!(texts[0].contains("its TTL of 30 min") && texts[0].contains(&format!("job keep {n}")), "{}", texts[0]);
    assert_eq!(r.state(n), "running", "a TTL kills nothing");
    // Not again: not later, and not by a daemon that takes over.
    for _ in 0..2 {
        r.work(&cgroup);
        r.pass(10 * MIN);
        r.restart();
        assert!(r.q.to_type().is_empty());
    }
    r.work(&cgroup);
    r.pass(10 * MIN);
    assert_eq!(r.q.show(n).unwrap()["review"]["for_user"], true, "nobody answered");

    let v = r.q.keep(&a, n, None, None, None).unwrap();
    assert_eq!((v["ttl_left_ms"].as_i64(), v["kept"].as_u64()), (Some(30 * MIN), Some(1)));
    r.work(&cgroup);
    r.pass(29 * MIN);
    assert!(r.q.show(n).unwrap()["review"].is_null());
    r.work(&cgroup);
    r.pass(MIN);
    assert_eq!(r.typed_texts().len(), 1, "a new TTL, a new review");
}

#[test]
fn a_ttl_is_kept_within_bounds() {
    let r = Rig::new();
    let mut j = ask(1);
    j.ttl_ms = Some(1000);
    let n = r.submit(&session("a"), j);
    let v = r.q.follow(&session("a"), n, 0).unwrap();
    assert!(v["notices"][0].as_str().unwrap().contains("it is 10 min"), "{v}");
}

#[test]
fn what_a_command_leaves_behind_is_reviewed_and_keeps_its_reservation() {
    let r = Rig::new();
    let a = session("a");
    let (n, cgroup, pid) = r.running(&a, ask(20));
    let left = r.pid(&cgroup);
    r.q.exited(&a, n, None, Exit::Code(3), None).unwrap();
    r.gone(pid);
    r.pass(1000);
    assert!(r.q.to_type().is_empty(), "processes may take a moment to go");
    r.pass(5000);
    let texts = r.typed_texts();
    assert!(texts[0].contains("has exited with 3") && texts[0].contains(&format!("{left} `server`")), "{}", texts[0]);
    assert_eq!(r.q.list().unwrap()["host"]["ram_owed"], 22 * GB);

    // Clearing up: the job ends as its command did.
    r.cancel(&a, n, false);
    assert_eq!(r.host.0.lock().terminated, [left]);
    r.pass(1000);
    assert_eq!(r.state(n), "running");
    r.pass(10_000);
    assert_eq!(r.host.0.lock().killed, [cgroup]);
    r.pass(1000);
    assert_eq!(r.state(n), "failed");
    assert!(r.q.show(n).unwrap()["reason"].as_str().unwrap().contains("exited with 3"));
}

#[test]
fn what_is_left_can_live_on_with_less_but_not_with_less_than_it_holds() {
    let r = Rig::new();
    let a = session("a");
    let (n, cgroup, _) = r.running(&a, ask(20));
    r.host.0.lock().held.insert(cgroup, 2 * GB);
    r.pass(1000);
    assert!(refused(r.q.keep(&a, n, None, Some(GB), None)).contains("holds 2 GB"));
    assert!(refused(r.q.keep(&a, n, None, Some(21 * GB), None)).contains("only lowers"));
    r.q.keep(&a, n, None, Some(3 * GB), None).unwrap();
    let max = 3 * GB + (512 << 20);
    assert_eq!(r.host.0.lock().limits.last().unwrap().1, max);
    assert_eq!(r.q.list().unwrap()["host"]["ram_owed"], max - 2 * GB);
}

#[test]
fn a_job_that_ends_says_how_many_cpus_it_kept_busy() {
    let mut r = Rig::new();
    let a = session("a");
    let end_after = |r: &Rig, secs: i64, cores: f64| {
        let (n, cgroup, pid) = r.running(&a, ask(1));
        for _ in 0..secs {
            *r.host.0.lock().cpu_us.entry(cgroup.clone()).or_default() += (cores * 1e6) as u64;
            r.pass(1000);
        }
        (n, pid)
    };
    let finish = |r: &Rig, n, pid| {
        r.q.exited(&a, n, None, Exit::Code(0), None).unwrap();
        r.gone(pid);
        r.pass(1000);
        r.q.show(n).unwrap()
    };

    // What it used counts from its start, also for the next daemon.
    let (n, pid) = end_after(&r, 20, 17.4);
    assert!(r.q.show(n).unwrap()["cpus_used"].is_null(), "told at the end");
    r.restart();
    let v = finish(&r, n, pid);
    assert_eq!(v["cpus_used"], 17.4);
    assert!(v["report"].as_str().unwrap().contains("Use `--cpus 18` next time"), "{v}");

    // The fake host has 32, of which 4 are kept back.
    let (n, pid) = end_after(&r, 20, 31.0);
    let v = finish(&r, n, pid);
    assert!(v["report"].as_str().unwrap().contains("Use `--cpus 28` next time"), "{v}");

    let (n, pid) = end_after(&r, 3, 20.0);
    assert!(finish(&r, n, pid)["cpus_used"].is_null(), "too short to tell");
}

#[test]
fn a_detached_job_is_not_asked_about_its_command_leaving() {
    let r = Rig::new();
    let a = session("a");
    let mut j = ask(1);
    j.detach = true;
    let (n, cgroup, pid) = r.running(&a, j);
    r.pid(&cgroup);
    r.q.exited(&a, n, None, Exit::Code(0), None).unwrap();
    r.gone(pid);
    r.pass(MIN);
    assert!(r.q.to_type().is_empty());
}

#[test]
fn a_job_that_does_nothing_is_reviewed_once_in_a_ttl() {
    let r = Rig::new();
    let a = session("a");
    let (n, _, _) = r.running(&a, ask(1));
    r.pass(19 * MIN);
    assert!(r.q.to_type().is_empty());
    r.pass(MIN);
    assert!(r.typed_texts()[0].contains("has done nothing for 20 min"));
    r.q.keep(&a, n, None, None, None).unwrap();
    r.pass(1000);
    r.pass(21 * MIN);
    assert_eq!(r.typed_texts().len(), 1, "the new TTL allows one more");
}

#[test]
fn an_unanswered_review_can_be_set_to_stop_the_job() {
    let r = Rig::with(Settings {
        stop_on_no_answer: true,
        ..Default::default()
    });
    let (n, cgroup, pid) = r.running(&session("a"), ask(1));
    r.pass(20 * MIN);
    r.pass(30 * MIN);
    r.q.tick();
    assert_eq!(r.host.0.lock().terminated, [pid]);
    r.gone(pid);
    r.pass(1000);
    assert_eq!(r.state(n), "cancelled");
    assert!(r.host.0.lock().killed.is_empty(), "{cgroup}");
}

#[test]
fn a_job_of_the_users_own_is_the_users_to_review() {
    let r = Rig::new();
    let (n, _, _) = r.running(&user(), ask(1));
    r.pass(20 * MIN);
    assert!(r.q.to_type().is_empty());
    assert_eq!(r.q.show(n).unwrap()["review"]["for_user"], true);
}

#[test]
fn a_running_job_is_asked_to_end_and_killed_after_the_grace() {
    let r = Rig::new();
    let a = session("a");
    let (n, cgroup, pid) = r.running(&a, ask(1));
    let worker = r.pid(&cgroup);
    r.pass(1000);
    r.cancel(&a, n, false);
    r.cancel(&a, n, false);
    assert_eq!(r.host.0.lock().terminated, [pid], "the command, once");
    r.gone(pid);
    r.pass(1000);
    assert_eq!(r.host.0.lock().terminated, [pid, worker], "then what it leaves");
    r.pass(10_000);
    assert_eq!(r.host.0.lock().killed.len(), 1);
    r.pass(1000);
    assert_eq!(r.state(n), "cancelled");
    assert!(matches!(r.q.cancel(&a, n, false, None), Err(JobError::Conflict(_))));

    let (m, _, _) = r.running(&a, ask(1));
    r.cancel(&a, m, true);
    r.pass(1000);
    assert_eq!(r.state(m), "cancelled");
}

#[test]
fn no_job_leaves_a_failed_scope_behind() {
    let r = Rig::new();
    let a = session("a");
    // A child of each was killed for want of memory; the job itself went on.
    r.host.0.lock().oom = true;
    let (done, _, pid) = r.running(&a, ask(1));
    r.q.exited(&a, done, None, Exit::Code(0), None).unwrap();
    r.gone(pid);
    let (stopped, _, _) = r.running(&a, ask(1));
    r.cancel(&a, stopped, true);
    r.pass(1000);
    assert_eq!((r.state(done), r.state(stopped)), ("done".into(), "cancelled".into()));
    assert_eq!(r.host.0.lock().cleared.len(), 2);
}

#[test]
fn a_grant_that_is_not_taken_up_is_cleared_away_and_the_next_has_its_own_scope() {
    let r = Rig::new();
    let a = session("a");
    let n = r.submit(&a, ask(1));
    r.q.tick();
    let (first, _) = r.cgroup(&a, n);
    r.pass(31_000);
    let (second, token) = r.cgroup(&a, n);
    assert_ne!(first, second, "what is left of the first can't be in its way");
    // The first one's process, if it wakes up now, gets nowhere.
    let late = r.pid(&first);
    refused(r.q.redeem(&a, n, &token, late));
    r.cancel(&a, n, false);
    r.pass(4000);
    assert_eq!(r.host.0.lock().dropped.len(), 0, "systemd may still be making it");
    r.pass(1000);
    let dropped = r.host.0.lock().dropped.clone();
    assert_eq!(dropped.len(), 2);
    assert!(first.ends_with(&format!("{}.scope", dropped[0])));
}

#[test]
fn a_session_changes_only_its_own_jobs() {
    let r = Rig::new();
    let (a, b) = (session("a"), session("b"));
    let (n, _, _) = r.running(&a, ask(1));
    assert!(matches!(r.q.cancel(&b, n, false, None), Err(JobError::NotYours(_))));
    assert!(matches!(r.q.keep(&b, n, None, None, None), Err(JobError::NotYours(_))));
    assert!(matches!(r.q.follow(&b, n, 0), Err(JobError::NotYours(_))));
    assert!(matches!(r.q.cancel(&b, 99, false, None), Err(JobError::NoSuchJob(99))));
    r.cancel(&user(), n, false);
    // Nor does it move itself to the front.
    let mut j = ask(1);
    j.priority = 5;
    let m = r.submit(&a, j.clone());
    assert_eq!(r.q.show(m).unwrap()["priority"], 0);
    assert_eq!(r.q.show(r.submit(&user(), j)).unwrap()["priority"], 5);
}

#[test]
fn jobs_that_died_with_the_systemd_manager_are_lost_and_never_done() {
    let mut r = Rig::new();
    let (a, b) = (session("a"), session("b"));
    let jobs: Vec<_> = [&a, &a, &a, &b].iter().map(|s| r.running(s, ask(2))).collect();
    // Fits alone, up to its ceiling of 49.5 GB, but not beside the other four.
    let waiting = r.submit(&b, ask(45));
    r.pass(1000);
    assert_eq!(r.state(waiting), "queued");
    {
        let mut m = r.host.0.lock();
        m.manager.up = false;
        for (_, _, pid) in &jobs {
            m.procs.remove(pid);
        }
    }
    r.q.exited(&a, jobs[0].0, None, Exit::Signal(9), None).unwrap();
    r.pass(1000);
    assert_eq!(r.state(jobs[0].0), "running", "not settled on a guess");
    // The daemon was restarted in between, too.
    r.restart();
    r.pass(1000);
    r.pass(4000);
    for (n, _, _) in &jobs {
        assert_eq!(r.state(*n), "failed");
        assert!(r.q.show(*n).unwrap()["reason"].as_str().unwrap().contains("systemd manager"));
    }
    let notes = r.q.to_type();
    assert_eq!(notes.len(), 2, "one for each session, however many jobs");
    assert!(notes.iter().any(|t| t.session == "a" && t.text.contains("1, 2, 3")), "{notes:?}");
    assert_eq!(r.typed_texts().len(), 2);
    assert!(r.q.to_type().is_empty());

    assert_eq!(r.state(waiting), "queued", "it keeps its place");
    assert_eq!(r.q.show(waiting).unwrap()["waits"]["key"], "manager");
    r.host.0.lock().manager = Manager {
        up: true,
        id: "m2".into(),
        protected: true,
    };
    r.pass(1000);
    assert_eq!(r.state(waiting), "starting");
}

#[test]
fn a_new_start_of_the_manager_gives_the_loss_away_too() {
    let r = Rig::new();
    let a = session("a");
    let (n, _, pid) = r.running(&a, ask(1));
    let (ok, _, pid_ok) = r.running(&a, ask(1));
    r.q.exited(&a, ok, None, Exit::Code(0), None).unwrap();
    r.gone(pid);
    r.gone(pid_ok);
    r.host.0.lock().manager.id = "m2".into();
    r.pass(1000);
    r.pass(3000);
    assert_eq!(r.state(n), "failed");
    assert_eq!(r.state(ok), "done", "it is known to have succeeded");
}

#[test]
fn a_job_past_its_ceiling_is_killed_and_told_what_to_ask_for() {
    let r = Rig::new();
    let a = session("a");
    let (n, cgroup, pid) = r.running(&a, ask(10));
    // The rest of its growth falls between two measurements.
    r.host.0.lock().held.insert(cgroup, GB);
    r.pass(1000);
    r.host.0.lock().oom = true;
    r.q.exited(&a, n, None, Exit::Signal(9), None).unwrap();
    r.gone(pid);
    r.pass(1000);
    r.pass(3000);
    assert_eq!(r.state(n), "killed");
    let v = r.q.show(n).unwrap();
    assert!(v["reason"].as_str().unwrap().contains("ceiling of 11 GB"), "{v}");
    let report = v["report"].as_str().unwrap();
    assert!(report.contains("peaked at 11 GB"), "{v}");
    assert!(report.contains("ask for at least 16 GB"), "{v}");
}

#[test]
fn how_a_job_ended_is_never_guessed_to_be_success() {
    let r = Rig::new();
    let a = session("a");
    let (n, _, pid) = r.running(&a, ask(1));
    r.gone(pid);
    r.gone(pid - 1); // its `job run`
    r.pass(1000);
    r.pass(3000);
    assert_eq!(r.state(n), "failed");
    assert!(r.q.show(n).unwrap()["reason"].as_str().unwrap().contains("isn't known"));
}

#[test]
fn a_job_told_to_end_from_outside_was_cancelled_and_did_not_fail() {
    let r = Rig::new();
    let a = session("a");
    for (exit, told, state, reason) in [
        // The command alone, by `kill`.
        (Exit::Signal(15), None, "cancelled", "it was told to stop by SIGTERM, not by the queue"),
        // Its `job run`, which passed it on: Ctrl-C, or an agent's tool that
        // stops what it runs. A command may catch that and exit by itself.
        (Exit::Signal(2), Some(2), "cancelled", "it was told to stop by SIGINT, not by the queue"),
        (Exit::Code(1), Some(15), "cancelled", "it was told to stop by SIGTERM, not by the queue, and exited with 1"),
        (Exit::Code(0), Some(15), "done", ""),
        // Nobody asked for these.
        (Exit::Signal(9), None, "failed", "its command was killed by signal 9"),
        (Exit::Signal(11), None, "failed", "its command was killed by signal 11"),
        (Exit::Code(143), None, "failed", "its command exited with 143"),
    ] {
        let (n, _, pid) = r.running(&a, ask(1));
        r.q.exited(&a, n, None, exit, told).unwrap();
        r.gone(pid);
        r.pass(1000);
        r.pass(3000);
        let v = r.q.show(n).unwrap();
        assert_eq!((r.state(n).as_str(), v["reason"].as_str().unwrap_or("")), (state, reason));
    }
    assert!(r.typed_texts().is_empty(), "it was somebody's wish");
}

#[test]
fn a_scope_that_could_not_be_made_fails_the_job_or_puts_it_back() {
    let r = Rig::new();
    let a = session("a");
    let n = r.submit(&a, ask(1));
    r.q.tick();
    r.host.0.lock().manager.up = false;
    r.q.exited(&a, n, None, Exit::Code(1), None).unwrap();
    assert_eq!(r.state(n), "queued", "the manager is down: it keeps its place");
    r.host.0.lock().manager.up = true;
    r.pass(1000);
    assert_eq!(r.state(n), "starting");
    r.q.exited(&a, n, None, Exit::Code(1), None).unwrap();
    assert_eq!(r.state(n), "failed");
}

#[test]
fn one_daemon_keeps_the_queue_and_the_next_takes_over_what_runs() {
    let mut r = Rig::new();
    let a = session("a");
    let (n, _, pid) = r.running(&a, ask(20));
    let second = open(&r.host, &r.dir, Settings::default());
    second.tick();
    match second.list() {
        Err(JobError::Off(why)) => assert!(why.contains("another ASM daemon"), "{why}"),
        other => panic!("{other:?}"),
    }
    drop(second);
    r.restart();
    assert_eq!(r.state(n), "running");
    assert_eq!(r.q.list().unwrap()["host"]["ram_owed"], 22 * GB);
    r.q.exited(&a, n, None, Exit::Code(0), None).unwrap();
    r.gone(pid);
    r.pass(1000);
    assert_eq!(r.state(n), "done");
}

/// The waiting jobs, first to last.
fn line(r: &Rig) -> Vec<i64> {
    let v = r.q.list().unwrap();
    let jobs = v["jobs"].as_array().unwrap();
    jobs.iter().filter(|j| j["state"] == "queued").map(|j| j["num"].as_i64().unwrap()).collect()
}

#[test]
fn the_user_arranges_the_line_and_a_session_does_not() {
    let r = Rig::new();
    let (a, b) = (session("a"), session("b"));
    let (big, _, _) = r.running(&a, ask(20));
    let [x, y, z] = [&b, &b, &b].map(|s| r.submit(s, ask(40)));
    r.q.tick();
    assert_eq!(line(&r), [x, y, z]);
    for refusal in [
        r.q.place(&b, z, 1),
        r.q.hold(&b, x, true),
        r.q.set_priority(&b, z, 9),
        r.q.start_now(&b, z),
    ] {
        assert!(refused(refusal).contains("only the user"));
    }

    r.q.place(&user(), z, 2).unwrap();
    r.q.tick();
    assert_eq!(line(&r), [x, z, y]);
    // The ones above are fixed too: a higher priority doesn't pass them.
    r.q.set_priority(&user(), y, 9).unwrap();
    r.q.tick();
    assert_eq!(line(&r), [x, z, y]);
    let v = r.q.follow(&b, z, 0).unwrap();
    assert!(v["notices"][0].as_str().unwrap().contains("the user moved this job to place 2"), "{v}");

    r.q.hold(&user(), x, true).unwrap();
    r.q.tick();
    assert_eq!(r.q.show(x).unwrap()["waits"]["key"], "held");
    r.cancel(&user(), big, true);
    r.pass(1000);
    assert_eq!((r.state(x), r.state(z)), ("queued".into(), "starting".into()));
    assert!(refused(r.q.place(&user(), z, 1)).contains("isn't waiting"));
    assert!(r.q.show(big).unwrap()["reason"].as_str().unwrap().contains("the user stopped it"));
}

#[test]
fn start_now_takes_the_reserve_and_never_what_a_running_job_is_owed() {
    let r = Rig::new();
    let a = session("a");
    let (holder, _, _) = r.running(&a, ask(20));
    // 60 free, 22 owed: 38 left, 30 of it without the reserve of 8.
    let (fits, too_big) = (r.submit(&a, ask(32)), r.submit(&a, ask(36)));
    r.q.tick();
    assert_eq!((r.state(fits), r.state(too_big)), ("queued".into(), "queued".into()));
    let why = refused(r.q.start_now(&user(), too_big));
    assert!(why.contains("not even into the reserve"), "{why}");
    let v = r.q.start_now(&user(), fits).unwrap();
    assert_eq!(v["from_reserve"], "5.2 GB of RAM");
    assert_eq!(r.state(fits), "starting");
    assert_eq!(r.state(holder), "running");
}

#[test]
fn the_user_is_told_what_start_now_would_take_before_they_decide() {
    let r = Rig::new();
    let a = session("a");
    let (holder, _, _) = r.running(&a, ask(20));
    let (fits, too_big) = (r.submit(&a, ask(32)), r.submit(&a, ask(36)));
    r.q.tick();
    let v = r.q.could_start(fits).unwrap();
    assert_eq!((&v["fits"], &v["from_reserve"]), (&json!(true), &json!("5.2 GB of RAM")));
    let v = r.q.could_start(too_big).unwrap();
    assert_eq!(v["fits"], false);
    assert!(v["why"].as_str().unwrap().contains("not even into the reserve"), "{v}");
    assert_eq!(r.state(fits), "queued", "asking starts nothing");
    let v = r.q.could_start(holder).unwrap();
    assert!(v["why"].as_str().unwrap().contains("isn't waiting"), "{v}");
}

#[test]
fn nothing_starts_by_itself_while_the_user_holds_the_whole_queue() {
    let mut r = Rig::new();
    let a = session("a");
    let (running, _, _) = r.running(&a, ask(1));
    assert!(refused(r.q.hold_all(&a, true)).contains("only the user"));
    r.q.hold_all(&user(), true).unwrap();
    let [x, y] = [ask(1), ask(1)].map(|q| r.submit(&a, q));
    r.pass(1000);
    assert_eq!((r.state(running), r.state(x)), ("running".into(), "queued".into()));
    assert_eq!(r.q.show(x).unwrap()["waits"]["key"], "all_held");
    r.restart();
    r.pass(1000);
    assert_eq!(r.q.list().unwrap()["held_all"], true, "a new daemon still holds it");
    assert_eq!(r.state(x), "queued");
    r.q.start_now(&user(), y).unwrap();
    assert_eq!(r.state(y), "starting", "the user's own choice");
    r.q.hold_all(&user(), false).unwrap();
    r.q.tick();
    assert_eq!(r.state(x), "starting");
}

#[test]
fn the_user_can_give_the_line_back_to_the_rule() {
    let r = Rig::new();
    let (a, b) = (session("a"), session("b"));
    r.running(&a, ask(20));
    let [x, y] = [&b, &b].map(|s| r.submit(s, ask(40)));
    r.q.place(&user(), y, 1).unwrap();
    r.q.tick();
    assert_eq!(line(&r), [y, x]);
    assert!(refused(r.q.automatic_order(&b)).contains("only the user"));
    r.q.automatic_order(&user()).unwrap();
    assert_eq!(line(&r), [x, y], "at once");
    assert_eq!(r.q.show(y).unwrap()["placed"], false);
}

#[test]
fn what_needs_the_user_is_counted_and_a_watcher_hears_of_it() {
    let r = Rig::new();
    let a = session("a");
    let seen = || r.q.summary().map(|s| (s.running, s.waiting, s.needs)).unwrap();
    assert_eq!(seen(), (0, 0, 0));
    r.host.0.lock().free = 10 * GB;
    let n = r.submit(&a, ask(20));
    r.pass(1000);
    assert_eq!(seen(), (0, 1, 0), "it may clear up by itself");
    let watch = r.q.watch();
    r.pass(OUTSIDE_MS);
    assert!(watch.has_changed().unwrap());
    assert_eq!(r.q.list().unwrap()["needs"], json!([{ "kind": "outside", "num": n }]));
    let asks = || json!(r.q.summary().unwrap().asks);
    let job = r.q.summary().unwrap().asks[0].job.clone().unwrap();
    assert!(job.starts_with(&n.to_string()), "{job}");
    assert_eq!(asks(), json!([{ "kind": "outside", "num": n, "job": job, "service": null, "session": "a" }]));

    r.host.0.lock().free = 60 * GB;
    r.pass(1000);
    assert_eq!(seen(), (1, 0, 0));
    r.host.0.lock().manager.up = false;
    r.submit(&a, ask(1));
    r.pass(3000);
    assert_eq!(r.q.list().unwrap()["needs"][0], json!({ "kind": "manager" }));
    assert_eq!(asks()[0], json!({ "kind": "manager", "job": null, "service": null, "session": null }));
}

#[test]
fn a_sessions_row_gets_its_jobs_in_short() {
    let r = Rig::new();
    let (a, b) = (session("a"), session("b"));
    r.host.0.lock().free = 60 * GB;
    let (first, ..) = r.running(&a, ask(20));
    r.submit(&user(), ask(1));
    r.submit(&a, ask(50));
    r.submit(&b, ask(40));
    r.pass(1000);
    let of = |id: &str| r.q.summary().unwrap().sessions.remove(id);
    let jobs = |running, paused, waiting, ram, asked| {
        Some(SessionJobs { running, paused, waiting, ram: ram * GB, ram_asked: asked * GB })
    };
    assert_eq!((of("a"), of("b")), (jobs(1, 0, 1, 20, 50), jobs(0, 0, 1, 0, 40)));
    assert_eq!(r.q.summary().unwrap().sessions.len(), 2, "the user's own has no row");
    r.q.pause(&user(), first, true).unwrap();
    assert_eq!(of("a"), jobs(1, 1, 1, 20, 50));
}

#[test]
fn a_session_of_another_daemon_is_asked_through_that_daemon() {
    let r = Rig::new();
    let mut far = session("far");
    far.node = "other".into();
    r.running(&far, ask(1));
    r.pass(20 * MIN);
    assert!(r.q.to_type().is_empty(), "this daemon can't reach it");
    let notes = r.q.to_type_for("other");
    assert_eq!(notes[0].session, "far");
    assert!(r.q.settled(notes[0].what, true));
    assert!(!r.q.settled(notes[0].what, true), "once");
    assert!(r.q.to_type_for("other").is_empty());
}

#[test]
fn a_daemon_that_may_not_keep_the_queue_finds_the_one_that_does() {
    let r = Rig::new();
    let paths = Paths {
        owner: r.dir.join("jobs.owner"),
        journal: r.dir.join("never.sqlite3"),
        services: r.dir.join("jobs.toml"),
        may_own: false,
        sessions: "asm-sessions.slice".into(),
    };
    let host = Box::new(r.host.clone());
    let q = Arc::new(JobQueue::new(Ok(host), Some(paths), Settings::default(), "dev".into()));
    q.start("http://127.0.0.1:1");
    assert!(q.is_reachable());
    let owner = q.elsewhere().unwrap();
    assert!(r.q.knows(&owner.secret) && !q.knows(&owner.secret));
    assert!(matches!(q.list(), Err(JobError::Off(_))));
    assert!(!r.dir.join("never.sqlite3").exists());
    assert!(r.q.elsewhere().is_none(), "the owner asks nobody");
}

#[test]
fn a_daemon_that_may_not_keep_the_queue_never_takes_it() {
    let r = Rig::new();
    let paths = Paths {
        owner: r.dir.join("free.owner"),
        journal: r.dir.join("free.sqlite3"),
        services: r.dir.join("jobs.toml"),
        may_own: false,
        sessions: "asm-sessions.slice".into(),
    };
    let host = Box::new(r.host.clone());
    let q = Arc::new(JobQueue::new(Ok(host), Some(paths), Settings::default(), "dev".into()));
    q.start("http://127.0.0.1:1");
    q.tick();
    let pid = r.pid("/session");
    assert!(matches!(q.list(), Err(JobError::Off(why)) if why.contains("no ASM daemon keeps")));
    assert!(matches!(q.fit(&user(), &ask(1)), Err(JobError::Off(_))));
    assert!(matches!(q.submit(&user(), ask(1), pid), Err(JobError::Off(_))));
    assert!(!r.dir.join("free.owner").exists() && !r.dir.join("free.sqlite3").exists());
}

#[test]
fn a_process_is_told_by_its_job_or_its_service() {
    let r = Rig::new();
    let (n, _, pid) = r.running(&session("a"), ask(1));
    let (job, _, _) = r.q.who(pid).unwrap();
    assert_eq!(job.unwrap()["num"], n);
    let svc = r.pid("/user.slice/user@1000.service/app.slice/voice.service");
    assert_eq!(r.q.who(svc).unwrap().1.as_deref(), Some("voice.service"));
    let loose = r.pid("/user.slice/user@1000.service/init.scope");
    let (job, unit, _) = r.q.who(loose).unwrap();
    assert!(job.is_none() && unit.is_none());
}

// ---------- jobs that outgrow what they declared ----------

/// A fake job, and what a test does to it.
struct Runs {
    n: i64,
    cgroup: String,
    pid: u32,
}

impl Rig {
    fn runs(&self, who: &Caller, r: Request) -> Runs {
        let (n, cgroup, pid) = self.running(who, r);
        CLOCK.with(|c| c.set(c.get() + 1000));
        Runs { n, cgroup, pid }
    }

    /// What the job holds, and what is free beside it.
    fn holds(&self, j: &Runs, held: u64, free: u64) {
        let mut m = self.host.0.lock();
        m.held.insert(j.cgroup.clone(), held);
        m.free = free;
    }

    fn frozen(&self, j: &Runs) -> bool {
        self.host.0.lock().frozen.contains(&j.cgroup)
    }

    fn ends(&self, who: &Caller, j: &Runs, code: i32) {
        self.q.exited(who, j.n, None, Exit::Code(code), None).unwrap();
        self.gone(j.pid);
    }

    /// The job writes a checkpoint and says so.
    fn saves(&self, who: &Caller, j: &Runs) {
        let _ = who;
        let unit = j.cgroup.rsplit('/').next().unwrap().trim_end_matches(".scope");
        std::thread::sleep(Duration::from_millis(15));
        std::fs::write(self.dir.join("jobs.d").join(unit).join("saved"), "").unwrap();
        std::thread::sleep(Duration::from_millis(15));
    }

    fn asked_by_file(&self, j: &Runs) -> bool {
        let unit = j.cgroup.rsplit('/').next().unwrap().trim_end_matches(".scope");
        self.dir.join("jobs.d").join(unit).join("stop").exists()
    }

    fn view(&self, n: i64) -> Value {
        self.q.show(n).unwrap()
    }

    fn notices(&self, who: &Caller, n: i64) -> String {
        self.q.follow(who, n, 0).unwrap()["notices"].to_string()
    }
}

fn resumable(ram_gb: u64) -> Request {
    Request {
        resumable: true,
        ..ask(ram_gb)
    }
}

#[test]
fn a_job_past_its_reservation_gets_more_while_there_is_room() {
    let r = Rig::new();
    let a = session("a");
    let j = r.runs(&a, ask(10));
    r.holds(&j, 10 * GB, 50 * GB);
    r.pass(1000);
    assert_eq!(r.view(j.n)["ram"], 10 * GB, "exactly what it declared");
    r.holds(&j, 10 * GB + 1, 50 * GB);
    r.pass(1000);
    assert_eq!(r.view(j.n)["ram"], 11 * GB + 1);
    let (high, max) = *r.host.0.lock().limits.last().unwrap();
    assert_eq!((high, max), (11 * GB + 1, ceiling(11 * GB + 1)));
    assert!(r.notices(&a, j.n).contains("grew past 10 GB"));
    assert!(!r.frozen(&j));
}

#[test]
fn without_room_it_is_paused_and_goes_on_before_anything_new_starts() {
    let r = Rig::new();
    let a = session("a");
    let first = r.runs(&a, ask(30));
    let grows = r.runs(&a, ask(10));
    r.holds(&first, 30 * GB, 12 * GB);
    r.holds(&grows, 10 * GB + 5, 12 * GB);
    r.pass(1000);
    assert!(r.frozen(&grows), "3 GB are owed to the first, 1 GB to this one, 8 GB kept back");
    let v = r.view(grows.n);
    assert_eq!((v["paused"]["by"].as_str(), v["state"].as_str()), (Some("room"), Some("running")));
    assert!(r.typed_texts().is_empty(), "it may pass");
    let next = r.submit(&a, ask(5));
    r.pass(15_000);
    assert_eq!(r.state(next), "queued");
    assert!(r.view(next)["waits"]["text"].as_str().unwrap().contains("outgrew its reservation"));
    let told = r.typed_texts();
    assert!(told.len() == 1 && told[0].contains("is paused"), "{told:?}");
    r.work(&first.cgroup);
    r.pass(60 * MIN);
    assert!(r.typed_texts().is_empty(), "once");

    let due = r.view(grows.n)["ttl_left_ms"].as_i64().unwrap();
    r.ends(&a, &first, 0);
    r.host.0.lock().free = 42 * GB;
    r.pass(1000);
    assert!(!r.frozen(&grows));
    let v = r.view(grows.n);
    assert!(v["paused"].is_null() && v["ram"].as_u64().unwrap() > 11 * GB, "{v}");
    assert!(v["ttl_left_ms"].as_i64().unwrap() - due > 59 * MIN, "standing still takes no time");
    assert_eq!(r.state(next), "starting");
}

#[test]
fn a_session_has_one_small_job_that_waits_for_nobody() {
    let r = Rig::new();
    let (a, b) = (session("a"), session("b"));
    let render = r.runs(&a, ask(40));
    // 1 GB is left beside the 8 kept back, and the 4 owed to the render.
    r.holds(&render, 40 * GB, 13 * GB);
    let next = r.submit(&b, ask(20));
    r.pass(1000);
    assert_eq!(r.state(next), "queued");
    let fits = |who: &Caller, ram| r.q.fit(who, &ask(ram)).unwrap()["fit"].as_str().unwrap().to_string();
    assert_eq!([fits(&b, 4), fits(&b, 5)], ["now", "later"]);

    let small = r.runs(&b, ask(4));
    r.holds(&small, GB, 12 * GB);
    let more = r.submit(&b, ask(1));
    r.pass(1000);
    assert_eq!(r.state(more), "queued");
    let why = r.view(more)["waits"]["text"].as_str().unwrap().to_string();
    assert!(why.contains(&format!("one small job at a time, and job {} is that", small.n)), "{why}");
    assert!(!r.view(next)["waits"]["text"].as_str().unwrap().contains("small job"), "that is no way for this one");
    assert_eq!([fits(&b, 1), fits(&a, 1)], ["later", "now"]);

    r.ends(&b, &small, 0);
    r.host.0.lock().free = 13 * GB;
    r.pass(1000);
    assert_eq!((r.state(more), r.state(next)), ("starting".into(), "queued".into()));
}

#[test]
fn a_small_job_that_outgrew_that_doesnt_keep_the_others_from_starting() {
    let r = Rig::new();
    let (a, b, c) = (session("a"), session("b"), session("c"));
    let render = r.runs(&a, ask(40));
    r.holds(&render, 40 * GB, 13 * GB);
    let grows = r.runs(&b, ask(2));
    r.holds(&grows, 2 * GB + 5, 11 * GB);
    r.pass(1000);
    assert!(r.frozen(&grows), "the reserve isn't for that");
    let (small, large) = (r.submit(&c, ask(1)), r.submit(&c, ask(5)));
    r.pass(1000);
    assert_eq!((r.state(small), r.state(large)), ("starting".into(), "queued".into()));

    // With the render over there is room, and the one that waits for it is first.
    r.ends(&a, &render, 0);
    r.host.0.lock().free = 51 * GB;
    r.pass(1000);
    assert!(!r.frozen(&grows));
}

#[test]
fn the_room_goes_to_the_job_that_started_first() {
    let r = Rig::new();
    let a = session("a");
    let (one, two) = (r.runs(&a, ask(20)), r.runs(&a, ask(20)));
    let rest = r.runs(&a, ask(1));
    // A step takes 2.2 GB, and there are 3.
    r.holds(&two, 20 * GB + 1, 0);
    r.holds(&rest, GB, 0);
    r.holds(&one, 20 * GB + 1, 8 * GB + 512 * (1 << 20) + 4 * GB + 3 * GB);
    r.pass(1000);
    assert!(!r.frozen(&one) && r.frozen(&two));
    assert!(r.q.list().unwrap()["stuck"].is_null(), "one of them can still end");
}

#[test]
fn gpu_memory_over_its_reservation_is_counted_or_the_job_is_paused() {
    let r = Rig::new();
    let a = session("a");
    let gpu = |gb: u64| Request { vram: gb * GB, ..ask(1) };
    let (one, two) = (r.runs(&a, gpu(4)), r.runs(&a, gpu(4)));
    r.host.0.lock().vram.insert(one.pid, 5 * GB);
    r.host.0.lock().vram_free = 7 * GB;
    r.pass(3000);
    let v = r.view(one.n);
    assert!(v["vram"].as_u64().unwrap() > 5 * GB, "{v}");
    assert!(!r.frozen(&one));
    // Now it takes what the other was promised.
    r.host.0.lock().vram.insert(one.pid, 8 * GB);
    r.host.0.lock().vram_free = 4 * GB;
    r.pass(3000);
    assert!(r.frozen(&one) && !r.frozen(&two));
    r.ends(&a, &two, 0);
    r.pass(3000);
    assert!(!r.frozen(&one), "4 GB free, 1 kept back, and nobody is owed any");
}

/// Two jobs that both need more than there is, and nothing else runs.
fn both_wait(r: &Rig, first: Request, second: Request) -> (Runs, Runs) {
    let a = session("a");
    let (one, two) = (r.runs(&a, first), r.runs(&a, second));
    r.holds(&one, 21 * GB, 8 * GB);
    r.holds(&two, 21 * GB, 8 * GB);
    r.pass(1000);
    assert!(r.frozen(&one) && r.frozen(&two));
    (one, two)
}

#[test]
fn when_every_job_waits_one_makes_way_and_stays_out_until_the_other_is_done() {
    let r = Rig::new();
    let a = session("a");
    let (one, two) = both_wait(&r, ask(20), Request { rerun: true, ..ask(20) });
    let v = r.q.list().unwrap();
    assert_eq!(v["needs"], json!([{ "kind": "stuck", "num": 1 }]));
    let ways = v["stuck"]["ways"].as_array().unwrap();
    assert_eq!((ways[0]["picked"].as_bool(), ways[1]["picked"].as_bool()), (Some(false), Some(true)));
    assert_eq!(ways[1]["frees"], 21 * GB);
    assert_eq!(r.typed_texts().len(), 2, "both sessions, at once");
    r.pass(9 * MIN);
    assert!(r.frozen(&two), "the user has ten minutes");
    r.pass(MIN + 1000);
    r.q.tick();
    assert!(!r.frozen(&two), "it can't even take a signal while it is frozen");
    assert_eq!(r.host.0.lock().terminated, [two.pid]);
    assert!(r.frozen(&one));
    r.ends(&a, &two, 143);
    r.host.0.lock().free = 29 * GB;
    r.pass(1000);
    assert!(!r.frozen(&one), "room again");
    assert_eq!(r.state(two.n), "queued");
    let v = r.view(two.n);
    assert!(v["waits"]["text"].as_str().unwrap().contains("made way for job 1"), "{v}");
    assert_eq!(v["ram"], 29 * GB, "21 and a quarter more, and a tenth");
    assert_eq!(r.typed_texts().len(), 1);

    r.ends(&a, &one, 0);
    r.host.0.lock().free = 60 * GB;
    r.pass(1000);
    r.pass(1000);
    assert_eq!(r.state(two.n), "starting");
    assert_ne!(r.cgroup(&a, two.n).0, two.cgroup, "a scope of its own");
}

#[test]
fn a_job_that_can_not_run_again_is_stopped_and_a_new_one_waits_as_it_would() {
    let r = Rig::with(Settings {
        on_stuck: OnStuck::Stop,
        ..Default::default()
    });
    let a = session("a");
    let named = |n: &str| Request { name: Some(n.into()), ..ask(20) };
    let (one, two) = both_wait(&r, named("one"), named("two"));
    r.q.tick();
    r.ends(&a, &two, 143);
    r.host.0.lock().free = 29 * GB;
    r.pass(1000);
    assert_eq!(r.state(two.n), "stopped");
    let v = r.view(two.n);
    assert!(v["reason"].as_str().unwrap().contains("made way for job 1"), "{v}");
    assert!(v["report"].as_str().unwrap().contains("ask for at least 29 GB"), "{v}");
    assert!(r.typed_texts().iter().any(|t| t.contains("job rerun 2")));

    let again = r.submit(&a, named("two"));
    assert!(r.notices(&a, again).contains("reserving 29 GB"), "{}", r.notices(&a, again));
    r.ends(&a, &one, 0);
    r.pass(1000);
    assert_eq!(r.state(again), "queued", "29 GB don't fit into 29 less 8");
    r.host.0.lock().free = 60 * GB;
    r.pass(1000);
    assert_eq!(r.state(again), "starting");
}

#[test]
fn a_job_that_can_resume_is_the_one_to_stop() {
    let r = Rig::new();
    let a = session("a");
    let one = r.runs(&a, resumable(20));
    r.saves(&a, &one);
    let two = r.runs(&a, ask(20));
    r.holds(&one, 21 * GB, 8 * GB);
    r.holds(&two, 21 * GB, 8 * GB);
    r.pass(1000);
    let ways = r.q.list().unwrap()["stuck"]["ways"].clone();
    assert_eq!((ways[0]["picked"].as_bool(), ways[0]["num"].as_i64()), (Some(true), Some(one.n)));

    // The user decides otherwise; and only once.
    let n = r.q.list().unwrap()["stuck"]["n"].as_i64().unwrap();
    refused(r.q.resolve(&a, n, two.n));
    refused(r.q.resolve(&user(), n + 1, two.n));
    r.q.resolve(&user(), n, two.n).unwrap();
    refused(r.q.resolve(&user(), n, one.n));
    r.q.tick();
    assert!(r.frozen(&one) && !r.frozen(&two));
    r.ends(&a, &two, 0);
    r.pass(1000);
    assert_eq!(r.state(two.n), "stopped", "it didn't say that it may run twice");
}

#[test]
fn a_job_the_user_paused_is_neither_stuck_nor_let_go_by_the_queue() {
    let r = Rig::new();
    let a = session("a");
    let (one, two) = (r.runs(&a, ask(20)), r.runs(&a, ask(20)));
    refused(r.q.pause(&a, one.n, true));
    r.q.pause(&user(), one.n, true).unwrap();
    r.holds(&one, 5 * GB, 8 * GB);
    r.holds(&two, 21 * GB, 8 * GB);
    r.pass(60 * MIN);
    r.pass(60 * MIN);
    assert!(r.frozen(&one) && r.frozen(&two));
    assert!(r.q.list().unwrap()["stuck"].is_null());
    r.host.0.lock().free = 60 * GB;
    r.pass(1000);
    assert!(r.frozen(&one) && !r.frozen(&two));
    assert!(r.view(one.n)["review"].is_null(), "it isn't asked why it does nothing");
    r.q.pause(&user(), one.n, false).unwrap();
    assert!(!r.frozen(&one));
}

#[test]
fn a_job_that_waits_alone_ends_only_when_this_host_can_never_give_it_more() {
    let r = Rig::new();
    let a = session("a");
    let j = r.runs(&a, ask(20));
    r.holds(&j, 21 * GB, 8 * GB);
    r.pass(1000);
    r.pass(MIN);
    assert!(r.frozen(&j), "something outside the queue may end");
    assert_eq!(r.q.list().unwrap()["needs"], json!([{ "kind": "outside", "num": j.n }]));
    r.cancel(&a, j.n, true);
    r.pass(1000);

    let big = {
        r.host.0.lock().free = 92 * GB;
        // Up to 83.8 GB of the 84 there are to hand out.
        r.runs(&a, Request { ram: 76 * GB + (200 << 20), name: Some("big".into()), ..ask(0) })
    };
    r.holds(&big, 77 * GB, 8 * GB);
    r.pass(1000);
    r.pass(1000);
    r.ends(&a, &big, 143);
    r.pass(1000);
    assert_eq!(r.state(big.n), "failed");
    assert!(r.view(big.n)["reason"].as_str().unwrap().contains("more memory than this host"));
}

#[test]
fn the_user_gives_a_job_room_from_the_reserve_but_not_from_another_job() {
    let r = Rig::new();
    let a = session("a");
    let (one, two) = (r.runs(&a, ask(20)), r.runs(&a, ask(20)));
    r.holds(&one, 21 * GB, 10 * GB);
    r.holds(&two, 20 * GB, 10 * GB);
    r.pass(1000);
    assert!(r.frozen(&one));
    refused(r.q.extend(&a, one.n, GB, 0, None));
    // 10 GB free, less the 1 and 2 that the two may still take.
    assert!(refused(r.q.extend(&user(), one.n, 8 * GB, 0, None)).contains("not even in the reserve"));
    let v = r.q.extend(&user(), one.n, 5 * GB, 0, None).unwrap();
    assert!(v["from_reserve"].as_str().unwrap().contains("GB of RAM"), "{v}");
    assert_eq!(v["ram"], 25 * GB);
    assert!(!r.frozen(&one));
}

#[test]
fn room_given_to_settle_a_stuck_queue_settles_only_that_one() {
    let r = Rig::new();
    let a = session("a");
    let (one, two) = (r.runs(&a, ask(20)), r.runs(&a, ask(20)));
    r.holds(&one, 21 * GB, 10 * GB);
    r.holds(&two, 21 * GB, 10 * GB);
    r.pass(1000);
    r.pass(1000);
    let stuck = || r.q.list().unwrap()["stuck"].clone();
    let n = stuck()["n"].as_i64().unwrap();
    assert!(refused(r.q.extend(&user(), one.n, GB, 0, Some(n - 1))).contains("settled already"));
    assert!(r.frozen(&one));
    let gives = stuck()["ways"][0]["reserve"].as_u64().unwrap();
    r.q.extend(&user(), one.n, gives, 0, Some(n)).unwrap();
    assert!(!r.frozen(&one) && r.frozen(&two));
    // Someone else had the same question open.
    refused(r.q.resolve(&user(), n, two.n));
    refused(r.q.extend(&user(), two.n, gives, 0, Some(n)));
    r.pass(1000);
    assert!(stuck().is_null());
}

// ---------- stopping a job so that it can save ----------

#[test]
fn a_job_is_asked_in_the_one_way_it_chose_with_room_to_save() {
    let r = Rig::new();
    let a = session("a");
    let j = r.runs(&a, resumable(10));
    r.holds(&j, 10 * GB, 20 * GB);
    r.pass(1000);
    r.cancel(&a, j.n, false);
    assert!(r.asked_by_file(&j));
    assert!(r.host.0.lock().terminated.is_empty(), "a signal would end it before it looked");
    let (high, max) = *r.host.0.lock().limits.last().unwrap();
    assert_eq!((high, max), (27 * GB, 27 * GB), "20 free, 1 owed to itself, 3 for the host");
    // That is counted: nothing starts into it.
    let small = r.submit(&a, ask(1));
    r.pass(1000);
    assert_eq!(r.state(small), "queued");
    r.saves(&a, &j);
    r.ends(&a, &j, 0);
    r.pass(1000);
    assert_eq!(r.state(j.n), "cancelled", "whoever cancels a run wants it to end");
    assert!(r.view(j.n)["reason"].as_str().unwrap().contains("it saved, confirmed"));
    assert!(!r.asked_by_file(&j), "its files go with it");
}

#[test]
fn a_stop_says_what_is_lost() {
    let r = Rig::with(Settings {
        stop_grace_ms: 10_000,
        ..Default::default()
    });
    let a = session("a");
    let reason = |confirm: bool, exits: bool| {
        let j = r.runs(&a, resumable(1));
        if confirm {
            r.saves(&a, &j);
            r.pass(1000);
        }
        r.cancel(&a, j.n, false);
        if exits {
            r.ends(&a, &j, 0);
        } else {
            r.pass(9_000);
            assert!(r.host.0.lock().killed.is_empty());
            r.pass(1_000);
        }
        r.pass(1000);
        r.host.0.lock().killed.clear();
        r.view(j.n)["reason"].as_str().unwrap().to_string()
    };
    assert!(reason(false, true).contains("without confirming"));
    assert!(reason(false, false).contains("no checkpoint was ever confirmed"));
    assert!(reason(true, false).contains("last confirmed checkpoint is from"));
}

#[test]
fn a_cancelled_job_can_go_back_in_line_and_go_on_from_its_checkpoint() {
    let r = Rig::new();
    let a = session("a");
    let j = r.runs(&a, Request { resume_with: Some("train --resume".into()), ..resumable(10) });
    r.q.cancel(&a, j.n, false, Some(Size::default())).unwrap();
    r.q.tick();
    r.saves(&a, &j);
    r.ends(&a, &j, 0);
    r.host.0.lock().free = 9 * GB;
    r.pass(1000);
    assert_eq!(r.state(j.n), "queued");
    assert!(r.notices(&a, j.n).contains("from its checkpoint"));
    assert!(r.typed_texts().is_empty(), "it asked for this itself");
    refused(r.q.cancel(&a, j.n, false, Some(Size::default())));
    r.host.0.lock().free = 60 * GB;
    r.pass(1000);
    let v = r.q.follow(&a, j.n, 0).unwrap();
    assert_eq!(v["grant"]["command"], json!(["sh", "-c", "train --resume"]));
    assert_eq!(v["attempt"], 2);

    // Cancelled while it was going to run again: then it doesn't.
    let k = r.runs(&a, Request { rerun: true, name: Some("k".into()), ..ask(1) });
    r.q.cancel(&a, k.n, false, Some(Size::default())).unwrap();
    r.cancel(&a, k.n, false);
    r.ends(&a, &k, 0);
    r.pass(1000);
    assert_eq!(r.state(k.n), "cancelled");
}

#[test]
fn a_job_that_waits_for_room_can_go_back_in_line_for_more() {
    let r = Rig::new();
    let a = session("a");
    let first = r.runs(&a, ask(30));
    let grows = r.runs(&a, Request { rerun: true, name: Some("grows".into()), ..ask(10) });
    let squeeze = |j: &Runs| {
        r.holds(&first, 30 * GB, 12 * GB);
        r.holds(j, 10 * GB + 5, 12 * GB);
        r.pass(1000);
        assert!(r.frozen(j));
    };
    squeeze(&grows);
    r.pass(15_000);
    let told = r.typed_texts();
    let text = told[0].as_str();
    assert!(text.contains("--requeue` puts it back in line for 14 GB of RAM, or for what you say with --ram"), "{text}");
    assert!(text.contains("runs again from the start"), "{text}");

    let again = |ram: u64| Some(Size { ram: Some(ram), vram: None });
    let no = |e: Answer<Value>| match e {
        Err(JobError::Refused(why)) => why,
        other => panic!("{other:?}"),
    };
    assert!(no(r.q.cancel(&a, grows.n, false, again(5 * GB))).contains("has taken 10 GB of RAM already"));
    assert!(no(r.q.cancel(&a, grows.n, false, again(500 * GB))).contains("could never run here with that"));
    assert!(matches!(r.q.cancel(&session("b"), grows.n, false, again(20 * GB)), Err(JobError::NotYours(_))));
    assert!(r.frozen(&grows) && r.view(grows.n)["stopping"] == false, "nothing came of those");

    let v = r.q.cancel(&a, grows.n, false, again(20 * GB)).unwrap();
    assert_eq!(v["stop"]["next_ram"], 20 * GB);
    r.ends(&a, &grows, 143);
    r.pass(1000);
    let v = r.view(grows.n);
    assert_eq!((v["state"].as_str(), v["ram"].as_u64(), v["asked_ram"].as_u64()), (Some("queued"), Some(20 * GB), Some(20 * GB)));
    assert!(r.notices(&a, grows.n).contains("back in the queue with 20 GB of RAM"));
    r.ends(&a, &first, 0);
    r.host.0.lock().free = 60 * GB;
    r.pass(1000);
    assert_eq!(r.state(grows.n), "starting");
}

#[test]
fn a_job_that_waits_for_room_and_names_no_size_asks_for_what_it_reached_and_more() {
    let r = Rig::new();
    let a = session("a");
    let first = r.runs(&a, ask(30));
    let grows = r.runs(&a, ask(10));
    r.holds(&first, 30 * GB, 12 * GB);
    r.holds(&grows, 10 * GB + 5, 12 * GB);
    r.pass(1000);
    assert!(r.frozen(&grows));
    r.q.cancel(&a, grows.n, false, Some(Size::default())).unwrap();
    r.ends(&a, &grows, 143);
    r.pass(1000);
    let v = r.view(grows.n);
    assert_eq!((v["ram"].as_u64(), v["asked_ram"].as_u64()), (Some(14 * GB), Some(10 * GB)));
    // One that had room keeps what it has.
    r.host.0.lock().free = 60 * GB;
    let fits = r.runs(&a, ask(1));
    r.q.cancel(&a, fits.n, false, Some(Size::default())).unwrap();
    r.ends(&a, &fits, 143);
    r.pass(1000);
    assert_eq!(r.view(fits.n)["ram"], GB);
}

#[test]
fn the_end_of_one_start_told_late_is_not_the_end_of_the_next() {
    let r = Rig::new();
    let a = session("a");
    let j = r.runs(&a, resumable(1));
    r.q.cancel(&a, j.n, false, Some(Size::default())).unwrap();
    r.q.tick();
    r.saves(&a, &j);
    // The queue sees the cgroup empty before `job run` has said anything.
    r.gone(j.pid);
    r.pass(1000);
    r.pass(1000);
    assert_eq!((r.state(j.n).as_str(), r.view(j.n)["attempt"].as_i64()), ("starting", Some(2)));
    r.q.exited(&a, j.n, Some(1), Exit::Code(0), None).unwrap();
    assert_eq!(r.state(j.n), "starting");
    let (cgroup, token) = r.cgroup(&a, j.n);
    let pid = r.pid(&cgroup);
    r.q.redeem(&a, j.n, &token, pid).unwrap();
    r.q.exited(&a, j.n, Some(2), Exit::Code(0), None).unwrap();
    r.gone(pid);
    r.pass(1000);
    assert_eq!(r.state(j.n), "done");
}

#[test]
fn a_daemon_that_takes_over_in_the_middle_of_a_stop_carries_it_on() {
    let mut r = Rig::new();
    let a = session("a");
    let (one, two) = both_wait(&r, ask(20), resumable(20));
    let n = r.q.list().unwrap()["stuck"]["n"].as_i64().unwrap();
    r.q.resolve(&user(), n, two.n).unwrap();
    // Written down, and nothing done yet.
    assert!(r.frozen(&two) && !r.asked_by_file(&two));
    r.restart();
    assert!(!r.frozen(&two) && r.asked_by_file(&two));
    assert!(r.frozen(&one), "that one stays as it was");
    // A freeze or a thaw that wasn't written down is put right as well.
    r.host.0.lock().frozen.clear();
    r.restart();
    assert!(r.frozen(&one));
    r.saves(&a, &two);
    r.ends(&a, &two, 0);
    r.pass(1000);
    assert_eq!(r.state(two.n), "queued", "it can resume");
}

// ---------- a low-priority job at its TTL ----------

#[test]
fn a_low_priority_job_gives_way_at_its_ttl_to_one_that_waits_for_its_room() {
    let r = Rig::new();
    let a = session("a");
    let low = |ram| Request { priority: -1, ttl_ms: Some(20 * MIN), ..resumable(ram) };
    let j = r.runs(&a, low(40));
    r.holds(&j, 40 * GB, 20 * GB);
    r.work(&j.cgroup);
    r.pass(20 * MIN);
    assert_eq!(r.typed_texts().len(), 1, "nobody waits, so its owner is asked as ever");
    r.q.keep(&a, j.n, None, None, None).unwrap();
    r.saves(&a, &j);
    let next = r.submit(&session("b"), ask(30));
    r.pass(1000);
    r.work(&j.cgroup);
    r.pass(20 * MIN);
    r.q.tick();
    assert!(r.asked_by_file(&j));
    assert!(r.view(j.n)["review"].is_null());
    r.saves(&a, &j);
    r.ends(&a, &j, 0);
    r.host.0.lock().free = 60 * GB;
    r.pass(1000);
    assert_eq!(r.state(next), "starting");
    assert_eq!(r.state(j.n), "queued", "not before the other");
    assert!(r.view(j.n)["waits"]["text"].as_str().unwrap().contains("has started"));
    assert_eq!(r.view(j.n)["ram"], 40 * GB, "it wasn't stopped for its size");
    let told = r.typed_texts();
    assert!(told.len() == 1 && told[0].contains("made way for job 2"), "{told:?}");
}

#[test]
fn a_job_that_would_lose_its_work_is_not_made_to_give_way() {
    let r = Rig::new();
    let a = session("a");
    let j = r.runs(&a, Request { priority: -1, ttl_ms: Some(20 * MIN), ..ask(40) });
    r.holds(&j, 40 * GB, 20 * GB);
    r.submit(&session("b"), ask(30));
    r.work(&j.cgroup);
    r.pass(20 * MIN);
    r.q.tick();
    assert!(r.host.0.lock().terminated.is_empty());
    let told = r.typed_texts();
    assert!(told.len() == 1 && told[0].contains("--requeue` lets others go first"), "{told:?}");
    assert!(told[0].contains("from the start"));
}

// ---------- the right size next time ----------

#[test]
fn a_request_below_what_the_last_run_took_is_raised_and_one_without_a_size_gets_that() {
    let r = Rig::new();
    let a = session("a");
    let named = |gb: u64| Request { name: Some("train".into()), ..ask(gb) };
    assert!(refused(r.q.submit(&a, named(0), r.pid("/session"))).contains("--ram 13G"));
    let j = r.runs(&a, named(10));
    r.holds(&j, 13 * GB, 40 * GB);
    r.pass(6000);
    r.ends(&a, &j, 0);
    r.pass(1000);
    assert_eq!(r.state(j.n), "done");
    let ram = |req: Request| {
        let n = r.submit(&a, req);
        let v = (r.view(n)["ram"].as_u64().unwrap() / GB, r.notices(&a, n));
        r.cancel(&a, n, false);
        v
    };
    assert_eq!(ram(named(0)).0, 15);
    let (gb, said) = ram(named(10));
    assert!(gb == 15 && said.contains("you asked for 10 GB") && said.contains("took 13 GB"), "{said}");
    assert_eq!(ram(named(13)).0, 13, "enough, if only just");
    assert_eq!(ram(Request { as_declared: true, ..named(10) }).0, 10);
    for guess in [10, 40] {
        let (gb, said) = ram(Request { guess: true, ..named(guess) });
        assert!(gb == 15 && !said.contains("you asked for"), "{guess}: {gb} {said}");
    }
    assert_eq!(ram(Request { guess: true, name: Some("new".into()), ..named(40) }).0, 40, "the first run");
    assert_eq!(ram(Request { cwd: "/elsewhere".into(), ..named(10) }).0, 10);
    r.host.0.lock().free = 30 * GB;
    assert!(ram(named(40)).1.contains("with 15 GB of RAM it would start now"));
    let v = r.q.history(&named(0)).unwrap();
    assert_eq!(v["ask"]["ram"], 15 * GB);
}

#[test]
fn a_job_lost_with_the_manager_runs_again_once_if_it_may() {
    let r = Rig::new();
    let a = session("a");
    let lose = |j: &Runs, id: &str| {
        r.gone(j.pid);
        r.host.0.lock().manager.id = id.into();
        r.q.exited(&a, j.n, None, Exit::Signal(9), None).unwrap();
        r.pass(1000);
        r.pass(3000);
    };
    let j = r.runs(&a, Request { rerun: true, ..ask(1) });
    lose(&j, "m2");
    assert_eq!(r.state(j.n), "starting", "back in line, and it fits");
    assert!(r.typed_texts()[0].contains("runs again"));
    let (cgroup, token) = r.cgroup(&a, j.n);
    let pid = r.pid(&cgroup);
    r.q.redeem(&a, j.n, &token, pid).unwrap();
    r.q.tick();
    lose(&Runs { n: j.n, cgroup, pid }, "m3");
    assert_eq!(r.state(j.n), "failed", "it may be what brings the machine down");
}

#[test]
fn a_list_shows_the_last_ten_jobs_that_ended() {
    let r = Rig::new();
    let a = session("a");
    for _ in 0..12 {
        let j = r.runs(&a, ask(1));
        r.ends(&a, &j, 0);
        r.pass(1000);
    }
    let list = r.q.list().unwrap();
    let shown: Vec<i64> = list["ended"].as_array().unwrap().iter().map(|j| j["num"].as_i64().unwrap()).collect();
    assert_eq!(shown, (3..=12).rev().collect::<Vec<_>>());
}

// ---------- shared services ----------

/// A request for a job whose work is done in ComfyUI.
fn render(ram_gb: u64) -> Request {
    Request { service: Some("comfyui".into()), vram: 6 * GB, ..ask(ram_gb) }
}

fn upkeep() -> Request {
    Request { service: Some("comfyui".into()), maintenance: true, ..ask(1) }
}

impl Rig {
    /// With a ComfyUI that holds `held` GB and does nothing.
    fn with_comfy(held: u64) -> Rig {
        Rig::with_comfy_and(held, "", Settings::default())
    }

    fn with_comfy_and(held: u64, more: &str, settings: Settings) -> Rig {
        let r = Rig::with(settings);
        let toml = "[service.comfyui]\nkind = \"comfyui\"\nunit = \"c.service\"\nurl = \"http://comfy\"\n";
        std::fs::write(r.dir.join("jobs.toml"), format!("{toml}{more}")).unwrap();
        let pid = r.pid("/comfy");
        {
            let mut m = r.host.0.lock();
            m.comfy = Some(Comfy { run: "c1".into(), ..Default::default() });
            m.held.insert("/comfy".into(), held * GB);
            m.vram.insert(pid, 0);
        }
        r.look(0);
        r
    }

    /// Time passes, and the service is looked at and then the machine.
    fn look(&self, ms: i64) {
        CLOCK.with(|c| c.set(c.get() + ms));
        self.q.look_at_services(true);
        self.q.tick();
    }

    fn comfy<T>(&self, f: impl FnOnce(&mut Comfy) -> T) -> T {
        f(self.host.0.lock().comfy.as_mut().unwrap())
    }

    /// The job's client asks for an id and sends a prompt with it.
    fn sends(&self, who: &Caller, j: &Runs) -> String {
        let v = self.q.prompt_id(who, j.n).unwrap();
        let id = v["prompt_id"].as_str().unwrap().to_string();
        let one = (id.clone(), v["client_id"].as_str().unwrap().to_string());
        self.comfy(|c| if c.running.is_empty() { c.running.push(one) } else { c.pending.push(one) });
        id
    }

    /// The prompt that runs ends, and the next one is taken.
    fn renders(&self, ok: bool) {
        self.comfy(|c| {
            let (id, _) = c.running.remove(0);
            c.history.insert(id, ok);
            if !c.pending.is_empty() {
                let next = c.pending.remove(0);
                c.running.push(next);
            }
        });
    }

    fn waits(&self, n: i64) -> String {
        self.view(n)["waits"]["text"].as_str().unwrap_or("").to_string()
    }
}

#[test]
fn a_service_job_reserves_what_its_service_has_yet_to_take_and_has_it_alone() {
    let r = Rig::with_comfy(30);
    let (a, b) = (session("a"), session("b"));
    // 60 GB are free and 8 kept back. ComfyUI holds 30 of the 70 already.
    let one = r.runs(&a, render(70));
    let v = r.q.follow(&a, one.n, 0).unwrap();
    assert_eq!((v["held_ram"].as_u64(), v["ceiling"].as_u64()), (Some(30 * GB), Some(70 * GB)));
    assert!(r.host.0.lock().limits.is_empty(), "nobody caps a service");

    let two = r.submit(&b, render(20));
    r.look(1000);
    assert_eq!(r.waits(two), format!("comfyui is in use by job {}", one.n));
    let small = r.submit(&b, ask(10));
    r.look(1000);
    assert_eq!(r.state(small), "starting", "12 GB are left beside it, and the other holds nothing back");

    r.ends(&a, &one, 0);
    r.look(1000);
    r.look(1000);
    assert_eq!(r.state(one.n), "done");
    assert_eq!(r.state(two), "starting");
    assert_eq!(r.view(one.n)["peak_ram"], 0, "none of its prompts ran, so nothing was its doing");
}

#[test]
fn a_service_that_is_down_silent_or_busy_with_other_work_takes_no_job() {
    let r = Rig::with_comfy(1);
    let a = session("a");
    r.comfy(|c| c.running.push(("p".into(), "browser".into())));
    let n = r.submit(&a, render(10));
    r.look(1000);
    assert!(r.waits(n).contains("from outside the queue: 1 running, 0 waiting"), "{}", r.waits(n));
    r.comfy(|c| (c.running.clear(), c.silent = true));
    r.look(1000);
    assert!(r.waits(n).contains("doesn't answer: connection refused"), "{}", r.waits(n));
    let was = r.host.0.lock().comfy.take();
    r.look(1000);
    assert!(r.waits(n).contains("isn't running (c.service)"), "{}", r.waits(n));
    refused(r.q.start_now(&user(), n));
    // Looked at too long ago.
    r.host.0.lock().comfy = was;
    r.comfy(|c| c.silent = false);
    r.look(1000);
    assert_eq!(r.state(n), "starting");

    let why = refused(r.q.submit(&a, Request { service: Some("other".into()), ..ask(1) }, r.pid("/session")));
    assert!(why.contains("There is comfyui"), "{why}");
    refused(r.q.submit(&a, Request { maintenance: true, ..ask(1) }, r.pid("/session")));
}

#[test]
fn a_service_job_is_over_when_its_prompts_are() {
    let r = Rig::with_comfy(1);
    let a = session("a");
    let j = r.runs(&a, render(10));
    assert!(matches!(r.q.prompt_id(&session("b"), j.n), Err(JobError::NotYours(_))));
    r.sends(&a, &j);
    r.sends(&a, &j);
    r.ends(&a, &j, 0);
    r.look(1000);
    r.look(20_000);
    assert_eq!(r.state(j.n), "running", "the client is only a client");
    assert!(r.typed_texts().is_empty(), "nothing to ask: they are in its queue");
    r.renders(true);
    r.look(1000);
    assert_eq!(r.view(j.n)["prompts"], json!({ "done": 1, "failed": 0, "there": 1, "unseen": 0 }));
    r.renders(true);
    r.look(1000);
    assert_eq!(r.state(j.n), "done");

    // One of two fails, whatever the client says.
    let j = r.runs(&a, render(10));
    r.sends(&a, &j);
    r.sends(&a, &j);
    r.renders(false);
    r.look(1000);
    r.renders(true);
    r.ends(&a, &j, 0);
    r.look(1000);
    assert_eq!(r.state(j.n), "failed");
    assert_eq!(r.view(j.n)["reason"], "of 2 prompts for comfyui, 1 failed");

    // A client that took its result and deleted the entry between two looks.
    let deletes = |exit: i32| {
        let j = r.runs(&a, render(10));
        r.sends(&a, &j);
        r.look(1000);
        r.comfy(|c| c.running.clear());
        r.look(1000);
        assert_eq!(r.view(j.n)["prompts"]["failed"], 0, "nobody said so");
        r.ends(&a, &j, exit);
        r.look(1000);
        (r.state(j.n), r.view(j.n)["prompts"]["done"].as_u64(), r.view(j.n)["reason"].as_str().unwrap_or("").to_string())
    };
    assert_eq!(deletes(0), ("done".into(), Some(1), String::new()));
    let (state, _, why) = deletes(1);
    assert!(state == "failed" && why.contains("exited with 1") && why.contains("1 gone from its queue without a result"), "{why}");
    // The same, with the client gone before the next look.
    let j = r.runs(&a, render(10));
    r.sends(&a, &j);
    r.look(1000);
    r.comfy(|c| c.running.clear());
    r.ends(&a, &j, 0);
    r.look(1000);
    assert_eq!(r.state(j.n), "done");
    // Still there after its client had left, so the client can't know.
    let j = r.runs(&a, render(10));
    r.sends(&a, &j);
    r.ends(&a, &j, 0);
    r.look(1000);
    r.comfy(|c| c.running.clear());
    r.look(1000);
    assert_eq!(r.state(j.n), "failed");
    assert_eq!(r.view(j.n)["reason"], "of 1 prompt for comfyui, 1 gone from its queue without a result");

    // One that was over, and its entry deleted, before anyone looked.
    let j = r.runs(&a, render(10));
    r.sends(&a, &j);
    r.comfy(|c| c.running.clear());
    r.ends(&a, &j, 0);
    r.look(1000);
    r.look(4000);
    assert_eq!(r.state(j.n), "running", "it may be on its way");
    r.comfy(|c| c.silent = true);
    r.look(3000);
    assert_eq!(r.state(j.n), "running", "the service didn't say that it isn't there");
    r.comfy(|c| c.silent = false);
    r.look(1000);
    assert_eq!(r.state(j.n), "done");
    assert_eq!(r.view(j.n)["prompts"], json!({ "done": 1, "failed": 0, "there": 0, "unseen": 0 }));
    assert!(r.typed_texts().is_empty(), "nothing to settle");

    // One that only gave its name is followed as well as that allows.
    let j = r.runs(&a, render(10));
    let unit = j.cgroup.rsplit('/').next().unwrap().trim_end_matches(".scope").to_string();
    r.comfy(|c| c.running.push(("own-id".into(), unit)));
    r.look(1000);
    r.ends(&a, &j, 0);
    r.look(1000);
    assert_eq!(r.state(j.n), "running");
    r.renders(true);
    r.look(1000);
    assert_eq!(r.state(j.n), "done");
}

#[test]
fn a_prompt_nobody_has_seen_keeps_the_job_until_someone_settles_it() {
    let mut r = Rig::with_comfy(1);
    let a = session("a");
    let j = r.runs(&a, render(40));
    let id = r.q.prompt_id(&a, j.n).unwrap()["prompt_id"].as_str().unwrap().to_string();
    r.ends(&a, &j, 1);
    r.look(1000);
    r.look(13_000);
    assert!(r.typed_texts().is_empty(), "it may be on its way");
    r.look(2_000);
    let told = r.typed_texts();
    assert!(told.len() == 1 && told[0].contains("1 prompt it was to send never turned up"), "{told:?}");
    assert_eq!(r.q.list().unwrap()["needs"], json!([{ "kind": "client", "num": j.n }]));
    // What it may still take isn't given away: 60 free, 8 kept back, 39 owed.
    let n = r.submit(&a, ask(20));
    r.look(1000);
    assert_eq!(r.state(n), "queued");
    r.restart();
    r.look(1000);
    assert_eq!(r.state(j.n), "running", "nor by a daemon that takes over");
    assert!(r.typed_texts().is_empty());

    r.cancel(&a, j.n, false);
    r.look(1000);
    assert_eq!(r.state(j.n), "cancelled");
    r.look(1000);
    assert_eq!(r.state(n), "starting");
    // And then it does turn up.
    r.comfy(|c| c.running.push((id.clone(), "x".into())));
    r.look(1000);
    assert_eq!(r.comfy(|c| c.interrupted.clone()), [id]);
    let told = r.typed_texts();
    assert!(told.len() == 1 && told[0].contains("turned up in comfyui after all"), "{told:?}");
    r.look(1000);
    assert!(r.typed_texts().is_empty());
}

#[test]
fn an_unseen_prompt_is_given_up_by_time_only_where_that_is_set() {
    let r = Rig::with_comfy_and(1, "unknown_release = \"10m\"\n", Settings::default());
    let a = session("a");
    let j = r.runs(&a, render(10));
    r.q.prompt_id(&a, j.n).unwrap();
    r.ends(&a, &j, 1);
    r.look(9 * MIN);
    assert_eq!(r.state(j.n), "running");
    r.look(2 * MIN);
    assert_eq!(r.state(j.n), "failed");
    assert_eq!(r.view(j.n)["reason"], "its command exited with 1, and of 1 prompt for comfyui, 1 never seen there");
}

#[test]
fn only_its_own_prompt_counts_as_a_jobs_growth_and_a_service_is_never_frozen() {
    let r = Rig::with_comfy(30);
    let a = session("a");
    let j = r.runs(&a, render(20));
    r.sends(&a, &j);
    let holds = |held: u64, free: u64| {
        let mut m = r.host.0.lock();
        m.held.insert("/comfy".into(), held * GB);
        m.free = free * GB;
    };
    r.look(1000);
    assert_eq!(r.view(j.n)["ram"], 20 * GB, "the other 10 were there before");
    // Someone's own render grows it.
    let mine = r.comfy(|c| std::mem::replace(&mut c.running, vec![("p".into(), "browser".into())]));
    holds(40, 50);
    r.look(1000);
    assert_eq!((r.view(j.n)["ram"].as_u64(), r.view(j.n)["peak_ram"].as_u64()), (Some(20 * GB), Some(0)));
    r.comfy(|c| c.running = mine);
    r.look(1000);
    assert_eq!(r.view(j.n)["ram"], 44 * GB);
    assert_eq!(r.view(j.n)["peak_ram"], 40 * GB);

    holds(45, 8);
    r.look(1000);
    let small = r.submit(&a, ask(1));
    r.look(1000);
    r.look(1000);
    assert!(r.host.0.lock().frozen.is_empty());
    assert_eq!(r.state(small), "queued");
    let told = r.typed_texts();
    assert!(told.len() == 1 && told[0].contains("comfyui has outgrown the 44 GB"), "{told:?}");
    refused(r.q.pause(&user(), j.n, true));

    holds(52, 2);
    r.look(1000);
    r.look(0);
    assert_eq!(r.comfy(|c| c.interrupted.len()), 1, "before the machine runs out");
    r.gone(j.pid);
    r.look(1000);
    assert_eq!(r.state(j.n), "killed");
    assert!(r.view(j.n)["report"].as_str().unwrap().contains("true peak isn't known"));
}

#[test]
fn gpu_memory_a_service_takes_because_it_is_free_is_no_overrun() {
    let r = Rig::with_comfy(1);
    let a = session("a");
    let again = || Request { name: Some("frame".into()), ..render(10) };
    let j = r.runs(&a, again());
    r.sends(&a, &j);
    {
        let mut m = r.host.0.lock();
        for v in m.vram.values_mut() {
            *v = 11 * GB;
        }
    }
    r.look(1000);
    r.look(1000);
    r.look(5000);
    assert_eq!(r.view(j.n)["vram"], 6 * GB);
    assert_eq!(r.view(j.n)["held_vram"], 11 * GB, "it is taken all the same");
    let small = r.submit(&a, ask(1));
    r.look(1000);
    assert_eq!(r.state(small), "starting", "nothing waits for it to get more");
    r.renders(true);
    r.ends(&a, &j, 0);
    r.look(1000);
    assert_eq!(r.state(j.n), "done");
    assert!(!r.view(j.n)["report"].to_string().contains("GPU"), "{}", r.view(j.n)["report"]);
    let next = r.submit(&a, again());
    assert_eq!(r.view(next)["vram"], 6 * GB);
}

#[test]
fn cancelling_takes_out_only_the_jobs_own_prompts() {
    let r = Rig::with_comfy(1);
    let a = session("a");
    let j = r.runs(&a, render(10));
    let first = r.sends(&a, &j);
    r.sends(&a, &j);
    r.comfy(|c| c.pending.push(("theirs".into(), "browser".into())));
    r.look(1000);
    r.cancel(&a, j.n, false);
    refused(r.q.prompt_id(&a, j.n));
    r.look(0);
    assert_eq!(r.comfy(|c| (c.interrupted.clone(), c.pending.len(), c.pending[0].0.clone())), (vec![first], 1, "theirs".into()));
    r.gone(j.pid);
    r.look(1000);
    assert_eq!(r.state(j.n), "cancelled");

    // One that saves is asked first: its last frame may be nearly there.
    r.comfy(|c| c.pending.clear());
    let j = r.runs(&a, Request { resumable: true, ..render(10) });
    r.sends(&a, &j);
    r.look(1000);
    r.cancel(&a, j.n, false);
    r.look(1000);
    assert_eq!(r.comfy(|c| c.interrupted.len()), 1);
    r.renders(true);
    r.saves(&a, &j);
    r.ends(&a, &j, 0);
    r.look(1000);
    assert_eq!(r.state(j.n), "cancelled");
}

#[test]
fn what_a_service_that_was_restarted_had_is_lost() {
    let r = Rig::with_comfy(1);
    let a = session("a");
    let j = r.runs(&a, render(10));
    r.sends(&a, &j);
    r.q.prompt_id(&a, j.n).unwrap();
    r.look(1000);
    r.host.0.lock().comfy = Some(Comfy { run: "c2".into(), ..Default::default() });
    r.look(1000);
    let told = r.typed_texts();
    assert!(told.len() == 1 && told[0].contains("restarted or died") && told[0].contains("2 of its prompts"), "{told:?}");
    // The client may go on with the new one.
    r.sends(&a, &j);
    r.renders(true);
    r.ends(&a, &j, 0);
    r.look(1000);
    assert_eq!(r.state(j.n), "failed");
    assert_eq!(r.view(j.n)["reason"], "of 3 prompts for comfyui, 2 lost when it was restarted or died");
}

#[test]
fn an_idle_service_drops_its_models_for_the_first_in_line_only() {
    let r = Rig::with_comfy(40);
    let a = session("a");
    r.host.0.lock().free = 30 * GB;
    r.comfy(|c| c.running.push(("p".into(), "browser".into())));
    let n = r.submit(&a, ask(40));
    r.look(1000);
    r.look(1000);
    assert_eq!(r.comfy(|c| c.freed), 0, "it is at work");
    r.comfy(|c| c.running.clear());
    r.look(1000);
    r.look(1000);
    assert_eq!(r.comfy(|c| c.freed), 1);
    r.look(30_000);
    r.look(1000);
    assert_eq!(r.comfy(|c| c.freed), 1, "not again and again");
    r.host.0.lock().held.insert("/comfy".into(), GB / 2);
    r.look(60_000);
    r.look(1000);
    assert_eq!(r.comfy(|c| c.freed), 1, "there is nothing left to drop");
    r.cancel(&a, n, false);

    // Its own job counts what it holds as there already.
    r.host.0.lock().held.insert("/comfy".into(), 40 * GB);
    r.submit(&a, render(80));
    r.look(60_000);
    r.look(1000);
    assert_eq!(r.comfy(|c| c.freed), 1);
}

#[test]
fn a_restart_waits_for_everyones_work_and_holds_the_service_until_it_answers() {
    let r = Rig::with_comfy(1);
    let (a, b) = (session("a"), session("b"));
    r.comfy(|c| c.running.push(("p".into(), "browser".into())));
    let n = r.submit(&a, Request { restart: true, ..upkeep() });
    let next = r.submit(&b, render(10));
    r.look(1000);
    assert_eq!(r.state(n), "queued");
    r.comfy(|c| c.running.clear());
    r.look(1000);
    assert_eq!(r.state(n), "starting");

    // Someone was quicker.
    r.comfy(|c| c.running.push(("q".into(), "browser".into())));
    let (cgroup, token) = r.cgroup(&a, n);
    let pid = r.pid(&cgroup);
    assert!(refused(r.q.redeem(&a, n, &token, pid)).contains("given other work"));
    assert_eq!(r.state(n), "queued");
    r.gone(pid);
    r.comfy(|c| c.running.clear());
    r.look(1000);
    let (cgroup, token) = r.cgroup(&a, n);
    let pid = r.pid(&cgroup);
    assert_eq!(r.q.redeem(&a, n, &token, pid).unwrap()["restart"], "comfyui");

    assert!(matches!(r.q.restart_service(&b, "comfyui", Some(n), false, false), Err(JobError::NotYours(_))));
    refused(r.q.restart_service(&a, "comfyui", None, true, false));
    assert!(refused(r.q.restart_service(&user(), "comfyui", None, false, false)).contains(&format!("job {n}")));
    r.q.restart_service(&a, "comfyui", Some(n), false, false).unwrap();
    assert_eq!(r.host.0.lock().restarts, 1);
    r.ends(&a, &Runs { n, cgroup, pid }, 0);
    r.look(1000);
    r.look(20_000);
    assert_eq!((r.state(n).as_str(), r.state(next).as_str()), ("running", "queued"), "it doesn't answer yet");
    assert!(r.typed_texts().is_empty());
    r.comfy(|c| c.silent = false);
    r.look(1000);
    r.look(1000);
    assert_eq!((r.state(n).as_str(), r.state(next).as_str()), ("done", "starting"));
}

#[test]
fn a_service_that_is_down_is_started_and_only_once() {
    let r = Rig::with_comfy_and(1, "start = \"ctl start\"\n", Settings::default());
    let (a, b) = (session("a"), session("b"));
    {
        let mut m = r.host.0.lock();
        (m.comfy, m.starts) = (None, true);
    }
    let next = r.submit(&b, render(10));
    r.look(1000);
    assert!(r.waits(next).contains("`job service restart comfyui` starts it"), "{}", r.waits(next));

    // Both saw it down.
    let (one, two) = (r.submit(&a, Request { restart: true, ..upkeep() }), r.submit(&b, Request { restart: true, ..upkeep() }));
    r.look(1000);
    let up = |who: &Caller, n: i64, done: &str| {
        let (cgroup, token) = r.cgroup(who, n);
        let pid = r.pid(&cgroup);
        r.q.redeem(who, n, &token, pid).unwrap();
        assert_eq!(r.q.restart_service(who, "comfyui", Some(n), false, true).unwrap()["done"], done);
        r.ends(who, &Runs { n, cgroup, pid }, 0);
        r.look(1000);
    };
    up(&a, one, "was started");
    assert_eq!((r.state(one).as_str(), r.state(two).as_str()), ("running", "queued"), "it doesn't answer yet");
    r.comfy(|c| c.silent = false);
    r.look(1000);
    r.look(1000);
    assert_eq!((r.state(one).as_str(), r.state(next).as_str()), ("done", "starting"), "it came first");
    r.cancel(&b, next, false);
    r.look(1000);
    r.look(1000);
    up(&b, two, "runs already");
    let m = r.host.0.lock();
    assert_eq!((m.shell.clone(), m.restarts), (vec!["ctl start".to_string()], 0));
}

#[test]
fn a_service_that_cannot_be_started_says_why() {
    let failed = |r: &Rig| {
        r.host.0.lock().comfy = None;
        match r.q.restart_service(&user(), "comfyui", None, false, false) {
            Err(JobError::Failed(e)) => format!("{e:#}"),
            other => panic!("{other:?}"),
        }
    };
    let r = Rig::with_comfy(1);
    let why = failed(&r);
    assert!(why.contains("jobs.toml has no `start`") && why.contains("not found"), "{why}");
    let r = Rig::with_comfy_and(1, "start = \"ctl start\"\n", Settings::default());
    assert!(failed(&r).contains("no such file"));
    // It can be tried again.
    r.host.0.lock().starts = true;
    r.q.restart_service(&user(), "comfyui", None, false, false).unwrap();
}

#[test]
fn where_the_user_keeps_maintenance_to_themselves_it_waits_for_them() {
    let r = Rig::with_comfy_and(1, "maintenance = \"user\"\n", Settings::default());
    let a = session("a");
    let n = r.submit(&a, upkeep());
    r.look(60 * MIN);
    assert_eq!(r.state(n), "queued");
    assert_eq!(r.q.list().unwrap()["needs"], json!([{ "kind": "allow", "num": n }]));
    refused(r.q.start_now(&a, n));
    r.comfy(|c| c.running.push(("p".into(), "browser".into())));
    r.look(1000);
    r.q.start_now(&user(), n).unwrap();
    let (cgroup, token) = r.cgroup(&a, n);
    let pid = r.pid(&cgroup);
    r.q.redeem(&a, n, &token, pid).unwrap();
}

#[test]
fn a_low_priority_job_lets_go_of_its_service_at_its_ttl() {
    let r = Rig::with_comfy(1);
    let a = session("a");
    let j = r.runs(&a, Request { priority: -1, ttl_ms: Some(20 * MIN), resumable: true, ..render(10) });
    let next = r.submit(&session("b"), render(10));
    r.look(1000);
    r.work(&j.cgroup);
    r.look(20 * MIN);
    r.q.tick();
    assert!(r.asked_by_file(&j));
    r.saves(&a, &j);
    r.ends(&a, &j, 0);
    r.look(1000);
    r.look(1000);
    assert_eq!((r.state(j.n).as_str(), r.state(next).as_str()), ("queued", "starting"));
}

#[test]
fn a_broken_jobs_toml_leaves_the_services_as_they_were() {
    let r = Rig::with_comfy(1);
    std::fs::write(r.dir.join("jobs.toml"), "[service.comfyui]\nunit = 5\n").unwrap();
    r.look(1000);
    let v = r.q.list().unwrap();
    assert_eq!(v["services"][0]["name"], "comfyui");
    assert!(v["services_error"].as_str().unwrap().contains("unit"));
    r.submit(&session("a"), render(1));
    std::fs::write(r.dir.join("jobs.toml"), "").unwrap();
    r.look(1000);
    assert_eq!(r.q.list().unwrap()["services"], json!([]));
    assert!(r.waits(1).contains("isn't in jobs.toml any more"));
}

/// Has a job's `docker` command start a container that holds `gb`. Returns the
/// command's pid and a process in the container.
fn docker_run(r: &Rig, cgroup: &str, args: &str, id: &str, gb: u64) -> (u32, u32) {
    let by = r.pid(cgroup);
    let inside = r.pid(&format!("/docker/{id}"));
    let mut m = r.host.0.lock();
    m.commands.push(DockerCommand {
        pid: by,
        args: args.split(' ').map(str::to_owned).collect(),
        cwd: "/".into(),
        since_ms: clock(),
    });
    m.containers.push(Container {
        id: id.into(),
        name: id.into(),
        image: "wine".into(),
        command: "game".into(),
        created_ms: clock() / 1000 * 1000,
        ..Container::default()
    });
    m.held.insert(format!("/docker/{id}"), gb * GB);
    (by, inside)
}

fn docker_gone(r: &Rig, id: &str) {
    let mut m = r.host.0.lock();
    m.containers.retain(|c| c.id != id);
    m.procs.retain(|_, c| *c != format!("/docker/{id}"));
}

#[test]
fn a_jobs_containers_count_as_its_own() {
    let r = Rig::new();
    let a = session("a");
    let (n, cgroup, pid) = r.running(&a, ask(24));
    r.host.0.lock().held.insert(cgroup.clone(), GB);
    let (by, inside) = docker_run(&r, &cgroup, "docker run --rm --name box wine game", "box", 19);
    r.host.0.lock().vram.insert(inside, 2 * GB);
    r.pass(6000);
    let v = r.q.show(n).unwrap();
    assert_eq!((v["held_ram"].as_u64(), v["peak_ram"].as_u64()), (Some(20 * GB), Some(20 * GB)));
    assert_eq!(v["held_vram"], 2 * GB);
    assert_eq!(v["containers"], json!([{ "name": "box", "held": 19 * GB, "stopped_with_it": true }]));
    assert!(!v["pids"].as_array().unwrap().contains(&json!(inside)), "those aren't the queue's to signal");
    assert_eq!(r.q.who(inside).unwrap().0.unwrap()["num"], n);

    // It ends as its command does, and the job goes on without it.
    r.gone(by);
    docker_gone(&r, "box");
    r.pass(1000);
    let v = r.q.show(n).unwrap();
    assert_eq!((v["held_ram"].as_u64(), v["peak_ram"].as_u64()), (Some(GB), Some(20 * GB)));
    assert_eq!(v["containers"], json!([]));
    r.q.exited(&a, n, None, Exit::Code(0), None).unwrap();
    r.gone(pid);
    r.pass(1000);
    assert_eq!(r.state(n), "done");
    assert!(r.host.0.lock().told.is_empty());
}

#[test]
fn work_in_a_container_is_the_jobs_work_also_once_it_is_over() {
    let r = Rig::new();
    let (n, cgroup, _) = r.running(&session("a"), ask(24));
    let (by, _) = docker_run(&r, &cgroup, "docker run --name box wine", "box", 1);
    for _ in 0..4 {
        r.pass(5 * MIN);
        r.work("/docker/box");
    }
    r.pass(1000);
    assert!(r.q.show(n).unwrap()["review"].is_null(), "it isn't idle");
    r.gone(by);
    docker_gone(&r, "box");
    r.pass(1000);
    let job = r.q.read(|o| o.find(n)).unwrap();
    assert_eq!(job.containers_cpu_us, 4 * 3_600_000_000);
    assert_eq!(r.q.read(|o| Ok(o.live[&n].cpu_us)).unwrap(), 4 * 3_600_000_000);
}

#[test]
fn docker_is_asked_only_about_containers_that_are_new() {
    let r = Rig::new();
    docker_run(&r, "/session", "docker run --name db mongo", "db", 1);
    for _ in 0..3 {
        r.pass(1000);
    }
    assert_eq!(r.host.0.lock().docker_asked, 0, "no job runs");
    let (n, cgroup, _) = r.running(&session("a"), ask(1));
    for _ in 0..20 {
        r.pass(1000);
    }
    let asked = r.host.0.lock().docker_asked;
    assert_eq!(asked, 1, "it was there before the job");
    docker_run(&r, &cgroup, "docker run --name box wine", "box", 1);
    for _ in 0..20 {
        r.pass(1000);
    }
    assert_eq!(r.host.0.lock().docker_asked, asked + 1);
    assert_eq!(r.q.show(n).unwrap()["containers"][0]["name"], "box");

    // One that is nobody's is asked about for some seconds, not at every look.
    docker_run(&r, "/session", "docker run --name other wine", "other", 1);
    for _ in 0..100 {
        r.pass(100);
    }
    let more = r.host.0.lock().docker_asked - asked - 1;
    assert!((4..=7).contains(&more), "{more}");
    let asked = asked + 1 + more - 1;

    // One that doesn't answer holds everything up for as long as it is waited
    // for.
    r.host.0.lock().docker_silent = true;
    docker_run(&r, &cgroup, "docker run --name late wine", "late", 1);
    for _ in 0..29 {
        r.pass(1000);
    }
    assert_eq!(r.host.0.lock().docker_asked, asked + 2);
    r.host.0.lock().docker_silent = false;
    r.pass(2000);
    assert_eq!(r.q.show(n).unwrap()["containers"][1]["name"], "late");
}

#[test]
fn a_named_container_that_outlives_its_command_keeps_the_job_and_is_stopped_with_it() {
    let mut r = Rig::new();
    let a = session("a");
    let (n, cgroup, pid) = r.running(&a, ask(24));
    let (by, _) = docker_run(&r, &cgroup, "docker run --name box wine", "box", 19);
    r.pass(1000);
    // As a script does that kills its `docker run` for taking too long.
    r.gone(by);
    r.gone(pid);
    r.q.exited(&a, n, None, Exit::Code(1), None).unwrap();
    r.pass(1000);
    r.restart();
    r.pass(6000);
    assert_eq!(r.state(n), "running");
    let texts = r.typed_texts();
    assert!(texts[0].contains("containers it started are still there") && texts[0].contains("in Docker: box (19 GB)"), "{}", texts[0]);
    assert!(r.host.0.lock().told.is_empty(), "nothing is stopped for it");

    r.cancel(&a, n, false);
    assert_eq!(r.host.0.lock().told, [("box".to_string(), Tell::End)]);
    r.pass(11_000);
    assert_eq!(r.host.0.lock().told.last().unwrap().1, Tell::Kill);
    r.pass(1000);
    assert_eq!(r.state(n), "failed");
}

#[test]
fn a_stop_leaves_it_to_a_running_docker_command_to_pass_on() {
    let r = Rig::new();
    let a = session("a");
    let (n, cgroup, pid) = r.running(&a, ask(24));
    let (by, _) = docker_run(&r, &cgroup, "docker run --name box wine", "box", 19);
    r.pass(1000);
    r.cancel(&a, n, false);
    r.gone(pid);
    r.pass(1000);
    assert_eq!(r.host.0.lock().terminated, [pid, by]);
    assert!(r.host.0.lock().told.is_empty(), "a second signal means more to some programs");
    r.pass(11_000);
    assert_eq!(r.host.0.lock().told, [("box".to_string(), Tell::Kill)]);
    r.pass(1000);
    assert_eq!(r.state(n), "cancelled");
}

#[test]
fn one_that_only_looks_like_a_jobs_is_counted_and_never_touched() {
    let r = Rig::new();
    let a = session("a");
    let (n, cgroup, pid) = r.running(&a, ask(24));
    let (by, _) = docker_run(&r, &cgroup, "docker run wine game", "one", 5);
    // Another of the same, which nobody's command here stands for.
    let (other, _) = docker_run(&r, "/elsewhere", "docker run wine game", "two", 7);
    r.gone(other);
    r.pass(1000);
    let v = r.q.show(n).unwrap();
    assert_eq!(v["containers"].as_array().unwrap().len(), 1, "one command, one container: {v}");
    assert_eq!(v["containers"][0]["stopped_with_it"], false);
    r.cancel(&a, n, true);
    assert_eq!(r.host.0.lock().killed, [cgroup]);
    r.gone(by);
    r.gone(pid);
    r.pass(1000);
    assert_eq!(r.state(n), "cancelled", "it doesn't wait for a container it may not have");
    assert!(r.host.0.lock().told.is_empty());
}

#[test]
fn a_label_names_the_job_of_a_container_left_in_the_background() {
    let r = Rig::new();
    let a = session("a");
    let n = r.submit(&a, Request { detach: true, ..ask(24) });
    r.q.tick();
    let (cgroup, token) = r.cgroup(&a, n);
    let pid = r.pid(&cgroup);
    let env = r.q.redeem(&a, n, &token, pid).unwrap()["env"].clone();
    let label = env.as_array().unwrap().iter().find(|e| e[0] == "ASM_JOB_LABEL").unwrap()[1].clone();
    let (key, value) = label.as_str().unwrap().split_once('=').unwrap();

    let (by, _) = docker_run(&r, &cgroup, "docker run -d wine", "db", 4);
    r.host.0.lock().containers[0].labels.insert(key.into(), value.into());
    docker_run(&r, &cgroup, "docker run -d --name loose wine", "loose", 4);
    r.gone(by);
    r.gone(pid);
    r.q.exited(&a, n, None, Exit::Code(0), None).unwrap();
    for _ in 0..10 {
        r.pass(1000);
    }
    let v = r.q.show(n).unwrap();
    assert_eq!(v["containers"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!((v["state"].as_str(), v["review"].is_null()), (Some("running"), true), "it was meant to stay");
    docker_gone(&r, "db");
    let left = r.host.0.lock().procs.iter().find(|(_, c)| **c == cgroup).map(|(p, _)| *p).unwrap();
    r.gone(left);
    r.pass(1000);
    assert_eq!(r.state(n), "done");
}

#[test]
fn a_job_that_is_paused_has_its_containers_paused() {
    let r = Rig::new();
    let (n, cgroup, _) = r.running(&session("a"), ask(10));
    docker_run(&r, &cgroup, "docker run --name box wine", "box", 5);
    r.pass(1000);
    r.q.pause(&user(), n, true).unwrap();
    r.pass(1000);
    r.pass(1000);
    assert_eq!(r.host.0.lock().told, [("box".to_string(), Tell::Pause)]);
    r.q.pause(&user(), n, false).unwrap();
    r.pass(1000);
    assert_eq!(r.host.0.lock().told.last(), Some(&("box".to_string(), Tell::GoOn)));

    // A paused one would get no signal.
    r.q.pause(&user(), n, true).unwrap();
    r.pass(1000);
    r.cancel(&session("a"), n, false);
    assert_eq!(r.host.0.lock().told.last(), Some(&("box".to_string(), Tell::GoOn)));
}

#[test]
fn containers_that_outgrow_a_job_are_an_overrun_like_any() {
    let r = Rig::new();
    let (n, cgroup, _) = r.running(&session("a"), ask(10));
    docker_run(&r, &cgroup, "docker run --name box wine", "box", 12);
    r.host.0.lock().free = 40 * GB;
    r.pass(1000);
    assert!(r.q.show(n).unwrap()["ram"].as_u64().unwrap() > 12 * GB, "there is room");
    r.host.0.lock().held.insert("/docker/box".into(), 30 * GB);
    r.host.0.lock().free = GB;
    r.pass(1000);
    assert!(r.q.show(n).unwrap()["paused"].is_object());
    r.pass(1000);
    assert_eq!(r.host.0.lock().told, [("box".to_string(), Tell::Pause)]);
}

#[test]
fn of_a_container_without_a_job_there_is_what_docker_knows() {
    let r = Rig::new();
    let (by, inside) = docker_run(&r, "/session", "docker run --name db wine", "db", 1);
    r.host.0.lock().containers[0].folders = vec!["/work/a".into()];
    let (job, _, stray) = r.q.who(inside).unwrap();
    assert!(job.is_none());
    assert_eq!(stray, Some(Stray { name: "db".into(), by: Some(by), folders: vec!["/work/a".into()] }));
    r.host.0.lock().docker_silent = true;
    assert_eq!(r.q.who(inside).unwrap().2, None);
}

// ---------- containers outside the queue ----------

/// Seconds go by, in each of which the containers are looked at.
fn watch(r: &Rig, seconds: i64) {
    for _ in 0..seconds {
        r.pass(1000);
        r.q.watch_containers();
    }
}

fn hold(r: &Rig, ids: &[&str]) -> Vec<String> {
    r.q.limit_containers_of(ids.iter().map(|s| s.to_string()).collect())
}

/// The limits of these containers, in GB.
fn boxed<const N: usize>(r: &Rig, ids: [&str; N]) -> [Option<f64>; N] {
    let m = r.host.0.lock();
    ids.map(|id| m.boxed.get(id).map(|&b| b as f64 / GB as f64))
}

fn holds(r: &Rig, id: &str, gb: u64) {
    r.host.0.lock().held.insert(format!("/docker/{id}"), gb * GB);
}

#[test]
fn the_containers_of_a_session_share_what_it_may_hold() {
    let r = Rig::new();
    let there = [placed(&r, "a"), placed(&r, "b")];
    hold(&r, &["a", "b"]);
    docker_run(&r, &there[0].cgroup, "docker run --rm --name one wine game", "one", 0);
    watch(&r, 1);
    assert_eq!(boxed(&r, ["one"]), [Some(12.0)], "within a second");
    holds(&r, "one", 3);
    docker_run(&r, &there[0].cgroup, "docker run --rm --name two wine game", "two", 0);
    docker_run(&r, &there[1].cgroup, "docker run --rm --name other wine game", "other", 0);
    watch(&r, 1);
    assert_eq!(boxed(&r, ["one", "two", "other"]), [Some(6.0), Some(6.0), Some(12.0)]);

    // What holds little after a minute leaves its part to the other.
    let set = r.host.0.lock().boxings;
    watch(&r, 50);
    assert_eq!(r.host.0.lock().boxings, set, "nothing changed");
    watch(&r, 15);
    assert_eq!(boxed(&r, ["one", "two"]), [Some(12.0), Some(12.0)]);

    // One that holds much isn't killed for a new one, and doesn't get more either.
    holds(&r, "one", 10);
    docker_run(&r, &there[0].cgroup, "docker run --rm --name three wine game", "three", 0);
    watch(&r, 1);
    assert_eq!(boxed(&r, ["one", "three"]), [Some(10.5), Some(6.0)]);
    r.host.0.lock().held.insert("/docker/one".into(), 10 * GB + GB / 2);
    watch(&r, 1);
    assert_eq!(boxed(&r, ["one"]), [Some(10.5)]);
}

#[test]
fn a_container_keeps_a_smaller_limit_of_its_own() {
    let r = Rig::new();
    let there = [placed(&r, "a")];
    hold(&r, &["a"]);
    r.host.0.lock().boxed.extend([("small".to_string(), 2 * GB), ("large".to_string(), 16 * GB)]);
    docker_run(&r, &there[0].cgroup, "docker run --name small --memory 2g wine game", "small", 0);
    docker_run(&r, &there[0].cgroup, "docker run --name large --memory 16g wine game", "large", 15);
    watch(&r, 2);
    // It was past its part when it was first seen.
    assert_eq!(boxed(&r, ["small", "large"]), [Some(2.0), Some(15.5)]);
    holds(&r, "large", 1);
    watch(&r, 1);
    assert_eq!(boxed(&r, ["small", "large"]), [Some(2.0), Some(6.0)]);
}

#[test]
fn containers_that_no_session_is_known_to_have_started_are_left_alone() {
    let r = Rig::new();
    let there = [placed(&r, "a"), placed(&r, "free")];
    hold(&r, &["a"]);
    let (_, cgroup, _) = r.running(&session("a"), ask(24));
    docker_run(&r, &cgroup, "docker run --rm --name jobs wine game", "jobs", 6);
    // From the user's own terminal, in a session without a limit, and of another daemon.
    docker_run(&r, "/elsewhere", "docker run --rm --name mine wine game", "mine", 6);
    docker_run(&r, &there[1].cgroup, "docker run --rm --name free wine game", "free", 6);
    docker_run(&r, "/s/asm-session-other.scope", "docker run --rm --name others wine game", "others", 6);
    // One that a session started, and that has served since before this daemon.
    docker_run(&r, &there[0].cgroup, "docker run --name db wine game", "db", 6);
    r.host.0.lock().containers.last_mut().unwrap().created_ms = clock() - 13 * 60 * MIN;
    for id in ["mine", "others"] {
        r.host.0.lock().containers.iter_mut().find(|c| c.id == id).unwrap().folders = vec!["a".into()];
    }
    watch(&r, 10);
    r.q.loose_containers(|f| f.first().cloned());
    watch(&r, 10);
    assert_eq!(r.host.0.lock().boxings, 0, "{:?}", r.host.0.lock().boxed);
}

#[test]
fn one_left_in_the_background_is_known_by_its_folders() {
    let r = Rig::new();
    let there = [placed(&r, "a")];
    hold(&r, &["a"]);
    let (n, _, pid) = r.running(&session("a"), ask(24));
    let (by, inside) = docker_run(&r, &there[0].cgroup, "docker run -d --name left wine game", "left", 6);
    r.gone(by);
    r.host.0.lock().containers[0].folders = vec!["a".into()];
    let loose = |r: &Rig| r.q.loose_containers(|f| f.first().cloned());
    let found = loose(&r);
    assert_eq!((found.len(), found[0].session.as_str(), found[0].name.as_str()), (1, "a", "left"));
    assert_eq!((found[0].pid, found[0].held), (inside, 6 * GB));
    // It could be the job's: that would have to say so with the label.
    watch(&r, 5);
    assert_eq!(boxed(&r, ["left"]), [None]);
    r.gone(pid);
    watch(&r, 20);
    assert_eq!((r.state(n), boxed(&r, ["left"])), ("failed".into(), [Some(12.0)]));

    // Twelve hours later it is taken for a server.
    CLOCK.with(|c| c.set(c.get() + 13 * 60 * MIN));
    assert_eq!(loose(&r), []);
}

#[test]
fn a_session_hears_of_what_was_killed_at_the_limit_of_its_containers() {
    let r = Rig::new();
    let there = [placed(&r, "a")];
    hold(&r, &["a"]);
    docker_run(&r, &there[0].cgroup, "docker run --rm --name box wine game", "box", 0);
    let ran_out = |r: &Rig, times| r.host.0.lock().oom_kills.insert("/docker/box".into(), times);
    // Before there was a limit: that was another's.
    ran_out(&r, 1);
    watch(&r, 1);
    assert_eq!(hold(&r, &["a"]), [""; 0]);
    // It goes on without that process.
    ran_out(&r, 2);
    r.host.0.lock().ran_out.push(("box".into(), clock()));
    watch(&r, 3);
    assert_eq!((hold(&r, &["a"]), hold(&r, &["a"])), (vec!["a".to_string()], vec![]), "once");
    docker_gone(&r, "box");
    watch(&r, 2);
    assert_eq!(hold(&r, &["a"]), [""; 0], "that was told");

    // It ends with the process, and its cgroup with it.
    docker_run(&r, &there[0].cgroup, "docker run --rm --name gone wine game", "gone", 0);
    watch(&r, 2);
    r.host.0.lock().ran_out.push(("gone".into(), clock() + 500));
    docker_gone(&r, "gone");
    watch(&r, 1);
    assert_eq!(hold(&r, &["a"]), ["a"]);
}

#[test]
fn where_docker_refuses_a_limit_it_isnt_asked_every_second() {
    let r = Rig::new();
    let there = [placed(&r, "a")];
    hold(&r, &["a"]);
    docker_run(&r, &there[0].cgroup, "docker run --rm --name box wine game", "box", 0);
    r.q.loose_containers(|_| None);
    r.host.0.lock().docker_silent = true;
    watch(&r, 20);
    assert_eq!(r.host.0.lock().boxings, 1);
    r.host.0.lock().docker_silent = false;
    watch(&r, 20);
    assert_eq!(boxed(&r, ["box"]), [Some(12.0)]);

    // A limit of nothing is none.
    let r = Rig::with(Settings { session_ram: Some(0), ..Settings::default() });
    let there = [placed(&r, "a")];
    hold(&r, &["a"]);
    docker_run(&r, &there[0].cgroup, "docker run --rm --name box wine game", "box", 0);
    watch(&r, 5);
    assert_eq!(r.host.0.lock().boxings, 0);
}

// ---------- the share of the queue ----------

/// A session `id` whose agent started with the machine, in a cgroup of its own.
fn placed(r: &Rig, id: &str) -> Placed {
    let cgroup = format!("/s/asm-session-{id}.scope");
    let root = r.pid(&cgroup);
    Placed { session: id.into(), root, cgroup }
}

/// Something in this cgroup that started later. `gb` is what it holds.
fn started_there(r: &Rig, cgroup: &str, gb: u64) -> u32 {
    let pid = r.pid(cgroup);
    let mut m = r.host.0.lock();
    m.uses.insert(pid, ProcUse { started_s: 100, cpu_us: 0 });
    m.holds.insert(pid, gb * GB);
    pid
}

fn count(r: &Rig, there: &[Placed]) {
    let label = |id: &str| match id {
        "other" => None,
        "sh" => Some("shell (sh)".to_string()),
        "own" => Some("custom_command (own)".to_string()),
        _ => Some(format!("claude ({id})")),
    };
    r.q.count_outside(there.len(), there, label, |f| f.first().cloned());
}

/// Time passes, in looks a second apart, with 2 CPUs busy in each of `busy`.
fn time(r: &Rig, there: &[Placed], seconds: i64, busy: &[&str]) {
    for s in 1..=seconds {
        for c in busy {
            *r.host.0.lock().cpu_us.entry(c.to_string()).or_default() += 2_000_000;
        }
        r.pass(1000);
        if s % 10 == 0 {
            count(r, there);
        }
    }
}

/// CPU, RAM and GPU memory of the last 24 hours, through the queue and outside.
fn shares(r: &Rig) -> [[f64; 3]; 2] {
    let v = r.q.share(7).unwrap();
    ["queued", "outside"].map(|q| ["cpu", "ram", "vram"].map(|what| v["last_24h"][q][what].as_f64().unwrap()))
}

fn near(is: [f64; 3], should: [f64; 3]) -> bool {
    is.iter().zip(should).all(|(a, b)| (a - b).abs() <= 0.02 * b.max(0.05))
}

#[test]
fn what_jobs_use_is_set_against_what_sessions_use_without_them() {
    let r = Rig::new();
    let a = session("a");
    let there = [placed(&r, "a"), placed(&r, "b")];
    count(&r, &there);
    let (_, cgroup, pid) = r.running(&a, Request { vram: 4 * GB, ..ask(8) });
    started_there(&r, &there[1].cgroup, 6);
    let gpu = started_there(&r, &there[1].cgroup, 0);
    let (_, others, _) = r.running(&Caller { node: "another".into(), ..session("c") }, ask(8));
    {
        let mut m = r.host.0.lock();
        m.held.extend([(others, 8 * GB), (cgroup.clone(), 6 * GB), (there[1].cgroup.clone(), 6 * GB)]);
        m.vram.extend([(pid, 3 * GB), (gpu, GB)]);
    }
    time(&r, &there, 600, &[&cgroup, &there[1].cgroup]);
    // Ten minutes: a third of a core hour, one GB hour of RAM, half a one of the GPU's.
    let [queued, outside] = shares(&r);
    assert!(near(queued, [1.0 / 3.0, 1.0, 0.5]), "{queued:?}");
    assert!(near(outside, [1.0 / 3.0, 1.0, 1.0 / 6.0]), "{outside:?}");
    let v = r.q.share(7).unwrap();
    assert_eq!(v["counting"], true);
    assert_eq!(v["who"].as_array().unwrap().len(), 1, "who used nothing outside isn't named: {v}");
    assert_eq!((&v["who"][0]["session"], &v["who"][0]["label"]), (&json!("b"), &json!("claude (b)")));
    let days = v["days"].as_array().unwrap();
    assert_eq!((days.len(), &days[0]["outside"]), (1, &v["last_24h"]["outside"]));
}

#[test]
fn only_what_agents_use_is_in_the_share() {
    let r = Rig::new();
    let there = [placed(&r, "a"), placed(&r, "sh"), placed(&r, "own")];
    count(&r, &there);
    // Each holds 6 GB outside, and so does a job of each and one of the user.
    let shell = Caller { label: "shell (sh)".into(), ..session("sh") };
    let jobs = [session("a"), shell, user()].map(|who| r.running(&who, ask(8)).1);
    for p in &there {
        started_there(&r, &p.cgroup, 6);
    }
    r.host.0.lock().held.extend(there.iter().map(|p| p.cgroup.clone()).chain(jobs.clone()).map(|c| (c, 6 * GB)));
    time(&r, &there, 600, &[&jobs[0], &jobs[1], &jobs[2], &there[0].cgroup, &there[1].cgroup, &there[2].cgroup]);
    // Ten minutes of one job and one session.
    let [queued, outside] = shares(&r);
    assert!(near(queued, [1.0 / 3.0, 1.0, 0.0]), "{queued:?}");
    assert!(near(outside, [1.0 / 3.0, 1.0, 0.0]), "{outside:?}");
    let v = r.q.share(7).unwrap();
    let day = &v["days"][0];
    assert_eq!((&day["queued"], &day["outside"]), (&v["last_24h"]["queued"], &v["last_24h"]["outside"]));
    let who: Vec<_> = v["who"].as_array().unwrap().iter().map(|w| &w["label"]).collect();
    assert_eq!(who, ["claude (a)"]);
}

#[test]
fn a_day_with_nothing_but_shells_is_none() {
    let r = Rig::new();
    let there = [placed(&r, "sh")];
    started_there(&r, &there[0].cgroup, 6);
    r.host.0.lock().held.insert(there[0].cgroup.clone(), 6 * GB);
    count(&r, &there);
    time(&r, &there, 600, &[]);
    let v = r.q.share(7).unwrap();
    assert_eq!((&v["counting"], &v["days"], &v["who"]), (&json!(true), &json!([]), &json!([])));
    assert_eq!(shares(&r), [[0.0; 3]; 2]);
    // The hour was counted, and agents used nothing in it.
    let hours = r.q.share_by_hour(0).unwrap()["hours"].clone();
    let none = json!({ "cpu": 0.0, "ram": 0.0, "vram": 0.0 });
    assert!(hours.as_array().unwrap().iter().all(|h| h["outside"] == none && h["queued"] == none), "{hours}");
    assert!(!hours.as_array().unwrap().is_empty());
}

#[test]
fn an_agent_itself_is_no_work() {
    let r = Rig::new();
    let there = [placed(&r, "a")];
    let (own, root) = (there[0].cgroup.clone(), there[0].root);
    r.host.0.lock().held.insert(own.clone(), 2 * GB);
    r.host.0.lock().holds.insert(root, 2 * GB);
    count(&r, &there);
    for s in 1..=60u64 {
        let mut m = r.host.0.lock();
        m.uses.insert(root, ProcUse { started_s: 0, cpu_us: s * 10_000_000 });
        m.cpu_us.insert(own.clone(), s * 10_000_000);
        drop(m);
        r.pass(10_000);
        count(&r, &there);
    }
    assert_eq!(shares(&r), [[0.0; 3]; 2]);

    // Four workers that share 3 GB hold them once, whatever each is said to.
    for _ in 0..4 {
        started_there(&r, &own, 3);
    }
    r.host.0.lock().held.insert(own.clone(), 5 * GB);
    time(&r, &there, 600, &[]);
    let [_, outside] = shares(&r);
    assert!(near(outside, [0.0, 5.0 / 6.0, 0.0]), "{outside:?}");
}

#[test]
fn nothing_is_counted_while_only_the_queue_can_be_measured() {
    let r = Rig::new();
    let (_, cgroup, _) = r.running(&session("a"), ask(8));
    r.host.0.lock().held.insert(cgroup.clone(), 6 * GB);
    // A session there is, but in no cgroup of its own.
    for _ in 0..60 {
        r.pass(10_000);
        r.q.count_outside(1, &[], |_| None, |_| None);
    }
    assert_eq!(shares(&r), [[0.0; 3]; 2]);
    assert_eq!(r.q.share(7).unwrap()["counting"], false);

    // From when it can be. And a time without looks isn't made up.
    let there = [placed(&r, "a")];
    count(&r, &there);
    time(&r, &there, 60, &[]);
    r.pass(30 * MIN);
    count(&r, &there);
    let [queued, _] = shares(&r);
    assert!(near(queued, [0.0, 0.1, 0.0]), "{queued:?}");
}

#[test]
fn a_container_counts_to_the_session_that_started_it() {
    let r = Rig::new();
    let there = [placed(&r, "a")];
    let (_, cgroup, _) = r.running(&session("a"), ask(24));
    docker_run(&r, &cgroup, "docker run --rm --name jobs wine game", "jobs", 6);
    docker_run(&r, &there[0].cgroup, "docker run --rm --name stray wine game", "stray", 12);
    let (by, _) = docker_run(&r, "/elsewhere", "docker run -d --name left wine game", "left", 3);
    let (gone, _) = docker_run(&r, "/elsewhere", "docker run -d --name server db", "server", 40);
    let (nobody, _) = docker_run(&r, "/elsewhere", "docker run -d --name nobody db", "nobody", 40);
    // Of a session of another daemon.
    docker_run(&r, "/s/asm-session-other.scope", "docker run --name others wine game", "others", 40);
    for pid in [by, gone, nobody] {
        r.gone(pid);
    }
    {
        let mut m = r.host.0.lock();
        for c in &mut m.containers {
            match c.name.as_str() {
                "left" => c.folders = vec!["b".into()],
                "server" => (c.folders, c.created_ms) = (vec!["b".into()], clock() - 13 * 60 * MIN),
                _ => {}
            }
        }
    }
    count(&r, &there);
    time(&r, &there, 600, &["/docker/stray"]);
    let [queued, outside] = shares(&r);
    assert!(near(queued, [0.0, 1.0, 0.0]), "{queued:?}");
    assert!(near(outside, [1.0 / 3.0, 2.5, 0.0]), "{outside:?}");
    let who = r.q.share(7).unwrap()["who"].clone();
    assert_eq!((&who[0]["session"], &who[1]["session"]), (&json!("a"), &json!("b")));
    let asked = r.host.0.lock().docker_asked;
    time(&r, &there, 60, &[]);
    assert_eq!(r.host.0.lock().docker_asked, asked, "only of new ones");

    // One that comes and goes between two counts but for a moment counts from
    // when it was made.
    let before = shares(&r)[1][0];
    r.pass(5_000);
    docker_run(&r, &there[0].cgroup, "docker run --rm --name short wine game", "short", 1);
    time(&r, &there, 30, &["/docker/short"]);
    let short = shares(&r)[1][0] - before;
    assert!((short - 60.0 / 3600.0).abs() < 0.004, "{short}");
}

#[test]
fn a_service_counts_to_its_job_and_past_the_queue_to_nobody() {
    let r = Rig::with_comfy(12);
    let a = session("a");
    let comfy = |r: &Rig, seconds: i64| {
        for s in 1..=seconds {
            *r.host.0.lock().cpu_us.entry("/comfy".into()).or_default() += 2_000_000;
            r.look(1000);
            if s % 10 == 0 {
                count(r, &[]);
            }
        }
    };
    // It stands ready: nobody's.
    count(&r, &[]);
    comfy(&r, 60);
    assert_eq!(shares(&r), [[0.0; 3]; 2]);

    let id = ("past".to_string(), "someone".to_string());
    r.comfy(|c| c.running.push(id));
    comfy(&r, 600);
    r.comfy(|c| c.running.clear());
    r.look(1000);
    let [queued, outside] = shares(&r);
    assert_eq!(queued, [0.0; 3]);
    assert!((outside[1] - 1.9).abs() < 0.12, "{outside:?}");
    let who = r.q.share(7).unwrap()["who"][0].clone();
    assert_eq!((&who["session"], &who["service"]), (&Value::Null, &json!("comfyui")));

    let (n, cgroup, pid) = r.running(&a, render(1));
    let j = Runs { n, cgroup, pid };
    r.sends(&a, &j);
    comfy(&r, 600);
    let [queued, _] = shares(&r);
    assert!((queued[0] - 1.0 / 3.0).abs() < 0.03 && (queued[1] - 2.0).abs() < 0.1, "{queued:?}");
}

#[test]
fn a_service_is_looked_at_for_the_count_when_no_job_needs_it() {
    let r = Rig::with_comfy(12);
    let there = [placed(&r, "a")];
    let idle = |r: &Rig, seconds: i64| {
        for s in 1..=seconds {
            CLOCK.with(|c| c.set(c.get() + 1000));
            r.q.look_at_services(false);
            r.q.tick();
            if s % 10 == 0 {
                count(r, &there);
            }
        }
    };
    count(&r, &there);
    idle(&r, 60);
    r.comfy(|c| c.running.push(("past".into(), "someone".into())));
    idle(&r, 600);
    let used = shares(&r)[1][1];
    // All but the first half minute, in which it isn't known yet.
    assert!((used - 1.9).abs() < 0.12, "{used}");
    // And it is seen to be over, not taken for going on.
    r.comfy(|c| c.running.clear());
    idle(&r, 600);
    assert!(shares(&r)[1][1] - used < 0.1);
}

#[test]
fn the_shares_outlive_the_daemon_and_are_kept_by_day() {
    let mut r = Rig::new();
    let there = [placed(&r, "a")];
    let own = there[0].cgroup.clone();
    started_there(&r, &own, 6);
    r.host.0.lock().held.insert(own, 6 * GB);
    count(&r, &there);
    time(&r, &there, 600, &[]);
    r.restart();
    count(&r, &there);
    CLOCK.with(|c| c.set(c.get() + 48 * 60 * MIN));
    count(&r, &there);
    time(&r, &there, 300, &[]);
    let v = r.q.share(7).unwrap();
    let days: Vec<f64> = v["days"].as_array().unwrap().iter().map(|d| d["outside"]["ram"].as_f64().unwrap()).collect();
    assert!(days.len() == 2 && (days[0] - 1.0).abs() < 0.12 && (days[1] - 0.5).abs() < 0.02, "{days:?}");
    assert_eq!(shares(&r)[1][1], days[1], "the first day is over");
    assert_eq!(r.q.share(1).unwrap()["days"].as_array().unwrap().len(), 1);

    // By the hour, those that were counted alone.
    let hour = 60 * MIN;
    let by_hour = |since: i64| r.q.share_by_hour(since).unwrap();
    let v = by_hour(clock() - 72 * hour);
    let hours = v["hours"].as_array().unwrap();
    let ram: f64 = hours.iter().map(|h| h["outside"]["ram"].as_f64().unwrap()).sum();
    assert!(hours.len() <= 4 && (ram - days[0] - days[1]).abs() < 0.01, "{v}");
    assert_eq!((v["first"].as_i64(), hours[0]["at"].as_i64().unwrap() % hour), (hours[0]["at"].as_i64(), 0));
    let late = by_hour(clock() - hour);
    assert!(late["hours"].as_array().unwrap().iter().all(|h| h["at"].as_i64().unwrap() > clock() - 2 * hour), "{late}");
    assert_eq!(late["first"], v["first"]);

    CLOCK.with(|c| c.set(c.get() + 91 * 24 * 60 * MIN));
    count(&r, &there);
    time(&r, &there, 120, &[]);
    assert_eq!(r.q.share(90).unwrap()["days"].as_array().unwrap().len(), 1, "what is older than 90 days is forgotten");
}
