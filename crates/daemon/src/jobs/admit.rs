//! Which queued job starts next: the admission rule and the order, with no
//! I/O (docs/job-queue.md → Admission).
//!
//! RAM and GPU memory are admitted strictly: a job starts when what it may
//! come to hold fits into what is free now, less what running jobs may still
//! take, less a reserve. CPUs and GPU compute can't kill anything, so they are
//! only counted. A job gets everything it asked for at once, or waits.

use std::collections::HashMap;

/// The least margin between a job's declared RAM and its hard ceiling.
const MIN_MARGIN: u64 = 512 << 20;

/// The most RAM the kernel lets a job hold: what it declared plus 10%, and at
/// least [`MIN_MARGIN`]. Admission counts jobs up to it, so what is admitted
/// can't add up to more than the host has.
pub fn ceiling(ram: u64) -> u64 {
    ram.saturating_add((ram / 10).max(MIN_MARGIN))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    pub reserve_ram: u64,
    pub reserve_vram: u64,
    pub reserve_cpus: u32,
    pub gpu_shared_max: usize,
    pub head_wait_ms: i64,
    pub small: Small,
}

/// Which jobs start past the line.
#[derive(Debug, Clone, PartialEq)]
pub struct Small {
    /// The most one declares. 0: every job waits in line.
    pub ram: u64,
    pub cpus: u32,
    /// The most that all small jobs that run have declared together.
    pub all_ram: u64,
    /// The RAM that stays free beside them, in place of the reserve.
    pub floor: u64,
}

