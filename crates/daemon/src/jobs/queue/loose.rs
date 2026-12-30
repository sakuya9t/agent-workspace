//! The Docker containers that sessions start outside the queue
//! (docs/job-queue.md → Unqueued work, and limits per session).
//!
//! Docker runs them in cgroups of its own, so the limit of the session that
//! started one doesn't hold it, and it can take all the memory there is. So each
//! gets a limit through Docker: those of one session share what a session may
//! hold. New ones are looked for every second, because one can grow by gigabytes
//! in a few.
//!
//! One that serves something isn't touched when the daemon first meets it, nor
//! one that somebody outside every session started, as far as that can be told.

use std::collections::{HashMap, HashSet};

use super::super::docker;
use super::super::sessions::session_in;
use super::*;

/// Docker lists a container a moment after its cgroup is there.
const ASK_ABOUT: u32 = 5;
/// A container that is older serves something. It is no work that a job could
/// have done: that is as long as a TTL can be.
const SERVES_AFTER_MS: i64 = 12 * 60 * 60_000;
/// So long a container gets a part of the limit however little it holds. After
/// that one that holds less than [`SMALL`] leaves its part to the others.
const GROWS_FOR_MS: i64 = 60_000;
const SMALL: u64 = 1 << 30;
/// A limit isn't put closer than this to what a container holds: that would kill
/// it at once.
const SLACK: u64 = 512 << 20;
/// A limit that is right but for this much stays.
const STEP: u64 = 256 << 20;
/// Before another try where Docker refused.
const AGAIN_MS: i64 = 30_000;

#[derive(Default)]
pub(super) struct Containers {
    of: HashMap<String, One>,
    /// The sessions that are held to a limit.
    limited: HashSet<String>,
    /// Sessions that lost a process in a container to the limit set here, until
    /// they are asked for.
    killed: Vec<String>,
}

/// A container of Docker's, whoever started it.
#[derive(Default)]
struct One {
    cgroup: String,
    name: String,
    created_ms: i64,
    whose: Whose,
    asked: u32,
    /// The limit it was started with, once that was read.
    own: Option<Option<u64>>,
    /// The one it was given here.
    cap: Option<u64>,
    again_at: i64,
    looked_at: i64,
    oom_kills: u64,
}

#[derive(Debug, Default, PartialEq)]
enum Whose {
    #[default]
    Open,
    /// The command that started it is gone. The host's folders in it may tell.
    Folders(Vec<String>),
    /// `sure`: its command ran in the session's cgroup.
    Session { id: String, sure: bool },
    /// A job's, or of nobody that is known.
    Nobody,
}

/// One that a session started outside the queue.
#[derive(Debug, Clone, PartialEq)]
pub struct Loose {
    pub session: String,
    pub name: String,
    pub cgroup: String,
    pub created_ms: i64,
    /// The first process in it.
    pub pid: u32,
    pub held: u64,
}

impl One {
    fn serves(&self, now: i64) -> bool {
        now - self.created_ms > SERVES_AFTER_MS
    }
}

/// What jobs there are, as far as containers go.
struct OfJobs {
    containers: HashSet<String>,
    /// The sessions that run one.
    sessions: HashSet<String>,
}

impl JobQueue {
    fn of_jobs(&self) -> Option<OfJobs> {
        let owned = self.owned.lock();
        let jobs = &owned.as_ref()?.jobs;
        let active = jobs.iter().filter(|j| matches!(j.state, State::Granted | State::Running));
        Some(OfJobs {
            containers: jobs.iter().flat_map(|j| &j.containers).map(|c| c.id.clone()).collect(),
            sessions: active.filter_map(|j| j.session.clone()).collect(),
        })
    }

    /// Look for new containers, and keep those that sessions started outside the
    /// queue within their limit. Blocking.
    pub fn watch_containers(&self) {
        let (now, Some(host), Some(jobs)) = (self.now(), self.host.as_deref(), self.of_jobs()) else { return };
        let mut all = self.loose.lock();
        all.find(host, &jobs, now);
        if all.limited.is_empty() || all.of.is_empty() {
            return;
        }
        let Ok((total, _)) = host.memory() else { return };
        let (one, _) = sessions::limits(total, self.settings.session_ram, self.settings.all_sessions_ram);
        if let Some(one) = one {
            all.limit(host, &jobs, one, now);
        }
    }

    /// The containers that sessions started outside the queue, but for those that
    /// serve something. `by_folders` finds the session that works in the folders
    /// of a container. Blocking.
    pub fn loose_containers(&self, by_folders: impl Fn(&[String]) -> Option<String>) -> Vec<Loose> {
        let (now, Some(host), Some(jobs)) = (self.now(), self.host.as_deref(), self.of_jobs()) else { return Vec::new() };
        let mut all = self.loose.lock();
        all.find(host, &jobs, now);
        all.settle(&by_folders);
        let of = all.of.iter().filter(|(id, o)| !jobs.containers.contains(*id) && !o.serves(now));
        of.filter_map(|(_, o)| {
            let Whose::Session { id, .. } = &o.whose else { return None };
            let g = host.group(&o.cgroup)?;
            Some(Loose {
                session: id.clone(),
                name: o.name.clone(),
                cgroup: o.cgroup.clone(),
                created_ms: o.created_ms,
                pid: g.pids.iter().copied().min()?,
                held: g.held,
            })
        })
        .collect()
    }

