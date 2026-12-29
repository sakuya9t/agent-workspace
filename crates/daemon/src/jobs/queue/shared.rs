//! Jobs that send their work to a shared service, and jobs that work on one
//! (docs/job-queue.md → Services).
//!
//! A service may not answer, so it is looked at on a thread of its own. The
//! queue decides by what was last heard.

use super::super::services::{self, Fate, Maintenance, Prompt, Service, Services};
use super::share::COUNT_EVERY_MS;
use super::*;
use crate::jobs::host::Unit;

/// What was heard longer ago says nothing about now.
const FRESH_MS: i64 = 10_000;
/// Models a service keeps are dropped for a waiting job at most this often.
const FREE_EVERY_MS: i64 = 60_000;
/// Less than this isn't worth emptying a service's cache for.
const FREE_LEAST: u64 = 1 << 30;
/// A prompt may take a moment to turn up after its client is gone.
const GONE_TOLD_MS: i64 = 15_000;
/// A prompt that isn't there this long after its client left isn't on its way,
/// if the client says that all went well.
const ABSENT_MS: i64 = 5_000;
const WATCHED: &str = "watched";

/// The services of this host, as last seen.
#[derive(Default)]
pub(super) struct Shared {
    pub known: BTreeMap<String, Seen>,
    /// `jobs.toml` as it was read.
    text: Option<String>,
    /// Why the file isn't followed now. What was read before still holds.
    pub error: Option<String>,
    watched: Vec<Watched>,
}

pub(super) struct Seen {
    pub entry: Service,
    /// When it was last looked at. 0: not since it was set up or restarted.
    pub at: i64,
    pub unit: Option<Unit>,
    pub queue: std::result::Result<Vec<Prompt>, String>,
    pub held: u64,
    pub vram: u64,
    pub cpu_us: u64,
    pids: Vec<u32>,
    freed_at: i64,
    /// It is to drop its models at the next look.
    free: bool,
    restarting: bool,
}

/// A prompt whose job is over, with nobody left who wants it. If it turns up
/// after all, it is taken out: nothing is reserved for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Watched {
    service: String,
    run: Option<String>,
    id: String,
    job: String,
    node: String,
    session: Option<String>,
    /// It was in the service's queue.
    seen: bool,
}

/// Why a service can't take a job now.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Taken {
    /// Goes into a URL as it is.
    pub key: String,
    pub text: String,
    /// The user can start the job all the same.
    pub soft: bool,
}

/// What one look is to find out and to do.
struct Ask {
    name: String,
    entry: Service,
    follow: Vec<String>,
    /// Prompts to take out, by id and by who sent them.
    cancel: Vec<String>,
    clients: Vec<String>,
    free: bool,
}

struct Heard {
    name: String,
    unit: Option<Unit>,
    queue: std::result::Result<Vec<Prompt>, String>,
    /// `None`: it is nowhere.
    fates: HashMap<String, Option<Fate>>,
}

impl JobQueue {
    /// Look at the services that matter now, and do there what was decided.
    /// Blocking, for as long as they take to answer.
    pub fn look_at_services(&self, anyway: bool) {
        let (Some(host), Some(paths)) = (self.host.as_deref(), &self.paths) else {
            return;
        };
        if !paths.may_own {
            return;
        }
        // One look at a time: an answer mustn't be overtaken by an older one.
        let _one = self.looking.lock();
        let text = std::fs::read_to_string(&paths.services).unwrap_or_default();
        let now = self.now();
        let asks = match self.owned.lock().as_mut() {
            Some(o) => {
                o.shared.reread(text);
                o.asks(anyway, now)
            }
            None => return,
        };
        if asks.is_empty() {
            return;
        }
        let heard: Vec<Heard> = asks.iter().filter_map(|a| look(a, host)).collect();
        let mut owned = self.owned.lock();
        let Some(o) = owned.as_mut() else { return };
        o.at = now;
        let mut news = false;
        for h in heard {
            news |= o.heard(h, now);
        }
        self.write_down(o, news);
        drop(owned);
        if news {
            self.poke_tick();
        }
    }

    /// The services of this host as its user set them up. Every daemon can
    /// tell, whichever keeps the queue.
    pub fn service_names(&self) -> Vec<String> {
        let text = self.paths.as_ref().and_then(|p| std::fs::read_to_string(&p.services).ok());
        let entries = text.and_then(|t| services::read(&t).ok()).unwrap_or_default();
        entries.into_keys().collect()
    }

