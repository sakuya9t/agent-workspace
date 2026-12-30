//! Keeping what sessions do outside the job queue within limits
//! (docs/job-queue.md → Unqueued work, and limits per session). The rules are
//! [`crate::jobs::sessions`]. This finds the sessions' processes, and tells an
//! agent that lost one why, because all it sees is a program that was killed.
//!
//! **It ends by itself.** Between two lines the user submits, an agent is told
//! once.

use super::*;
use crate::jobs::sessions::{Cgroups, Killed, Limit, Live, Rules, Sessions};
use crate::jobs::{duration, size, JobQueue};

#[derive(Default)]
pub(super) struct SessionLimits {
    sessions: Sessions,
    /// Some were put into scopes since this daemon started.
    on: bool,
    /// The limit of one session, once some are under it.
    one: Option<u64>,
    /// What agents weren't told of yet.
    owed: HashMap<String, Owed>,
    told_at: HashMap<String, i64>,
}

#[derive(Debug, Clone, PartialEq)]
struct Owed {
    count: u64,
    at: Limit,
    when: i64,
}

impl Owed {
    fn text(&self, now: i64, one: Option<u64>, job: &str) -> String {
        let what = match self.count {
            1 => "a process".to_string(),
            n => format!("{n} processes"),
        };
        let why = match self.at {
            Limit::Session => format!(
                "What this session runs outside the job queue had reached its limit of {} of RAM.",
                size(one.unwrap_or(0))
            ),
            Limit::AllSessions => "What all sessions run outside the job queue had together reached their limit, \
                                   and the kernel takes the largest."
                .to_string(),
            Limit::Containers => format!(
                "It was in a Docker container that this session started outside the job queue. Those may hold \
                 {} of RAM together, each its part of that. In a job they may hold what the job asks for, once \
                 they have a --name, or with `docker run -d` the label from `{job} help`.",
                size(one.unwrap_or(0))
            ),
            Limit::Machine => "The machine had run out of memory.".to_string(),
        };
        format!(
            "[ASM] The kernel killed {what} of this session {} ago. {why} If work of yours died with it, run it \
             again through `{job} run --ram <peak> -- <command>`: a job waits until its memory is free, and \
             doesn't count to this limit. {} If nothing is missing, there is nothing to do now.",
            duration((now - self.when).max(1000)),
            SessionManager::queues_by_itself(job)
        )
    }
}

impl SessionManager {
    /// The limit agents are told of.
    pub(super) fn session_limit(&self) -> Option<u64> {
        self.limits.lock().one
    }

