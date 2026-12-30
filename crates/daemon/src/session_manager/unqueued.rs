//! Telling an agent that its session runs heavy work outside the job queue
//! (docs/job-queue.md → Unqueued work).
//!
//! The queue sees such work only as memory that is gone. It can't know how far
//! the work still grows, so it starts jobs on top of it, and when memory runs
//! out the kernel kills whatever it picks. Every [`LOOK_EVERY_MS`] this adds up
//! what each session's processes hold outside the queue. Past the limit, the
//! agent is told, under the rule for every job prompt: it is idle and nobody
//! types into it (`job_prompt.rs`).
//!
//! **It ends by itself.** Between two lines the user submits, an agent is told
//! again only of at least twice what it was told of last. However it reacts,
//! that is a handful of turns.
//!
//! This is in memory. After a daemon restart, work that still runs is reported
//! once more.

use super::*;
use crate::jobs::{size, JobQueue};

/// Every second tick of the coordinator, 10 s. A tick can come a few ms early.
const LOOK_EVERY_MS: i64 = 9_500;
/// What holds less isn't placed. A session's many small tools stay far below
/// any limit worth setting.
const SMALL: u64 = 16 << 20;
/// Processes a prompt names.
const NAMED: usize = 3;

#[derive(Debug, Clone, PartialEq)]
struct Proc {
    pid: u32,
    parent: u32,
    name: String,
    /// Memory the kernel can't just drop. What processes share counts in each.
    held: u64,
    /// It stands for a whole container, whose first process this is.
    container: bool,
}

#[derive(Default)]
pub(super) struct Unqueued {
    looked_at: i64,
    sessions: HashMap<String, Watched>,
}

/// One session, across looks.
#[derive(Debug, Default)]
struct Watched {
    /// Looks in a row that found it over the limit.
    over: u32,
    /// The most it held that it wasn't told of yet, and what held it.
    peak: u64,
    what: String,
    /// The plain sum when `peak` was last read exactly.
    read_at: u64,
    /// The processes of the last look.
    pids: HashSet<u32>,
    /// What it was last told of, and when.
    told: u64,
    told_at: i64,
    /// The processes it was told of, until that work is over.
    told_pids: HashSet<u32>,
}

impl Watched {
    /// `user_at`: when the user last submitted a line. `exact` reads what
    /// `procs` hold without counting shared memory twice, which takes most of a
    /// second for 30 GB: so only once it could be due, and then at a new high.
    fn look(&mut self, procs: &[Proc], limit: u64, user_at: i64, exact: impl FnOnce() -> (u64, String)) {
        let sum: u64 = procs.iter().map(|p| p.held).sum();
        let left: u64 = procs.iter().filter(|p| self.told_pids.contains(&p.pid)).map(|p| p.held).sum();
        self.pids = procs.iter().map(|p| p.pid).collect();
        // Other work can follow without a pause that a look would find, so what
        // it was told of is over when those processes are.
        let told_is_over = !self.told_pids.is_empty() && left < limit;
        if told_is_over {
            self.told_pids.clear();
        }
        if told_is_over || sum < limit {
            // What it knows of isn't owed again later.
            if !self.owed(limit) {
                self.peak = 0;
            }
            (self.over, self.read_at) = (0, 0);
        }
        if self.told_pids.is_empty() && user_at > self.told_at {
            self.told = 0;
        }
        if sum < limit {
            return;
        }
        self.over += 1;
        // Not at the first look: a short peak isn't worth a turn.
        let due = self.due(limit);
        let new_high = self.read_at < due || sum >= self.read_at.saturating_add(self.read_at / 4);
        if self.over >= 2 && sum >= due && new_high {
            self.read_at = sum;
            let (held, what) = exact();
            if held > self.peak {
                (self.peak, self.what) = (held, what);
            }
        }
    }

    /// How much it must hold to be told.
    fn due(&self, limit: u64) -> u64 {
        limit.max(self.told.saturating_mul(2))
    }