impl Limits {
    /// Without what is kept back.
    pub fn bare(&self) -> Limits {
        Limits {
            reserve_ram: 0,
            reserve_vram: 0,
            reserve_cpus: 0,
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct HostNow {
    pub ram_total: u64,
    pub ram_free: u64,
    pub cpus: u32,
    pub gpus: Vec<GpuNow>,
}

#[derive(Debug, Clone, Default)]
pub struct GpuNow {
    pub uuid: String,
    pub name: String,
    pub total: u64,
    pub free: u64,
}

/// What a job asks for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Need {
    /// Its hard ceiling, not what it declared.
    pub ram: u64,
    pub vram: u64,
    pub cpus: u32,
    pub exclusive: bool,
    /// Only this GPU will do: the one the job's service is on.
    pub on: Option<String>,
}

impl Need {
    fn takes(&self, g: &GpuNow) -> bool {
        self.on.as_ref().is_none_or(|uuid| *uuid == g.uuid)
    }

    pub fn gpu(&self) -> bool {
        self.vram > 0 || self.exclusive
    }
}

#[derive(Debug, Clone)]
pub struct Running {
    pub num: i64,
    pub session: String,
    pub need: Need,
    pub held_ram: u64,
    pub held_vram: u64,
    /// The GPU it was given, if it asked for one.
    pub gpu: Option<String>,
    /// The RAM it declared, without the margin. `None`: it works in a service,
    /// and is never a small job.
    pub declared: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Waiting {
    pub num: i64,
    pub session: String,
    pub need: Need,
    pub priority: i32,
    pub queued_at: i64,
    /// Held by the user: keeps its place and isn't started.
    pub held: bool,
    /// Where the user put it. Placed jobs come first, lowest first.
    pub placed: Option<i64>,
    /// The RAM it declared, without the margin. `None`: it works in a service,
    /// and is never a small job.
    pub declared: Option<u64>,
}

/// A resource a job is short of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Short {
    Ram,
    Vram,
    Cpus,
    /// The GPU is taken: by an exclusive job, or by as many as may share it.
    Gpu,
}

/// What a job lacks now, by how much. Empty: it fits.
pub type Shortfall = Vec<(Short, u64)>;

#[derive(Debug, Clone, PartialEq)]
pub struct Grant {
    pub num: i64,
    pub gpu: Option<String>,
}

impl Small {
    /// What a job declared, if it is a small one. One that has grown out of that
    /// got its room as any other job does.
    pub fn size(&self, declared: Option<u64>, need: &Need) -> Option<u64> {
        declared.filter(|&ram| ram <= self.ram && self.ram > 0 && need.cpus <= self.cpus && !need.gpu())
    }
}

impl HostNow {
    /// Why this host could never run `need`, however empty it is.
    pub fn never(&self, need: &Need, limits: &Limits) -> Option<String> {
        use super::units::size;
        let ram = self.ram_total.saturating_sub(limits.reserve_ram);
        if need.ram > ram {
            return Some(format!(
                "it needs up to {} of RAM (what it declared plus 10%), and this host has {} to hand out",
                size(need.ram),
                size(ram)
            ));
        }
        let cpus = self.cpu_budget(limits);
        if need.cpus > cpus {
            return Some(format!(
                "it asks for {} CPUs, and this host has {cpus} to hand out",
                need.cpus
            ));
        }
        if need.gpu() {
            let Some(most) = self
                .gpus
                .iter()
                .filter(|g| need.takes(g))
                .map(|g| g.total.saturating_sub(limits.reserve_vram))
                .max()
            else {
                return Some("it asks for a GPU, and this host has none that ASM can see".into());
            };
            if need.vram > most {
                return Some(format!(
                    "it asks for {} of GPU memory, and the largest GPU here has {} to hand out",
                    size(need.vram),
                    size(most)
                ));
            }
        }
        None
    }

    /// CPUs the queue hands out. A small host still hands out one.
    pub fn cpu_budget(&self, limits: &Limits) -> u32 {
        self.cpus.saturating_sub(limits.reserve_cpus).max(1)
    }

    /// RAM that is free, owed to nobody and not kept back.
    pub fn ram_room(&self, running: &[Running], limits: &Limits) -> u64 {
        let owed: u64 = running
            .iter()
            .map(|r| r.need.ram.saturating_sub(r.held_ram))
            .sum();
        self.ram_free
            .saturating_sub(owed)
            .saturating_sub(limits.reserve_ram)
    }

    pub fn vram_room(&self, gpu: &GpuNow, running: &[Running], limits: &Limits) -> u64 {
        gpu.free
            .saturating_sub(self.vram_owed(&gpu.uuid, running))
            .saturating_sub(limits.reserve_vram)
    }

    /// What jobs on this GPU have reserved and don't hold yet.
    pub fn vram_owed(&self, uuid: &str, running: &[Running]) -> u64 {
        on_gpu(running, uuid)
            .map(|r| r.need.vram.saturating_sub(r.held_vram))
            .sum()
    }

    /// What `need` lacks beside `running`, and the GPU it would get.
    pub fn shortfall(
        &self,
        need: &Need,
        running: &[Running],
        limits: &Limits,
    ) -> (Shortfall, Option<String>) {
        let mut short = Vec::new();
        let ram = self.ram_room(running, limits);
        if need.ram > ram {
            short.push((Short::Ram, need.ram - ram));
        }
        let asked: u32 = running.iter().map(|r| r.need.cpus).sum();
        let cpus = self.cpu_budget(limits).saturating_sub(asked);
        if need.cpus > cpus {
            short.push((Short::Cpus, u64::from(need.cpus - cpus)));
        }
        let mut given = None;
        if need.gpu() {
            // An idle GPU first, then the tightest fit. When none fits, the
            // one that lacks least says what the job waits for.
            let mut best: Option<(bool, u64, &GpuNow)> = None;
            let mut nearest: Option<(u64, u64)> = None;
            for g in self.gpus.iter().filter(|g| need.takes(g)) {
                let sharers = on_gpu(running, &g.uuid).count();
                let taken = on_gpu(running, &g.uuid).any(|r| r.need.exclusive)
                    || (need.exclusive && sharers > 0)
                    || sharers >= limits.gpu_shared_max;
                let room = self.vram_room(g, running, limits);
                let lack = need.vram.saturating_sub(room);
                if !taken && lack == 0 {
                    let candidate = (sharers > 0, room, g);
                    if best.as_ref().is_none_or(|b| (candidate.0, candidate.1) < (b.0, b.1)) {
                        best = Some(candidate);
                    }
                } else {
                    let lacks = (u64::from(taken), lack);
                    nearest = Some(nearest.map_or(lacks, |n| n.min(lacks)));
                }
            }
            match (best, nearest) {
                (Some((_, _, g)), _) => given = Some(g.uuid.clone()),
                (None, Some((taken, lack))) => {
                    if lack > 0 {
                        short.push((Short::Vram, lack));
                    }
                    if taken > 0 {
                        short.push((Short::Gpu, 1));
                    }
                }
                (None, None) => short.push((Short::Gpu, 1)),
            }
        }
        (short, given)
    }

    /// The largest fraction of any one resource `session`'s jobs have reserved.
    fn dominant_share(&self, session: &str, running: &[Running], limits: &Limits) -> f64 {
        let part = |used: u64, of: u64| if of == 0 { 0.0 } else { used as f64 / of as f64 };
        let mine = || running.iter().filter(|r| r.session == session);
        let ram = part(
            mine().map(|r| r.need.ram).sum(),
            self.ram_total.saturating_sub(limits.reserve_ram),
        );
        let cpus = part(
            mine().map(|r| u64::from(r.need.cpus)).sum(),
            u64::from(self.cpu_budget(limits)),
        );
        let gpu = self
            .gpus
            .iter()
            .map(|g| {
                if mine().any(|r| r.need.exclusive && r.gpu.as_deref() == Some(&g.uuid)) {
                    return 1.0;
                }
                let held = mine()
                    .filter(|r| r.gpu.as_deref() == Some(&g.uuid))
                    .map(|r| r.need.vram)
                    .sum();
                part(held, g.total.saturating_sub(limits.reserve_vram))
            })
            .fold(0.0, f64::max);
        ram.max(cpus).max(gpu)
    }
}

fn on_gpu<'a>(running: &'a [Running], uuid: &'a str) -> impl Iterator<Item = &'a Running> {
    running.iter().filter(move |r| r.gpu.as_deref() == Some(uuid))
}

/// The order jobs are looked at: those the user placed; those past the head
/// wait limit, oldest first; then by priority, then the session that holds least, then first come.
pub fn order(
    host: &HostNow,
    running: &[Running],
    waiting: &[Waiting],
    limits: &Limits,
    now: i64,
) -> Vec<Waiting> {
    let mut shares: HashMap<&str, f64> = HashMap::new();
    for w in waiting {
        shares
            .entry(&w.session)
            .or_insert_with(|| host.dominant_share(&w.session, running, limits));
    }
    let mut out = waiting.to_vec();
    out.sort_by(|a, b| {
        match (a.placed, b.placed) {
            (Some(x), Some(y)) => return x.cmp(&y),
            (Some(_), None) => return std::cmp::Ordering::Less,
            (None, Some(_)) => return std::cmp::Ordering::Greater,
            (None, None) => {}
        }
        let aged = |w: &Waiting| aged(w, limits, now);
        match (aged(a), aged(b)) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => (a.queued_at, a.num).cmp(&(b.queued_at, b.num)),
            (false, false) => b
                .priority
                .cmp(&a.priority)
                .then(shares[a.session.as_str()].total_cmp(&shares[b.session.as_str()]))
                .then((a.queued_at, a.num).cmp(&(b.queued_at, b.num))),
        }
    });
    out
}

fn aged(w: &Waiting, limits: &Limits, now: i64) -> bool {
    !w.held && now - w.queued_at >= limits.head_wait_ms
}

/// Every job that may start now, in the order they were granted. A job further
/// back starts when it fits, unless it would delay one that is past the head
/// wait limit or that the user placed. Of those, only the ones that could run
/// beside each other count: one that has to wait for another of them gains
/// nothing when the rest is held back for it too. A small job may start whoever
/// is in line ([`past_the_line`]).
///
/// The running jobs in `growing` wait for room to become as large as they are
/// given there. While there are any, only small jobs start.
pub fn grants(
    growing: &[Running],
    host: &HostNow,
    running: &[Running],
    waiting: &[Waiting],
    limits: &Limits,
    now: i64,
) -> Vec<Grant> {
    let mut running = running.to_vec();
    let mut waiting: Vec<Waiting> = waiting.iter().filter(|w| !w.held).cloned().collect();
    let mut out = Vec::new();
    let emptied = once_all_ended(host, &running);
    'next: loop {
        let queue = order(host, &running, &waiting, limits, now);
        // As if they ran already.
        let mut protected: Vec<Running> = growing.to_vec();
        for w in &queue {
            let (short, gpu) = host.shortfall(&w.need, &running, limits);
            let mut with = running.clone();
            with.push(just_started(w, gpu.clone()));
            let in_turn = growing.is_empty()
                && short.is_empty()
                && !protected
                    .iter()
                    .any(|p| delays(host, &p.need, &running, &with, limits));
            if !in_turn && !past_the_line(host, w, &running, &protected, limits) {
                if !short.is_empty() && (w.placed.is_some() || aged(w, limits, now)) {
                    // If it doesn't fit even then, it waits for one ahead of
                    // it, or for something outside the queue.
                    let (short, gpu) = emptied.shortfall(&w.need, &protected, limits);
                    if short.is_empty() {
                        protected.push(just_started(w, gpu));
                    }
                }
                continue;
            }
            out.push(Grant { num: w.num, gpu });
            let num = w.num;
            running = with;
            waiting.retain(|w| w.num != num);
            continue 'next;
        }
        return out;
    }
}

