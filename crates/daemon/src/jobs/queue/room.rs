//! Jobs that outgrow what they declared: more while there is room, a pause
//! while there isn't, and the way out when every job waits
//! (docs/job-queue.md → When a job grows past its reservation).

use super::stops::{begin_stop, runs_again, thaw};
use super::*;

const RAM_STEP: u64 = 1 << 30;
/// Less than this isn't worth going on for.
const LEAST: u64 = 256 << 20;
/// A session hears of a pause that lasts.
const PAUSE_TOLD_MS: i64 = 15_000;
const STUCK: &str = "stuck";
const STUCK_COUNT: &str = "stuck_count";

/// Every running job is paused for want of room, and none is left to end.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) struct Stuck {
    /// A choice is made for one stuck state, and only while it lasts.
    pub n: i64,
    pub since: i64,
}

/// What jobs that are paused wait for: nothing new may take it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Starving {
    pub ram: Vec<i64>,
    /// GPU and job.
    pub vram: Vec<(String, i64)>,
}

fn step(ram: u64) -> u64 {
    (ram / 10).max(RAM_STEP)
}

/// The next reservation for a job with `ram` reserved that holds `held`, when
/// `room` is left beside it. `None`: not enough to be worth it.
fn grown(ram: u64, held: u64, room: u64) -> Option<u64> {
    let base = ram.max(held);
    let want = base + step(base);
    if ceiling(want) - ceiling(ram) <= room {
        return Some(want);
    }
    // What there is. A ceiling rises by at most 11 for every 10.
    let more = (room / 11 * 10).checked_sub(base - ram)?;
    (more >= LEAST).then_some(base + more)
}

fn waits_for_room(j: &Job) -> bool {
    j.state == State::Running
        && j.stop.is_none()
        && matches!(&j.pause, Some(p) if matches!(p.why, PauseWhy::Room { .. }))
}

fn paused_by_user(j: &Job) -> bool {
    matches!(&j.pause, Some(p) if p.why == PauseWhy::User)
}

/// What a person can do about jobs that all wait, worked out beforehand.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Way {
    pub num: i64,
    /// What stopping it frees.
    pub frees: u64,
    /// The job that goes on then, and how large it can get.
    pub other: i64,
    pub other_to: u64,
    /// The one the queue would stop.
    pub picked: bool,
    /// Whether the reserve alone lets this one go on, and how much that gives.
    pub reserve: Option<u64>,
}

impl Owned {
    /// The jobs that wait for RAM, as large as they would go on: with those,
    /// only small ones start. `None` when nothing may start, because no other
    /// job is left that could end and make room. Small ones would then only put
    /// off what is done about that ([`Self::look_for_stuck`]).
    pub(super) fn growing(&self, limits: &Limits) -> Option<Vec<Running>> {
        let mut running = self.running();
        let waits = |r: &Running| self.starving.ram.contains(&r.num);
        if !running.iter().any(waits) {
            return Some(Vec::new());
        }
        let ends = |r: &Running| !waits(r) && limits.small.size(r.declared, &r.need).is_none();
        if !running.iter().any(ends) {
            return None;
        }
        running.retain(waits);
        for r in &mut running {
            let held = r.declared.map_or(r.held_ram, |_| ceiling(r.held_ram));
            r.need.ram = r.need.ram.max(held) + LEAST;
        }
        Some(running)
    }

