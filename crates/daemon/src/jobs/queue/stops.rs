//! Stopping a running job so that it can save, and whether it runs again
//! (docs/job-queue.md → Stopping a job so that it can save).
//!
//! A stop is written down first and carried out by the next look at the
//! machine. Each step can be done twice, so a daemon that takes over in the
//! middle does them all again.

use super::*;

/// A job made from the one that was stopped waits for it as that one would.
pub(super) fn made_way(job: &Job) -> Option<After> {
    match job.stop.as_ref()?.why {
        StopWhy::Stuck(num) => Some(After { num, ended: true }),
        StopWhy::GiveWay(num) => Some(After { num, ended: false }),
        _ => None,
    }
}

/// Whether the queue itself may start it again.
pub(super) fn runs_again(job: &Job) -> bool {
    job.request.rerun || (job.request.resumable && job.saved_at.is_some())
}

/// The scope of the helper that runs a job's `--on-stop` command.
pub(super) fn helper_of(name: &str) -> String {
    match name.strip_suffix(".scope") {
        Some(cgroup) => format!("{cgroup}-stop.scope"),
        None => format!("{name}-stop"),
    }
}

/// Decide that a running job is to end. `lend` is the RAM it may take to save.
pub(super) fn begin_stop(
    job: &mut Job,
    main_runs: bool,
    why: StopWhy,
    again: bool,
    lend: u64,
    set: &Settings,
    now: i64,
) {
    job.review = None;
    if let Some(stop) = &mut job.stop {
        // Whoever cancels it now also cancels the run that was to follow.
        if !why.by_queue() {
            (stop.why, stop.again) = (why, again);
        }
        return;
    }
    // What is left of a job in a service is there, not here.
    let leftovers = !main_runs && !job.request.detach && job.request.in_service().is_none();
    let grace = set.grace(job.request.stop_grace_ms);
    job.stop = Some(Stop {
        at: now,
        deadline: now + if leftovers { SWEEP_MS } else { grace },
        leftovers,
        swept: !main_runs,
        killed: false,
        why,
        // A job that said nothing about saving gets no memory for it: it might
        // only grow.
        lent: (job.request.can_save() && !leftovers && lend > 0 && job.request.in_service().is_none())
            .then(|| ceiling(job.ram) + lend),
        again,
        next_ram: None,
        next_vram: None,
        asked: false,
    });
    let who = match why {
        StopWhy::Owner => return,
        StopWhy::User => "the user is stopping this job".to_string(),
        StopWhy::NoAnswer => "nobody answered its review, so it is being stopped".into(),
        StopWhy::Stuck(n) => format!("every running job waits for room, so this one is being stopped for job {n}"),
        StopWhy::GiveWay(n) => format!(
            "its TTL of {} is over, its priority is low, and job {n} waits: it is being stopped to make way",
            duration(job.ttl_ms)
        ),
        StopWhy::TooBig => "it needs more memory than this host can give it, so it is being stopped".into(),
        StopWhy::Floor => "it outgrew its reservation in its service, and this machine is about to run out of \
                           memory: its prompts are taken out, and it is being stopped"
            .into(),
    };
    tracing::info!("job {} is being stopped: {why:?}", job.in_log());
    job.notices.push(if job.request.can_save() {
        format!("{who}. It has {} to save", duration(grace))
    } else {
        who
    });
}