/// Whether a small job starts although it isn't its turn, or only the reserve
/// has room for it. Each session has one such job at a time, and all of them
/// have [`Small::all_ram`]. A session may use as much beside the queue, so when
/// small jobs had to wait for a render of 50 GB, that is where they went.
pub fn past_the_line(
    host: &HostNow,
    w: &Waiting,
    running: &[Running],
    protected: &[Running],
    limits: &Limits,
) -> bool {
    let size = |r: &Running| limits.small.size(r.declared, &r.need);
    let Some(ram) = limits.small.size(w.declared, &w.need) else { return false };
    let has_one = |num: i64, session: &str| {
        running.iter().any(|r| r.num != num && r.session == session && size(r).is_some())
    };
    let all: u64 = running.iter().filter_map(size).sum();
    if has_one(w.num, &w.session) || all + ram > limits.small.all_ram {
        return false;
    }
    let to_the_floor = Limits {
        reserve_ram: limits.small.floor.min(limits.reserve_ram),
        reserve_cpus: 0,
        ..limits.clone()
    };
    if !host.shortfall(&w.need, running, &to_the_floor).0.is_empty() {
        return false;
    }
    // One that only small jobs keep waiting has its turn first, or a stream of
    // them could keep it waiting for good. Not a small one that waits for the
    // one its own session has.
    !protected.iter().filter(|p| size(p).is_none() || !has_one(p.num, &p.session)).any(|p| {
        let (over, left): (Vec<Running>, Vec<Running>) =
            running.iter().cloned().partition(|r| size(r).is_some() || r.num == p.num);
        once_all_ended(host, &over).shortfall(&p.need, &left, limits).0.is_empty()
    })
}