    /// Give jobs that outgrew their reservation more, or stop them from
    /// growing. The one that started first is served first: split evenly, the
    /// room could leave each of them short.
    pub(super) fn settle_overruns(&mut self, host: &dyn Host, set: &Settings, now: i64) {
        self.starving = Starving::default();
        let mut line: Vec<(Option<i64>, i64)> = self
            .jobs
            .iter()
            .filter(|j| j.state == State::Running && j.stop.is_none() && !paused_by_user(j))
            .map(|j| (j.started_at, j.num))
            .collect();
        line.sort_unstable();
        // The next step of every earlier job that has outgrown its size. A
        // later one gets what is left beside that.
        let mut kept = 0;
        let mut sinking = None;
        for (_, num) in line {
            let running = self.running();
            let ram_room = if self.starving.ram.is_empty() {
                self.now.ram_room(&running, &set.limits).saturating_sub(kept)
            } else {
                0
            };
            let Some(job) = self.jobs.iter_mut().find(|j| j.num == num) else { continue };
            let Some(live) = self.live.get_mut(&num).filter(|l| l.measured_at > 0) else { continue };
            let Some(cgroup) = job.cgroup.clone() else { continue };
            let (waited_ram, waited_vram) = match job.pause.as_ref().map(|p| p.why) {
                Some(PauseWhy::Room { ram, vram }) => (ram, vram),
                _ => (false, false),
            };
            let mut short = (false, false);
            // A service holds more than one job brought there, and only while
            // it works for this one is what it takes this one's. Of a GPU's
            // memory it takes what is free, and makes do with less when that
            // is short.
            let in_service = job.request.in_service().map(str::to_owned);
            let (mut over_ram, mut over_vram) = (live.held > job.ram, live.vram > job.vram);
            if let (Some(_), Some(at)) = (&in_service, &job.at_service) {
                over_ram &= live.mine && live.held > at.base_ram;
                over_vram = false;
            }

            if over_ram || waited_ram {
                match grown(job.ram, live.held, ram_room) {
                    None => short.0 = true,
                    Some(ram) => match limit(host, job, ram) {
                        Ok(()) => {
                            let from = std::mem::replace(&mut job.ram, ram);
                            // Not for every step of a job that grows steadily.
                            if job.ram_told == 0 || ram >= job.ram_told + job.ram_told / 4 {
                                job.ram_told = ram;
                                job.notices.push(format!(
                                    "it grew past {} of RAM; its reservation is now {}",
                                    size(from),
                                    size(ram)
                                ));
                            }
                        }
                        Err(e) => tracing::debug!("job {} keeps its limits: {e:#}", job.in_log()),
                    },
                }
            }

            if over_vram || waited_vram {
                if job.gpu.is_none() {
                    job.gpu = live.gpu.clone();
                    job.notices.push(
                        "it uses GPU memory and declared none, so the queue didn't count on it. Declare \
                         it with --vram next time"
                            .into(),
                    );
                }
                let gpu = job.gpu.clone().unwrap_or_default();
                let taken = self.starving.vram.iter().any(|(g, _)| *g == gpu);
                let left = self.now.gpus.iter().find(|g| g.uuid == gpu).map_or(0, |g| {
                    g.free.saturating_sub(self.now.vram_owed(&gpu, &running))
                });
                // What it took is taken. It may go on unless that came out of
                // the reserve, or of what another was promised.
                let need = set.limits.reserve_vram + if waited_vram { LEAST } else { 0 };
                if left >= need && !taken {
                    let base = job.vram.max(live.vram);
                    let from = job.vram;
                    job.vram = base + (base / 10).max(LEAST).min(left - set.limits.reserve_vram);
                    if from > 0 {
                        job.notices.push(format!(
                            "it grew past {} of GPU memory; its reservation is now {}",
                            size(from),
                            size(job.vram)
                        ));
                    }
                } else {
                    short.1 = true;
                    self.starving.vram.push((gpu, num));
                }
            }

            if short.0 {
                self.starving.ram.push(num);
            }
            if job.ram_told > 0 {
                kept += ceiling(job.ram + step(job.ram)) - ceiling(job.ram);
            }
            if let (Some(service), Some(at)) = (&in_service, job.at_service.as_mut()) {
                if !(short.0 || short.1) {
                    at.short_since = None;
                } else if at.short_since.is_none() {
                    at.short_since = Some(now);
                    let text = format!(
                        "{service} has outgrown the {} it reserved, and there is no room for more. A service \
                         isn't paused, so nothing new starts, and if free memory falls under {}, this job's \
                         prompts are taken out",
                        reserved(job),
                        size(set.floor)
                    );
                    job.notices.push(text.clone());
                    if let Some(session) = &job.session {
                        let text = format!("ASM job queue: job {}: {text}.", job.title());
                        if let Err(e) = self.journal.post(&job.node, session, &text) {
                            tracing::warn!("a session won't hear that its job outgrew its size: {e:#}");
                        }
                    }
                }
                if short.0 && self.now.ram_free < set.floor {
                    sinking = Some(num);
                }
                continue;
            }
            let why = PauseWhy::Room { ram: short.0, vram: short.1 };
            match (&mut job.pause, short.0 || short.1) {
                (Some(p), true) => p.why = why,
                (Some(_), false) => {
                    thaw(job, live, host, &cgroup, now);
                    if job.pause.is_none() {
                        job.notices.push(format!("there is room again: it goes on, with {} reserved", reserved(job)));
                        tracing::info!("job {} goes on", job.in_log());
                    }
                }
                (None, true) => match host.freeze(&cgroup, true) {
                    Ok(()) => {
                        live.frozen = true;
                        job.pause = Some(Pause { at: now, why });
                        job.notices.push(format!(
                            "it outgrew the {} it has reserved, and there is no room for more: it is \
                             paused. It keeps what it holds and goes on by itself when there is room",
                            reserved(job)
                        ));
                        tracing::info!("job {} is paused for want of room", job.in_log());
                    }
                    Err(e) => tracing::warn!("job {} can't be paused: {e:#}", job.in_log()),
                },
                (None, false) => {}
            }
        }
        if let Some(num) = sinking {
            let main_runs = self.live.get(&num).is_some_and(|l| l.main_runs);
            if let Some(job) = self.jobs.iter_mut().find(|j| j.num == num) {
                begin_stop(job, main_runs, StopWhy::Floor, false, 0, set, now);
            }
        }
    }

