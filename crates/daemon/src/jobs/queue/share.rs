//! How much of what agents' sessions use goes through the queue
//! (docs/job-queue.md → The share of the queue).
//!
//! Two sums over time, for CPU, RAM and GPU memory: what jobs used, and what
//! sessions used without the queue. Both are what was really used, not what was
//! reserved. What nobody chose to run isn't in either: the agents themselves,
//! and a shared service or a container that only stands ready. Shells and the
//! user are summed up too, but not shown (`journal::of_agents`).
//!
//! What jobs use is added at every look of the queue, and the rest every
//! [`COUNT_EVERY_MS`]. While the rest can't be measured nothing is added, or
//! the queue would seem to have it all. For the same reason only sessions of
//! this daemon are in it: what those of another one do outside isn't seen here.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use super::super::docker;
use super::super::journal::Journal;
use super::super::sessions::{self, AGENT_STARTS};
use super::*;

/// Every sixth tick of the coordinator, 30 s. A tick can come a few ms early.
/// CPU time is a sum that the kernel keeps, so none is missed in between.
pub(super) const COUNT_EVERY_MS: i64 = 29_000;
/// Longer without a look, and what went on meanwhile isn't known.
const GAP_MS: i64 = 90_000;
/// A job seen for the first time this soon after its start did all it did since.
const FRESH_MS: i64 = 5_000;
const WRITE_EVERY_MS: i64 = 60_000;
pub(super) const HOUR_MS: i64 = 3_600_000;
const KEEP_HOURS: i64 = 90 * 24;
/// A container that is older serves something. It is no work that a job could
/// have done: that is as long as a TTL can be.
const SERVES_AFTER_MS: i64 = 12 * HOUR_MS;
/// Docker lists a container a moment after its cgroup is there.
const ASK_ABOUT: u32 = 3;
const WHO_MOST: usize = 8;

/// Core hours, and GB hours of memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Used {
    pub cpu: f64,
    pub ram: f64,
    pub vram: f64,
}

impl Used {
    fn over(ms: i64, cpu_us: u64, ram: u64, vram: u64) -> Used {
        let hours = ms.max(0) as f64 / HOUR_MS as f64;
        let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
        Used { cpu: cpu_us as f64 / 3.6e9, ram: gb(ram) * hours, vram: gb(vram) * hours }
    }

    fn is_none(&self) -> bool {
        self.cpu + self.ram + self.vram <= 0.0
    }

    /// As it is shown.
    fn rounded(self) -> Used {
        let r = |n: f64| (n * 1000.0).round() / 1000.0;
        Used { cpu: r(self.cpu), ram: r(self.ram), vram: r(self.vram) }
    }
}

impl std::ops::AddAssign for Used {
    fn add_assign(&mut self, o: Used) {
        self.cpu += o.cpu;
        self.ram += o.ram;
        self.vram += o.vram;
    }
}

/// What one of them used in an hour or a day.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// A session, [`USER`], or a service that was used past the queue.
    pub who: String,
    pub label: String,
    pub queued: bool,
    pub used: Used,
}

const USER: &str = "user";

/// What wasn't written down yet.
#[derive(Default)]
pub(super) struct Tally {
    /// By hour, who, and whether through the queue.
    sums: HashMap<(i64, String, bool), (String, Used)>,
    /// When the use outside was last measured.
    outside_at: i64,
    written_at: i64,
    /// The daemon whose sessions are counted.
    node: String,
}

impl Tally {
    pub fn of(node: String) -> Tally {
        Tally { node, ..Tally::default() }
    }

    pub fn counts(&self, now: i64) -> bool {
        self.outside_at > 0 && now - self.outside_at < GAP_MS
    }

    fn add(&mut self, now: i64, who: &str, label: &str, queued: bool, used: Used) {
        if used.is_none() {
            return;
        }
        let at = self.sums.entry((now / HOUR_MS, who.to_string(), queued)).or_default();
        at.0 = label.to_string();
        at.1 += used;
    }