    /// The services, for people. Looks at them first.
    pub fn services(&self) -> Answer<Value> {
        self.look_at_services(true);
        self.pass(true);
        self.read(|o| Ok(json!({ "services": o.services_view(), "error": o.shared.error })))
    }

    /// An id for a prompt the job is about to send. It is written down before
    /// the job has it, so whatever happens next, it is known what to look for.
    pub fn prompt_id(&self, caller: &Caller, num: i64) -> Answer<Value> {
        self.change(|o, _| {
            let job = o.own_mut(caller, num)?;
            let name = job.request.in_service().map(str::to_owned);
            let Some(at) = job.at_service.as_mut().filter(|_| name.is_some()) else {
                return Err(JobError::Refused(format!(
                    "job {num} has no service to send prompts to: job run --service <name>"
                )));
            };
            if job.state != State::Running || job.stop.is_some() {
                return Err(JobError::Conflict(format!("job {num} is over or is being stopped: send nothing more")));
            }
            let id = Uuid::new_v4().hyphenated().to_string();
            at.sent.push(Sent::new(id.clone(), Fate::Unknown, None));
            Ok(json!({ "prompt_id": id, "client_id": job.unit() }))
        })
    }

    /// Start a service, anew if it runs: for the maintenance job `num` that
    /// holds it, or because the user says so. `anyway`: whatever it is working
    /// on. `if_down`: leave it alone if it runs by now. Several may have seen it
    /// down, and the second mustn't stop what the first has started.
    pub fn restart_service(
        &self,
        caller: &Caller,
        name: &str,
        num: Option<i64>,
        anyway: bool,
        if_down: bool,
    ) -> Answer<Value> {
        if num.is_none() {
            by_user(caller)?;
            self.look_at_services(true);
        }
        let host = self.host()?;
        let entry = self.change(|o, _| {
            if let Some(num) = num {
                let job = o.own(caller, num)?;
                let holds = job.state == State::Running && job.request.maintenance && job.stop.is_none();
                if !holds || job.request.service.as_deref() != Some(name) {
                    return Err(JobError::Refused(format!("job {num} doesn't hold {name} for maintenance")));
                }
            } else if let Some(taken) = o.busy(name, None).filter(|_| !anyway) {
                return Err(JobError::Conflict(taken.text));
            }
            let s = o.shared.known.get_mut(name).ok_or_else(|| unknown(name))?;
            s.restarting = true;
            Ok(s.entry.clone())
        })?;
        let done = bring_up(host, &entry, if_down);
        if let Ok(done) = done {
            tracing::info!("{name} ({}) {done}, for {}", entry.unit, caller.label);
        }
        // A look that began before mustn't bring the old one back.
        let _one = self.looking.lock();
        self.change(|o, _| {
            if let Some(s) = o.shared.known.get_mut(name) {
                s.restarting = false;
                // What it said before says nothing about the new one.
                s.at = 0;
            }
            Ok(())
        })?;
        let done = done.map_err(|e| JobError::Failed(e.context(format!("starting {name}"))))?;
        Ok(json!({ "service": name, "done": done }))
    }

    /// Have an idle service let go of the models it keeps.
    pub fn free_service(&self, caller: &Caller, name: &str) -> Answer<()> {
        by_user(caller)?;
        self.look_at_services(true);
        self.change(|o, _| {
            if let Some(taken) = o.busy(name, None) {
                return Err(JobError::Conflict(taken.text));
            }
            let now = self.now();
            let s = o.shared.known.get_mut(name).ok_or_else(|| unknown(name))?;
            (s.free, s.freed_at) = (true, now);
            Ok(())
        })?;
        self.look_at_services(true);
        Ok(())
    }

    /// Whether other work got into the service between the grant and now. Asked
    /// right before a maintenance job is let through.
    pub(super) fn slipped_in(&self, num: i64) -> Option<String> {
        let host = self.host.as_deref()?;
        let (name, entry) = {
            let owned = self.owned.lock();
            let o = owned.as_ref()?;
            let job = o.jobs.iter().find(|j| j.num == num && j.request.maintenance)?;
            job.grant.as_ref().filter(|g| !g.forced)?;
            let name = job.request.service.clone()?;
            let s = o.shared.known.get(&name)?;
            s.unit.as_ref()?;
            (name, s.entry.clone())
        };
        let there = entry.queue(host).ok()?;
        (!there.is_empty()).then(|| format!("{name} was given other work just now"))
    }
}