    /// See whether anything is left that could end and make room, and find a
    /// way out if not.
    pub(super) fn look_for_stuck(&mut self, set: &Settings, now: i64) {
        let there = self
            .jobs
            .iter()
            .filter(|j| matches!(j.state, State::Granted | State::Running))
            .count();
        let waiting = self.jobs.iter().filter(|j| waits_for_room(j)).count();
        let all = waiting > 0 && waiting == there;
        if !(all && waiting > 1) {
            if self.stuck.take().is_some() {
                self.note(STUCK, None);
            }
            if all {
                self.give_up_on_the_impossible(set, now);
            }
            return;
        }
        let stuck = match self.stuck {
            Some(s) => s,
            None => {
                let last = self.journal.note(STUCK_COUNT).ok().flatten();
                let n = last.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0) + 1;
                let s = Stuck { n, since: now };
                self.note(STUCK_COUNT, Some(&n.to_string()));
                self.note(STUCK, serde_json::to_string(&s).ok().as_deref());
                tracing::warn!("every running job waits for room, and none is left to end");
                s
            }
        };
        self.stuck = Some(stuck);
        let due = match set.on_stuck {
            OnStuck::Ask => false,
            OnStuck::Stop => true,
            OnStuck::AskThenStop => now - stuck.since >= set.stuck_wait_ms,
        };
        if due {
            if let Some(way) = self.ways(set).into_iter().find(|w| w.picked) {
                self.make_way(way.num, way.other, StopWhy::Stuck(way.other), set, now);
            }
        }
    }

    pub(super) fn note(&self, name: &str, value: Option<&str>) {
        if let Err(e) = self.journal.set_note(name, value) {
            tracing::warn!("the job journal didn't take a note: {e:#}");
        }
    }

    pub(super) fn stuck_as_noted(journal: &Journal) -> Option<Stuck> {
        serde_json::from_str(&journal.note(STUCK).ok()??).ok()
    }

    /// The jobs that all wait, with what stopping each would do. The queue
    /// picks one that can resume before one that can't, and then the one that
    /// has lost the least work.
    pub(super) fn ways(&self, set: &Settings) -> Vec<Way> {
        let mut jobs: Vec<&Job> = self.jobs.iter().filter(|j| waits_for_room(j)).collect();
        jobs.sort_by_key(|j| (j.started_at, j.num));
        let pick = jobs
            .iter()
            .max_by_key(|j| (runs_again(j) && j.request.resumable, j.started_at, j.num))
            .map(|j| j.num);
        let running = self.running();
        let bare = Limits { reserve_ram: 0, ..set.limits.clone() };
        let held = |n: i64| self.live.get(&n).map_or(0, |l| l.held);
        jobs.iter()
            .filter_map(|j| {
                let other = jobs.iter().find(|o| o.num != j.num)?;
                let owed: u64 = running.iter().map(|r| r.need.ram.saturating_sub(r.held_ram)).sum();
                let owed_to = |x: &Job| ceiling(x.ram).saturating_sub(held(x.num));
                let left = self.now.ram_free.saturating_sub(owed);
                let after = (left + owed_to(j) + owed_to(other) + held(j.num)).saturating_sub(set.limits.reserve_ram);
                let only_reserve = matches!(j.pause.as_ref().map(|p| p.why), Some(PauseWhy::Room { vram: false, .. }));
                let room = self.now.ram_room(&running, &bare);
                Some(Way {
                    num: j.num,
                    frees: held(j.num),
                    other: other.num,
                    other_to: (held(other.num) + after) / 11 * 10,
                    picked: Some(j.num) == pick,
                    reserve: only_reserve
                        .then(|| grown(j.ram, held(j.num), room))
                        .flatten()
                        .map(|to| to - j.ram),
                })
            })
            .collect()
    }

    /// Stop `num` so that `other` can go on.
    pub(super) fn make_way(&mut self, num: i64, other: i64, why: StopWhy, set: &Settings, now: i64) {
        let lend = self.to_lend(set);
        let main_runs = self.live.get(&num).is_some_and(|l| l.main_runs);
        if let Some(job) = self.jobs.iter_mut().find(|j| j.num == num) {
            begin_stop(job, main_runs, why, true, lend, set, now);
            tracing::info!("job {num} makes way for job {other}");
        }
    }

    /// RAM a job may take while it saves: what is free and owed to nobody, the
    /// reserve included, down to what keeps the machine itself alive.
    pub(super) fn to_lend(&self, set: &Settings) -> u64 {
        let least = Limits { reserve_ram: set.floor, ..set.limits.clone() };
        self.now.ram_room(&self.running(), &least)
    }

    /// The only job waits, and even an empty machine couldn't give it more.
    fn give_up_on_the_impossible(&mut self, set: &Settings, now: i64) {
        let most = self.now.ram_total.saturating_sub(set.limits.reserve_ram);
        let gpu_most = |uuid: &Option<String>| {
            let g = self.now.gpus.iter().find(|g| Some(&g.uuid) == uuid.as_ref());
            g.map_or(u64::MAX, |g| g.total.saturating_sub(set.limits.reserve_vram))
        };
        let num = self.jobs.iter().filter(|j| waits_for_room(j)).find_map(|j| {
            let PauseWhy::Room { ram, vram } = j.pause.as_ref()?.why else { return None };
            let never = (ram && ceiling(j.ram + LEAST) > most) || (vram && j.vram + LEAST > gpu_most(&j.gpu));
            never.then_some(j.num)
        });
        if let Some(num) = num {
            let lend = self.to_lend(set);
            let main_runs = self.live.get(&num).is_some_and(|l| l.main_runs);
            if let Some(job) = self.jobs.iter_mut().find(|j| j.num == num) {
                begin_stop(job, main_runs, StopWhy::TooBig, false, lend, set, now);
            }
        }
    }

    /// Low-priority jobs whose TTL is over while another waits for just what
    /// they hold, and which one that is.
    pub(super) fn yields(&self, set: &Settings, now: i64) -> HashMap<i64, i64> {
        let mut out = HashMap::new();
        let running = self.running();
        let candidates = self.jobs.iter().filter(|j| {
            j.state == State::Running
                && j.request.priority < 0
                && j.request.resumable
                && !j.gave_way_unsaved
                && j.stop.is_none()
                && j.pause.is_none()
                && j.review.is_none()
                && j.main_exited_at.is_none()
                && j.ttl_due.is_some_and(|due| now >= due)
        });
        for j in candidates {
            let held = self.live.get(&j.num).cloned().unwrap_or_default();
            let mut without = self.now.clone();
            let in_service = j.request.in_service().is_some();
            // A service keeps what it holds. What gets free there is its turn.
            if !in_service {
                without.ram_free += held.held;
                for g in without.gpus.iter_mut().filter(|g| Some(&g.uuid) == j.gpu.as_ref()) {
                    g.free += held.vram;
                }
            }
            let kept_out: Vec<i64> = self.waiting().iter().filter(|w| w.held).map(|w| w.num).collect();
            let others: Vec<Running> = running.iter().filter(|r| r.num != j.num).cloned().collect();
            let queue = admit::order(&self.now, &running, &self.waiting_but(Some(j.num)), &set.limits, now);
            let first = queue.iter().find(|w| {
                !w.held
                    && w.priority >= j.request.priority
                    && (kept_out.contains(&w.num)
                        || !self.now.shortfall(&w.need, &running, &set.limits).0.is_empty())
                    && without.shortfall(&w.need, &others, &set.limits).0.is_empty()
            });
            if let Some(w) = first {
                out.insert(j.num, w.num);
                // One at a time: the next may not be needed any more.
                break;
            }
        }
        out
    }

    /// What to type into the session of a job that is paused for want of room.
    /// Once for a job, and once more when nothing is left that could end.
    pub(super) fn pause_text(&self, j: &Job, set: &Settings, now: i64) -> Option<(String, i64)> {
        if !waits_for_room(j) {
            return None;
        }
        let n = self.stuck.map_or(0, |s| s.n);
        let due = match j.pause_told {
            None => n > 0 || now - j.pause.as_ref()?.at >= PAUSE_TOLD_MS,
            Some(told) => n > 0 && told != n,
        };
        if !due {
            return None;
        }
        let live = self.live.get(&j.num)?;
        let mut s = format!(
            "job {} is paused: it outgrew the {} it has reserved, holds {} of RAM, and there is no room \
             for more. It goes on by itself when there is room.",
            j.title(),
            reserved(j),
            size(live.held)
        );
        if n > 0 {
            s += " But every running job waits like this, so none will end by itself.";
            s += &match set.on_stuck {
                OnStuck::AskThenStop => format!(
                    " Unless the user decides, one of them is stopped in {}.",
                    duration((self.stuck?.since + set.stuck_wait_ms - now).max(0))
                ),
                OnStuck::Ask => " The user is asked which one to stop.".into(),
                OnStuck::Stop => " One of them is being stopped.".into(),
            };
        }
        let num = j.num;
        let next = self.next_size(j, Size::default(), &set.limits).ok().filter(|_| live.main_runs);
        s += &match next {
            Some(next) => format!(
                " You can wait. Or give back what it holds: `job cancel {num} --requeue` puts it back in line \
                 for {}, or for what you say with --ram, and it runs again {}. `job cancel {num}` if it isn't \
                 needed.",
                reserved(&next.of(j)),
                if j.request.resumable { "from its checkpoint" } else { "from the start" }
            ),
            None => format!(" You can wait, or `job cancel {num}`."),
        };
        Some((s, n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const GB: u64 = 1 << 30;

    #[test]
    fn a_reservation_grows_by_a_step_or_by_what_there_is() {
        assert_eq!(grown(10 * GB, 10 * GB + 1, 60 * GB), Some(11 * GB + 1));
        assert_eq!(grown(40 * GB, 40 * GB, 60 * GB), Some(44 * GB));
        let part = grown(40 * GB, 41 * GB, 3 * GB).unwrap();
        assert!(part > 41 * GB && ceiling(part) - ceiling(40 * GB) <= 3 * GB, "{part}");
        assert_eq!(grown(40 * GB, 40 * GB, 200 << 20), None, "not worth going on for");
        assert_eq!(grown(40 * GB, 43 * GB, 3 * GB), None, "it has taken that much already");
        assert_eq!(grown(GB, GB, 0), None);
    }
}