    /// A job was measured. `before`: when it last was, and the CPU time then.
    pub fn job(&mut self, job: &Job, live: &Live, before: (i64, u64), now: i64) {
        if job.session.is_some() && job.node != self.node {
            return;
        }
        let (since, cpu_us) = match before {
            // A service's CPU time from before the job isn't the job's.
            (0, _) => match job.started_at {
                Some(at) if now - at <= FRESH_MS && job.request.in_service().is_none() => (at, 0),
                _ => return,
            },
            seen => seen,
        };
        if !self.counts(now) || now - since > GAP_MS {
            return;
        }
        let used = Used::over(now - since, live.cpu_us.saturating_sub(cpu_us), live.held, live.vram);
        self.add(now, job.session.as_deref().unwrap_or(USER), &job.owner, true, used);
    }

    fn write(&mut self, journal: &Journal, now: i64) -> Result<()> {
        let rows: Vec<(i64, Entry)> = self
            .sums
            .iter()
            .map(|((hour, who, queued), (label, used))| {
                (*hour, Entry { who: who.clone(), label: label.clone(), queued: *queued, used: *used })
            })
            .collect();
        journal.add_shares(&rows, now / HOUR_MS - KEEP_HOURS)?;
        self.sums.clear();
        self.written_at = now;
        Ok(())
    }
}

/// A live session whose processes are in a cgroup of its own.
#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub session: String,
    /// The process it was launched as.
    pub root: u32,
    pub cgroup: String,
}

/// What is known from the last count of the use outside the queue.
#[derive(Default)]
pub(super) struct Outside {
    at: i64,
    /// By cgroup, the CPU time of all in it and of each process of an agent.
    cpu: HashMap<String, (u64, HashMap<u32, u64>)>,
    containers: HashMap<String, Stranger>,
}

/// A container that no job has.
#[derive(Default)]
struct Stranger {
    whose: Option<String>,
    created_ms: i64,
    asked: u32,
}

/// Something to measure.
struct Source {
    who: String,
    cgroup: String,
    /// The process of the agent in it.
    agent: Option<u32>,
    /// When a container was made, by the host's clock.
    made_at: Option<i64>,
}