/// Returns what was done.
fn bring_up(host: &dyn Host, s: &Service, if_down: bool) -> anyhow::Result<&'static str> {
    if host.unit(&s.unit)?.is_some() {
        if if_down {
            return Ok("runs already");
        }
        return host.restart_unit(&s.unit).map(|()| "was restarted");
    }
    let Some(command) = &s.start else {
        host.restart_unit(&s.unit).with_context(|| {
            format!("jobs.toml has no `start` that says how to start {}, and systemd can't by its name", s.unit)
        })?;
        return Ok("was started");
    };
    let ran = host.shell(command);
    // The command may give up on waiting for a service that is on its way.
    if host.unit(&s.unit)?.is_none() {
        ran?;
        anyhow::bail!("`{command}` is over, and {} still isn't running", s.unit);
    }
    Ok("was started")
}

fn unknown(name: &str) -> JobError {
    JobError::Refused(format!("{name} isn't a service the queue knows"))
}

fn look(ask: &Ask, host: &dyn Host) -> Option<Heard> {
    let unit = match host.unit(&ask.entry.unit) {
        Ok(u) => u,
        // Not the same as a service that is down: its jobs' work would be
        // given up.
        Err(e) => {
            tracing::warn!("can't tell whether {} runs: {e:#}", ask.name);
            return None;
        }
    };
    let queue = match unit {
        Some(_) => ask.entry.queue(host).map_err(|e| format!("{e:#}")),
        None => Err("it isn't running".into()),
    };
    let mut fates = HashMap::new();
    if let Ok(there) = &queue {
        for id in &ask.follow {
            if there.iter().any(|p| p.id == *id) {
                fates.insert(id.clone(), Some(Fate::Accepted));
            } else if let Ok(fate) = ask.entry.outcome(host, id) {
                fates.insert(id.clone(), fate);
            }
        }
        for p in there {
            let out = ask.cancel.contains(&p.id) || p.client.as_ref().is_some_and(|c| ask.clients.contains(c));
            if out {
                match ask.entry.cancel(host, &p.id) {
                    Ok(()) => tracing::info!("took prompt {} out of {}", p.id, ask.name),
                    Err(e) => tracing::warn!("prompt {} stays in {}: {e:#}", p.id, ask.name),
                }
            }
        }
        if ask.free && there.is_empty() {
            match ask.entry.free(host) {
                Ok(()) => tracing::info!("{} was told to drop the models it keeps", ask.name),
                Err(e) => tracing::warn!("{} keeps its models: {e:#}", ask.name),
            }
        }
    }
    Some(Heard {
        name: ask.name.clone(),
        unit,
        queue,
        fates,
    })
}

impl Shared {
    pub fn reread(&mut self, text: String) {
        if self.text.as_ref() == Some(&text) {
            return;
        }
        match services::read(&text) {
            Ok(entries) => {
                self.error = None;
                let mut before = std::mem::take(&mut self.known);
                for (name, entry) in entries {
                    let seen = before.remove(&name).filter(|s| s.entry == entry);
                    self.known.insert(name, seen.unwrap_or_else(|| Seen::new(entry)));
                }
            }
            Err(e) => {
                tracing::warn!("jobs.toml can't be used: {e}");
                self.error = Some(e);
            }
        }
        self.text = Some(text);
    }

    /// The service a request names, or why there is none.
    pub fn pick(&self, name: &str) -> Answer<String> {
        let entries: Services = self.known.iter().map(|(n, s)| (n.clone(), s.entry.clone())).collect();
        services::pick(&entries, name).map_err(|why| {
            JobError::Refused(match &self.error {
                Some(e) => format!("{why} (jobs.toml can't be read: {e})"),
                None => why,
            })
        })
    }

    pub fn remember(journal: &Journal) -> Shared {
        let watched = journal.note(WATCHED).ok().flatten();
        Shared {
            watched: watched.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default(),
            ..Default::default()
        }
    }

