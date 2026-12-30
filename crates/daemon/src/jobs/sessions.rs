//! Limits for what sessions do outside the queue (docs/job-queue.md →
//! Unqueued work, and limits per session).
//!
//! The queue plans for its jobs. A session that starts heavy work past it takes
//! memory nobody counted on, and when the machine runs out the kernel kills
//! whatever is largest, which was ComfyUI with someone else's render. So each
//! session gets a scope of its own in the user's systemd manager, with a limit,
//! and the slice they are all in gets one too. Whatever is killed at either
//! limit is a session's.
//!
//! **Processes are moved, not started there.** That needs nothing of the holder,
//! so it also works for sessions that already run. What a process starts later
//! is born in the scope. Memory a process had before stays with its old cgroup:
//! a session that was moved is counted from then on.
//!
//! **The agent goes last.** At a limit the kernel kills the largest process. When
//! that limit was reached by many small ones, the largest is the agent, and the
//! session would end. So in a session that is halfway to its limit, what was
//! started after the agent is marked to be killed first.
//!
//! Jobs aren't affected: `job run` makes a scope outside the session's.

use std::collections::{HashMap, HashSet};

use anyhow::Result;

/// The slice of the host's sessions.
pub const SLICE: &str = "asm-sessions.slice";
const GB: u64 = 1 << 30;
/// How much all sessions together may still grow when the limit over them comes
/// down on what they hold. At a limit equal to that, the next page any of them
/// needs would kill one.
const SLACK: u64 = GB;
/// The limit over all of them follows the machine in steps of this size.
const STEP: u64 = 256 << 20;
/// Before another try for a session that couldn't be placed.
const AGAIN_MS: i64 = 60_000;
/// Before looking again for the process of a session that has none.
const ABSENT_MS: i64 = 10_000;
/// Looks for processes that were born elsewhere while the others were moved.
/// One that can't be moved doesn't go on for ever.
const MOVES: u32 = 5;
/// What an agent starts within this many seconds is part of it: its real program
/// under a wrapper, and its tools' servers. The rest is work.
pub(super) const AGENT_STARTS: u64 = 30;
/// The `oom_score_adj` of what is killed first: at a limit it counts like half
/// that limit on top of the size of the process.
pub const KILL_FIRST: &str = "500";

/// What sessions may hold now.
#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    pub slice: String,
    /// The limit of one session. `None`: it has none.
    pub one: Option<u64>,
    /// What all of them may hold together whatever the queue has promised.
    pub all: Option<u64>,
    /// Free RAM that is neither promised to a job nor kept back.
    pub spare: u64,
    /// Whether sessions may be moved: the user's systemd manager outlives a
    /// shortage of memory. What is in a scope of its goes with it.
    pub may_move: bool,
}

impl Rules {
    fn wanted(&self) -> bool {
        self.may_move && (self.one.is_some() || self.all.is_some())
    }
}

/// The limits for a host with `total` RAM, from what the settings say (0: none).
pub fn limits(total: u64, one: Option<u64>, all: Option<u64>) -> (Option<u64>, Option<u64>) {
    let or = |asked: Option<u64>, default: u64| Some(asked.unwrap_or(default)).filter(|&n| n > 0);
    (or(one, (12 * GB).min(total / 2)), or(all, total / 3))
}

/// One live session.
#[derive(Debug, Clone, PartialEq)]
pub struct Live {
    pub id: String,
    pub root: u32,
    /// The cgroup it was started in, its holder's.
    pub home: String,
}

/// Processes the kernel killed for want of memory.
#[derive(Debug, Clone, PartialEq)]
pub struct Killed {
    pub session: String,
    pub count: u64,
    pub at: Limit,
    /// The session ended with them. When several ended since the last look,
    /// `session` names them all.
    pub ended: bool,
}

/// What was reached.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Limit {
    Session,
    AllSessions,
    /// Of the containers that one session started.
    Containers,
    /// Not a limit: there was no memory left.
    Machine,
}