impl JobQueue {
    /// Count what sessions use outside the queue, every few seconds. `live`: how
    /// many sessions there are. `label` names one if it is this daemon's, and
    /// `by_folders` finds the one that works in the folders of a container.
    /// Blocking.
    pub fn count_outside(
        &self,
        live: usize,
        placed: &[Placed],
        label: impl Fn(&str) -> Option<String>,
        by_folders: impl Fn(&[String]) -> Option<String>,
    ) {
        let (now, Some(host)) = (self.now(), self.host.as_deref()) else { return };
        let mut seen = self.outside.lock();
        if now - seen.at < COUNT_EVERY_MS {
            return;
        }
        // Without cgroups of their own, what sessions use can't be told.
        if placed.is_empty() && live > 0 {
            return;
        }
        let (of_jobs, services, fresh_gpus) = {
            let owned = self.owned.lock();
            let Some(o) = owned.as_ref() else { return };
            let of_jobs: HashSet<String> = o.jobs.iter().flat_map(|j| &j.containers).map(|c| c.id.clone()).collect();
            let gpus = (now - o.gpus_at < COUNT_EVERY_MS).then(|| o.gpu_used.clone());
            (of_jobs, o.used_past_the_queue(now), gpus)
        };

        let mut sources: Vec<Source> = placed
            .iter()
            .map(|p| Source { who: p.session.clone(), cgroup: p.cgroup.clone(), agent: Some(p.root), made_at: None })
            .collect();
        let mut labels: HashMap<String, String> = HashMap::new();
        sources.extend(services.into_iter().map(|(name, cgroup)| {
            let who = format!("service:{name}");
            labels.insert(who.clone(), name);
            Source { who, cgroup, agent: None, made_at: None }
        }));
        sources.extend(strangers(host, &mut seen.containers, &of_jobs, now, &by_folders));

        let since = std::mem::replace(&mut seen.at, now);
        let known = std::mem::take(&mut seen.cpu);
        let nothing = (0, HashMap::new());
        let mut gpus = fresh_gpus;
        let mut out: Vec<(String, Used)> = Vec::new();
        for s in sources {
            let Some(g) = host.group(&s.cgroup) else { continue };
            let start = s.agent.and_then(|root| host.process_use(root)).map(|p| p.started_s);
            let (mut agent, mut work, mut held) = (HashMap::new(), s.agent.is_none(), 0);
            for &pid in g.pids.iter().filter(|_| s.agent.is_some()) {
                let Some(p) = host.process_use(pid) else { continue };
                // The agent is gone, so what is left is what it started.
                if start.is_some_and(|at| p.started_s <= at + AGENT_STARTS) {
                    agent.insert(pid, p.cpu_us);
                } else {
                    (work, held) = (true, held + host.process_held(pid));
                }
            }
            // Processes that share memory each count it, and the cgroup once. But
            // in the cgroup is also what the agent took.
            let held = if s.agent.is_some() { g.held.min(held) } else { g.held };
            let vram = if work {
                let gpus = gpus.get_or_insert_with(|| host.gpu_use());
                gpus.iter().filter(|u| g.pids.contains(&u.pid)).map(|u| u.bytes).sum()
            } else {
                0
            };
            // All of a container that wasn't there at the last count is new.
            let (from, before) = match (known.get(&s.cgroup), s.made_at) {
                (None, Some(at)) if at >= since => (at, Some(&nothing)),
                (before, _) => (since, before),
            };
            if let Some((all, of_agent)) = before.filter(|_| since > 0 && now - since < GAP_MS) {
                let agents: u64 = agent.iter().map(|(pid, us)| us.saturating_sub(*of_agent.get(pid).unwrap_or(us))).sum();
                let cpu = g.cpu_us.saturating_sub(*all).saturating_sub(agents);
                out.push((s.who, Used::over(now - from, cpu, held, vram)));
            }
            seen.cpu.insert(s.cgroup, (g.cpu_us, agent));
        }
        drop(seen);

        out.retain(|(who, used)| {
            if used.is_none() {
                return false;
            }
            if !labels.contains_key(who) {
                let Some(l) = label(who) else { return false };
                labels.insert(who.clone(), l);
            }
            true
        });
        let mut owned = self.owned.lock();
        let Some(o) = owned.as_mut() else { return };
        o.tally.outside_at = now;
        for (who, used) in out {
            o.tally.add(now, &who, &labels[&who], false, used);
        }
        if now - o.tally.written_at >= WRITE_EVERY_MS {
            if let Err(e) = o.tally.write(&o.journal, now) {
                tracing::warn!("the share of the queue can't be written down: {e:#}");
            }
        }
    }

    /// The share of the last `days` days, and of the last 24 hours by session.
    pub fn share(&self, days: u32) -> Answer<Value> {
        let now = self.now();
        self.host()?;
        let mut owned = self.owned.lock();
        let Some(o) = owned.as_mut() else {
            return Err(JobError::Off(self.off.lock().clone()));
        };
        o.tally.write(&o.journal, now).map_err(JobError::Failed)?;
        let hour = now / HOUR_MS;
        let by_day = o.journal.shares_by_day(days.clamp(1, 90)).map_err(JobError::Failed)?;
        let of_day = |(day, queued, outside): (String, Used, Used)| {
            json!({ "day": day, "queued": queued.rounded(), "outside": outside.rounded() })
        };
        // The hour that runs, and the 23 before it.
        let lately = o.journal.shares(hour - 23).map_err(JobError::Failed)?;
        let mut all = [Used::default(); 2];
        let mut who: BTreeMap<String, (String, [Used; 2])> = BTreeMap::new();
        for e in lately {
            let at = who.entry(e.who).or_default();
            at.0 = e.label;
            at.1[usize::from(!e.queued)] += e.used;
            all[usize::from(!e.queued)] += e.used;
        }
        let gpu: u64 = o.now.gpus.iter().map(|g| g.total).sum();
        let gb = |bytes: u64| (bytes as f64 / (1u64 << 30) as f64).max(1.0);
        // By how much of the machine it took.
        let weight = |u: &Used| u.cpu / f64::from(o.now.cpus.max(1)) + u.ram / gb(o.now.ram_total) + u.vram / gb(gpu);
        let mut who: Vec<_> = who.into_iter().filter(|(_, (_, u))| !u[1].rounded().is_none()).collect();
        who.sort_by(|a, b| weight(&b.1 .1[1]).total_cmp(&weight(&a.1 .1[1])));
        who.truncate(WHO_MOST);
        let who: Vec<Value> = who
            .into_iter()
            .map(|(id, (label, [queued, outside]))| {
                json!({
                    "session": (id != USER && !id.starts_with("service:")).then_some(&id),
                    "service": id.strip_prefix("service:"),
                    "label": label,
                    "queued": queued.rounded(),
                    "outside": outside.rounded(),
                })
            })
            .collect();
        Ok(json!({
            "counting": o.tally.counts(now),
            "last_24h": { "queued": all[0].rounded(), "outside": all[1].rounded() },
            "days": by_day.into_iter().map(of_day).collect::<Vec<_>>(),
            "who": who,
        }))
    }
}