    fn owed(&self, limit: u64) -> bool {
        self.peak >= self.due(limit)
    }

    fn tell(&mut self, now: i64) {
        (self.told, self.told_at) = (self.peak, now);
        (self.peak, self.told_pids) = (0, std::mem::take(&mut self.pids));
    }

    fn text(&self, job: &str) -> String {
        let (held, what) = (size(self.peak), &self.what);
        let why = "The queue can't plan for work it doesn't know of, and when memory runs out, processes \
                   are killed: yours or another session's.";
        let next = SessionManager::queues_by_itself(job);
        if self.over > 0 {
            format!(
                "[ASM] This session's processes hold {held} of RAM outside the job queue: {what}. {why} If \
                 little is lost by it, stop that work and start it again through `{job} run --ram <peak> -- \
                 <command>`. Otherwise let it finish. Run later work of this size through the queue. {next}"
            )
        } else {
            format!(
                "[ASM] This session's processes held {held} of RAM outside the job queue: {what}. That is \
                 over, and nothing has to be stopped now. {why} Run later work of this size through `{job} \
                 run --ram <peak> -- <command>`. {next}"
            )
        }
    }
}

impl SessionManager {
    /// Look at what sessions hold outside the queue, and tell the agents that
    /// are due and free. Blocking.
    pub(super) fn unqueued_tick(&self, now: i64, jobs: &JobQueue, job: &str) {
        let limit = jobs.unqueued_limit();
        let mut state = self.unqueued.lock();
        if limit == 0 {
            return;
        }
        if now - state.looked_at >= LOOK_EVERY_MS {
            state.looked_at = now;
            self.look_at_unqueued(&mut state, jobs, limit);
        }
        for (id, w) in state.sessions.iter_mut().filter(|(_, w)| w.owed(limit)) {
            let Some(handle) = self.free_for_a_prompt(id, now) else {
                continue;
            };
            let text = w.text(job);
            tracing::info!(session = %id, "told of {} outside the job queue: {}", size(w.peak), w.what);
            // First, so that nothing makes it due twice.
            w.tell(now);
            self.type_job_prompt(id, handle.as_ref(), &text);
        }
    }

    fn look_at_unqueued(&self, state: &mut Unqueued, jobs: &JobQueue, limit: u64) {
        let roots = self.session_roots();
        // A copilot only reads and reviews.
        let told: HashSet<&String> = roots
            .values()
            .filter(|id| {
                self.jobs_can_reach(id).unwrap_or(false)
                    && self.db.copilot_seat(id).is_ok_and(|seat| seat.is_none())
            })
            .collect();
        state.sessions.retain(|id, _| told.contains(id));
        if told.is_empty() {
            return;
        }
        let mut held = outside_the_queue(&roots, &processes(), cgroup_of, session_named_by);
        for c in jobs.loose_containers(|folders| self.id_by_folders(folders)) {
            let name = format!("container {}", c.name);
            held.entry(c.session).or_default().push(Proc { pid: c.pid, parent: 0, name, held: c.held, container: true });
        }
        for id in told {
            let procs = held.remove(id).unwrap_or_default();
            let user_at = self
                .interactions
                .lock()
                .get(id)
                .map_or(0, |sig| sig.user_turn_ms.load(Ordering::Relaxed));
            let watched = state.sessions.entry(id.clone()).or_default();
            watched.look(&procs, limit, user_at, || exactly(&procs, unshared));
        }
    }
}