/// What is done to cgroups, so the rules are tested without any.
pub trait Cgroups: Send + Sync {
    /// The cgroup of a process, like `/user.slice/…/x.scope`.
    fn of(&self, pid: u32) -> Option<String>;
    /// Move a process into a new scope. Returns once it is in there.
    fn make(&self, unit: &str, slice: &str, pid: u32, max: Option<u64>) -> Result<()>;
    /// Move processes into a scope there is. All or none.
    fn join(&self, unit: &str, pids: &[u32]) -> Result<()>;
    /// RAM the kernel can't take back.
    fn held(&self, cgroup: &str) -> Option<u64>;
    /// `None`: it can't be read. `Some(None)`: no limit.
    fn max(&self, cgroup: &str) -> Option<Option<u64>>;
    /// Of a scope, for good.
    fn set_max(&self, unit: &str, max: Option<u64>) -> Result<()>;
    /// Of a slice, until the next time.
    fn set_slice_max(&self, cgroup: &str, max: Option<u64>) -> Result<()>;
    /// How often a limit was reached, and how many processes were killed.
    /// `own`: not counting the limits of cgroups below it.
    fn events(&self, cgroup: &str, own: bool) -> Option<(u64, u64)>;
    fn pids(&self, cgroup: &str) -> Vec<u32>;
    /// When a process started, in seconds since the machine did.
    fn started(&self, pid: u32) -> Option<u64>;
    /// Have the kernel take this process before others of a similar size.
    fn kill_first(&self, pid: u32);
}

#[derive(Default)]
pub struct Sessions {
    placed: HashMap<String, Placed>,
    /// When to try again for those that couldn't be.
    again: HashMap<String, i64>,
    slice_hits: u64,
    /// How often limits were reached and how much was killed in the whole slice,
    /// as far as it was looked at. `None` before the first look.
    seen: Option<(u64, u64)>,
    said: String,
}

struct Placed {
    root: u32,
    home: String,
    cgroup: String,
    /// Looks left for processes that aren't in it yet.
    moves: u32,
    hits: u64,
    kills: u64,
}

pub fn unit(session: &str) -> String {
    format!("asm-session-{session}")
}

/// The session whose scope a cgroup is, or is in.
pub fn session_in(cgroup: &str) -> Option<&str> {
    cgroup.split('/').find_map(|p| p.strip_prefix("asm-session-")?.strip_suffix(".scope"))
}

impl Sessions {
    /// Whether `ids` are all in their place, so that `look` needs neither their
    /// processes nor `protected`.
    pub fn settled(&self, now: i64, ids: &HashSet<String>, cg: &dyn Cgroups) -> bool {
        ids.iter().all(|id| match self.placed.get(id) {
            // Another process under the same id: it was launched again.
            Some(p) => p.moves == 0 && cg.of(p.root).as_ref() == Some(&p.cgroup),
            None => self.again.get(id).is_some_and(|&at| now < at),
        })
    }

    /// Put the sessions in `live` that aren't yet into scopes of their own.
    /// `ids`: every session there is. `procs`: every process by session.
    pub fn place(
        &mut self,
        now: i64,
        rules: &Rules,
        ids: &HashSet<String>,
        live: &[Live],
        cg: &dyn Cgroups,
        procs: impl Fn() -> HashMap<String, Vec<u32>>,
    ) {
        self.placed.retain(|id, p| ids.contains(id) && cg.of(p.root).as_ref() == Some(&p.cgroup));
        self.again.retain(|id, _| ids.contains(id));
        for id in ids {
            if self.placed.contains_key(id) || self.again.get(id).is_some_and(|&at| now < at) {
                continue;
            }
            let Some(s) = live.iter().find(|s| s.id == *id) else {
                self.again.insert(id.clone(), now + ABSENT_MS);
                continue;
            };
            // One from before a restart of the daemon is there already.
            if cg.of(s.root).as_deref().and_then(session_in) != Some(id) {
                if !rules.wanted() {
                    self.again.insert(id.clone(), now + AGAIN_MS);
                    continue;
                }
                let unit = unit(id);
                // Something it left when it ran before keeps the scope.
                let made = cg.make(&unit, &rules.slice, s.root, rules.one).or_else(|e| cg.join(&unit, &[s.root]).map_err(|_| e));
                if let Err(e) = made {
                    self.again.insert(id.clone(), now + AGAIN_MS);
                    let said = format!("{e:#}");
                    if self.said != said {
                        tracing::warn!(session = %id, "it stays without a limit of its own: {said}");
                        self.said = said;
                    }
                    continue;
                }
            }
            let Some(cgroup) = cg.of(s.root) else { continue };
            let (hits, kills) = cg.events(&cgroup, false).unwrap_or_default();
            if cg.max(&cgroup).is_some_and(|max| max != rules.one) {
                // Below what it holds, the limit would kill at once.
                let fits = rules.one.is_none_or(|one| cg.held(&cgroup).is_some_and(|h| h + SLACK / 2 < one));
                if fits {
                    if let Err(e) = cg.set_max(&unit(id), rules.one) {
                        tracing::warn!(session = %id, "its limit couldn't be changed: {e:#}");
                    }
                }
            }
            self.again.remove(id);
            let p = Placed { root: s.root, home: s.home.clone(), cgroup, moves: MOVES, hits, kills };
            self.placed.insert(id.clone(), p);
        }
        if self.placed.values().all(|p| p.moves == 0) {
            return;
        }
        let mut procs = procs();
        for (id, p) in self.placed.iter_mut().filter(|(_, p)| p.moves > 0) {
            // Only from where the session was started: what is in another unit
            // was put there, a job above all.
            let mut stray = procs.remove(id).unwrap_or_default();
            stray.retain(|&pid| cg.of(pid).as_ref() == Some(&p.home));
            if stray.is_empty() || p.home == p.cgroup {
                p.moves = 0;
                continue;
            }
            p.moves -= 1;
            // One that ended meanwhile fails them all.
            if cg.join(&unit(id), &stray).is_err() {
                for pid in stray {
                    let _ = cg.join(&unit(id), &[pid]);
                }
            }
        }
    }

