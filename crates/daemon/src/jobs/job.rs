//! What the queue keeps about a job.

use serde::{Deserialize, Serialize};

use super::admit::ceiling;
use super::services::Fate;
use super::units::{duration, size};

/// Jobs are measured once a second, so what a shorter one used isn't known.
pub(super) const MEASURED_MS: i64 = 5_000;

/// What a job asks for when it is submitted.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Request {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub why: Option<String>,
    pub command: Vec<String>,
    pub cwd: String,
    /// Peak RAM, in bytes. The hard ceiling is a margin above it. 0: what the
    /// last run of this job took.
    #[serde(default)]
    pub ram: u64,
    #[serde(default)]
    pub vram: u64,
    #[serde(default = "one")]
    pub cpus: u32,
    /// The GPU to itself.
    #[serde(default)]
    pub exclusive: bool,
    #[serde(default)]
    pub priority: i32,
    /// `None`: the queue's default.
    #[serde(default)]
    pub ttl_ms: Option<i64>,
    /// The command is meant to exit and leave its work running.
    #[serde(default)]
    pub detach: bool,
    /// Running it twice does no harm, so the queue may start it over.
    #[serde(default)]
    pub rerun: bool,
    /// It saves when asked to stop, and goes on from there.
    #[serde(default)]
    pub resumable: bool,
    /// What to run in place of the command once a checkpoint exists.
    #[serde(default)]
    pub resume_with: Option<String>,
    /// `None`: by file if it is resumable, by signal otherwise.
    #[serde(default)]
    pub stop_by: Option<StopBy>,
    /// Run by a helper beside the job when it is asked to stop.
    #[serde(default)]
    pub on_stop: Option<String>,
    #[serde(default)]
    pub on_stop_ram: Option<u64>,
    #[serde(default)]
    pub stop_grace_ms: Option<i64>,
    /// The size is right although the last run took more.
    #[serde(default)]
    pub as_declared: bool,
    /// Its sizes are a guess for a first run: once a run is known, what that
    /// took counts, whether it is more or less.
    #[serde(default)]
    pub guess: bool,
    /// The shared service it sends its work to. The sizes are then the
    /// service's, at this job's peak.
    #[serde(default)]
    pub service: Option<String>,
    /// It needs the service kept free while it works on it. The sizes are its
    /// own.
    #[serde(default)]
    pub maintenance: bool,
    /// All it does is to start the service anew.
    #[serde(default)]
    pub restart: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StopBy {
    File,
    Signal,
}

impl Request {
    /// The service whose memory this job uses in place of its own.
    pub fn in_service(&self) -> Option<&str> {
        self.service.as_deref().filter(|_| !self.maintenance)
    }

    /// The most RAM a reservation of `ram` may come to. A service is never
    /// capped, so nothing is kept for it to overshoot into.
    pub fn most(&self, ram: u64) -> u64 {
        if self.in_service().is_some() {
            ram
        } else {
            ceiling(ram)
        }
    }

    /// How the job is asked to stop. The ways are never combined: a signal
    /// would end a job that watches for the file before it looked.
    pub fn asked_by(&self) -> StopBy {
        let file = self.resumable || self.on_stop.is_some();
        self.stop_by.unwrap_or(if file { StopBy::File } else { StopBy::Signal })
    }

    /// Whether the job has said that it does something when asked to stop.
    pub fn can_save(&self) -> bool {
        self.resumable || self.on_stop.is_some() || self.stop_by == Some(StopBy::File)
    }
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    /// May start: its CLI is making the cgroup. Counted in full.
    Granted,
    Running,
    Done,
    Failed,
    Cancelled,
    Killed,
    /// By the queue, to free memory for another.
    Stopped,
}

impl State {
    pub fn ended(self) -> bool {
        !matches!(self, State::Queued | State::Granted | State::Running)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Granted => "starting",
            State::Running => "running",
            State::Done => "done",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
            State::Killed => "killed",
            State::Stopped => "stopped",
        }
    }
}

/// A process, told apart from a later one with the same pid by its start time.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub start: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Cause {
    /// The TTL ran out.
    Ttl,
    /// The command exited and left processes behind.
    Left,
    /// It has done nothing for a while.
    Idle,
}

/// The owner has been asked whether the job is still needed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Review {
    pub opened_at: i64,
    pub causes: Vec<Cause>,
    /// What the owner is told, as it was when the review opened.
    pub text: String,
    /// When it was typed into the owning session. At most once.
    #[serde(default)]
    pub typed_at: Option<i64>,
    /// There is nobody to ask, or nobody answered: it is the user's now.
    #[serde(default)]
    pub for_user: bool,
}