    /// What each service's unit holds, by the same look as the jobs.
    pub fn measure(&mut self, groups: &HashMap<String, Option<Group>>, used: Option<&[GpuUse]>) {
        for (name, s) in &mut self.known {
            let Some(g) = groups.get(name) else { continue };
            let g = g.clone().unwrap_or_default();
            (s.held, s.cpu_us, s.pids) = (g.held, g.cpu_us, g.pids);
            if let Some(used) = used {
                s.vram = used.iter().filter(|u| s.pids.contains(&u.pid)).map(|u| u.bytes).sum();
            }
        }
    }
}

impl Seen {
    fn new(entry: Service) -> Seen {
        Seen {
            entry,
            at: 0,
            unit: None,
            queue: Err("it wasn't looked at yet".into()),
            held: 0,
            vram: 0,
            cpu_us: 0,
            pids: Vec::new(),
            freed_at: 0,
            free: false,
            restarting: false,
        }
    }

    /// Whether the prompt that runs now is this job's.
    fn works_for(&self, job: &Job) -> bool {
        let unit = job.unit();
        let mine = |p: &Prompt| {
            p.client.as_deref() == Some(&unit)
                || job.at_service.as_ref().is_some_and(|a| a.sent.iter().any(|s| s.id == p.id))
        };
        matches!(&self.queue, Ok(q) if q.iter().any(|p| p.running && mine(p)))
    }
}

/// What is measured for a job in a service: what the service holds. It counts
/// as this job's growth while its own prompt runs.
pub(super) fn charge(job: &mut Job, live: &mut Live, s: &Seen) {
    (live.held, live.vram) = (s.held, s.vram);
    live.mine = s.works_for(job);
    let Some(at) = &job.at_service else { return };
    if live.mine && s.held > at.base_ram {
        job.peak_ram = job.peak_ram.max(s.held);
    }
    if live.mine && s.vram > at.base_vram {
        job.peak_vram = job.peak_vram.max(s.vram);
    }
}

/// Whether a job whose own processes are gone still has something going on in
/// its service.
pub(super) fn holds_on(job: &mut Job, s: Option<&Seen>, now: i64) -> bool {
    if let Some(at) = job.at_service.as_mut() {
        at.left_at.get_or_insert(now);
    }
    let (Some(at), Some(s)) = (&job.at_service, s) else {
        return false;
    };
    let left = job.main_exited_at.unwrap_or(now);
    if job.request.maintenance {
        // The next job gets the service once it answers again.
        let settled = s.at > left && (s.unit.is_none() || s.queue.is_ok());
        return !settled && job.stop.is_none();
    }
    match &job.stop {
        Some(stop) => now < stop.deadline && at.count(|f| f == Fate::Accepted) > 0,
        None if at.count(|f| f == Fate::Accepted) > 0 => true,
        None if job.exit == Some(Exit::Code(0)) && at.sent.iter().all(|s| !s.fate.open() || s.client_knows(Some(left))) => false,
        None => at.count(Fate::open) > 0 && s.entry.unknown_release.is_none_or(|ms| now - left < ms),
    }
}

/// Its client went before the service had seen all it meant to send. Returns
/// what its session is told, once.
pub(super) fn client_gone(job: &mut Job, now: i64) -> Option<String> {
    let left = job.main_exited_at?;
    let at = job.at_service.as_mut()?;
    let unseen = at.count(|f| f == Fate::Unknown);
    if unseen == 0 || at.told_gone || job.stop.is_some() || job.request.maintenance || now - left < GONE_TOLD_MS {
        return None;
    }
    at.told_gone = true;
    let service = job.request.service.as_deref().unwrap_or("its service");
    let text = format!(
        "its command is over, and {} it was to send never turned up in {service}. {} may still arrive, so the \
         job keeps its place and what it reserved. If nothing was sent, `job cancel {}`",
        count(unseen, "prompt"),
        if unseen == 1 { "It" } else { "They" },
        job.num
    );
    job.notices.push(text.clone());
    Some(format!("job {}: {text}.", job.title()))
}

/// Its command ended well, so what only the command can know went well too.
pub(super) fn believe(job: &mut Job) {
    let left = job.main_exited_at;
    if let Some(at) = job.at_service.as_mut() {
        let before = at.sent.len();
        at.sent.retain(|s| !s.client_knows(left));
        at.done += (before - at.sent.len()) as u32;
    }
}