/// Whether `need` lacks more of anything once `after` runs than it does now.
fn delays(
    host: &HostNow,
    need: &Need,
    before: &[Running],
    after: &[Running],
    limits: &Limits,
) -> bool {
    let (was, _) = host.shortfall(need, before, limits);
    let (is, _) = host.shortfall(need, after, limits);
    let lack = |s: &Shortfall, r: Short| s.iter().find(|(k, _)| *k == r).map_or(0, |(_, n)| *n);
    [Short::Ram, Short::Vram, Short::Cpus, Short::Gpu]
        .into_iter()
        .any(|r| lack(&is, r) > lack(&was, r))
}

fn just_started(w: &Waiting, gpu: Option<String>) -> Running {
    Running {
        num: w.num,
        session: w.session.clone(),
        need: w.need.clone(),
        held_ram: 0,
        held_vram: 0,
        gpu,
        declared: w.declared,
    }
}

/// The host as it would be if every queued job that runs now were over. What
/// is still taken then is taken by something outside the queue.
fn once_all_ended(host: &HostNow, running: &[Running]) -> HostNow {
    let mut empty = host.clone();
    empty.ram_free += running.iter().map(|r| r.held_ram).sum::<u64>();
    for g in &mut empty.gpus {
        g.free += on_gpu(running, &g.uuid).map(|r| r.held_vram).sum::<u64>();
    }
    empty
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn limits() -> Limits {
        Limits {
            reserve_ram: 8 * GB,
            reserve_vram: GB,
            reserve_cpus: 4,
            gpu_shared_max: 2,
            head_wait_ms: 600_000,
            small: Small { ram: 4 * GB, cpus: 4, all_ram: 8 * GB, floor: 3 * GB },
        }
    }

    fn host(free: u64) -> HostNow {
        HostNow {
            ram_total: 92 * GB,
            ram_free: free * GB,
            cpus: 32,
            gpus: vec![GpuNow {
                uuid: "gpu0".into(),
                name: "test".into(),
                total: 12 * GB,
                free: 12 * GB,
            }],
        }
    }

    fn need(ram: u64) -> Need {
        Need {
            ram: ram * GB,
            cpus: 1,
            ..Default::default()
        }
    }

    fn running(session: &str, need: Need, held: u64) -> Running {
        let gpu = need.gpu().then(|| "gpu0".to_string());
        Running {
            num: 0,
            session: session.into(),
            need,
            held_ram: held * GB,
            held_vram: 0,
            gpu,
            declared: None,
        }
    }

    fn waiting(num: i64, session: &str, need: Need) -> Waiting {
        Waiting {
            num,
            session: session.into(),
            need,
            priority: 0,
            queued_at: num,
            held: false,
            placed: None,
            declared: None,
        }
    }

    /// One that is small if its size allows it.
    fn own(num: i64, session: &str, need: Need) -> Waiting {
        Waiting { declared: Some(need.ram), ..waiting(num, session, need) }
    }

    fn small(num: i64, session: &str, ram: u64) -> Waiting {
        own(num, session, need(ram))
    }

    fn grants(host: &HostNow, running: &[Running], waiting: &[Waiting], limits: &Limits, now: i64) -> Vec<Grant> {
        super::grants(&[], host, running, waiting, limits, now)
    }

    fn started(g: Vec<Grant>) -> Vec<i64> {
        g.into_iter().map(|g| g.num).collect()
    }

    #[test]
    fn the_ceiling_has_a_margin_of_a_tenth_and_at_least_half_a_gigabyte() {
        assert_eq!(ceiling(20 * GB), 22 * GB);
        assert_eq!(ceiling(GB), GB + (512 << 20));
    }

    #[test]
    fn the_worked_example_of_the_design() {
        // docs/job-queue.md → Memory: three jobs of 20 GB, 22 with the margin.
        let l = limits();
        let ask = [waiting(9, "c", need(22))];
        assert_eq!(started(grants(&host(60), &[], &ask, &l, 0)), [9], "A starts");
        let a = running("a", need(22), 5);
        assert_eq!(started(grants(&host(55), &[a], &ask, &l, 0)), [9], "B beside A");
        let both = [running("a", need(22), 20), running("b", need(22), 20)];
        assert!(grants(&host(20), &both, &ask, &l, 0).is_empty(), "C queues");
        let b = [running("b", need(22), 20)];
        assert_eq!(started(grants(&host(40), &b, &ask, &l, 0)), [9], "C starts");
    }

    #[test]
    fn what_a_running_job_may_still_take_is_not_free() {
        // 50 GB free, but the job that just started is owed 40 of them.
        let r = [running("a", need(40), 0)];
        assert!(grants(&host(50), &r, &[waiting(1, "b", need(5))], &limits(), 0).is_empty());
        assert_eq!(
            started(grants(&host(50), &r, &[waiting(1, "b", need(2))], &limits(), 0)),
            [1]
        );
    }

    #[test]
    fn two_jobs_granted_together_are_counted_against_each_other() {
        let q = [waiting(1, "a", need(30)), waiting(2, "b", need(30))];
        assert_eq!(started(grants(&host(60), &[], &q, &limits(), 0)), [1]);
    }

    #[test]
    fn priority_then_the_session_that_holds_least_then_first_come() {
        let r = [running("a", need(20), 20)];
        let mut urgent = waiting(4, "a", need(10));
        urgent.priority = 1;
        let q = [
            waiting(1, "a", need(10)),
            waiting(2, "b", need(10)),
            waiting(3, "b", need(10)),
            urgent,
        ];
        let got: Vec<i64> = order(&host(60), &r, &q, &limits(), 10)
            .iter()
            .map(|w| w.num)
            .collect();
        assert_eq!(got, [4, 2, 3, 1]);
    }

    #[test]
    fn a_small_job_passes_a_big_one_until_the_big_one_has_waited_too_long() {
        let l = limits();
        let r = [running("x", need(40), 40)];
        // 30 GB free, 22 to hand out: the 40 GB job waits for job x.
        let q = [waiting(1, "a", need(40)), waiting(2, "b", need(10))];
        assert_eq!(started(grants(&host(30), &r, &q, &l, 100)), [2], "backfill");
        let late = l.head_wait_ms + 100;
        let mut q = q.to_vec();
        q[1].queued_at = late;
        assert!(
            grants(&host(30), &r, &q, &l, late).is_empty(),
            "now the small job would take RAM the big one waits for"
        );
    }

    #[test]
    fn a_job_that_takes_nothing_the_aged_one_lacks_still_passes_it() {
        let l = limits();
        let gpu_job = Need {
            ram: 2 * GB,
            vram: 8 * GB,
            cpus: 1,
            exclusive: false,
            on: None,
        };
        let mut h = host(60);
        h.gpus[0].free = 4 * GB;
        let mut holder = running("x", gpu_job.clone(), 2);
        holder.held_vram = 8 * GB;
        let late = l.head_wait_ms + 100;
        let mut build = waiting(2, "b", need(20));
        build.queued_at = late;
        let q = [waiting(1, "a", gpu_job), build];
        assert_eq!(started(grants(&h, &[holder], &q, &l, late)), [2]);
    }

    /// Jobs that have all waited past the limit, and one that came just now.
    fn aged_and_new(aged: &[Need], new: Need, l: &Limits) -> (Vec<Waiting>, i64) {
        let late = l.head_wait_ms + 100;
        let mut q: Vec<Waiting> =
            aged.iter().enumerate().map(|(i, n)| waiting(i as i64 + 1, "a", n.clone())).collect();
        q.push(Waiting { queued_at: late, ..waiting(9, "b", new) });
        (q, late)
    }

    fn render(ram: u64) -> Need {
        Need { vram: 9 * GB, ..need(ram) }
    }

    #[test]
    fn an_aged_job_that_has_to_wait_for_another_one_holds_nobody_back() {
        // 2026-12-30: 44 GB to hand out and the GPU taken. A render of 33 GB was
        // next and one of 50 GB behind it, and a job of 5 GB waited for both.
        let l = limits();
        let h = host(52);
        let mut on_the_gpu = running("x", Need { vram: 4 * GB, ..need(6) }, 6);
        on_the_gpu.held_vram = 4 * GB;
        let r = [on_the_gpu.clone(), on_the_gpu];
        let start = |new: u64, r: &[Running]| {
            let (q, late) = aged_and_new(&[render(33), render(50)], need(new), &l);
            started(grants(&h, r, &q, &l, late))
        };
        assert_eq!(start(5, &r), [9]);
        assert!(start(12, &r).is_empty(), "it would leave the next one 32 GB");

        // The first one has started: now it's the turn of the other.
        let (mut q, late) = aged_and_new(&[render(33), render(50)], need(5), &l);
        q.remove(0);
        assert!(grants(&h, &[running("a", render(33), 33)], &q, &l, late).is_empty());
    }

    #[test]
    fn aged_jobs_that_can_run_side_by_side_are_all_kept_from_being_delayed() {
        let l = limits();
        // 22 GB to hand out, and 62 when job x is over: enough for both. The
        // first lacks the GPU alone, so that the RAM is kept for the second.
        let mut h = host(30);
        h.gpus[0].free = 3 * GB;
        let mut x = running("x", Need { vram: 9 * GB, ..need(40) }, 40);
        x.held_vram = 9 * GB;
        let (q, late) = aged_and_new(&[render(10), need(40)], need(5), &l);
        assert!(grants(&h, &[x.clone()], &q, &l, late).is_empty());
        // Not when the second is too large for that.
        let (q, late) = aged_and_new(&[render(10), need(60)], need(5), &l);
        assert_eq!(started(grants(&h, &[x], &q, &l, late)), [9]);
    }

    #[test]
    fn a_small_job_starts_past_the_line_and_out_of_the_reserve() {
        // 2026-12-30: a render holds the RAM, 1 GB is left beside the reserve,
        // and jobs of 4 GB waited for half an hour behind one that lacks more.
        let l = limits();
        let render = running("x", render(51), 51);
        let late = l.head_wait_ms + 100;
        let start = |free: u64, r: &[Running], new: &[Waiting]| {
            let mut q = vec![waiting(1, "a", need(12))];
            q.extend(new.iter().cloned());
            started(grants(&host(free), r, &q, &l, late))
        };
        let r = [render.clone()];
        assert_eq!(start(9, &r, &[small(2, "b", 4)]), [2]);
        assert!(start(9, &r, &[small(2, "b", 5)]).is_empty(), "too large for that");
        assert!(start(9, &r, &[own(2, "b", Need { cpus: 5, ..need(1) })]).is_empty(), "too many CPUs");
        assert!(start(9, &[], &[own(2, "b", Need { vram: GB, ..need(4) })]).is_empty(), "it uses the GPU");
        assert!(start(9, &r, &[waiting(2, "b", need(4))]).is_empty(), "it works in a service");

        // Down to 3 GB, whatever the reserve is.
        assert_eq!(start(7, &r, &[small(2, "b", 4)]), [2]);
        assert!(start(6, &r, &[small(2, "b", 4)]).is_empty());
        // Two sessions have one each, up to 8 GB for all. One session has one.
        assert_eq!(start(16, &r, &[small(2, "b", 4), small(3, "b", 1), small(4, "c", 4), small(5, "d", 1)]), [2, 4]);

        // The CPUs kept back are for them too, but no more than there are.
        let cpus = running("y", Need { cpus: 27, ..need(0) }, 0);
        let four = |n, s| own(n, s, Need { cpus: 4, ..need(1) });
        assert_eq!(start(9, &[render, cpus], &[four(2, "b"), four(3, "c")]), [2]);
    }

    #[test]
    fn a_job_that_waits_for_small_ones_only_isnt_kept_waiting_by_more_of_them() {
        let l = limits();
        let one = |s: &str| Running { declared: Some(4 * GB), ..running(s, need(4), 4) };
        let late = l.head_wait_ms + 100;
        let start = |asks: u64| {
            // 6 GB to hand out, and 10 without the small job that runs.
            let new = Waiting { queued_at: late, ..small(2, "c", 4) };
            started(grants(&host(14), &[one("b")], &[waiting(1, "a", need(asks)), new], &l, late))
        };
        assert!(start(10).is_empty(), "it's next once that one has ended");
        assert_eq!(start(11), [2], "it waits for something else");
        // One that hasn't waited long isn't there yet.
        let q = [waiting(1, "a", need(10)), small(2, "c", 4)];
        assert_eq!(started(grants(&host(14), &[one("b")], &q, &l, 100)), [2]);

        // A session with many small jobs waits for its own, and nobody with it.
        let start = |line: &str| {
            let new = Waiting { queued_at: late, ..small(2, "c", 4) };
            started(grants(&host(10), &[one("b")], &[small(1, line, 4), new], &l, late))
        };
        assert_eq!(start("b"), [2]);
        assert_eq!(start("a"), [1], "in the order of the line");
    }

    #[test]
    fn while_a_job_waits_for_room_to_grow_only_small_ones_start() {
        let l = limits();
        // It was small, holds its 4 GB, and needs one more than there is.
        let grown = Running { num: 7, declared: Some(4 * GB), ..running("a", need(4), 4) };
        let more = Running { need: need(5), ..grown.clone() };
        let start = |free: u64, with: &[Running], new: Waiting| {
            let mut r = vec![grown.clone()];
            r.extend(with.iter().cloned());
            started(super::grants(std::slice::from_ref(&more), &host(free), &r, &[new], &l, 0))
        };
        assert_eq!(start(8, &[], small(1, "b", 4)), [1]);
        assert!(start(8, &[], own(1, "b", need(5))).is_empty());
        assert!(start(60, &[], own(1, "b", need(5))).is_empty(), "it has the next room");
        // What it needs is held by a small job: no other one takes that.
        let other = Running { num: 8, declared: Some(GB), ..running("c", need(1), 1) };
        assert!(start(8, &[other], small(1, "b", 4)).is_empty());
    }

    #[test]
    fn one_the_user_placed_behind_another_is_no_different() {
        let l = limits();
        let r = [running("x", need(40), 40)];
        // 14 GB to hand out, 54 when job x is over. The new one takes 4.
        let place = |second: u64| {
            let mut q = [waiting(1, "a", need(50)), waiting(2, "a", need(second)), waiting(3, "b", need(4))];
            q[0].placed = Some(0);
            q[1].placed = Some(1);
            q.to_vec()
        };
        // Whatever takes RAM delays the first, which lacks it.
        assert!(grants(&host(22), &r, &place(20), &l, 0).is_empty());
        // One that takes other things doesn't, though the second lacks those.
        let cpus = |n: u32| Need { cpus: n, ram: 0, ..Default::default() };
        let mut q = place(20);
        q[1].need = Need { cpus: 28, ..need(20) };
        q[2].need = cpus(2);
        assert_eq!(started(grants(&host(22), &r, &q, &l, 0)), [3]);
    }

    #[test]
    fn an_aged_job_blocked_from_outside_the_queue_holds_nobody_back() {
        let l = limits();
        // 30 GB free and no job running: whatever has the rest isn't ours.
        let late = l.head_wait_ms + 100;
        let mut small = waiting(2, "b", need(10));
        small.queued_at = late;
        let q = [waiting(1, "a", need(60)), small];
        assert_eq!(started(grants(&host(30), &[], &q, &l, late)), [2]);
    }

    #[test]
    fn a_gpu_is_shared_by_two_or_held_by_one() {
        let l = limits();
        let shared = Need {
            ram: GB,
            vram: 2 * GB,
            cpus: 1,
            exclusive: false,
            on: None,
        };
        let alone = Need {
            exclusive: true,
            ..shared.clone()
        };
        let short = |r: &[Running], n: &Need| host(60).shortfall(n, r, &l).0;
        let one = [running("a", shared.clone(), 0)];
        let two = [running("a", shared.clone(), 0), running("b", shared.clone(), 0)];
        assert!(short(&one, &shared).is_empty());
        assert_eq!(short(&two, &shared), [(Short::Gpu, 1)]);
        assert_eq!(short(&one, &alone), [(Short::Gpu, 1)]);
        assert_eq!(short(&[running("a", alone, 0)], &shared), [(Short::Gpu, 1)]);
        assert!(short(&two, &need(1)).is_empty(), "a job without a GPU doesn't care");
    }

    #[test]
    fn what_can_never_fit_is_known_at_once() {
        let l = limits();
        let h = host(10);
        assert!(h.never(&need(84), &l).is_none(), "it fits an empty host");
        assert!(h.never(&need(85), &l).unwrap().contains("RAM"));
        let cpus = Need {
            cpus: 29,
            ..Default::default()
        };
        assert!(h.never(&cpus, &l).unwrap().contains("28 to hand out"));
        let gpu = Need {
            vram: 11 * GB + 1,
            ..Default::default()
        };
        assert!(h.never(&gpu, &l).unwrap().contains("GPU memory"));
        let mut none = h.clone();
        none.gpus.clear();
        assert!(none.never(&gpu, &l).unwrap().contains("has none"));
    }

    #[test]
    fn a_job_the_user_placed_goes_first_and_nothing_delays_it() {
        let mut big = waiting(1, "a", need(40));
        let mut small = waiting(2, "b", need(10));
        small.priority = 5;
        let busy = [running("x", need(30), 30)];
        let h = host(35);
        let start = |w: &[Waiting]| -> Vec<i64> {
            grants(&h, &busy, w, &limits(), 1000).iter().map(|g| g.num).collect()
        };
        assert_eq!(start(&[big.clone(), small.clone()]), [2], "it fits, so it passes");
        big.placed = Some(1);
        assert!(start(&[big.clone(), small.clone()]).is_empty(), "it would delay the placed one");
        small.placed = Some(0);
        assert_eq!(start(&[big, small]), [2]);
    }

    #[test]
    fn a_held_job_keeps_its_place_and_does_not_start() {
        let mut w = waiting(1, "a", need(1));
        w.held = true;
        assert!(grants(&host(60), &[], &[w], &limits(), i64::MAX / 2).is_empty());
    }
}