/// A stop in progress.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Stop {
    pub at: i64,
    /// Killed if it is still there.
    pub deadline: i64,
    /// The command had already exited: this only clears up what it left.
    pub leftovers: bool,
    /// What the command left behind has been asked to end too.
    #[serde(default)]
    pub swept: bool,
    #[serde(default)]
    pub killed: bool,
    #[serde(default)]
    pub why: StopWhy,
    /// The hard ceiling while it saves: it may need more memory for that.
    #[serde(default)]
    pub lent: Option<u64>,
    /// It is to run again afterwards.
    #[serde(default)]
    pub again: bool,
    /// With this much RAM, where that isn't what it has.
    #[serde(default)]
    pub next_ram: Option<u64>,
    #[serde(default)]
    pub next_vram: Option<u64>,
    /// The signal was sent, where it is asked by one.
    #[serde(default)]
    pub asked: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StopWhy {
    /// Its owner cancelled it.
    #[default]
    Owner,
    /// The user stopped another's job.
    User,
    /// Nobody answered its review.
    NoAnswer,
    /// Every job waited for room. This one makes way for that one.
    Stuck(i64),
    /// Its priority is low, its TTL is over, and that job waits.
    GiveWay(i64),
    /// It needs more than this host has.
    TooBig,
    /// It outgrew its size in a service, which can't be paused, and the machine
    /// was about to run out.
    Floor,
}

impl StopWhy {
    /// Whether the queue chose to, and not a person or a session.
    pub fn by_queue(self) -> bool {
        matches!(self, StopWhy::Stuck(_) | StopWhy::GiveWay(_) | StopWhy::TooBig | StopWhy::Floor)
    }
}

/// A running job that is frozen. It keeps what it holds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Pause {
    pub at: i64,
    pub why: PauseWhy,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PauseWhy {
    /// Only the user lets it go on.
    User,
    /// It outgrew its reservation and there is no room. It goes on by itself.
    Room { ram: bool, vram: bool },
}

/// A job that made way stays out until the other has started, or ended.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct After {
    pub num: i64,
    pub ended: bool,
}

/// How many CPUs an ended job kept busy.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct CpuUse {
    /// Over the whole run, to a tenth.
    pub average: f64,
    /// What to ask for next time. Never more than this host hands out: such a
    /// job would be refused.
    pub ask: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Grant {
    /// What the job's first process shows to be let through.
    pub token: String,
    pub expires: i64,
    /// The user started it by hand, whatever its service is doing.
    #[serde(default)]
    pub forced: bool,
}

/// What a running job has to do with its service.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AtService {
    /// The start of the service it was given. `None`: it didn't run.
    pub run: Option<String>,
    /// What the service held then. Up to that, nothing is this job's doing.
    pub base_ram: u64,
    pub base_vram: u64,
    /// Prompts that got done. The others are in `sent`.
    #[serde(default)]
    pub done: u32,
    pub sent: Vec<Sent>,
    /// There is no room for how far it grew, since when.
    pub short_since: Option<i64>,
    /// Its session was told that its client went before its prompts were seen.
    pub told_gone: bool,
    /// Since when none of the job's own processes is left.
    #[serde(default)]
    pub left_at: Option<i64>,
}

/// A piece of work it sent, or said it would send.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Sent {
    pub id: String,
    pub fate: Fate,
    /// When it was last in the service's queue.
    #[serde(default)]
    pub seen_at: Option<i64>,
    /// It never was, and still wasn't well after its client had left.
    #[serde(default)]
    pub absent: bool,
}

impl Sent {
    pub fn new(id: String, fate: Fate, seen_at: Option<i64>) -> Sent {
        Sent { id, fate, seen_at, absent: false }
    }

    /// The service has nothing on it any more, and had nothing after its client
    /// `left`. A client that takes its result may delete the entry, as Comfy
    /// Studio does, so the client knows how it ended. One that is over between
    /// two looks was never seen at all.
    pub fn client_knows(&self, left: Option<i64>) -> bool {
        match self.fate {
            Fate::Removed => left.is_none_or(|left| self.seen_at.is_none_or(|at| at <= left)),
            Fate::Unknown => self.absent,
            _ => false,
        }
    }
}