    /// Put sessions where a limit holds them, and tell those that met it.
    /// `job`: the job CLI, where agents can be told of it. Blocking.
    #[cfg(target_os = "linux")]
    pub(super) fn limits_tick(&self, now: i64, jobs: &JobQueue, job: Option<&str>) {
        self.limits_look(now, jobs, &crate::jobs::sessions::Systemd, job);
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn limits_tick(&self, _: i64, _: &JobQueue, _: Option<&str>) {}

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn limits_look(&self, now: i64, jobs: &JobQueue, cg: &dyn Cgroups, job: Option<&str>) {
        let Some(mut rules) = jobs.session_rules() else { return };
        let mut state = self.limits.lock();
        let ids: HashSet<String> = self.live.lock().keys().cloned().collect();
        // First, since a session that is launched again takes the old one's place.
        for k in state.sessions.killed(cg) {
            tracing::warn!(
                session = %k.session,
                "the kernel killed {} of its processes{}: {}",
                k.count,
                if k.ended { ", and it ended" } else { "" },
                match k.at {
                    Limit::Session => "it reached its limit",
                    Limit::AllSessions => "all sessions together reached theirs",
                    Limit::Containers => "its containers reached theirs",
                    Limit::Machine => "the machine ran out of memory",
                }
            );
            if !k.ended {
                state.owe(now, k);
            }
        }
        if !state.sessions.settled(now, &ids, cg) {
            rules.may_move = jobs.manager_is_protected();
            self.place_sessions(now, &rules, &mut state.sessions, &ids, cg);
        }
        if state.sessions.any() && !state.on {
            state.on = true;
            let limit = |n: Option<u64>| n.map_or("none".into(), size);
            tracing::info!(slice = %rules.slice, "sessions have limits outside the job queue: {} each, {} always for all", limit(rules.one), limit(rules.all));
        }
        state.one = rules.one.filter(|_| state.on);
        let held = state.one.map(|_| state.sessions.placed().into_iter().map(|p| p.session).collect());
        for session in jobs.limit_containers_of(held.unwrap_or_default()) {
            state.owe(now, Killed { session, count: 1, at: Limit::Containers, ended: false });
        }
        state.sessions.mark_work(&rules, cg);
        state.sessions.limit_all(&rules, cg);
        if let Some(job) = job {
            self.tell_of_kills(now, &mut state, job);
        }
    }

    /// Have the queue count what sessions use past it. Blocking.
    pub(super) fn count_outside(&self, jobs: &JobQueue) {
        let placed = self.limits.lock().sessions.placed();
        let live = self.live.lock().len();
        let label = |id: &str| {
            let s = self.db.get_session(id).ok()??;
            Some(crate::forum::Author::session(&s.id, &s.agent_plugin_id).label)
        };
        jobs.count_outside(live, &placed, label, |folders| self.id_by_folders(folders));
    }

    pub(super) fn id_by_folders(&self, folders: &[String]) -> Option<String> {
        Some(self.session_by_folders(folders).ok()??.id)
    }

    fn place_sessions(
        &self,
        now: i64,
        rules: &Rules,
        sessions: &mut Sessions,
        ids: &HashSet<String>,
        cg: &dyn Cgroups,
    ) {
        let roots = self.session_roots();
        let mut holders = HashSet::from([std::process::id()]);
        let live: Vec<Live> = roots
            .iter()
            .filter_map(|(&root, id)| {
                let holder = agent_claim::parent_of(root)?;
                holders.insert(holder);
                Some(Live { id: id.clone(), root, home: cg.of(holder)? })
            })
            .collect();
        let procs = || {
            let mut by: HashMap<String, Vec<u32>> = HashMap::new();
            // What keeps the sessions is none of theirs, though one may have
            // started it.
            for pid in unqueued::pids().into_iter().filter(|p| !holders.contains(p)) {
                let id = agent_claim::session_of(pid, &roots, agent_claim::parent_of).cloned();
                if let Some(id) = id.or_else(|| agent_claim::session_in_environment_of(pid)) {
                    by.entry(id).or_default().push(pid);
                }
            }
            by
        };
        sessions.place(now, rules, ids, &live, cg, procs);
    }

    fn tell_of_kills(&self, now: i64, state: &mut SessionLimits, job: &str) {
        let due: Vec<String> = state.owed.keys().cloned().collect();
        for id in due {
            // A shell has nobody to tell, and a copilot only reads and reviews.
            let told = self.jobs_can_reach(&id);
            if !told.as_ref().is_ok_and(|&t| t) || !self.db.copilot_seat(&id).is_ok_and(|seat| seat.is_none()) {
                if told.is_ok() {
                    state.owed.remove(&id);
                }
                continue;
            }
            let user_at = self.interactions.lock().get(&id).map_or(0, |s| s.user_turn_ms.load(Ordering::Relaxed));
            if state.told_at.get(&id).is_some_and(|&at| user_at <= at) {
                state.owed.remove(&id);
                continue;
            }
            let Some(handle) = self.free_for_a_prompt(&id, now) else { continue };
            if let Some(owed) = state.owed.remove(&id) {
                state.told_at.insert(id.clone(), now);
                self.type_job_prompt(&id, handle.as_ref(), &owed.text(now, state.one, job));
            }
        }
    }
}

impl SessionLimits {
    fn owe(&mut self, now: i64, k: Killed) {
        let owed = self.owed.entry(k.session).or_insert(Owed { count: 0, at: k.at, when: now });
        owed.count += k.count;
        (owed.at, owed.when) = (k.at, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_is_told_what_was_reached_and_what_to_do() {
        let mut s = SessionLimits::default();
        let killed = |count, at| Killed { session: "a".into(), count, at, ended: false };
        s.owe(1_000, killed(1, Limit::Session));
        let text = s.owed["a"].text(61_000, Some(12 << 30), "asm job");
        assert!(text.starts_with("[ASM] The kernel killed a process of this session 1 min ago."), "{text}");
        assert!(text.contains("limit of 12 GB") && text.contains("`asm job run --ram <peak> -- <command>`"), "{text}");
        // More of them before it is free to be told.
        s.owe(62_000, killed(2, Limit::Machine));
        let text = s.owed["a"].text(62_000, None, "asm job");
        assert!(text.contains("killed 3 processes of this session 1 s ago. The machine had run out"), "{text}");
        s.owe(63_000, killed(1, Limit::Containers));
        let text = s.owed["a"].text(63_000, Some(12 << 30), "asm job");
        assert!(text.contains("in a Docker container") && text.contains("may hold 12 GB of RAM together"), "{text}");
    }
}