/// The larger processes of each session, without those the queue counts itself:
/// a job's, and a service's. A session's own unit doesn't make it a service.
fn outside_the_queue(
    roots: &HashMap<u32, String>,
    all: &HashMap<u32, Proc>,
    cgroup_of: impl Fn(u32) -> String,
    named_by: impl Fn(&Proc) -> Option<String>,
) -> HashMap<String, Vec<Proc>> {
    let own: HashMap<&String, String> = roots.iter().map(|(pid, id)| (id, cgroup_of(*pid))).collect();
    let mut held: HashMap<String, Vec<Proc>> = HashMap::new();
    for p in all.values().filter(|p| p.held >= SMALL) {
        let parent = |pid| all.get(&pid).map(|p| p.parent);
        let Some(id) = agent_claim::session_of(p.pid, roots, parent).cloned().or_else(|| named_by(p)) else {
            continue;
        };
        let Some(own) = own.get(&id) else { continue };
        let cgroup = cgroup_of(p.pid);
        if !in_a_job(&cgroup) && (cgroup == *own || !in_a_service(&cgroup)) && !in_a_container(&cgroup) {
            held.entry(id).or_default().push(p.clone());
        }
    }
    held
}

fn in_a_job(cgroup: &str) -> bool {
    cgroup.split('/').any(|part| part.starts_with("asm-job-"))
}

/// Docker's. Those are counted whole.
fn in_a_container(cgroup: &str) -> bool {
    cgroup.starts_with("/docker/") || cgroup.starts_with("/system.slice/docker-")
}

fn in_a_service(cgroup: &str) -> bool {
    cgroup.split('/').any(|part| part.ends_with(".service") && !part.starts_with("user@"))
}

/// What `procs` hold together, and the largest of them by name.
fn exactly(procs: &[Proc], unshared: impl Fn(u32) -> Option<u64>) -> (u64, String) {
    let mut procs = procs.to_vec();
    for p in procs.iter_mut().filter(|p| !p.container) {
        p.held = unshared(p.pid).unwrap_or(p.held);
    }
    procs.sort_by_key(|p| (std::cmp::Reverse(p.held), p.pid));
    let mut what: Vec<String> = procs
        .iter()
        .take(NAMED)
        .map(|p| format!("{} (pid {}) {}", p.name, p.pid, size(p.held)))
        .collect();
    if procs.len() > NAMED {
        what.push(format!("and {} more", procs.len() - NAMED));
    }
    (procs.iter().map(|p| p.held).sum(), what.join(", "))
}

/// Every process there is. None where there is no `/proc`.
pub(super) fn pids() -> Vec<u32> {
    let entries = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    entries.filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
}

fn processes() -> HashMap<u32, Proc> {
    pids()
        .into_iter()
        .filter_map(|pid| {
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            Some((pid, parse_status(pid, &status)?))
        })
        .collect()
}

/// A `/proc/<pid>/status`. A kernel thread has no memory in it.
fn parse_status(pid: u32, text: &str) -> Option<Proc> {
    let get = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':')).map(str::trim);
    Some(Proc {
        pid,
        parent: get("PPid")?.parse().ok()?,
        name: get("Name")?.to_string(),
        held: get("RssAnon").map_or(0, kilobytes) + get("RssShmem").map_or(0, kilobytes),
        container: false,
    })
}

/// What a process holds, with its part of what it shares.
fn unshared(pid: u32) -> Option<u64> {
    parse_rollup(&std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?)
}

fn parse_rollup(text: &str) -> Option<u64> {
    let get = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)).map(kilobytes);
    Some(get("Pss_Anon:")? + get("Pss_Shmem:")?)
}

/// The bytes in `  1234 kB`.
fn kilobytes(field: &str) -> u64 {
    let number = field.split_whitespace().next();
    number.and_then(|n| n.parse::<u64>().ok()).unwrap_or(0) * 1024
}

fn cgroup_of(pid: u32) -> String {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
    text.lines().find_map(|l| l.strip_prefix("0::")).unwrap_or_default().to_string()
}