    /// The sessions that are in a scope of their own.
    pub fn placed(&self) -> Vec<super::Placed> {
        let one = |(id, p): (&String, &Placed)| super::Placed { session: id.clone(), root: p.root, cgroup: p.cgroup.clone() };
        self.placed.iter().map(one).collect()
    }

    pub fn any(&self) -> bool {
        !self.placed.is_empty()
    }

    /// What was killed since the last look. A scope goes with its last process and
    /// its counts with it, so what killed a whole session shows in the slice's only.
    pub fn killed(&mut self, cg: &dyn Cgroups) -> Vec<Killed> {
        let Some(slice) = self.slice() else { return Vec::new() };
        let all = cg.events(&slice, false).unwrap_or_default();
        let own = cg.events(&slice, true).unwrap_or_default().0;
        let own_before = std::mem::replace(&mut self.slice_hits, own);
        let over_all = own > own_before;
        let mut now = (own.saturating_sub(own_before), 0);
        let mut gone = Vec::new();
        let mut out = Vec::new();
        self.placed.retain(|id, p| {
            let Some((hits, kills)) = cg.events(&p.cgroup, false) else {
                gone.push(id.clone());
                return false;
            };
            now.0 += hits.saturating_sub(p.hits);
            now.1 += kills.saturating_sub(p.kills);
            let at = match () {
                _ if hits > p.hits => Limit::Session,
                _ if over_all => Limit::AllSessions,
                _ => Limit::Machine,
            };
            if kills > p.kills {
                out.push(Killed { session: id.clone(), count: kills - p.kills, at, ended: false });
            }
            (p.hits, p.kills) = (hits, kills);
            true
        });
        // A kill between two of the reads above is in a scope's count now and in
        // the slice's at the next look.
        let seen = self.seen.map_or(all, |s| (s.0 + now.0, s.1 + now.1));
        self.seen = Some((seen.0.max(all.0), seen.1.max(all.1)));
        if all.1 > seen.1 {
            gone.sort();
            let at = match () {
                _ if over_all => Limit::AllSessions,
                _ if all.0 > seen.0 => Limit::Session,
                _ => Limit::Machine,
            };
            let session = if gone.is_empty() { "one that had ended".into() } else { gone.join(" or ") };
            out.push(Killed { session, count: all.1 - seen.1, at, ended: true });
        }
        out
    }

    /// Mark what is killed first in the sessions that come near their limit.
    pub fn mark_work(&self, rules: &Rules, cg: &dyn Cgroups) {
        let Some(one) = rules.one else { return };
        for p in self.placed.values() {
            if cg.held(&p.cgroup).is_none_or(|held| held < one / 2) {
                continue;
            }
            let Some(agent) = cg.started(p.root) else { continue };
            for pid in cg.pids(&p.cgroup) {
                if cg.started(pid).is_some_and(|at| at > agent + AGENT_STARTS) {
                    cg.kill_first(pid);
                }
            }
        }
    }

