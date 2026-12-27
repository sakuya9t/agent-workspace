//! The queue against a made-up machine and clock.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

use super::super::host::ProcInfo;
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
    manager: Manager,
    oom: bool,
    terminated: Vec<u32>,
    killed: Vec<String>,
    ceilings: Vec<u64>,
    /// Units whose failed state was cleared away.
    cleared: Vec<String>,
    dropped: Vec<String>,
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
            free: 12 * GB,
        }]
    }
    fn gpu_use(&self) -> Vec<GpuUse> {
        Vec::new()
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
            oom_kills: 0,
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
    fn terminate(&self, pids: &[u32]) {
        self.0.lock().terminated.extend(pids);
    }
    fn kill_group(&self, cgroup: &str) {
        let mut m = self.0.lock();
        m.killed.push(cgroup.into());
        m.procs.retain(|_, c| c != cgroup);
    }
    fn set_ceiling(&self, _unit: &str, bytes: u64) -> Result<()> {
        self.0.lock().ceilings.push(bytes);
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
        may_own: true,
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
        detach: false,
    }
}

fn refused<T>(r: Answer<T>) -> String {
    match r {
        Err(JobError::Refused(s) | JobError::Conflict(s)) => s,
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

    r.q.exited(&a, n, Exit::Code(0)).unwrap();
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
    r.q.exited(&a, n, Exit::Code(3)).unwrap();
    r.gone(pid);
    r.pass(1000);
    assert!(r.q.to_type().is_empty(), "processes may take a moment to go");
    r.pass(5000);
    let texts = r.typed_texts();
    assert!(texts[0].contains("has exited with 3") && texts[0].contains(&format!("{left} `server`")), "{}", texts[0]);
    assert_eq!(r.q.list().unwrap()["host"]["ram_owed"], 22 * GB);

    // Clearing up: the job ends as its command did.
    r.q.cancel(&a, n, false).unwrap();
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
    assert_eq!(r.host.0.lock().ceilings, [max]);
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
        r.q.exited(&a, n, Exit::Code(0)).unwrap();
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
    r.q.exited(&a, n, Exit::Code(0)).unwrap();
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
    r.q.cancel(&a, n, false).unwrap();
    r.q.cancel(&a, n, false).unwrap();
    assert_eq!(r.host.0.lock().terminated, [pid], "the command, once");
    r.gone(pid);
    r.pass(1000);
    assert_eq!(r.host.0.lock().terminated, [pid, worker], "then what it leaves");
    r.pass(10_000);
    assert_eq!(r.host.0.lock().killed.len(), 1);
    r.pass(1000);
    assert_eq!(r.state(n), "cancelled");
    assert!(matches!(r.q.cancel(&a, n, false), Err(JobError::Conflict(_))));

    let (m, _, _) = r.running(&a, ask(1));
    r.q.cancel(&a, m, true).unwrap();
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
    r.q.exited(&a, done, Exit::Code(0)).unwrap();
    r.gone(pid);
    let (stopped, _, _) = r.running(&a, ask(1));
    r.q.cancel(&a, stopped, true).unwrap();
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
    r.q.cancel(&a, n, false).unwrap();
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
    assert!(matches!(r.q.cancel(&b, n, false), Err(JobError::NotYours(_))));
    assert!(matches!(r.q.keep(&b, n, None, None, None), Err(JobError::NotYours(_))));
    assert!(matches!(r.q.follow(&b, n, 0), Err(JobError::NotYours(_))));
    assert!(matches!(r.q.cancel(&b, 99, false), Err(JobError::NoSuchJob(99))));
    r.q.cancel(&user(), n, false).unwrap();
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
    r.q.exited(&a, jobs[0].0, Exit::Signal(9)).unwrap();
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
    r.q.exited(&a, ok, Exit::Code(0)).unwrap();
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
    r.q.exited(&a, n, Exit::Signal(9)).unwrap();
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
fn a_scope_that_could_not_be_made_fails_the_job_or_puts_it_back() {
    let r = Rig::new();
    let a = session("a");
    let n = r.submit(&a, ask(1));
    r.q.tick();
    r.host.0.lock().manager.up = false;
    r.q.exited(&a, n, Exit::Code(1)).unwrap();
    assert_eq!(r.state(n), "queued", "the manager is down: it keeps its place");
    r.host.0.lock().manager.up = true;
    r.pass(1000);
    assert_eq!(r.state(n), "starting");
    r.q.exited(&a, n, Exit::Code(1)).unwrap();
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
    r.q.exited(&a, n, Exit::Code(0)).unwrap();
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
    r.q.cancel(&user(), big, true).unwrap();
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
    let seen = || r.q.summary().unwrap();
    assert_eq!(seen(), Summary { running: 0, waiting: 0, needs: 0 });
    r.host.0.lock().free = 10 * GB;
    let n = r.submit(&a, ask(20));
    r.pass(1000);
    assert_eq!(seen(), Summary { running: 0, waiting: 1, needs: 0 }, "it may clear up by itself");
    let watch = r.q.watch();
    r.pass(OUTSIDE_MS);
    assert!(watch.has_changed().unwrap());
    assert_eq!(r.q.list().unwrap()["needs"], json!([{ "kind": "outside", "num": n }]));

    r.host.0.lock().free = 60 * GB;
    r.pass(1000);
    assert_eq!(seen(), Summary { running: 1, waiting: 0, needs: 0 });
    r.host.0.lock().manager.up = false;
    r.submit(&a, ask(1));
    r.pass(3000);
    assert_eq!(r.q.list().unwrap()["needs"][0], json!({ "kind": "manager" }));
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
        may_own: false,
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
        may_own: false,
    };
    let host = Box::new(r.host.clone());
    let q = Arc::new(JobQueue::new(Ok(host), Some(paths), Settings::default(), "dev".into()));
    q.start("http://127.0.0.1:1");
    q.tick();
    let pid = r.pid("/session");
    assert!(matches!(q.list(), Err(JobError::Off(why)) if why.contains("no ASM daemon keeps")));
    assert!(matches!(q.fit(&ask(1)), Err(JobError::Off(_))));
    assert!(matches!(q.submit(&user(), ask(1), pid), Err(JobError::Off(_))));
    assert!(!r.dir.join("free.owner").exists() && !r.dir.join("free.sqlite3").exists());
}

#[test]
fn a_process_is_told_by_its_job_or_its_service() {
    let r = Rig::new();
    let (n, _, pid) = r.running(&session("a"), ask(1));
    let (job, _) = r.q.who(pid).unwrap();
    assert_eq!(job.unwrap()["num"], n);
    let svc = r.pid("/user.slice/user@1000.service/app.slice/voice.service");
    assert_eq!(r.q.who(svc).unwrap().1.as_deref(), Some("voice.service"));
    let loose = r.pid("/user.slice/user@1000.service/init.scope");
    let (job, unit) = r.q.who(loose).unwrap();
    assert!(job.is_none() && unit.is_none());
}