    /// Hold the containers of these sessions, and of no others, to a limit.
    /// Returns the sessions that lost a process to one since the last time, each
    /// as often as it did.
    pub fn limit_containers_of(&self, sessions: HashSet<String>) -> Vec<String> {
        let mut all = self.loose.lock();
        all.limited = sessions;
        std::mem::take(&mut all.killed)
    }
}

impl Containers {
    fn find(&mut self, host: &dyn Host, jobs: &OfJobs, now: i64) {
        let there = host.containers_there();
        let mut gone = Vec::new();
        self.of.retain(|id, o| {
            let stays = there.iter().any(|(t, _)| t == id);
            if let (false, Whose::Session { id: session, .. }, Some(cap)) = (stays, &o.whose, o.cap) {
                gone.push((id.clone(), session.clone(), std::mem::take(&mut o.name), cap, o.looked_at));
            }
            stays
        });
        for (id, session, name, cap, since) in gone {
            // Its cgroup went with it, and the count in there.
            if host.container_ran_out(&id, since) {
                self.lost(session, &name, cap);
            }
        }
        for (id, cgroup) in there {
            self.of.entry(id).or_insert_with(|| One { cgroup, ..One::default() });
        }

        let open = |id: &str, o: &One| o.whose == Whose::Open && o.asked < ASK_ABOUT && !jobs.containers.contains(id);
        if !self.of.iter().any(|(id, o)| open(id, o)) {
            return;
        }
        // Unanswered, it was asked all the same: this isn't worth a wait each time.
        let listed = host.containers().unwrap_or_default();
        let commands = host.docker_commands(None);
        for (id, o) in self.of.iter_mut().filter(|(id, o)| open(id, o)) {
            o.asked += 1;
            let Some(c) = listed.iter().find(|c| c.id == *id) else { continue };
            (o.name, o.created_ms) = (c.name.clone(), c.created_ms);
            if c.labels.contains_key(docker::LABEL) || o.serves(now) {
                o.whose = Whose::Nobody;
                continue;
            }
            let by = commands.iter().filter_map(|cmd| Some((cmd.started(c)?, cmd.since_ms, cmd.pid))).max();
            o.whose = match by.map(|(_, _, pid)| host.cgroup_of(pid).unwrap_or_default()) {
                // The queue finds it at its next look.
                Some(c) if c.contains("/asm-job-") => Whose::Open,
                Some(c) => session_in(&c).map_or(Whose::Nobody, |s| Whose::Session { id: s.into(), sure: true }),
                None => Whose::Folders(c.folders.clone()),
            };
        }
    }

    fn settle(&mut self, by_folders: &impl Fn(&[String]) -> Option<String>) {
        for o in self.of.values_mut() {
            if let Whose::Folders(folders) = &o.whose {
                o.whose = by_folders(folders).map_or(Whose::Nobody, |id| Whose::Session { id, sure: false });
            }
        }
    }

    /// Give each its part of `one`, what the containers of a session may hold
    /// together. A limit never rises above the one a container was started with,
    /// and one that is lowered stays above what the container holds.
    fn limit(&mut self, host: &dyn Host, jobs: &OfJobs, one: u64, now: i64) {
        let mut by: HashMap<String, Vec<(&String, &mut One, Group)>> = HashMap::new();
        for (id, o) in self.of.iter_mut().filter(|(id, _)| !jobs.containers.contains(*id)) {
            let Whose::Session { id: session, sure } = &o.whose else { continue };
            // It may be a container that a job left in the background.
            let maybe_a_jobs = !sure && jobs.sessions.contains(session);
            if !self.limited.contains(session) || maybe_a_jobs {
                continue;
            }
            let Some(g) = host.group(&o.cgroup) else { continue };
            by.entry(session.clone()).or_default().push((id, o, g));
        }
        let mut lost = Vec::new();
        for (session, boxes) in by {
            let has_part = |o: &One, g: &Group| !o.serves(now) && (g.held >= SMALL || now - o.created_ms < GROWS_FOR_MS);
            let parts = boxes.iter().filter(|(_, o, g)| has_part(o, g)).count().max(1) as u64;
            for (id, o, g) in boxes {
                if let (true, Some(cap)) = (g.oom_kills > o.oom_kills, o.cap) {
                    lost.push((session.clone(), o.name.clone(), cap));
                }
                (o.oom_kills, o.looked_at) = (g.oom_kills, now);
                let own = *o.own.get_or_insert_with(|| host.container_limit(&o.cgroup));
                let has = o.cap.or(own);
                let part = if o.serves(now) { one } else { one / parts };
                let want = part.max((g.held + SLACK).min(has.unwrap_or(u64::MAX))).min(own.unwrap_or(u64::MAX));
                if now < o.again_at || has.is_some_and(|has| has.abs_diff(want) < STEP) {
                    continue;
                }
                match host.limit_container(id, want) {
                    Ok(()) => {
                        tracing::info!(session = %session, container = %o.name, "a container outside the job queue may hold {}", size(want));
                        o.cap = Some(want);
                    }
                    Err(e) => {
                        tracing::warn!(session = %session, container = %o.name, "a container outside the job queue has no limit: {e:#}");
                        o.again_at = now + AGAIN_MS;
                    }
                }
            }
        }
        for (session, name, cap) in lost {
            self.lost(session, &name, cap);
        }
    }

    fn lost(&mut self, session: String, name: &str, cap: u64) {
        tracing::warn!(session = %session, container = %name, "the kernel killed a process in a container outside the job queue: it reached its limit of {}", size(cap));
        self.killed.push(session);
    }
}
