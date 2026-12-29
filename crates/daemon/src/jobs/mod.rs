//! The host's job queue: sessions run heavy work through `asm-daemon job run`,
//! which starts it when what it needs is free (docs/job-queue.md).
//!
//! A job runs in a systemd scope of its own with a hard memory ceiling. One
//! that outgrows what it declared gets more while there is room, and is paused
//! while there isn't.
//!
//! - [`admit`]: which job starts next. Pure.
//! - [`docker`]: which containers of Docker's are a job's. Pure.
//! - [`host`]: reading the machine, behind a trait.
//! - [`journal`]: the records, one file for the host.
//! - [`papers`]: the files by which a job is asked to save, and says it has.
//! - [`services`]: what jobs may send their work to, and how it is spoken to.
//! - [`sessions`]: limits for what sessions do outside the queue.
//! - [`queue`]: the queue, kept by one daemon per host.
//! - [`forward`]: asking the daemon that keeps the queue, from another one.
//! - [`cli`]: `asm-daemon job …`.

mod admit;
pub mod cli;
pub mod forward;
mod docker;
mod host;
mod job;
mod journal;
mod papers;
mod queue;
mod services;
pub mod sessions;
mod settings;
mod units;

use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;

pub use job::{Exit, Request};
pub use queue::share::Placed;
pub use queue::{Caller, JobError, JobQueue, Paths, Size, Stray, Submitted, What};
pub use units::{duration, size};

use crate::config::Config;

/// The queue for this daemon. It always exists; where it can't run it says
/// why to whoever asks.
pub fn open(config: &Config, node: String) -> Arc<JobQueue> {
    let (settings, host) = match settings::Settings::read(|k| std::env::var(k).ok()) {
        Ok(s) => (s, this_host()),
        Err(e) => (Default::default(), Err(e)),
    };
    Arc::new(JobQueue::new(host, config.jobs.clone(), settings, node))
}

/// A queue that is off, for tests of everything around it.
#[cfg(test)]
pub fn none() -> Arc<JobQueue> {
    Arc::new(JobQueue::new(
        Err("this is a test".into()),
        None,
        Default::default(),
        String::new(),
    ))
}

#[cfg(target_os = "linux")]
fn this_host() -> Result<Box<dyn host::Host>, String> {
    match host::LinuxHost::new() {
        Ok(h) => Ok(Box::new(h)),
        Err(e) => Err(format!("{e:#}")),
    }
}

#[cfg(not(target_os = "linux"))]
fn this_host() -> Result<Box<dyn host::Host>, String> {
    Err("it needs Linux with systemd".into())
}

/// Where the owner's lock and the journal are: one place for the host. A
/// daemon on a data directory of its own (a test, a dev stack) must not take
/// the host's queue. It passes jobs on to the daemon that has it, unless
/// `ASM_JOBS_DIR` gives it a private one.
pub fn paths(own_data_dir: bool) -> Option<Paths> {
    let dir = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(d) = dir("ASM_JOBS_DIR") {
        // A part of the host's: these are sessions of the host's too.
        let mut hash = std::hash::DefaultHasher::new();
        d.hash(&mut hash);
        return Some(Paths {
            sessions: format!("asm-sessions-{:016x}.slice", hash.finish()),
            owner: d.join("jobs.owner"),
            journal: d.join("jobs.sqlite3"),
            services: d.join("jobs.toml"),
            may_own: true,
        });
    }
    let state = dir("XDG_STATE_HOME").or_else(|| Some(dir("HOME")?.join(".local/state")))?;
    let runtime = dir("XDG_RUNTIME_DIR").unwrap_or_else(|| state.clone());
    let config = dir("XDG_CONFIG_HOME").or_else(|| Some(dir("HOME")?.join(".config")))?;
    Some(Paths {
        services: config.join("asm/jobs.toml"),
        owner: runtime.join("asm/jobs.owner"),
        journal: state.join("asm/jobs.sqlite3"),
        may_own: !own_data_dir,
        sessions: sessions::SLICE.into(),
    })
}