impl Owned {
    /// Services that work for somebody who has no job for it.
    fn used_past_the_queue(&self, now: i64) -> Vec<(String, String)> {
        self.shared
            .known
            .iter()
            .filter(|(name, s)| {
                let has_job = self.jobs.iter().any(|j| {
                    matches!(j.state, State::Granted | State::Running) && j.request.service.as_ref() == Some(*name)
                });
                let fresh = now - s.at < 3 * COUNT_EVERY_MS;
                !has_job && fresh && s.queue.as_ref().is_ok_and(|q| q.iter().any(|p| p.running))
            })
            .filter_map(|(name, s)| Some((name.clone(), s.unit.as_ref()?.cgroup.clone())))
            .collect()
    }
}

/// The containers that sessions started without the queue, by session.
fn strangers(
    host: &dyn Host,
    known: &mut HashMap<String, Stranger>,
    of_jobs: &HashSet<String>,
    now: i64,
    by_folders: &impl Fn(&[String]) -> Option<String>,
) -> Vec<Source> {
    let there = host.containers_there();
    known.retain(|id, _| there.iter().any(|(t, _)| t == id));
    for (id, _) in &there {
        known.entry(id.clone()).or_default();
    }
    let open = |id: &str, s: &Stranger| s.whose.is_none() && s.asked < ASK_ABOUT && !of_jobs.contains(id);
    if known.iter().any(|(id, s)| open(id, s)) {
        // Unanswered, it was asked all the same: this isn't worth a wait each time.
        let listed = host.containers().unwrap_or_default();
        let commands = host.docker_commands(None);
        for (id, s) in known.iter_mut() {
            if !open(id, s) {
                continue;
            }
            s.asked += 1;
            let Some(c) = listed.iter().find(|c| c.id == *id) else { continue };
            s.created_ms = c.created_ms;
            if c.labels.contains_key(docker::LABEL) || now - c.created_ms > SERVES_AFTER_MS {
                s.asked = ASK_ABOUT;
                continue;
            }
            let by = commands.iter().filter_map(|cmd| Some((cmd.started(c)?, cmd.since_ms, cmd.pid))).max();
            let cgroup = by.and_then(|(_, _, pid)| host.cgroup_of(pid));
            s.whose = match cgroup.as_deref() {
                // The queue finds it at its next look.
                Some(c) if c.contains("/asm-job-") => None,
                Some(c) if sessions::session_in(c).is_some() => sessions::session_in(c).map(str::to_owned),
                _ => by_folders(&c.folders),
            };
        }
    }
    there
        .into_iter()
        .filter(|(id, _)| !of_jobs.contains(id))
        .filter_map(|(id, cgroup)| {
            let s = known.get(&id).filter(|s| now - s.created_ms <= SERVES_AFTER_MS)?;
            Some(Source { who: s.whose.clone()?, cgroup, agent: None, made_at: Some(s.created_ms) })
        })
        .collect()
}