impl AtService {
    pub fn count(&self, is: impl Fn(Fate) -> bool) -> usize {
        self.sent.iter().filter(|s| is(s.fate)).count()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Job {
    /// Short, per host: what people and agents type.
    pub num: i64,
    pub id: String,
    /// The daemon it came through.
    pub node: String,
    /// The owning session. `None`: started by the user outside every session.
    pub session: Option<String>,
    pub owner: String,
    pub request: Request,
    pub state: State,
    pub queued_at: i64,
    /// `job run`, while it waits. If it goes, a job that hasn't started goes
    /// with it.
    pub cli: Proc,
    /// Where the user put it in the line, lowest first.
    #[serde(default)]
    pub placed: Option<i64>,
    /// The user holds it back.
    #[serde(default)]
    pub held: bool,

    /// How often it was granted. A grant that isn't taken up is one too.
    #[serde(default)]
    pub attempt: u32,
    #[serde(default)]
    pub grant: Option<Grant>,
    /// The GPU it was given, by UUID.
    #[serde(default)]
    pub gpu: Option<String>,
    /// What is reserved now. A `job keep --ram` lowers it.
    pub ram: u64,
    pub vram: u64,

    #[serde(default)]
    pub cgroup: Option<String>,
    #[serde(default)]
    pub main: Option<Proc>,
    /// The start of the systemd manager it runs under.
    #[serde(default)]
    pub manager: Option<String>,
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub main_exited_at: Option<i64>,
    #[serde(default)]
    pub exit: Option<Exit>,
    /// The signal that told its `job run`, and so the command, to end.
    #[serde(default)]
    pub told: Option<i32>,
    #[serde(default)]
    pub ended_at: Option<i64>,
    /// Why it ended as it did, when the state alone doesn't say.
    #[serde(default)]
    pub reason: Option<String>,

    pub ttl_ms: i64,
    #[serde(default)]
    pub ttl_due: Option<i64>,
    #[serde(default)]
    pub kept: u32,
    #[serde(default)]
    pub review: Option<Review>,
    /// It was reviewed for idling in this TTL already.
    #[serde(default)]
    pub idle_asked: bool,
    /// It was reviewed for what its command left behind already.
    #[serde(default)]
    pub left_asked: bool,
    #[serde(default)]
    pub stop: Option<Stop>,
    #[serde(default)]
    pub pause: Option<Pause>,
    /// Time spent paused in this attempt, before the pause it is in.
    #[serde(default)]
    pub paused_ms: i64,
    /// Its session was told that it is paused for want of room, and in which
    /// stuck state.
    #[serde(default)]
    pub pause_told: Option<i64>,
    /// The reservation `job run` last printed.
    #[serde(default)]
    pub ram_told: u64,
    /// The latest checkpoint it confirmed, in any attempt.
    #[serde(default)]
    pub saved_at: Option<i64>,
    /// The next attempt goes on from a checkpoint.
    #[serde(default)]
    pub resuming: bool,
    #[serde(default)]
    pub after: Option<After>,
    #[serde(default)]
    pub at_service: Option<AtService>,
    /// It was lost with the systemd manager once. Not started over twice.
    #[serde(default)]
    pub lost_before: bool,
    /// It gave way and didn't confirm that it saved. It isn't asked to again.
    #[serde(default)]
    pub gave_way_unsaved: bool,
    /// It was stopped or killed while it still grew: its peak isn't known.
    #[serde(default)]
    pub outgrew: bool,

    #[serde(default)]
    pub containers: Vec<JobContainer>,
    /// CPU time of its containers that are gone.
    #[serde(default)]
    pub containers_cpu_us: u64,

    #[serde(default)]
    pub peak_ram: u64,
    #[serde(default)]
    pub peak_vram: u64,
    /// Set when it ends. `None`: too short to tell.
    #[serde(default)]
    pub cpu: Option<CpuUse>,
    /// What the CLI prints, in order.
    #[serde(default)]
    pub notices: Vec<String>,
}

/// A Docker container that a job started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobContainer {
    pub id: String,
    pub name: String,
    pub cgroup: String,
    /// The `docker` command that started it, or 0 if its label says whose it is.
    pub by: u32,
    /// Its name or its label says it is the job's, so it is stopped with it.
    pub sure: bool,
    /// The queue paused it.
    #[serde(default)]
    pub paused: bool,
}

impl Job {
    /// The systemd scope the job runs in.
    pub fn unit(&self) -> String {
        match self.attempt {
            0 | 1 => format!("asm-job-{}", self.id),
            n => format!("asm-job-{}-{n}", self.id),
        }
    }

