//! Copilot pairs, the session-manager half ([`crate::copilot`] has the rest):
//! starting a copilot beside its main session, asking it to review, and ending
//! it with its main session.
//!
//! **Prompting.** The monitor reports each turn the main agent finishes
//! ([`SessionManager::copilot_turn_ended`]). A coordinator task
//! ([`SessionManager::spawn_copilot_coordinator`]) ticks every few seconds: it
//! adds a checkpoint review when the main agent has been working for
//! [`copilot::CHECKPOINT_EVERY`] and the files moved, and types a pending
//! request into the copilot once the copilot sits idle and the user isn't
//! typing into it. Requests coalesce: a copilot that is still busy reviewing
//! gets one request when it's done, however many turns ended meanwhile.
//!
//! A review takes after the main agent's turns it covers: if an agent's tag
//! started each of them, the review is on that agent's behalf too, and its
//! tags prompt no one (see [`crate::forum`] → Prompts). Otherwise one of them
//! was the user's, and so is the review.
//!
//! What the coordinator remembers ([`Watch`]) is in memory only. After a daemon
//! restart a copilot simply waits for the main agent's next turn.

use std::time::Instant;

use super::*;
use crate::copilot::{self, Nudge};
use crate::db::CopilotPair;
use crate::forum::Author;

/// How often the coordinator looks over the pairs.
const COPILOT_TICK: Duration = Duration::from_secs(5);

/// A copilot's native conversation id is captured only this long after its
/// first review request, when its own transcript is the newest in the
/// directory (see [`SessionManager::copilot_defers_capture`]).
const CAPTURE_AFTER_FIRST_LOOK_MS: i64 = 3_000;

/// A copilot to start beside a session.
#[derive(Debug, Clone)]
pub struct CopilotSpec {
    pub agent_plugin_id: String,
    /// Model override; `None` starts the agent on its own default.
    pub model: Option<String>,
    /// The copilot agent's option toggles, as a session's
    /// ([`CreateSessionRequest::options`]). A danger toggle, such as skipping
    /// permission prompts, stops it asking before it runs a command; what it
    /// does to the copilot's no-editing flags is up to
    /// [`copilot::restriction_args`].
    pub options: Vec<(String, bool)>,
}

/// Set by the daemon, never a client, on the request that launches a copilot.
#[derive(Debug, Clone)]
pub struct CopilotSeat {
    /// The id its session takes: chosen before the main session launched, so
    /// that the main's note could already name it.
    pub id: String,
    pub main_id: String,
}

/// What the coordinator remembers about one copilot between ticks.
#[derive(Debug, Default)]
pub(super) struct Watch {
    /// A review the copilot is owed, held until it is idle.
    pending: Option<Nudge>,
    /// The owed review covers a turn of the main agent's that the user
    /// started, not only ones an agent's tag started.
    for_user: bool,
    /// When the coordinator first saw the main agent working, this stretch.
    working_since: Option<i64>,
    /// When the copilot was last asked to look, or the files were last found
    /// unchanged: the checkpoint clock runs from here.
    last_look: i64,
    /// When a request was last typed, so the user's own typing can be told
    /// apart from it.
    last_nudge: i64,
    /// When the first request was typed (see `copilot_defers_capture`).
    first_nudge: Option<i64>,
    /// The main directory's state when the copilot last looked.
    fingerprint: Option<u64>,
}

impl SessionManager {
    /// Check a copilot request before anything is created for it.
    pub(super) fn check_copilot(
        &self,
        spec: &CopilotSpec,
        workspace_id: Option<&str>,
    ) -> Result<Arc<dyn AgentPlugin>> {
        if workspace_id.is_none() {
            bail!("a copilot needs a registered workspace: it posts its reviews in the workspace's forum");
        }
        if self.agent_api.lock().is_none() {
            bail!("copilots aren't available: this daemon has no agent API");
        }
        let plugin = self
            .registry
            .get(&spec.agent_plugin_id)
            .ok_or_else(|| anyhow!("unknown agent plugin `{}`", spec.agent_plugin_id))?;
        if !copilot::can_copilot(plugin.id()) {
            bail!(
                "{} can't be a copilot: ASM can't give it instructions",
                plugin.display_name()
            );
        }
        // A missing binary fails here, not later in the background.
        plugin.build_launch(&AgentContext {
            model: spec.model.clone(),
            options: spec.options.clone(),
            ..Default::default()
        })?;
        Ok(plugin)
    }