/// Take a stop as far as it can go now.
pub(super) fn carry_on(
    job: &mut Job,
    live: &mut Live,
    main_runs: bool,
    host: &dyn Host,
    papers: &Papers,
    now: i64,
) {
    let (unit, most) = (job.unit(), job.most_ram());
    let (Some(cgroup), Some(leftovers)) = (job.cgroup.clone(), job.stop.as_ref().map(|s| s.leftovers))
    else {
        return;
    };
    if !live.stop_ready {
        // The room and the request are there before the job runs another step.
        if !leftovers {
            if job.request.in_service().is_none() {
                if let Err(e) = host.set_limits(&unit, most, most) {
                    tracing::warn!("job {} can't be given room to save: {e:#}", job.in_log());
                }
            }
            let left = job.stop.as_ref().map_or(0, |s| s.deadline - now);
            let text = format!("Save and exit: this job is killed in {}.\n", duration(left.max(0)));
            if let Err(e) = papers.ask(&unit, &text) {
                tracing::warn!("job {} can't be asked by file: {e:#}", job.in_log());
            }
            if job.request.on_stop.is_some() && host.group(&helper_of(&cgroup)).is_none() {
                let gone = "its --on-stop command can't be run: the helper that would is gone";
                if !job.notices.iter().any(|n| n == gone) {
                    job.notices.push(gone.into());
                }
            }
        }
        if live.frozen || job.pause.is_some() {
            thaw(job, live, host, &cgroup, now);
        }
        // One that is paused gets no signal.
        containers::follow_pause(job, host, false);
        live.stop_ready = true;
    }
    let to_end = !main_runs && job.stop.as_ref().is_some_and(|s| !s.asked || !s.swept);
    let by_signal = leftovers || !main_runs || job.request.asked_by() == StopBy::Signal;
    let Some(stop) = &mut job.stop else { return };
    if !stop.asked {
        if by_signal {
            match job.main.filter(|_| main_runs) {
                Some(m) => host.terminate(&[m.pid]),
                None => host.terminate(&live.pids),
            }
        }
        stop.asked = true;
    }
    if !main_runs && !stop.swept {
        // The command took its leave; what it started gets the same word.
        stop.swept = true;
        stop.deadline = stop.deadline.min(now + SWEEP_MS);
        host.terminate(&live.pids);
    }
    let killed = now >= stop.deadline;
    if now >= stop.deadline && !stop.killed {
        stop.killed = true;
        host.kill_group(&cgroup);
        if job.request.on_stop.is_some() {
            host.kill_group(&helper_of(&cgroup));
        }
    }
    if killed {
        containers::kill_containers(job, live, host, now);
    } else if to_end {
        containers::end_containers(job, live, host);
    }
}

/// Let a paused job go on. The time it stood still doesn't count.
pub(super) fn thaw(job: &mut Job, live: &mut Live, host: &dyn Host, cgroup: &str, now: i64) {
    if let Err(e) = host.freeze(cgroup, false) {
        tracing::warn!("job {} can't go on: {e:#}", job.in_log());
        return;
    }
    live.frozen = false;
    live.idle_since = None;
    if let Some(p) = job.pause.take() {
        let stood = (now - p.at).max(0);
        job.paused_ms += stood;
        job.ttl_due = job.ttl_due.map(|d| d + stood);
    }
}

