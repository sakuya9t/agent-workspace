//! Typing what the job queue has to say into the sessions it is for
//! (docs/job-queue.md → How sessions reach it): a review of a job, that jobs
//! were lost, and once, to an agent that was started without it, the note
//! about the queue itself. Heavy work outside the queue is `unqueued.rs`, and
//! what is killed at a limit `limits.rs`.
//!
//! Called with the forum's tick, and under the same rule: the agent is idle
//! and nobody has typed into it for [`copilot::USER_TYPING_GRACE`]. Prompts
//! can't go on by themselves. Every notice follows from a job of the session's
//! own and is typed once, a review is asked again only after an answer started
//! a new TTL, and the note is typed once per version.

use super::*;
use crate::copilot;
use crate::jobs::JobQueue;
use workspace_instructions::JobsNote;

/// Between two agents that are told of the queue. When it first comes on, every
/// running agent is due, and each takes a turn for it.
const NOTE_GAP_MS: i64 = 30_000;

impl SessionManager {
    pub fn set_jobs(&self, jobs: Arc<JobQueue>) {
        *self.jobs.lock() = Some(jobs);
    }

    /// What agents are told of the queue, where there is one.
    pub(super) fn jobs_note(&self, api: &AgentApi) -> Option<JobsNote> {
        let jobs = self.jobs.lock().clone().filter(|q| q.is_reachable())?;
        Some(JobsNote {
            command: format!("{} job", shell_word(&api.cli.to_string_lossy())),
            services: jobs.service_names(),
            session_limit: self.session_limit(),
            small: jobs.small_jobs(),
        })
    }

    /// A process was launched, and what its instructions told of the queue.
    pub(super) fn note_launched_with(&self, id: &str, told: Option<&JobsNote>) {
        let version = told.map_or(0, JobsNote::version);
        if let Err(e) = self.db.set_jobs_note(id, version) {
            tracing::warn!(session = %id, "an agent may be told of the job queue twice: {e:#}");
        }
    }

    pub(super) fn job_tick(&self, now: i64) {
        let Some(jobs) = self.jobs.lock().clone() else {
            return;
        };
        // Until the sessions of the last run are adopted, a live one looks gone.
        if !self.is_ready() {
            return;
        }
        for note in jobs.to_type() {
            match self.jobs_can_reach(&note.session) {
                Ok(true) => {}
                Ok(false) => {
                    jobs.nobody_to_ask(note.what);
                    continue;
                }
                Err(_) => continue,
            }
            if let Some(handle) = self.free_for_a_prompt(&note.session, now) {
                // Marked first: typed twice would start two turns.
                if jobs.typed(note.what) {
                    self.type_job_prompt(&note.session, handle.as_ref(), &note.text);
                }
            }
        }
        self.introduce_jobs(now);
        let note = self.agent_api.lock().clone().and_then(|api| self.jobs_note(&api));
        self.limits_tick(now, &jobs, note.as_ref().map(|n| n.command.as_str()));
        self.count_outside(&jobs);
        if let Some(note) = note {
            self.unqueued_tick(now, &jobs, &note.command);
        }
    }

    /// Tell one agent about the queue that runs without the note, or was told
    /// before there were services or the rules were as they are now.
    fn introduce_jobs(&self, now: i64) {
        if now - *self.jobs_told_at.lock() < NOTE_GAP_MS {
            return;
        }
        let Some(note) = self.agent_api.lock().clone().and_then(|api| self.jobs_note(&api)) else {
            return;
        };
        let ids: Vec<String> = self.live.lock().keys().cloned().collect();
        for id in ids {
            let Ok(told) = self.db.jobs_note(&id) else { continue };
            let (rules, services) = workspace_instructions::knows(told);
            let services = workspace_instructions::services_note(&note).filter(|_| !services);
            let due = told < note.version()
                // Other rules alone are no reason to take a turn in a session that
                // nobody works in: they wait for the user's next line there.
                && (told == 0 || services.is_some() || self.user_was_there(&id))
                && self.jobs_can_reach(&id).unwrap_or(false)
                // A copilot only reads and reviews.
                && self.db.copilot_seat(&id).is_ok_and(|seat| seat.is_none());
            if !due {
                continue;
            }
            let Some(handle) = self.free_for_a_prompt(&id, now) else {
                continue;
            };
            if self.db.set_jobs_note(&id, note.version()).is_err() {
                continue;
            }
            *self.jobs_told_at.lock() = now;
            // The rest it has already.
            let mut news = Vec::new();
            if told == 0 {
                news.push(workspace_instructions::jobs_note(&note));
            } else {
                if !rules {
                    let rules = workspace_instructions::jobs_rules(&note);
                    news.push(format!("What belongs in the job queue has changed. {rules}"));
                }
                if let Some(services) = services {
                    news.push(format!("The job queue now takes work for shared services too. {services}"));
                }
            }
            let news = news.join(" ");
            let text = format!(
                "[ASM] New on this machine, for your later work; nothing to do now but take note. {news}"
            );
            self.type_job_prompt(&id, handle.as_ref(), &text);
            return;
        }
    }

    /// Whether the user submitted a line to it since this daemon started.
    fn user_was_there(&self, id: &str) -> bool {
        self.interactions.lock().get(id).is_some_and(|sig| sig.user_turn_ms.load(Ordering::Relaxed) > 0)
    }

    /// Whether `id` is a live session of an agent ASM can instruct.
    pub(super) fn jobs_can_reach(&self, id: &str) -> Result<bool> {
        if self.live_handle(id).is_none() {
            return Ok(false);
        }
        Ok(self
            .db
            .get_session(id)?
            .is_some_and(|s| copilot::AGENTS.contains(&s.agent_plugin_id.as_str())))
    }

    /// The session's process, if it is idle and the user isn't typing.
    pub(super) fn free_for_a_prompt(&self, id: &str, now: i64) -> Option<Arc<dyn BackendSession>> {
        let sig = self.interactions.lock().get(id).cloned()?;
        let grace = copilot::USER_TYPING_GRACE.as_millis() as i64;
        let free = sig.idle.load(Ordering::Relaxed)
            && now - sig.last_input_ms.load(Ordering::Relaxed) >= grace;
        if free {
            self.live_handle(id)
        } else {
            None
        }
    }

    /// What to do so that it doesn't happen again. Agents that only promised to
    /// think of it did it again within a day.
    pub(super) fn queues_by_itself(job: &str) -> String {
        format!(
            "What counts is all that runs at once, so also many small processes together. Don't rely on \
             remembering this: put `{job} run` into the script that starts this work, or write one, so that \
             it queues by itself (`{job} help`)."
        )
    }

    pub(super) fn type_job_prompt(&self, id: &str, handle: &dyn BackendSession, text: &str) {
        if let Err(e) = self.type_prompt(id, handle, text, false) {
            tracing::warn!(session = %id, "a job prompt couldn't be typed: {e:#}");
        }
    }
}
