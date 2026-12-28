//! The Docker containers of running jobs (docs/job-queue.md → Containers).

use super::super::docker::{self, Container, DockerCommand, Link, Tell};
use super::super::job::JobContainer;
use super::*;

/// How long a new container is looked at. Docker lists one a moment after its
/// cgroup is there.
const NEW_FOR_MS: i64 = 5_000;
/// Asking takes Docker some 30 ms, and the queue may look many times a second.
const ASK_AGAIN_MS: i64 = 1_000;
/// It didn't answer.
const SILENT_FOR_MS: i64 = 30_000;
const TELL_AGAIN_MS: i64 = 5_000;

/// Which containers were looked at, so that Docker is asked only about new ones.
#[derive(Default, Clone)]
pub(super) struct Known {
    /// Since when each is known.
    since: HashMap<String, (i64, Stage)>,
    ask_after: i64,
    silent_until: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    New,
    /// Docker was asked, and may not have known it yet.
    Asked,
    /// It is a job's, or no job's.
    Settled,
}

/// A running job, as far as its containers go.
pub(super) struct Of {
    pub num: i64,
    pub unit: String,
    pub started_at: i64,
    pub containers: Vec<JobContainer>,
}

/// What a look at the machine found of them.
#[derive(Default)]
pub(super) struct Found {
    known: Option<Known>,
    /// By job, those it had and new ones. `None`: it is gone.
    of: HashMap<i64, Vec<(JobContainer, Option<Group>)>>,
}

/// One of a job's containers, as it was last measured.
#[derive(Debug, Clone, Default)]
pub(super) struct Measured {
    pub held: u64,
    pub cpu_us: u64,
    pub pids: Vec<u32>,
}

/// Look for the containers of these jobs. After their processes were read: a
/// `docker` command is there before its container.
pub(super) fn find(host: &dyn Host, jobs: Vec<Of>, groups: &HashMap<i64, Option<Group>>, mut known: Known, now: i64) -> Found {
    if jobs.is_empty() {
        return Found::default();
    }
    let there = host.containers_there();
    known.since.retain(|id, _| there.iter().any(|(t, _)| t == id));
    for (id, _) in &there {
        known.since.entry(id.clone()).or_insert((now, Stage::New));
    }
    for c in jobs.iter().flat_map(|j| &j.containers) {
        if let Some(k) = known.since.get_mut(&c.id) {
            k.1 = Stage::Settled;
        }
    }
    let any = |stage: Stage| known.since.values().any(|(_, s)| *s == stage);
    let ask = any(Stage::New) || (any(Stage::Asked) && now >= known.ask_after);
    let mut new = Vec::new();
    if ask && now >= known.silent_until {
        match host.containers() {
            Ok(listed) => {
                let open: Vec<&Container> =
                    listed.iter().filter(|c| known.since.get(&c.id).is_some_and(|k| k.1 != Stage::Settled)).collect();
                let commands: Vec<(i64, DockerCommand)> = if open.is_empty() {
                    Vec::new()
                } else {
                    let pids = |j: &Of| groups.get(&j.num).cloned().flatten().map(|g| g.pids).unwrap_or_default();
                    jobs.iter()
                        .flat_map(|j| host.docker_commands(Some(&pids(j))).into_iter().map(|c| (j.num, c)))
                        .collect()
                };
                new = link(&open, &jobs, &commands, &there);
                // Older than every job that runs, so also than any to come.
                let first = jobs.iter().map(|j| j.started_at).min().unwrap_or(now);
                let old = open.iter().filter(|c| c.created_ms + 999 < first).map(|c| &c.id);
                for id in new.iter().map(|(_, c)| &c.id).chain(old) {
                    known.since.insert(id.clone(), (now, Stage::Settled));
                }
                for (since, stage) in known.since.values_mut() {
                    if *stage != Stage::Settled {
                        *stage = if now - *since >= NEW_FOR_MS { Stage::Settled } else { Stage::Asked };
                    }
                }
                known.ask_after = now + ASK_AGAIN_MS;
            }
            Err(e) => {
                tracing::warn!("can't tell whether new containers belong to jobs: {e:#}");
                known.silent_until = now + SILENT_FOR_MS;
            }
        }
    }
    let mut of: HashMap<i64, Vec<(JobContainer, Option<Group>)>> = HashMap::new();
    let had = jobs.into_iter().flat_map(|j| j.containers.into_iter().map(move |c| (j.num, c)));
    for (num, c) in had.chain(new) {
        let group = host.group(&c.cgroup);
        of.entry(num).or_default().push((c, group));
    }
    Found { known: Some(known), of }
}

fn link(open: &[&Container], jobs: &[Of], commands: &[(i64, DockerCommand)], there: &[(String, String)]) -> Vec<(i64, JobContainer)> {
    let mut out: Vec<(i64, JobContainer)> = Vec::new();
    for c in open {
        let labelled = c.labels.get(docker::LABEL).and_then(|l| jobs.iter().find(|j| j.unit == *l));
        let had = |pid: u32| jobs.iter().flat_map(|j| &j.containers).chain(out.iter().map(|(_, c)| c)).any(|c| !c.sure && c.by == pid);
        let started = || {
            commands
                .iter()
                .filter_map(|(num, cmd)| Some((cmd.started(c)?, cmd.since_ms, *num, cmd.pid)))
                // One command, one container.
                .filter(|(how, _, _, pid)| *how == Link::Sure || !had(*pid))
                .max()
        };
        let (num, by, sure) = match (labelled, started()) {
            (Some(j), _) if c.created_ms + 999 >= j.started_at => (j.num, 0, true),
            (_, Some((how, _, num, pid))) => (num, pid, how == Link::Sure),
            _ => continue,
        };
        let Some((_, cgroup)) = there.iter().find(|(id, _)| *id == c.id) else { continue };
        out.push((
            num,
            JobContainer { id: c.id.clone(), name: c.name.clone(), cgroup: cgroup.clone(), by, sure, paused: false },
        ));
    }
    out
}