/// A job that was stopped is gone. It ends, or goes back in line. Returns what
/// its session should be told, where the queue stopped it.
pub(super) fn settle(job: &mut Job, host: &dyn Host, papers: &Papers, limits: &Limits, total: u64, now: i64) -> Option<String> {
    let stop = job.stop.clone()?;
    let saved = papers.saved_when_asked(&job.unit());
    let mut parts: Vec<String> = Vec::new();
    match stop.why {
        StopWhy::Owner => {}
        StopWhy::User => parts.push("the user stopped it".into()),
        StopWhy::NoAnswer => parts.push("nobody said whether it was still needed".into()),
        StopWhy::Stuck(n) => parts.push(format!("every running job waited for room, so it made way for job {n}")),
        StopWhy::GiveWay(n) => parts.push(format!("its TTL was over and its priority is low, so it made way for job {n}")),
        StopWhy::TooBig => parts.push("it needs more memory than this host can give it".into()),
        StopWhy::Floor => parts.push(
            "it outgrew its reservation in its service, and this machine was about to run out of memory".into(),
        ),
    }
    let took = duration(now - stop.at);
    let saves = job.request.can_save();
    if saved {
        parts.push(format!("it saved, confirmed by the job, within {took}"));
    } else if stop.killed {
        let mut s = "it had to be killed".to_string();
        if saves {
            s += &match job.saved_at {
                Some(at) => format!(
                    "; its last confirmed checkpoint is from {} before",
                    duration((now - at).max(0))
                ),
                None => "; no checkpoint was ever confirmed".into(),
            };
        }
        parts.push(s);
    } else if saves {
        parts.push("it exited without confirming that it saved".into());
    }
    let how = parts.join(", and ");
    job.outgrew = matches!(stop.why, StopWhy::Stuck(_) | StopWhy::TooBig | StopWhy::Floor);

    let wanted = stop.again && (!stop.why.by_queue() || runs_again(job));
    let there = host.started(job.cli.pid) == Some(job.cli.start);
    if wanted && there {
        let after = made_way(job);
        if let StopWhy::Stuck(_) = stop.why {
            job.ram = larger(job.peak_ram, limits, total).max(job.ram);
        }
        job.ram = stop.next_ram.unwrap_or(job.ram);
        job.vram = stop.next_vram.unwrap_or(job.vram);
        job.gave_way_unsaved |= matches!(stop.why, StopWhy::GiveWay(_)) && !saved;
        requeue(job, after, now);
        let from = if job.resuming || (job.request.resumable && job.saved_at.is_some()) {
            "from its checkpoint"
        } else {
            "from the start"
        };
        let line = format!(
            "{}back in the queue with {}, to run again {from}",
            if how.is_empty() { String::new() } else { format!("{how}. It is ") },
            reserved(job)
        );
        job.notices.push(line.clone());
        return stop.why.by_queue().then(|| format!("job {}: {line}. Nothing to do.", job.title()));
    }
    let state = match stop.why {
        StopWhy::TooBig => State::Failed,
        StopWhy::Floor => State::Killed,
        w if w.by_queue() => State::Stopped,
        _ => State::Cancelled,
    };
    let num = job.num;
    let next = if stop.why == StopWhy::TooBig {
        "It isn't started again: make it smaller.".to_string()
    } else if wanted {
        "Its `job run` is gone, so it can't be started again by itself. Submit it again if you still \
         need it."
            .to_string()
    } else {
        format!("It isn't started again by itself. `job rerun {num}` runs it again from the start.")
    };
    let how = (!how.is_empty()).then_some(how);
    end(job, state, how.clone(), now);
    stop.why.by_queue().then(|| {
        let report = job.report().map(|r| format!(" It {r}. If a script or a note has the old figure, change it there."));
        format!("job {} was stopped: {}. {next}{}", job.title(), how.unwrap_or_default(), report.unwrap_or_default())
    })
}

/// What to reserve for a job that reached `peak` and was still growing.
pub(super) fn larger(peak: u64, limits: &Limits, total: u64) -> u64 {
    let most = total.saturating_sub(limits.reserve_ram) / 11 * 10;
    suggested(peak + peak / 4).min(most)
}

/// Back in line as a job submitted now, with the reservation it has.
pub(super) fn requeue(job: &mut Job, after: Option<After>, now: i64) {
    tracing::info!("job {} is back in the queue to run again", job.in_log());
    job.resuming = job.saved_at.is_some() && job.request.resume_with.is_some();
    job.state = State::Queued;
    job.queued_at = now;
    job.after = after;
    job.placed = None;
    job.grant = None;
    job.gpu = None;
    job.cgroup = None;
    job.main = None;
    job.manager = None;
    job.at_service = None;
    job.started_at = None;
    job.main_exited_at = None;
    job.told = None;
    job.exit = None;
    job.ttl_due = None;
    job.review = None;
    job.idle_asked = false;
    job.left_asked = false;
    job.stop = None;
    job.pause = None;
    job.paused_ms = 0;
    job.pause_told = None;
    job.ram_told = 0;
    job.containers = Vec::new();
    job.containers_cpu_us = 0;
}