/// For a process whose parents are gone.
fn session_named_by(p: &Proc) -> Option<String> {
    agent_claim::session_in_environment_of(p.pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;
    const LIMIT: u64 = 5 * GB;

    fn work(pid: u32, held: u64) -> Proc {
        Proc { pid, parent: 1, name: "work".into(), held, container: false }
    }

    /// Looks that each find the agent, and a process `pid` with `held`.
    fn look_at(w: &mut Watched, pid: u32, held: &[u64], user_at: i64) {
        for &h in held {
            let procs = [work(1, GB / 2), work(pid, h)];
            w.look(&procs, LIMIT, user_at, || (h, format!("p {}", h / GB)));
        }
    }

    fn look(w: &mut Watched, held: &[u64], user_at: i64) {
        look_at(w, 2, held, user_at);
    }

    #[test]
    fn heavy_work_is_reported_once_it_lasts() {
        let mut w = Watched::default();
        look(&mut w, &[GB, 9 * GB], 0);
        assert!(!w.owed(LIMIT), "one look may be a short peak");
        look(&mut w, &[GB, 6 * GB, 6 * GB], 0);
        assert!(w.owed(LIMIT));
        assert!(w.text("asm job").contains("processes hold 6 GB of RAM outside the job queue: p 6."));

        // It ends before the agent is free: it is told, and that it is over.
        look(&mut w, &[GB], 0);
        assert!(w.owed(LIMIT));
        let text = w.text("asm job");
        assert!(text.contains("held 6 GB") && text.contains("nothing has to be stopped now") && text.contains("`asm job run"), "{text}");
        w.tell(100);
        look(&mut w, &[GB, 6 * GB, 6 * GB, GB], 0);
        assert!(!w.owed(LIMIT), "the same again, and the user wasn't here");
    }

    #[test]
    fn only_twice_as_much_or_the_user_brings_it_up_again() {
        let mut w = Watched::default();
        look(&mut w, &[6 * GB, 6 * GB], 0);
        w.tell(100);
        look(&mut w, &[6 * GB, 11 * GB], 0);
        assert!(!w.owed(LIMIT));
        look(&mut w, &[13 * GB], 0);
        assert!(w.owed(LIMIT), "twice as much");
        w.tell(200);

        // The user goes on while it runs: they were told already.
        look(&mut w, &[13 * GB, 13 * GB], 300);
        assert!(!w.owed(LIMIT));
        // It ends, and other work starts.
        look(&mut w, &[GB], 300);
        assert!(!w.owed(LIMIT), "what is over was told");
        look(&mut w, &[6 * GB, 6 * GB], 300);
        assert!(w.owed(LIMIT));
    }

    #[test]
    fn other_work_right_after_is_news_once_the_user_was_there() {
        let mut w = Watched::default();
        look_at(&mut w, 2, &[6 * GB, 6 * GB], 0);
        w.tell(100);
        // No look finds the session with little.
        look_at(&mut w, 3, &[6 * GB, 6 * GB, 6 * GB], 0);
        assert!(!w.owed(LIMIT), "the user wasn't there");
        look_at(&mut w, 3, &[6 * GB], 200);
        assert!(w.owed(LIMIT));
        w.tell(300);
        look_at(&mut w, 3, &[6 * GB, 6 * GB, 6 * GB], 400);
        assert!(!w.owed(LIMIT), "it was told of this one");
    }

    /// Whatever an agent does by itself, it isn't told for ever.
    #[test]
    fn without_the_user_the_prompts_run_out() {
        let mut w = Watched::default();
        let mut told = 0;
        for i in 0..10_000u64 {
            look(&mut w, &[i * 7919 % 93 * GB], 0);
            if w.owed(LIMIT) {
                told += 1;
                w.tell(i as i64);
            }
        }
        assert!((1..=5).contains(&told), "{told}");
    }

    #[test]
    fn memory_is_read_exactly_only_at_a_new_high() {
        let mut w = Watched::default();
        let mut reads = 0;
        for sum in [6, 6, 6, 7, 7, 8, 8, 8] {
            // Workers that share most of it.
            w.look(&[work(1, sum * GB)], LIMIT, 0, || {
                reads += 1;
                (2 * GB, "workers".into())
            });
        }
        assert_eq!(reads, 2, "at 6 GB and at 8 GB");
        assert!(!w.owed(LIMIT), "2 GB, however often it is shared");
    }

    #[test]
    fn what_counts_is_a_sessions_own_and_outside_the_queue() {
        let p = |pid, parent, held| (pid, Proc { pid, parent, name: format!("p{pid}"), held, container: false });
        let all: HashMap<u32, Proc> = [
            p(10, 1, 0),       // the holder
            p(20, 10, GB),     // session a
            p(30, 20, 2 * GB), // its build
            p(31, 20, 3 * GB), // its job
            p(32, 20, 1 << 20),
            p(40, 1, 4 * GB), // detached from it
            p(41, 1, 5 * GB), // a service it started
            p(50, 1, 6 * GB), // nobody's
            p(21, 10, GB),    // session b
        ]
        .into();
        let roots: HashMap<u32, String> = [(20, "a".to_string()), (21, "b".to_string())].into();
        let seen = |login: &str| {
            let cgroup = |pid| match pid {
                31 => "/user@1000.service/asm-jobs.slice/asm-job-1.scope".to_string(),
                41 => "/user@1000.service/app.slice/comfyui.service".to_string(),
                _ => login.to_string(),
            };
            let named = |p: &Proc| (p.pid == 40 || p.pid == 41).then(|| "a".to_string());
            let mut held = outside_the_queue(&roots, &all, cgroup, named);
            let mut a: Vec<u32> = held.remove("a").unwrap().iter().map(|p| p.pid).collect();
            a.sort_unstable();
            (a, held.remove("b").unwrap().len(), held.len())
        };
        assert_eq!(seen("/session-3.scope"), (vec![20, 30, 40], 1, 0));
        // Where ASM itself runs as a service, its sessions are in there too.
        assert_eq!(seen("/user@1000.service/app.slice/asm.service"), (vec![20, 30, 40], 1, 0));
    }

    #[test]
    fn the_largest_are_named() {
        let p = |pid, held| Proc { pid, parent: 1, name: "blender".into(), held, container: false };
        let (sum, what) = exactly(&[p(1, GB), p(2, 3 * GB), p(3, 9 * GB), p(4, GB)], |pid| (pid == 3).then_some(2 * GB));
        assert_eq!(sum, 7 * GB);
        assert_eq!(what, "blender (pid 2) 3 GB, blender (pid 3) 2 GB, blender (pid 1) 1 GB, and 1 more");

        // A container is what all in it hold, not what its first process does.
        let c = Proc { name: "container box".into(), container: true, ..p(5, 6 * GB) };
        assert_eq!(exactly(&[c], |_| Some(GB)), (6 * GB, "container box (pid 5) 6 GB".into()));
    }

    #[test]
    fn proc_files_are_read() {
        let status = "Name:\tMain Thread (x)\nUmask:\t0022\nPPid:\t77\nVmRSS:\t  900 kB\nRssAnon:\t     500 kB\nRssFile:\t 300 kB\nRssShmem:\t     100 kB\n";
        let p = parse_status(5, status).unwrap();
        assert_eq!((p.parent, p.name.as_str(), p.held), (77, "Main Thread (x)", 600 * 1024));
        assert_eq!(parse_status(2, "Name:\tkthreadd\nPPid:\t0\n").unwrap().held, 0);
        let rollup = "00400000-7fff [rollup]\nRss: 900 kB\nPss: 500 kB\nPss_Anon:   300 kB\nPss_File: 150 kB\nPss_Shmem:  50 kB\n";
        assert_eq!(parse_rollup(rollup), Some(350 * 1024));
        #[cfg(target_os = "linux")]
        {
            let me = std::process::id();
            assert!(processes()[&me].held > 0 && unshared(me).unwrap() > 0 && !cgroup_of(me).is_empty());
        }
    }
}