    /// Set the limit over all of them, as things are now. They may always hold
    /// `rules.all`, and beyond it what nothing else is owed. Once nothing is
    /// left of that, the limit no longer rises with what they hold.
    pub fn limit_all(&self, rules: &Rules, cg: &dyn Cgroups) {
        let Some(slice) = self.slice() else { return };
        let (Some(held), Some(max)) = (cg.held(&slice), cg.max(&slice)) else { return };
        let want = rules.all.map(|all| {
            let more = match rules.spare {
                spare if spare >= SLACK => held + spare,
                _ => (held + SLACK).min(max.unwrap_or(u64::MAX)),
            };
            all.max(more)
        });
        let same = match (max, want) {
            (Some(max), Some(want)) => max.abs_diff(want) < STEP,
            (max, want) => max == want,
        };
        if !same {
            if let Err(e) = cg.set_slice_max(&slice, want) {
                tracing::debug!("the limit over all sessions couldn't be set: {e:#}");
            }
        }
    }

    fn slice(&self) -> Option<String> {
        let cgroup = &self.placed.values().next()?.cgroup;
        Some(cgroup.rsplit_once('/')?.0.to_string())
    }
}

#[cfg(target_os = "linux")]
pub use super::host::Systemd;

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    const LOGIN: &str = "/user.slice/session-3.scope";
    const ALL: &str = "/u/asm-sessions.slice";

    /// Cgroups by process, and what was asked of them.
    /// The slice's events without those of the scopes in it.
    const OWN: &str = "own";

    #[derive(Default)]
    struct Fake {
        at: Mutex<HashMap<u32, String>>,
        max: Mutex<HashMap<String, Option<u64>>>,
        held: Mutex<HashMap<String, u64>>,
        events: Mutex<HashMap<String, (u64, u64)>>,
        broken: Mutex<bool>,
        joins: Mutex<Vec<Vec<u32>>>,
        started: HashMap<u32, u64>,
        first: Mutex<Vec<u32>>,
        gone: Mutex<HashSet<String>>,
    }

    impl Fake {
        fn with(pids: &[u32]) -> Fake {
            let f = Fake::default();
            f.at.lock().extend(pids.iter().map(|&p| (p, LOGIN.to_string())));
            f
        }
        fn scope(&self, id: &str) -> String {
            format!("{ALL}/{}.scope", unit(id))
        }
        fn inside(&self, id: &str) -> Vec<u32> {
            let mut v: Vec<u32> = self.at.lock().iter().filter(|(_, c)| **c == self.scope(id)).map(|(p, _)| *p).collect();
            v.sort_unstable();
            v
        }
    }

    impl Cgroups for Fake {
        fn of(&self, pid: u32) -> Option<String> {
            self.at.lock().get(&pid).cloned()
        }
        fn make(&self, unit: &str, _: &str, pid: u32, max: Option<u64>) -> Result<()> {
            let scope = format!("{ALL}/{unit}.scope");
            anyhow::ensure!(!*self.broken.lock(), "no");
            anyhow::ensure!(!self.at.lock().values().any(|c| *c == scope), "exists");
            self.at.lock().insert(pid, scope.clone());
            self.max.lock().insert(scope, max);
            Ok(())
        }
        fn join(&self, unit: &str, pids: &[u32]) -> Result<()> {
            anyhow::ensure!(!*self.broken.lock(), "no");
            self.joins.lock().push(pids.to_vec());
            let mut at = self.at.lock();
            anyhow::ensure!(pids.iter().all(|p| at.contains_key(p)), "one is gone");
            at.extend(pids.iter().map(|&p| (p, format!("{ALL}/{unit}.scope"))));
            Ok(())
        }
        fn held(&self, cgroup: &str) -> Option<u64> {
            Some(self.held.lock().get(cgroup).copied().unwrap_or(0))
        }
        fn max(&self, cgroup: &str) -> Option<Option<u64>> {
            Some(self.max.lock().get(cgroup).copied().flatten())
        }
        fn set_max(&self, unit: &str, max: Option<u64>) -> Result<()> {
            self.max.lock().insert(format!("{ALL}/{unit}.scope"), max);
            Ok(())
        }
        fn set_slice_max(&self, cgroup: &str, max: Option<u64>) -> Result<()> {
            self.max.lock().insert(cgroup.into(), max);
            Ok(())
        }
        fn events(&self, cgroup: &str, own: bool) -> Option<(u64, u64)> {
            let there = !self.gone.lock().contains(cgroup);
            let key = if own { OWN } else { cgroup };
            there.then(|| self.events.lock().get(key).copied().unwrap_or_default())
        }
        fn pids(&self, cgroup: &str) -> Vec<u32> {
            self.at.lock().iter().filter(|(_, c)| *c == cgroup).map(|(p, _)| *p).collect()
        }
        fn started(&self, pid: u32) -> Option<u64> {
            self.started.get(&pid).copied()
        }
        fn kill_first(&self, pid: u32) {
            self.first.lock().push(pid);
        }
    }

    fn rules(spare: u64) -> Rules {
        Rules { slice: SLICE.into(), one: Some(12 * GB), all: Some(30 * GB), spare, may_move: true }
    }

    fn live(all: &[(&str, u32)]) -> (HashSet<String>, Vec<Live>) {
        let live: Vec<Live> = all.iter().map(|&(id, root)| Live { id: id.into(), root, home: LOGIN.into() }).collect();
        (live.iter().map(|l| l.id.clone()).collect(), live)
    }

    /// One look, where `procs` are the processes of each session.
    fn look(s: &mut Sessions, now: i64, r: &Rules, all: &[(&str, u32)], f: &Fake, procs: &[(&str, &[u32])]) {
        let (ids, live) = live(all);
        let procs = || procs.iter().map(|(id, p)| (id.to_string(), p.to_vec())).collect();
        s.place(now, r, &ids, &live, f, procs);
    }

    #[test]
    fn a_session_and_all_it_runs_is_moved_once() {
        let f = Fake::with(&[10, 11, 12, 20, 99]);
        f.at.lock().insert(13, "/u/asm-jobs.slice/asm-job-1.scope".into());
        let mut s = Sessions::default();
        let all = [("a", 10), ("b", 20)];
        look(&mut s, 0, &rules(0), &all, &f, &[("a", &[10, 11, 12, 13]), ("b", &[20])]);
        assert_eq!((f.inside("a"), f.inside("b")), (vec![10, 11, 12], vec![20]));
        assert_eq!(f.of(13).unwrap(), "/u/asm-jobs.slice/asm-job-1.scope", "a job stays where it is");
        assert_eq!(f.of(99).unwrap(), LOGIN);
        assert_eq!(f.max(&f.scope("a")), Some(Some(12 * GB)));

        // One was born outside in between. Then nothing is left to do.
        let ids = live(&all).0;
        assert!(!s.settled(1, &ids, &f));
        f.at.lock().insert(14, LOGIN.into());
        look(&mut s, 1, &rules(0), &all, &f, &[("a", &[10, 11, 12, 13, 14])]);
        look(&mut s, 2, &rules(0), &all, &f, &[("a", &[10, 11, 12, 13, 14])]);
        assert_eq!(f.inside("a"), vec![10, 11, 12, 14]);
        assert!(s.settled(3, &ids, &f));
    }

    #[test]
    fn one_that_ended_meanwhile_keeps_none_of_the_others_outside() {
        let f = Fake::with(&[10, 11, 12]);
        let mut s = Sessions::default();
        let procs: &[(&str, &[u32])] = &[("a", &[10, 11, 77, 12])];
        // It is listed, and gone by the time it is moved.
        struct Late<'a>(&'a Fake);
        impl Cgroups for Late<'_> {
            fn of(&self, pid: u32) -> Option<String> {
                if pid == 77 { Some(LOGIN.into()) } else { self.0.of(pid) }
            }
            fn make(&self, u: &str, s: &str, p: u32, m: Option<u64>) -> Result<()> { self.0.make(u, s, p, m) }
            fn join(&self, u: &str, p: &[u32]) -> Result<()> { self.0.join(u, p) }
            fn held(&self, c: &str) -> Option<u64> { self.0.held(c) }
            fn max(&self, c: &str) -> Option<Option<u64>> { self.0.max(c) }
            fn set_max(&self, u: &str, m: Option<u64>) -> Result<()> { self.0.set_max(u, m) }
            fn set_slice_max(&self, c: &str, m: Option<u64>) -> Result<()> { self.0.set_slice_max(c, m) }
            fn events(&self, c: &str, o: bool) -> Option<(u64, u64)> { self.0.events(c, o) }
            fn pids(&self, c: &str) -> Vec<u32> { self.0.pids(c) }
            fn started(&self, p: u32) -> Option<u64> { self.0.started(p) }
            fn kill_first(&self, p: u32) { self.0.kill_first(p) }
        }
        let (ids, live) = live(&[("a", 10)]);
        let by = || procs.iter().map(|(id, p)| (id.to_string(), p.to_vec())).collect();
        for now in 0..20 {
            s.place(now, &rules(0), &ids, &live, &Late(&f), by);
        }
        assert_eq!(f.inside("a"), vec![10, 11, 12]);
        assert!(s.settled(20, &ids, &f), "one that can't be moved isn't tried for ever");
        assert!(f.joins.lock().len() < 30);
    }

    #[test]
    fn a_relaunched_session_joins_what_it_left_behind() {
        let f = Fake::with(&[10, 11]);
        let mut s = Sessions::default();
        look(&mut s, 0, &rules(0), &[("a", 10)], &f, &[("a", &[10, 11])]);
        // The agent ends, a server it started goes on, and it is resumed.
        f.at.lock().remove(&10);
        f.at.lock().insert(30, LOGIN.into());
        assert!(!s.settled(1, &live(&[("a", 30)]).0, &f));
        look(&mut s, 1, &rules(0), &[("a", 30)], &f, &[("a", &[30])]);
        assert_eq!(f.inside("a"), vec![11, 30]);
    }

    #[test]
    fn nothing_moves_under_a_manager_that_may_be_killed_or_without_limits() {
        let f = Fake::with(&[10]);
        let (ids, live) = live(&[("a", 10)]);
        let mut s = Sessions::default();
        s.place(0, &Rules { may_move: false, ..rules(0) }, &ids, &live, &f, HashMap::new);
        assert!(f.inside("a").is_empty());
        assert!(s.settled(1, &ids, &f) && !s.settled(AGAIN_MS, &ids, &f), "asked again a minute later");
        let off = Rules { one: None, all: None, ..rules(0) };
        s.place(AGAIN_MS, &off, &ids, &live, &f, HashMap::new);
        assert!(f.inside("a").is_empty());
        *f.broken.lock() = true;
        s.place(2 * AGAIN_MS, &rules(0), &ids, &live, &f, HashMap::new);
        assert!(f.inside("a").is_empty() && s.settled(2 * AGAIN_MS + 1, &ids, &f));
    }

    #[test]
    fn a_changed_limit_reaches_a_session_that_runs_unless_it_would_kill() {
        let f = Fake::with(&[10, 20]);
        let all = [("a", 10), ("b", 20)];
        look(&mut Sessions::default(), 0, &rules(0), &all, &f, &[]);
        f.held.lock().insert(f.scope("b"), 9 * GB);
        // The daemon starts again with another setting.
        let less = Rules { one: Some(8 * GB), ..rules(0) };
        look(&mut Sessions::default(), 0, &less, &all, &f, &[]);
        assert_eq!(f.max(&f.scope("a")), Some(Some(8 * GB)));
        assert_eq!(f.max(&f.scope("b")), Some(Some(12 * GB)), "it holds more than that");
        let off = Rules { one: None, all: None, ..rules(0) };
        let mut s = Sessions::default();
        look(&mut s, 0, &off, &all, &f, &[]);
        s.limit_all(&off, &f);
        assert_eq!((f.max(&f.scope("b")), f.max(ALL)), (Some(None), Some(None)));
    }

    #[test]
    fn all_together_get_what_no_job_is_owed_and_never_less_than_they_hold() {
        let f = Fake::with(&[10]);
        let mut s = Sessions::default();
        look(&mut s, 0, &rules(0), &[("a", 10)], &f, &[]);
        let max = |held: u64, spare: u64| {
            f.held.lock().insert(ALL.into(), held * GB);
            s.limit_all(&rules(spare * GB), &f);
            f.max(ALL).unwrap().unwrap() / GB
        };
        assert_eq!(max(15, 50), 65, "nothing else wants it");
        assert_eq!(max(15, 4), 30, "their own, though a job is owed the rest");
        assert_eq!(max(33, 9), 42);
        assert_eq!(max(33, 0), 34, "a job was started: a little room, or the next page kills");
        assert_eq!(max(33, 0), 34);
        f.held.lock().insert(ALL.into(), 33 * GB + GB / 2);
        s.limit_all(&rules(0), &f);
        assert_eq!(f.max(ALL), Some(Some(34 * GB)), "it doesn't follow them up");
        assert_eq!(max(29, 0), 30);
        // Small steps aren't worth a write.
        f.held.lock().insert(ALL.into(), 29 * GB);
        s.limit_all(&rules(GB + (100 << 20)), &f);
        assert_eq!(f.max(ALL), Some(Some(30 * GB)));
    }

    #[test]
    fn a_kill_is_reported_once_and_with_the_limit_that_was_reached() {
        let f = Fake::with(&[10, 20]);
        let mut s = Sessions::default();
        f.events.lock().insert(f.scope("a"), (3, 3));
        look(&mut s, 0, &rules(0), &[("a", 10), ("b", 20)], &f, &[]);
        assert_eq!(s.killed(&f), vec![], "from before");
        let mut after = |a: (u64, u64), slice: u64| {
            f.events.lock().insert(f.scope("a"), a);
            f.events.lock().insert(OWN.into(), (slice, 0));
            s.killed(&f).into_iter().map(|k| (k.session, k.count, k.at)).collect::<Vec<_>>()
        };
        assert_eq!(after((4, 5), 0), vec![("a".into(), 2, Limit::Session)]);
        assert_eq!(after((4, 5), 0), vec![]);
        assert_eq!(after((4, 6), 1), vec![("a".into(), 1, Limit::AllSessions)]);
        assert_eq!(after((4, 7), 1), vec![("a".into(), 1, Limit::Machine)]);
        assert_eq!(after((5, 7), 1), vec![], "the limit was reached, and enough could be freed");
    }

    #[test]
    fn a_kill_that_ended_the_session_is_found_in_the_count_of_all() {
        let f = Fake::with(&[10, 20, 30]);
        let mut s = Sessions::default();
        let set = |cgroup: String, hits, kills| f.events.lock().insert(cgroup, (hits, kills));
        set(ALL.into(), 7, 9);
        look(&mut s, 0, &rules(0), &[("a", 10), ("b", 20), ("c", 30)], &f, &[]);
        assert_eq!(s.killed(&f), vec![], "from before");
        // One lives on, another went with its scope.
        set(f.scope("b"), 1, 2);
        set(ALL.into(), 9, 12);
        f.gone.lock().insert(f.scope("a"));
        let killed = |session: &str, count, ended| Killed { session: session.into(), count, at: Limit::Session, ended };
        assert_eq!(s.killed(&f), vec![killed("b", 2, false), killed("a", 1, true)]);
        assert_eq!(s.killed(&f), vec![]);
        // Read between a scope's count and the slice's.
        set(f.scope("b"), 2, 3);
        assert_eq!(s.killed(&f), vec![killed("b", 1, false)]);
        set(ALL.into(), 10, 13);
        assert_eq!(s.killed(&f), vec![]);
        // One that just ends.
        f.gone.lock().insert(f.scope("c"));
        assert_eq!(s.killed(&f), vec![]);
    }

    #[test]
    fn near_its_limit_a_sessions_work_goes_before_its_agent() {
        let mut f = Fake::with(&[10, 11, 12, 20, 21]);
        // The agent's wrapper, the agent, its build a minute later; and another.
        f.started = [(10, 100), (11, 103), (12, 160), (20, 100), (21, 900)].into();
        let mut s = Sessions::default();
        look(&mut s, 0, &rules(0), &[("a", 10), ("b", 20)], &f, &[("a", &[10, 11, 12]), ("b", &[20, 21])]);
        f.held.lock().insert(f.scope("a"), 5 * GB);
        s.mark_work(&rules(0), &f);
        assert!(f.first.lock().is_empty(), "far from it");
        f.held.lock().insert(f.scope("a"), 7 * GB);
        s.mark_work(&rules(0), &f);
        assert_eq!(*f.first.lock(), vec![12]);
    }

    #[test]
    fn defaults_follow_the_machine() {
        assert_eq!(limits(93 * GB, None, None), (Some(12 * GB), Some(31 * GB)));
        assert_eq!(limits(12 * GB, None, None), (Some(6 * GB), Some(4 * GB)));
        assert_eq!(limits(93 * GB, Some(0), Some(20 * GB)), (None, Some(20 * GB)));
    }

    #[test]
    fn a_cgroup_names_its_session() {
        assert_eq!(session_in("/u/asm.slice/asm-sessions.slice/asm-session-ab-1.scope"), Some("ab-1"));
        assert_eq!(session_in("/u/asm-session-ab.scope/inner"), Some("ab"));
        assert_eq!(session_in("/u/asm-jobs.slice/asm-job-1.scope"), None);
    }
}