impl Owned {
    pub(super) fn with_containers(&self) -> (Vec<Of>, Known) {
        let jobs = self
            .jobs
            .iter()
            // Of a job in a service, the service's own size counts.
            .filter(|j| j.state == State::Running && j.request.in_service().is_none())
            .map(|j| Of {
                num: j.num,
                unit: j.unit(),
                started_at: j.started_at.unwrap_or(0),
                containers: j.containers.clone(),
            })
            .collect();
        (jobs, self.containers.clone())
    }
}

impl Found {
    pub(super) fn known(&mut self) -> Option<Known> {
        self.known.take()
    }

    /// What a job's processes and its containers come to. `own`: its
    /// processes. `None`: nothing of it is left.
    pub(super) fn add_to(&mut self, job: &mut Job, live: &mut Live, own: Option<Group>) -> Option<Group> {
        for (c, _) in self.of.get(&job.num).into_iter().flatten() {
            if !job.containers.iter().any(|had| had.id == c.id) {
                tracing::info!(container = %c.name, sure = c.sure, "job {} has a container", job.in_log());
                job.containers.push(c.clone());
            }
        }
        let mut groups = self.of.remove(&job.num).unwrap_or_default();
        let mut sum = own.clone().unwrap_or_default();
        match &own {
            Some(g) => live.own_cpu_us = g.cpu_us,
            None => sum.cpu_us = live.own_cpu_us,
        }
        sum.cpu_us += job.containers_cpu_us;
        let measured = &mut live.containers;
        let gone_cpu = &mut job.containers_cpu_us;
        job.containers.retain(|c| {
            let seen = groups.iter_mut().find(|(g, _)| g.id == c.id).map(|(_, group)| group.take());
            // One that only looks like it is the job's while its command runs.
            let stays = c.sure || own.as_ref().is_some_and(|g| g.pids.contains(&c.by));
            let Some(g) = seen.flatten().filter(|_| stays) else {
                let used = measured.remove(&c.id).map_or(0, |m| m.cpu_us);
                *gone_cpu += used;
                sum.cpu_us += used;
                return false;
            };
            sum.held += g.held;
            sum.cpu_us += g.cpu_us;
            sum.pids.extend(&g.pids);
            measured.insert(c.id.clone(), Measured { held: g.held, cpu_us: g.cpu_us, pids: g.pids });
            true
        });
        (own.is_some() || job.containers.iter().any(|c| c.sure)).then_some(sum)
    }
}

/// Pause or let go on what a job runs in containers, as the job itself.
pub(super) fn follow_pause(job: &mut Job, host: &dyn Host, on: bool) {
    let title = job.in_log();
    for c in job.containers.iter_mut().filter(|c| c.sure && c.paused != on) {
        match host.tell_container(&c.id, if on { Tell::Pause } else { Tell::GoOn }) {
            Ok(()) => c.paused = on,
            Err(e) => {
                tracing::warn!("job {title}: its container {} can't be paused or go on: {e:#}", c.name);
                return;
            }
        }
    }
}

/// End those that no `docker` command of the job passes a signal on to.
pub(super) fn end_containers(job: &Job, live: &Live, host: &dyn Host) {
    tell(job, host, Tell::End, |c| !live.pids.contains(&c.by));
}

pub(super) fn kill_containers(job: &Job, live: &mut Live, host: &dyn Host, now: i64) {
    if now - live.containers_told_at >= TELL_AGAIN_MS {
        live.containers_told_at = now;
        tell(job, host, Tell::Kill, |_| true);
    }
}

fn tell(job: &Job, host: &dyn Host, what: Tell, which: impl Fn(&JobContainer) -> bool) {
    for c in job.containers.iter().filter(|c| c.sure && which(c)) {
        if let Err(e) = host.tell_container(&c.id, what) {
            tracing::warn!("job {}: its container {} can't be stopped: {e:#}", job.in_log(), c.name);
            return;
        }
    }
}

/// `box-a (1.6 GB), box-b (900 MB)`.
pub(super) fn listed(job: &Job, live: &Live) -> String {
    let one = |c: &JobContainer| format!("{} ({})", c.name, size(live.containers.get(&c.id).map_or(0, |m| m.held)));
    let mut s: Vec<String> = job.containers.iter().take(5).map(one).collect();
    if job.containers.len() > 5 {
        s.push(format!("and {} more", job.containers.len() - 5));
    }
    s.join(", ")
}

/// A container that no job has, and what there is to tell whose it is.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Stray {
    pub name: String,
    /// The `docker` command that started it, if it still runs.
    pub by: Option<u32>,
    /// The host's folders in it.
    pub folders: Vec<String>,
}

pub(super) fn stray(host: &dyn Host, cgroup: &str) -> Option<Stray> {
    let (id, _) = host.containers_there().into_iter().find(|(_, c)| in_cgroup(cgroup, Some(c)))?;
    let c = host.containers().ok()?.into_iter().find(|c| c.id == id)?;
    let by = host.docker_commands(None).iter().filter_map(|cmd| Some((cmd.started(&c)?, cmd.since_ms, cmd.pid))).max();
    Some(Stray { name: c.name, by: by.map(|(_, _, pid)| pid), folders: c.folders })
}
