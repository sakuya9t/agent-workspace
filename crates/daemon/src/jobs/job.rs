//! What the queue keeps about a job.

use serde::{Deserialize, Serialize};

use super::units::{duration, size};

/// Jobs are measured once a second, so what a shorter one used isn't known.
pub(super) const MEASURED_MS: i64 = 5_000;

/// What a job asks for when it is submitted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub why: Option<String>,
    pub command: Vec<String>,
    pub cwd: String,
    /// Peak RAM, in bytes. The hard ceiling is a margin above it.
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
    /// The user stopped another's job.
    #[serde(default)]
    pub by_user: bool,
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
            let too_much = peak > asked || (self.state == State::Killed && what == "RAM");
            if peak == 0 || (brief && !too_much) {
                continue;
            }
            let mut s = format!("declared {} of {what}, peaked at {}", size(asked), size(peak));
            let suggest = suggested(peak);
            if self.state == State::Killed && what == "RAM" {
                s += &format!(
                    ". It was still growing, so its true peak isn't known: ask for at least {}",
                    size(suggested(peak + peak / 4))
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

    /// How long it ran, or has run.
    pub fn ran_for(&self, now: i64) -> Option<String> {
        Some(duration(self.ended_at.unwrap_or(now) - self.started_at?))
    }
}

/// A peak plus 10%, rounded up to a figure one would type.
fn suggested(peak: u64) -> u64 {
    let want = peak + peak / 10;
    let step = if want > 2 << 30 { 1 << 30 } else { 128 << 20 };
    want.div_ceil(step) * step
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
            detach: false,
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
        j.state = State::Killed;
        assert!(j.report().unwrap().contains("true peak isn't known"));
    }
}