/// Why a job that got through isn't done, where its service says so.
pub(super) fn verdict(job: &Job) -> Option<String> {
    let at = job.at_service.as_ref().filter(|a| !a.sent.is_empty())?;
    let service = job.request.service.as_deref().unwrap_or("its service");
    let all = at.sent.len() + at.done as usize;
    let parts: Vec<String> = [
        (Fate::Failed, "failed"),
        (Fate::Removed, "gone from its queue without a result"),
        (Fate::Lost, "lost when it was restarted or died"),
        (Fate::Accepted, "not over"),
        (Fate::Unknown, "never seen there"),
    ]
    .into_iter()
    .filter_map(|(fate, how)| {
        let n = at.count(|f| f == fate);
        (n > 0).then(|| format!("{n} {how}"))
    })
    .collect();
    Some(format!("of {} for {service}, {}", count(all, "prompt"), parts.join(", ")))
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// Whether the prompts of a job that is being stopped are taken out now. One
/// that saves may first want to see the current one end.
fn cancels_now(job: &Job, now: i64) -> bool {
    job.stop.as_ref().is_some_and(|s| {
        !job.request.can_save() || job.main_exited_at.is_some() || now >= s.deadline || s.why == StopWhy::Floor
    })
}

impl Owned {
    fn asks(&mut self, anyway: bool, now: i64) -> Vec<Ask> {
        let matters = anyway
            || self.jobs.iter().any(|j| {
                j.state != State::Running || j.request.service.is_some() || matches!(&j.pause, Some(p) if p.why != PauseWhy::User)
            });
        // Or whether somebody uses it without a job is what is asked.
        let counting = self.tally.counts(now);
        let (jobs, watched) = (&self.jobs, &self.shared.watched);
        let mut out = Vec::new();
        for (name, s) in &mut self.shared.known {
            let left: Vec<String> = watched.iter().filter(|w| w.service == *name).map(|w| w.id.clone()).collect();
            let due = counting && now - s.at >= COUNT_EVERY_MS;
            if s.restarting || (!matters && !due && left.is_empty()) {
                continue;
            }
            let mut ask = Ask {
                name: name.clone(),
                entry: s.entry.clone(),
                follow: left.clone(),
                cancel: left,
                clients: Vec::new(),
                free: std::mem::take(&mut s.free),
            };
            for j in jobs.iter().filter(|j| j.request.in_service() == Some(name)) {
                let Some(at) = &j.at_service else { continue };
                let open = at.sent.iter().filter(|s| s.fate.open()).map(|s| s.id.clone());
                ask.follow.extend(open.clone());
                if cancels_now(j, now) {
                    ask.cancel.extend(open);
                    ask.clients.push(j.unit());
                }
            }
            out.push(ask);
        }
        out
    }

    /// Take in what a service said. Returns whether anything is new.
    fn heard(&mut self, h: Heard, now: i64) -> bool {
        let Some(s) = self.shared.known.get_mut(&h.name) else {
            return false;
        };
        let mut news = s.at == 0 || s.unit != h.unit || s.queue != h.queue;
        (s.at, s.unit, s.queue) = (now, h.unit, h.queue);
        let run = s.unit.as_ref().map(|u| u.run.clone());
        let mut letters = Vec::new();
        for job in &mut self.jobs {
            if job.state != State::Running || job.request.service.as_ref() != Some(&h.name) {
                continue;
            }
            let (unit, title) = (job.unit(), job.title());
            let Some(at) = job.at_service.as_mut() else { continue };
            if at.run != run {
                let was = std::mem::replace(&mut at.run, run.clone());
                (at.base_ram, at.base_vram) = (0, 0);
                let lost = at.count(Fate::open);
                for sent in at.sent.iter_mut().filter(|s| s.fate.open()) {
                    sent.fate = Fate::Lost;
                }
                // A maintenance job is what does it.
                if was.is_some() && !job.request.maintenance {
                    let text = format!(
                        "{} was restarted or died while this job had it{}",
                        h.name,
                        match lost {
                            0 => String::new(),
                            1 => ". One of its prompts was lost".into(),
                            n => format!(". {n} of its prompts were lost"),
                        }
                    );
                    job.notices.push(text.clone());
                    letters.push((job.node.clone(), job.session.clone(), format!("job {title}: {text}.")));
                }
            }
            for sent in at.sent.iter_mut().filter(|s| s.fate.open()) {
                match h.fates.get(&sent.id) {
                    Some(Some(fate)) => {
                        sent.fate = *fate;
                        if *fate == Fate::Accepted {
                            sent.seen_at = Some(now);
                        }
                    }
                    Some(None) if sent.fate == Fate::Accepted => sent.fate = Fate::Removed,
                    Some(None) => sent.absent = at.left_at.is_some_and(|left| now - left >= ABSENT_MS),
                    _ => {}
                }
            }
            // A client that gave no id for it is known by its name alone.
            for p in s.queue.iter().flatten().filter(|p| p.client.as_deref() == Some(&unit)) {
                if !at.sent.iter().any(|x| x.id == p.id) {
                    at.sent.push(Sent::new(p.id.clone(), Fate::Accepted, Some(now)));
                }
            }
            let before = at.sent.len();
            at.sent.retain(|s| s.fate != Fate::Done);
            at.done += (before - at.sent.len()) as u32;
        }

        let watched = self.shared.watched.clone();
        self.shared.watched.retain_mut(|w| {
            if w.service != h.name {
                return true;
            }
            if w.run != run {
                return false;
            }
            match h.fates.get(&w.id) {
                Some(Some(Fate::Accepted)) => {
                    if !w.seen {
                        letters.push((
                            w.node.clone(),
                            w.session.clone(),
                            format!(
                                "a prompt of job {}, which is over, turned up in {} after all. It was taken out: \
                                 nothing is reserved for it any more.",
                                w.job, h.name
                            ),
                        ));
                    }
                    w.seen = true;
                    true
                }
                Some(Some(_)) => false,
                Some(None) => !w.seen,
                None => true,
            }
        });
        if self.shared.watched != watched {
            self.note_watched();
        }
        for (node, session, text) in letters {
            news = true;
            tracing::info!("{text}");
            if let Some(session) = session {
                if let Err(e) = self.journal.post(&node, &session, &format!("ASM job queue: {text}")) {
                    tracing::warn!("a session won't hear about its service: {e:#}");
                }
            }
        }
        news
    }

    /// A job is over: go on looking for what it may still have on the way.
    pub(super) fn watch_for(&mut self, jobs: Vec<Job>) {
        for job in jobs {
            let (Some(at), Some(service)) = (&job.at_service, &job.request.service) else { continue };
            for s in at.sent.iter().filter(|s| s.fate.open()) {
                self.shared.watched.push(Watched {
                    service: service.clone(),
                    run: at.run.clone(),
                    id: s.id.clone(),
                    job: job.title(),
                    node: job.node.clone(),
                    session: job.session.clone(),
                    seen: s.fate == Fate::Accepted,
                });
            }
        }
        self.note_watched();
    }

    fn note_watched(&self) {
        let text = (!self.shared.watched.is_empty()).then(|| serde_json::to_string(&self.shared.watched).ok()).flatten();
        self.note(WATCHED, text.as_deref());
    }

    /// Who has a service, or what it is busy with. `but`: as if that job were
    /// gone.
    fn busy(&self, name: &str, but: Option<i64>) -> Option<Taken> {
        let taken = |key: String, soft, text| Some(Taken { key, text, soft });
        let holder = self.jobs.iter().find(|j| {
            matches!(j.state, State::Granted | State::Running)
                && j.request.service.as_deref() == Some(name)
                && Some(j.num) != but
        });
        if let Some(j) = holder {
            return taken(format!("service{}", j.num), false, format!("{name} is in use by job {}", j.num));
        }
        let s = self.shared.known.get(name)?;
        if s.restarting {
            return taken("restart".into(), false, format!("{name} is being restarted"));
        }
        let queue = s.queue.as_ref().ok().filter(|q| !q.is_empty())?;
        let running = queue.iter().filter(|p| p.running).count();
        // While its own job is looked past, what that sent isn't in the way.
        but.is_none().then(|| Taken {
            key: "outside".into(),
            text: format!(
                "{name} is in use from outside the queue: {running} running, {} waiting in it",
                queue.len() - running
            ),
            soft: true,
        })
    }

    /// What keeps a job's service from taking it now.
    pub(super) fn slot(&self, r: &Request, but: Option<i64>) -> Option<Taken> {
        let name = r.service.as_deref()?;
        let no = |key: &str, soft, text: String| Some(Taken { key: key.into(), text, soft });
        let Some(s) = self.shared.known.get(name) else {
            return no("unknown", false, format!("{name} isn't in jobs.toml any more"));
        };
        if let Some(t) = self.busy(name, but) {
            return Some(t);
        }
        if s.at == 0 || self.at - s.at > FRESH_MS {
            return no("asking", false, format!("{name} is being asked what it does"));
        }
        if r.maintenance {
            if s.entry.maintenance == Maintenance::User {
                return no("allow", true, format!("only the user may take {name} out of use, and hasn't started this yet"));
            }
            return match (&s.unit, &s.queue) {
                (Some(_), Err(e)) => no(
                    "silent",
                    true,
                    format!("{name} doesn't answer ({e}), so what it is doing isn't known. The user can start this all the same"),
                ),
                _ => None,
            };
        }
        match (&s.unit, &s.queue) {
            (None, _) => no("down", false, format!(
                "{name} isn't running ({}). Once it is, this goes on: `job service restart {name}` starts it",
                s.entry.unit
            )),
            (_, Err(e)) => no("silent", false, format!("{name} doesn't answer: {e}")),
            _ => None,
        }
    }

    /// What a waiting job would add to the machine: what its service holds
    /// already is there.
    pub(super) fn beside(&self, r: &Request, mut need: Need) -> Need {
        if let Some(s) = r.in_service().and_then(|n| self.shared.known.get(n)) {
            need.ram = need.ram.saturating_sub(s.held);
            if need.vram > 0 {
                // Never none at all: it does use the GPU.
                need.vram = need.vram.saturating_sub(s.vram).max(1);
            }
            need.on = s.entry.gpu.clone();
        }
        need
    }

    /// Have idle services drop the models they keep, when that may let the
    /// first job in line start or a paused one go on.
    pub(super) fn reclaim(&mut self, set: &Settings, now: i64) {
        let mut wants = (!self.starving.ram.is_empty(), !self.starving.vram.is_empty());
        let mut head = None;
        if wants == (false, false) {
            let running = self.running();
            let line = admit::order(&self.now, &running, &self.waiting(), &set.limits, now);
            let Some(first) = line.iter().find(|w| !w.held) else { return };
            let short = self.now.shortfall(&first.need, &running, &set.limits).0;
            let lacks = |what| short.iter().any(|(k, _)| *k == what);
            wants = (lacks(Short::Ram), lacks(Short::Vram));
            head = self.jobs.iter().find(|j| j.num == first.num).and_then(|j| j.request.service.clone());
        }
        let idle: Vec<String> = self
            .shared
            .known
            .iter()
            .filter(|(name, s)| {
                let much = (wants.0 && s.held >= FREE_LEAST) || (wants.1 && s.vram >= FREE_LEAST);
                much && head.as_ref() != Some(name)
                    && now - s.at <= FRESH_MS
                    && now - s.freed_at >= FREE_EVERY_MS
                    && matches!(&s.queue, Ok(q) if q.is_empty())
                    && self.busy(name, None).is_none()
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in idle {
            if let Some(s) = self.shared.known.get_mut(&name) {
                (s.free, s.freed_at) = (true, now);
            }
        }
    }

    pub(super) fn services_view(&self) -> Vec<Value> {
        let row = |(name, s): (&String, &Seen)| {
            let count = |running| s.queue.as_ref().map_or(0, |q| q.iter().filter(|p| p.running == running).count());
            let holder = self.jobs.iter().find(|j| {
                j.request.service.as_ref() == Some(name) && matches!(j.state, State::Granted | State::Running)
            });
            json!({
                "name": name,
                "unit": s.entry.unit,
                "up": s.unit.is_some(),
                "looked_at": s.at,
                "problem": s.queue.as_ref().err().filter(|_| s.unit.is_some()),
                "held_ram": s.held,
                "held_vram": s.vram,
                "running": count(true),
                "waiting": count(false),
                "job": holder.map(|j| j.num),
                "outside": holder.is_none() && count(true) + count(false) > 0,
                "restarting": s.restarting,
            })
        };
        self.shared.known.iter().map(row).collect()
    }
}