    /// Open a pair's forum topic and put the pair on record. Done before either
    /// session launches: the main session's note names both.
    pub(super) fn open_pair(
        &self,
        main_id: &str,
        main_agent: &str,
        workspace_id: &str,
        copilot_agent: &str,
    ) -> Result<CopilotPair> {
        let id = Uuid::new_v4().to_string();
        let now = now_millis();
        let (title, body) =
            copilot::topic(&Author::session(main_id, main_agent).label, &crate::forum::tag(&id));
        let (thread, _) = self.db.forum_create_thread(
            workspace_id,
            &Author::copilot(&id, copilot_agent),
            "thought",
            &title,
            &body,
            now,
        )?;
        if let Err(e) = self
            .db
            .insert_copilot(&id, main_id, copilot_agent, thread.id, now)
        {
            let _ = self.db.forum_delete_thread(workspace_id, thread.id);
            return Err(e);
        }
        Ok(CopilotPair {
            copilot_id: id,
            main_id: main_id.into(),
            agent: copilot_agent.into(),
            thread_id: thread.id,
            created_at: now,
        })
    }

    /// Undo [`open_pair`](Self::open_pair) for a main session that never started.
    pub(super) fn close_pair(&self, pair: &CopilotPair, workspace_id: &str) {
        let _ = self.db.delete_copilot(&pair.copilot_id);
        let _ = self.db.forum_delete_thread(workspace_id, pair.thread_id);
    }

    /// Give a running session a copilot. Refused for a copilot, and for a
    /// session whose copilot is still running or about to.
    pub fn start_copilot(self: &Arc<Self>, main_id: &str, spec: CopilotSpec) -> Result<CopilotPair> {
        let main = self
            .db
            .get_session(main_id)?
            .ok_or_else(|| anyhow!("no such session"))?;
        if self.live_handle(main_id).is_none() {
            bail!("the session isn't running");
        }
        if self.db.copilot_seat(main_id)?.is_some() {
            bail!("a copilot can't have a copilot of its own");
        }
        if self.current_copilot(main_id)?.is_some() {
            bail!("this session already has a copilot");
        }
        self.check_copilot(&spec, main.workspace_id.as_deref())?;
        let workspace = main.workspace_id.clone().unwrap_or_default();
        let pair = self.open_pair(&main.id, &main.agent_plugin_id, &workspace, &spec.agent_plugin_id)?;
        self.launch_copilot_soon(pair.clone(), spec, &main);
        Ok(pair)
    }

    /// `main_id`'s copilot that is running, or on record and about to launch.
    pub(super) fn current_copilot(&self, main_id: &str) -> Result<Option<CopilotPair>> {
        for pair in self.db.copilots_of(main_id)?.into_iter().rev() {
            match self.db.get_session(&pair.copilot_id)? {
                None => return Ok(Some(pair)),
                Some(s) if !s.status.is_terminal() => return Ok(Some(pair)),
                Some(_) => {}
            }
        }
        Ok(None)
    }