    /// `41 (train-lora) of claude (1a2b3c4d)`, for the log. The command isn't in
    /// it: people put passwords in those.
    pub fn in_log(&self) -> String {
        format!("{} of {}", self.title(), self.owner)
    }

    /// `41 (train-lora)`.
    pub fn title(&self) -> String {
        match self.request.name.as_deref() {
            Some(name) => format!("{} ({name})", self.num),
            None => self.num.to_string(),
        }
    }

    /// What the job declared against what it used, and what to ask for next
    /// time. `None` when it ended before it was measured. Only a job that got
    /// done shows that less is enough: another may have ended before it grew.
    pub fn report(&self) -> Option<String> {
        let mut parts = Vec::new();
        let done = self.state == State::Done;
        let brief = matches!((self.started_at, self.ended_at), (Some(s), Some(e)) if e - s < MEASURED_MS);
        for (what, asked, peak) in [
            ("RAM", self.request.ram, self.peak_ram),
            ("GPU memory", self.request.vram, self.peak_vram),
        ] {
            let too_much = peak > asked || (self.outgrew && what == "RAM");
            // It takes what is free there, whatever the job needs.
            if what != "RAM" && too_much && self.request.in_service().is_some() {
                continue;
            }
            if peak == 0 || (brief && !too_much) {
                continue;
            }
            let mut s = format!("declared {} of {what}, peaked at {}", size(asked), size(peak));
            let suggest = suggested(peak);
            if self.outgrew && what == "RAM" {
                s += &format!(
                    ". It was still growing, so its true peak isn't known: ask for at least {}",
                    size(suggested_growing(peak))
                );
            } else if peak > asked {
                let over = (peak - asked) * 100 / asked.max(1);
                s += &format!(" ({over}% over). Ask for {} next time", size(suggest));
            } else if done && suggest < asked && asked - suggest >= asked / 4 {
                s += &format!(". {} would have been enough", size(suggest));
            }
            parts.push(s);
        }
        if let Some(CpuUse { average, ask }) = self.cpu {
            let asked = self.request.cpus;
            let was = format!(
                "declared {asked} CPU{}, used {average} on average",
                if asked == 1 { "" } else { "s" }
            );
            if ask > asked && average >= f64::from(asked) * 1.25 {
                parts.push(format!("{was}. Use `--cpus {ask}` next time"));
            } else if done && ask < asked && average * 3.0 < f64::from(asked) {
                // Only when far off: beside other jobs one is slowed down, and
                // uses less than it would alone.
                parts.push(format!("{was}. `--cpus {ask}` would have been enough"));
            }
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// The most RAM the kernel lets it hold now.
    pub fn most_ram(&self) -> u64 {
        let lent = self.stop.as_ref().and_then(|s| s.lent);
        lent.unwrap_or(self.request.most(self.ram))
    }

    /// How long it has run in this attempt, not counting pauses.
    pub fn worked_ms(&self, now: i64) -> i64 {
        let pause = self.pause.as_ref().map_or(0, |p| now - p.at);
        self.started_at.map_or(0, |s| now - s - self.paused_ms - pause)
    }

    /// How long it ran, or has run.
    pub fn ran_for(&self, now: i64) -> Option<String> {
        Some(duration(self.ended_at.unwrap_or(now) - self.started_at?))
    }
}

/// The most that is asked for beyond a peak that was measured.
const MOST_MARGIN: u64 = 2 << 30;

/// A peak plus 10%, rounded up to a figure one would type, and at most
/// [`MOST_MARGIN`] more than the peak. A tenth of a large job is what several
/// small ones need, and large jobs don't vary by that much.
pub(super) fn suggested(peak: u64) -> u64 {
    let (want, step) = a_tenth_more(peak);
    want.min((peak + MOST_MARGIN) / step * step)
}

/// The same for a job that was ended at `reached` while it still grew. How far it
/// would have gone isn't known, so it gets a quarter more, and all of the 10%.
pub(super) fn suggested_growing(reached: u64) -> u64 {
    a_tenth_more(reached + reached / 4).0
}

/// Rounded up, and to what.
fn a_tenth_more(ram: u64) -> (u64, u64) {
    let want = ram + ram / 10;
    let step = if want > 2 << 30 { 1 << 30 } else { 128 << 20 };
    (want.div_ceil(step) * step, step)
}

#[cfg(test)]
pub(super) fn sample(num: i64, ram: u64) -> Job {
    Job {
        num,
        id: format!("id{num}"),
        node: "n".into(),
        session: Some("s1".into()),
        owner: "claude (s1)".into(),
        request: Request {
            name: None,
            why: None,
            command: vec!["true".into()],
            cwd: "/".into(),
            ram,
            vram: 0,
            cpus: 1,
            exclusive: false,
            priority: 0,
            ttl_ms: None,
            ..Request::default()
        },
        state: State::Queued,
        queued_at: 0,
        cli: Proc { pid: 1, start: 1 },
        placed: None,
        held: false,
        attempt: 0,
        grant: None,
        gpu: None,
        ram,
        vram: 0,
        cgroup: None,
        main: None,
        manager: None,
        started_at: None,
        main_exited_at: None,
        told: None,
        exit: None,
        ended_at: None,
        reason: None,
        ttl_ms: 1,
        ttl_due: None,
        kept: 0,
        review: None,
        idle_asked: false,
        left_asked: false,
        stop: None,
        pause: None,
        paused_ms: 0,
        pause_told: None,
        ram_told: 0,
        saved_at: None,
        resuming: false,
        after: None,
        at_service: None,
        lost_before: false,
        gave_way_unsaved: false,
        outgrew: false,
        containers: Vec::new(),
        containers_cpu_us: 0,
        peak_ram: 0,
        peak_vram: 0,
        cpu: None,
        notices: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_ends_with_the_cpus_it_used() {
        let mut j = sample(1, 1 << 30);
        let mut said = |state, cpus, average, ask| {
            j.state = state;
            j.request.cpus = cpus;
            j.cpu = Some(CpuUse { average, ask });
            j.report()
        };
        assert_eq!(
            said(State::Done, 1, 17.4, 18).unwrap(),
            "declared 1 CPU, used 17.4 on average. Use `--cpus 18` next time"
        );
        assert!(said(State::Failed, 1, 17.4, 18).is_some(), "that much it did use");
        assert_eq!(said(State::Done, 1, 1.2, 2), None, "near enough");
        assert_eq!(said(State::Done, 28, 30.0, 28), None, "this host has no more to give");
        assert_eq!(
            said(State::Done, 16, 3.2, 4).unwrap(),
            "declared 16 CPUs, used 3.2 on average. `--cpus 4` would have been enough"
        );
        assert_eq!(said(State::Failed, 16, 3.2, 4), None);
        assert_eq!(said(State::Done, 1, 0.0, 1), None, "it can't ask for less");
        assert_eq!(
            said(State::Done, 14, 9.4, 10),
            None,
            "a render that uses 13 to 17 alone, beside another on the same GPU"
        );
    }

    #[test]
    fn what_is_asked_for_beyond_a_peak_is_a_tenth_and_at_most_2_gb() {
        const GB: u64 = 1 << 30;
        assert_eq!([1, 12, 20, 46].map(|n| suggested(n * GB) / (128 << 20)), [9, 14 * 8, 22 * 8, 48 * 8]);
        assert_eq!(suggested(45 * GB + 700 * (1 << 20)), 47 * GB);
        assert_eq!(suggested_growing(40 * GB), 55 * GB, "its peak isn't known");
    }

    #[test]
    fn a_job_ends_with_declared_against_measured() {
        const GB: u64 = 1 << 30;
        let mut j = sample(1, 10 * GB);
        assert_eq!(j.report(), None, "never measured");
        j.peak_ram = 13 * GB + 400 * (1 << 20);
        let r = j.report().unwrap();
        assert!(r.contains("peaked at 13.4 GB (33% over). Ask for 15 GB"), "{r}");
        j.request.ram = 40 * GB;
        j.peak_ram = 12 * GB;
        assert_eq!(
            j.report().unwrap(),
            "declared 40 GB of RAM, peaked at 12 GB",
            "it may have ended before it grew"
        );
        j.state = State::Done;
        assert!(j.report().unwrap().ends_with("14 GB would have been enough"));
        j.request.ram = 13 * GB;
        assert_eq!(j.report().unwrap(), "declared 13 GB of RAM, peaked at 12 GB");
        (j.request.ram, j.started_at, j.ended_at) = (40 * GB, Some(0), Some(MEASURED_MS));
        assert!(j.report().unwrap().contains("enough"));
        j.ended_at = Some(MEASURED_MS - 1);
        assert_eq!(j.report(), None, "it may have grown between two measurements");
        j.request.ram = 11 * GB;
        assert!(j.report().unwrap().contains("Ask for 14 GB"), "that much is certain");
        (j.state, j.outgrew) = (State::Killed, true);
        assert!(j.report().unwrap().contains("true peak isn't known"));
    }
}