    /// Launch the copilot now, or, when it runs the same agent as its main
    /// session, in the background once the main session has its conversation
    /// id (at most [`copilot::LAUNCH_WAIT`]). Two sessions of one agent in one
    /// directory can otherwise be matched to each other's transcripts: the
    /// match is "the newest transcript here", and a copilot started alongside
    /// its main session is the newest.
    pub(super) fn launch_copilot_soon(self: &Arc<Self>, pair: CopilotPair, spec: CopilotSpec, main: &Session) {
        if main.agent_plugin_id != spec.agent_plugin_id || main.agent_session_id.is_some() {
            let _ = self.launch_copilot(&pair, &spec);
            return;
        }
        let this = self.clone();
        let launch = move || {
            let deadline = Instant::now() + copilot::LAUNCH_WAIT;
            while Instant::now() < deadline {
                match this.db.get_session(&pair.main_id) {
                    Ok(Some(s)) if s.agent_session_id.is_some() || s.status.is_terminal() => break,
                    _ => std::thread::sleep(Duration::from_millis(500)),
                }
            }
            let _ = this.launch_copilot(&pair, &spec);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn_blocking(launch);
            }
            Err(_) => {
                std::thread::spawn(launch);
            }
        }
    }

    /// Launch a copilot's session in its main session's directory. A failure
    /// takes the pair off record and says so in its topic, where the user looks
    /// for its reviews.
    pub(super) fn launch_copilot(self: &Arc<Self>, pair: &CopilotPair, spec: &CopilotSpec) -> Result<Session> {
        let main = self.db.get_session(&pair.main_id)?;
        let result = match &main {
            None => Err(anyhow!("its session no longer exists")),
            Some(m) if m.status.is_terminal() => Err(anyhow!("its session ended before it started")),
            Some(m) => self.create_session(CreateSessionRequest {
                agent_plugin_id: spec.agent_plugin_id.clone(),
                cwd: m.working_directory.clone(),
                command: None,
                args: Vec::new(),
                env: Vec::new(),
                rows: m.rows,
                cols: m.cols,
                workspace_id: m.workspace_id.clone(),
                approve_custom: false,
                direct_checkout: false,
                branch: None,
                create_branch: false,
                base_ref: None,
                options: spec.options.clone(),
                model: spec.model.clone(),
                fork: None,
                copilot: None,
                as_copilot: Some(CopilotSeat {
                    id: pair.copilot_id.clone(),
                    main_id: pair.main_id.clone(),
                }),
            }),
        };
        if let Err(e) = &result {
            tracing::warn!(copilot = %pair.copilot_id, main = %pair.main_id, "copilot did not start: {e:#}");
            if let Some(ws) = main.as_ref().and_then(|m| m.workspace_id.as_deref()) {
                let _ = self.db.forum_reply(
                    ws,
                    pair.thread_id,
                    &Author::copilot(&pair.copilot_id, &pair.agent),
                    "thought",
                    &copilot::failed_to_start(&format!("{e:#}")),
                    now_millis(),
                );
            }
            let _ = self.db.delete_copilot(&pair.copilot_id);
        }
        result
    }

    /// The working directory and workspace instance a copilot shares with its
    /// main session. It owns neither the worktree nor the branch, so archiving
    /// the copilot only ever releases its claim (see `discard_instance`).
    pub(super) fn copilot_instance(&self, seat: &CopilotSeat) -> Result<(String, Option<WorkspaceInstance>)> {
        let main = self
            .db
            .get_session(&seat.main_id)?
            .ok_or_else(|| anyhow!("no such session `{}`", seat.main_id))?;
        let inst = self
            .db
            .get_instance_for_session(&main.id)?
            .ok_or_else(|| anyhow!("a copilot needs its session to be in a registered workspace"))?;
        let isolation = match inst.isolation.as_str() {
            "worktree" | "shared" => "shared",
            other => other,
        };
        Ok((
            main.working_directory.clone(),
            Some(WorkspaceInstance {
                id: Uuid::new_v4().to_string(),
                workspace_id: inst.workspace_id,
                session_id: Some(seat.id.clone()),
                path: inst.path,
                branch: inst.branch,
                isolation: isolation.into(),
                status: "active".into(),
                created_at: now_millis(),
                owns_worktree: false,
                owns_branch: false,
            }),
        ))
    }

    /// The pair note and launch restrictions for `session_id`, if it is in a
    /// pair. A main session hears about its current copilot only. `risky`: the
    /// launch turns one of its agent's guardrails off (see
    /// [`copilot::restriction_args`]).
    pub(super) fn pair_access(
        &self,
        session_id: &str,
        agent: &str,
        forum_command: &str,
        risky: bool,
    ) -> (Option<copilot::PairNote>, Vec<String>) {
        if let Ok(Some(seat)) = self.db.copilot_seat(session_id) {
            let main = match self.db.get_session(&seat.main_id) {
                Ok(Some(m)) => Author::session(&m.id, &m.agent_plugin_id).label,
                _ => format!("({})", crate::forum::short_id(&seat.main_id)),
            };
            return (
                Some(copilot::PairNote {
                    role: copilot::PairRole::Copilot {
                        main,
                        tag: crate::forum::tag(&seat.main_id),
                    },
                    thread: seat.thread_id,
                }),
                copilot::restriction_args(agent, forum_command, risky),
            );
        }
        match self.current_copilot(session_id) {
            Ok(Some(pair)) => (
                Some(copilot::PairNote {
                    role: copilot::PairRole::Main {
                        copilot: copilot::label(&pair.copilot_id, &pair.agent),
                        tag: crate::forum::tag(&pair.copilot_id),
                    },
                    thread: pair.thread_id,
                }),
                Vec::new(),
            ),
            _ => (None, Vec::new()),
        }
    }

    /// The main agent `main_id` finished a turn the user started: its copilots
    /// are owed a review.
    pub(super) fn copilot_turn_ended(&self, main_id: &str) {
        let Ok(pairs) = self.db.copilots_of(main_id) else {
            return;
        };
        let for_user = !self.agent_started(main_id);
        let mut watches = self.copilot_watch.lock();
        for pair in pairs {
            if self.live_handle(&pair.copilot_id).is_none() {
                continue;
            }
            let watch = watches.entry(pair.copilot_id).or_default();
            watch.pending = watch.pending.max(Some(Nudge::TurnEnd));
            watch.for_user |= for_user;
        }
    }

    /// Whether `session_id` is a copilot that hasn't been asked to look yet.
    /// Its native id is not captured until then: before its first prompt it has
    /// no transcript of its own, and the newest one in the directory it shares
    /// is its main session's.
    pub(super) fn copilot_defers_capture(&self, session_id: &str) -> bool {
        if !matches!(self.db.copilot_seat(session_id), Ok(Some(_))) {
            return false;
        }
        let first = self
            .copilot_watch
            .lock()
            .get(session_id)
            .and_then(|w| w.first_nudge);
        first.is_none_or(|at| now_millis() - at < CAPTURE_AFTER_FIRST_LOOK_MS)
    }

    /// A session ended. Forget its watch, and stop its copilots: one with no
    /// session to follow has nothing left to review. They are stopped with
    /// force, since a copilot has no work of its own to lose.
    pub(super) fn copilot_session_ended(&self, session_id: &str) {
        self.copilot_watch.lock().remove(session_id);
        let Ok(pairs) = self.db.copilots_of(session_id) else {
            return;
        };
        for pair in pairs {
            if self.live_handle(&pair.copilot_id).is_some() {
                if let Err(e) = self.stop_session(&pair.copilot_id, true) {
                    tracing::warn!(copilot = %pair.copilot_id, "could not stop the copilot of an ended session: {e:#}");
                }
            }
        }
    }

    /// Archive `main_id`'s ended copilots ahead of it, so that the main session
    /// is the last one out of the worktree they shared and reclaims it.
    pub(super) fn archive_copilots_of(&self, main_id: &str) {
        let Ok(pairs) = self.db.copilots_of(main_id) else {
            return;
        };
        for pair in pairs {
            let Ok(Some(s)) = self.db.get_session(&pair.copilot_id) else {
                continue;
            };
            if s.status == SessionStatus::Archived {
                continue;
            }
            if self.live_handle(&s.id).is_some() {
                let _ = self.stop_session(&s.id, true);
            }
            let inst = self.db.get_instance_for_session(&s.id).ok().flatten();
            if inst.as_ref().is_some_and(|i| i.owns_worktree || i.owns_branch) {
                // Not a copilot's instance as `copilot_instance` makes them:
                // take the ordinary path, with its guards.
                if let Err(e) = self.archive_session(&s.id, false) {
                    tracing::warn!(copilot = %s.id, "could not archive the copilot: {e:#}");
                }
                continue;
            }
            // It owns nothing in the directory it shared, so archiving it is
            // releasing its claim and marking it archived. Done directly rather
            // than through `archive_session`, whose live-process guard would
            // refuse a copilot stopped a moment ago and still exiting.
            match self.db.get_session(&s.id) {
                Ok(Some(now)) if now.status.is_definitively_ended() => {
                    if let Some(i) = inst.filter(|i| i.status == "active") {
                        let _ = self.db.set_instance_status(&i.id, "released");
                    }
                    let _ = self.db.update_status(
                        &s.id,
                        SessionStatus::Archived,
                        now.exit_code,
                        now_millis(),
                    );
                }
                _ => tracing::warn!(copilot = %s.id, "the copilot did not stop, so it stays"),
            }
        }
    }

    /// Start the task that asks copilots to review (see the module docs).
    pub fn spawn_copilot_coordinator(self: &Arc<Self>) {
        let this = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(COPILOT_TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let manager = this.clone();
                // Reads the database, runs git, and pauses before Enter. Forum
                // prompts go second, so they see what a review request just
                // typed and hold back.
                let _ = tokio::task::spawn_blocking(move || {
                    manager.copilot_tick(now_millis());
                    manager.forum_tick(now_millis());
                })
                .await;
            }
        });
    }

    /// One pass over the live pairs. Blocking.
    pub(super) fn copilot_tick(&self, now: i64) {
        let Some(api) = self.agent_api.lock().clone() else {
            return;
        };
        let cmd = forum_command(&api);
        let Ok(pairs) = self.db.live_copilots() else {
            return;
        };
        for pair in pairs {
            if let Err(e) = self.look_after(&pair, now, &cmd) {
                tracing::debug!(copilot = %pair.copilot_id, "copilot review request failed: {e:#}");
            }
        }
    }

    fn look_after(&self, pair: &CopilotPair, now: i64, cmd: &str) -> Result<()> {
        let (Some(copilot), Some(_)) = (
            self.live_handle(&pair.copilot_id),
            self.live_handle(&pair.main_id),
        ) else {
            return Ok(());
        };
        let sigs = {
            let sigs = self.interactions.lock();
            (sigs.get(&pair.main_id).cloned(), sigs.get(&pair.copilot_id).cloned())
        };
        let (Some(main_sig), Some(copilot_sig)) = sigs else {
            return Ok(());
        };
        // The user archived its topic: the copilot couldn't post a review there,
        // so it is owed none until the topic is open again.
        if !self.db.forum_topic_open(pair.thread_id)? {
            if let Some(watch) = self.copilot_watch.lock().get_mut(&pair.copilot_id) {
                watch.pending = None;
                watch.for_user = false;
            }
            return Ok(());
        }
        let Some(main) = self.db.get_session(&pair.main_id)? else {
            return Ok(());
        };
        let dir = PathBuf::from(&main.working_directory);
        let every = copilot::CHECKPOINT_EVERY.as_millis() as i64;

        // A long turn: look at the work in progress, if it moved.
        let due = {
            let mut watches = self.copilot_watch.lock();
            let watch = watches.entry(pair.copilot_id.clone()).or_default();
            if main_sig.working.load(Ordering::Relaxed) {
                let since = *watch.working_since.get_or_insert(now);
                now - since.max(watch.last_look) >= every
            } else {
                watch.working_since = None;
                false
            }
        };
        if due {
            let print = copilot::fingerprint(&dir);
            let mut watches = self.copilot_watch.lock();
            let watch = watches.entry(pair.copilot_id.clone()).or_default();
            watch.last_look = now;
            if print.is_none() || print != watch.fingerprint {
                watch.pending = watch.pending.max(Some(Nudge::Checkpoint));
                watch.for_user |= !main_sig.agent_started.load(Ordering::Relaxed);
            }
        }

        // Deliver what's owed, once the copilot is free and the user isn't
        // typing to it.
        let (kind, minutes, for_agent) = {
            let mut watches = self.copilot_watch.lock();
            let watch = watches.entry(pair.copilot_id.clone()).or_default();
            let Some(kind) = watch.pending else {
                return Ok(());
            };
            if !copilot_sig.idle.load(Ordering::Relaxed) {
                return Ok(());
            }
            let typed = copilot_sig.last_input_ms.load(Ordering::Relaxed);
            let grace = copilot::USER_TYPING_GRACE.as_millis() as i64;
            if typed > watch.last_nudge + 2_000 && now - typed < grace {
                return Ok(());
            }
            watch.pending = None;
            let for_agent = !std::mem::take(&mut watch.for_user);
            watch.last_nudge = now;
            watch.last_look = now;
            watch.first_nudge.get_or_insert(now);
            let minutes = watch.working_since.map_or(0, |s| (now - s) / 60_000);
            (kind, minutes, for_agent)
        };
        let main_label = Author::session(&main.id, &main.agent_plugin_id).label;
        let text = copilot::nudge(kind, &main_label, minutes, pair.thread_id, cmd, for_agent);
        copilot.send_input(text.as_bytes())?;
        self.note_prompt(&pair.copilot_id, text.as_bytes(), for_agent);
        std::thread::sleep(copilot::SUBMIT_DELAY);
        copilot.send_input(b"\r")?;
        self.note_prompt(&pair.copilot_id, b"\r", for_agent);

        // What it is about to look at: the next checkpoint compares with this.
        let print = copilot::fingerprint(&dir);
        if let Some(watch) = self.copilot_watch.lock().get_mut(&pair.copilot_id) {
            watch.fingerprint = print;
        }
        Ok(())
    }
}

/// The command line that runs the forum CLI, as the agents are told it.
pub(super) fn forum_command(api: &AgentApi) -> String {
    format!("{} forum", shell_word(&api.cli.to_string_lossy()))
}
