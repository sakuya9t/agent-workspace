use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use uuid::Uuid;

/// How long output must be silent before a *working* session is considered idle
/// (finished its turn, waiting for the next input).
const IDLE_AFTER: Duration = Duration::from_secs(4);

/// After the user sends input, output arriving within this window is treated as
/// the terminal *echoing* their keystrokes back — not the agent working — so an
/// idle prompt stays idle while you type your next command into it. The window
/// is bypassed once the input submits a line (CR/LF), which does hand control to
/// the agent (see [`Interaction::submitted`]).
const ECHO_WINDOW: Duration = Duration::from_millis(1000);

/// How often a live session is checked for the agent's own conversation id, until
/// one is found. An agent writes its transcript shortly *after* it starts, so this
/// cannot be a single attempt at spawn. Once captured, polling stops; the only
/// later change is a plugin-proven repair of duplicate bindings left by an older
/// matcher. See [`SessionManager::capture_native_id`].
const CAPTURE_EVERY: Duration = Duration::from_secs(5);

use crate::backend::{
    BackendSession, BackendSpawnSpec, BackendStatus, HolderEntry, SessionBackend, StreamEnd,
};
use crate::db::Db;
use crate::domain::{
    AttentionState, Session, SessionStatus, SessionSummary, Workspace, WorkspaceInstance,
};
use crate::host_boot::BootInfo;
use crate::plugins::usage::TranscriptContext;
use crate::plugins::{attention, AgentContext, AgentPlugin, PluginRegistry};
use crate::util::now_millis;
use crate::workspace;

mod agent_claim;
mod copilot;
mod fork;
mod forum_prompt;
mod job_prompt;
mod unqueued;
mod limits;
mod monitor;
mod resume;
mod wheel;
mod workspace_instructions;
mod workspaces;

pub use agent_claim::ClaimError;
pub use copilot::CopilotSpec;
use copilot::CopilotSeat;
pub use fork::ForkRequest;

/// A destructive operation was refused because it would discard uncommitted or
/// unmerged work. Carried as a typed error so the API can answer `409 Conflict`
/// and the client can confirm and retry with `force`.
#[derive(Debug)]
pub struct NeedsForce(pub String);

impl std::fmt::Display for NeedsForce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for NeedsForce {}

/// A stop was refused because the agent has a turn in flight — it is working,
/// or blocked on a prompt waiting for the user (see
/// [`AttentionState::is_busy`]). Typed like [`NeedsForce`] so the API can answer
/// `409 Conflict` and the client can offer the force-stop escape hatch, but kept
/// distinct because the reason is different: nothing on disk is at risk here,
/// the *running turn* is.
#[derive(Debug)]
pub struct SessionBusy(pub String);

impl std::fmt::Display for SessionBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for SessionBusy {}

/// A deck response named a prompt revision that is no longer on screen. Typed
/// so the API can return 409 and make controllers refresh instead of guessing.
#[derive(Debug)]
pub struct StaleDeckPrompt;

impl std::fmt::Display for StaleDeckPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the approval prompt changed; refresh before responding")
    }
}

impl std::error::Error for StaleDeckPrompt {}

/// Request to start a new session.
#[derive(Debug, Clone)]
pub struct CreateSessionRequest {
    pub agent_plugin_id: String,
    pub cwd: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub rows: u16,
    pub cols: u16,
    pub workspace_id: Option<String>,
    /// Explicit approval, required for the `custom_command` plugin.
    pub approve_custom: bool,
    /// Run directly in the source checkout instead of an isolated worktree.
    pub direct_checkout: bool,
    /// Branch for the isolated worktree. `None` auto-generates an app-managed
    /// branch (the default). Otherwise it is created or checked out per
    /// `create_branch`.
    pub branch: Option<String>,
    /// When `branch` is set: `true` creates it off `base_ref`, `false` checks
    /// out an existing branch of that name.
    pub create_branch: bool,
    /// Start point for a newly created branch (branch/tag/commit). `None` = HEAD.
    pub base_ref: Option<String>,
    /// Selected agent-option toggles (see `AgentPlugin::options`).
    pub options: Vec<(String, bool)>,
    /// An explicit model override (see [`AgentContext::model`]). `None` launches
    /// with no model flag, so the agent uses its own configured default.
    pub model: Option<String>,
    /// Set when this session is a fork: how it inherits the origin's context.
    /// Resolved by [`SessionManager::fork_session`] before the session exists,
    /// and applied here once the working directory is known.
    pub fork: Option<ForkPlan>,
    /// Start a copilot beside this session ([`crate::copilot`]).
    pub copilot: Option<CopilotSpec>,
    /// Internal: this session *is* a copilot, and takes this seat's id and its
    /// main session's directory. Set by the daemon only.
    pub as_copilot: Option<CopilotSeat>,
}

/// A resolved decision about how a forked session picks up its origin's context.
/// Built by [`SessionManager::fork_session`], consumed by `create_session`.
#[derive(Debug, Clone)]
pub struct ForkPlan {
    /// Origin session id — persisted as `forked_from`, giving the UI a lineage.
    pub origin_id: String,
    pub seed: ForkSeed,
}

/// The two ways a fork inherits context. Every fork gets exactly one.
#[derive(Debug, Clone)]
pub enum ForkSeed {
    /// The agent reloads the origin's *own* conversation, forking it so the
    /// origin's transcript is never appended to. Full fidelity, no summarizing,
    /// and only possible when the fork keeps the same agent.
    Native { native_id: String },
    /// The agent is pointed at a brief written into its working directory.
    /// The path is handed over, never the text: a transcript typed into a TUI hits
    /// bracketed-paste and input-length limits, and one passed in argv would be
    /// readable by any process on the box via `/proc`.
    Brief { markdown: String },
}

/// Per-session signal shared from the input path (the API's WebSocket handler)
/// to the monitor task, letting the monitor tell keystroke *echo* apart from the
/// agent actually working. Consistent with the rest of the monitor: cheap atomic
/// stores on the hot input path, read when output arrives.
#[derive(Default)]
struct Interaction {
    /// Set when the user views or answers a session — tells the monitor to clear
    /// a sticky "blocked" (needs-attention) state.
    reset: AtomicBool,
    /// Wall-clock ms of the user's most recent input (`0` = none yet). Output
    /// within [`ECHO_WINDOW`] of this is likely the terminal echoing keystrokes.
    last_input_ms: AtomicI64,
    /// When the user last submitted a line that wasn't an answer to a decision
    /// prompt. Unlike `last_input_ms`, not when ASM typed.
    user_turn_ms: AtomicI64,
    /// The user's most recent input submitted a line (contained CR/LF), i.e. it
    /// likely handed control to the agent, so its output *is* real work — not
    /// echo. Latched on submit, cleared when the session settles back to idle.
    submitted: AtomicBool,
    /// The monitor's own reading of the session, mirrored for the copilot
    /// coordinator: at a ready prompt, or working. Kept here rather than read
    /// from the database because viewing a session resets its stored state.
    idle: AtomicBool,
    working: AtomicBool,
    /// Parked on a decision prompt (an approval, a question) inside a turn.
    blocked: AtomicBool,
    /// ASM started the current turn on another agent's behalf: a forum prompt
    /// about agents' tags only, or a copilot review of a turn one of those
    /// started. Tags written in such a turn prompt no one (see
    /// [`crate::forum`] → Prompts). Cleared when the user submits a line,
    /// other than an answer to a decision prompt: then the user is driving.
    agent_started: AtomicBool,
    /// Net wheel-up reports the app has been sent, from any client: how far a
    /// TUI that owns its scroll is back from its live tail (see [`wheel`]).
    wheel_up: AtomicU32,
}

impl Interaction {
    /// Mirror the monitor's reading of the session.
    fn show(&self, state: AttentionState) {
        self.idle.store(state == AttentionState::Idle, Ordering::Relaxed);
        self.working.store(state == AttentionState::Activity, Ordering::Relaxed);
        self.blocked.store(
            matches!(state, AttentionState::LikelyBlocked | AttentionState::ApprovalNeeded),
            Ordering::Relaxed,
        );
    }
}

/// Owns session lifecycle: plugin resolution, backend spawn, persistence, and
/// the per-session monitor task that tracks exit, summaries, and attention.
pub struct SessionManager {
    db: Db,
    registry: Arc<PluginRegistry>,
    backend: Arc<dyn SessionBackend>,
    live: Mutex<HashMap<String, Arc<dyn BackendSession>>>,
    /// Base directory under which per-session Git worktrees are created,
    /// spelled the way git reports it (see [`resolve_worktree_root`]).
    worktree_root: PathBuf,
    /// Per-session interaction signals, keyed by session id (see [`Interaction`]).
    interactions: Mutex<HashMap<String, Arc<Interaction>>>,
    /// Serializes reconcile passes. Startup runs one in the background while a
    /// holder reconnect can fire another; without this, both could see the same
    /// session as "alive in the holder, not in `live`" and adopt it twice.
    /// Only ever taken on a blocking thread (a pass is a serial holder RPC).
    reconcile_pass: Mutex<()>,
    /// `false` until the startup reconcile pass has finished. See
    /// [`Self::wait_until_ready`].
    ready_tx: watch::Sender<bool>,
    /// The host boot this daemon runs in. Stamped on every session whose
    /// process starts, so a later boot can tell that process is gone (see
    /// `resume.rs`).
    boot: BootInfo,
    /// How a session's own processes reach this daemon: set once the listener
    /// is bound. `None` (tests, or before then) launches sessions without it.
    agent_api: Mutex<Option<AgentApi>>,
    /// Per-copilot coordinator state, keyed by the copilot's session id (see
    /// `copilot.rs`).
    copilot_watch: Mutex<HashMap<String, copilot::Watch>>,
    /// Forum posts owed to idle agents (see `forum_prompt.rs`).
    forum_prompts: Mutex<forum_prompt::ForumPrompts>,
    /// The host's job queue, whose notices are typed into sessions (see
    /// `job_prompt.rs`).
    jobs: Mutex<Option<Arc<crate::jobs::JobQueue>>>,
    /// When an agent was last told of the queue.
    jobs_told_at: Mutex<i64>,
    /// What sessions hold outside the queue (see `unqueued.rs`).
    unqueued: Mutex<unqueued::Unqueued>,
    /// The cgroups sessions are in (see `limits.rs`).
    limits: Mutex<limits::SessionLimits>,
}

/// Where the daemon answers its agents, and the binary that talks to it.
#[derive(Debug, Clone)]
pub struct AgentApi {
    /// `http://127.0.0.1:4600`: the primary listener, spelled so a process on
    /// this host reaches it.
    pub url: String,
    /// This daemon's own executable, whose `forum` subcommand is the agents' CLI.
    pub cli: PathBuf,
}

/// The environment an agent's forum CLI reads. Put in the spawned process's
/// environment only, never in the session's stored launch line: the token is a
/// credential, and the URL is this run's.
pub const ENV_DAEMON_URL: &str = "ASM_DAEMON_URL";
pub const ENV_SESSION_ID: &str = "ASM_SESSION_ID";
pub const ENV_AGENT_TOKEN: &str = "ASM_AGENT_TOKEN";

/// What a session is given to use the host's job queue, and to take part in
/// its workspace's forum if it has one.
#[derive(Default)]
struct AgentAccess {
    env: Vec<(String, String)>,
    forum: Option<workspace_instructions::ForumNote>,
    /// The job CLI's command line, where there is a queue.
    jobs: Option<workspace_instructions::JobsNote>,
    /// Launch flags that keep a copilot from editing ([`crate::copilot`]).
    restrict: Vec<String>,
}

impl SessionManager {
    pub fn new(
        db: Db,
        registry: Arc<PluginRegistry>,
        backend: Arc<dyn SessionBackend>,
        worktree_root: PathBuf,
    ) -> Self {
        Self {
            db,
            registry,
            backend,
            live: Mutex::new(HashMap::new()),
            worktree_root: resolve_worktree_root(worktree_root),
            interactions: Mutex::new(HashMap::new()),
            reconcile_pass: Mutex::new(()),
            ready_tx: watch::channel(false).0,
            boot: BootInfo::current().clone(),
            agent_api: Mutex::new(None),
            copilot_watch: Mutex::new(HashMap::new()),
            forum_prompts: Mutex::new(Default::default()),
            jobs: Mutex::new(None),
            jobs_told_at: Mutex::new(0),
            unqueued: Mutex::default(),
            limits: Mutex::default(),
        }
    }

    /// Tell sessions launched from now on how to reach this daemon (see
    /// [`AgentApi`]). Called once the listener is bound, before any relaunch.
    pub fn set_agent_api(&self, api: AgentApi) {
        *self.agent_api.lock() = Some(api);
    }

    /// How a session's processes speak for it, and what its agent is told: the
    /// job queue, and the forum of `workspace_id`. Empty when the daemon has no
    /// agent API yet; best-effort otherwise, since a session without these is
    /// still a working session.
    /// `risky`: the launch turns off one of the agent's guardrails ([`risky`]).
    fn agent_access(
        &self,
        session_id: &str,
        workspace_id: Option<&str>,
        agent: &str,
        risky: bool,
    ) -> AgentAccess {
        let Some(api) = self.agent_api.lock().clone() else {
            return AgentAccess::default();
        };
        let token = match self.db.agent_token(session_id, now_millis()) {
            Ok(token) => token,
            Err(e) => {
                tracing::warn!(session = %session_id, "no agent token, so no forum and no jobs: {e:#}");
                return AgentAccess::default();
            }
        };
        let mut access = AgentAccess {
            jobs: self.jobs_note(&api),
            env: vec![
                (ENV_DAEMON_URL.into(), api.url.clone()),
                (ENV_SESSION_ID.into(), session_id.into()),
                (ENV_AGENT_TOKEN.into(), token),
            ],
            ..Default::default()
        };
        let workspace = workspace_id.and_then(|id| self.db.get_workspace(id).ok().flatten());
        if let Some(workspace) = workspace {
            let command = copilot::forum_command(&api);
            let (pair, restrict) = self.pair_access(session_id, agent, &command, risky);
            access.forum = Some(workspace_instructions::ForumNote {
                workspace: workspace.name,
                command,
                pair,
            });
            access.restrict = restrict;
        }
        access
    }

    /// Record that `id`'s process runs in this boot. Best-effort: without the
    /// stamp a later boot cannot prove the process gone, and the session falls
    /// back to `indeterminate` — today's behavior, not a failure.
    fn stamp_boot(&self, id: &str) {
        if let Some(boot) = &self.boot.id {
            if let Err(e) = self.db.set_boot_id(id, boot) {
                tracing::warn!(session = %id, "could not record the host boot: {e:#}");
            }
        }
    }

    /// The persistence handle. Crate-internal accessor so auth/ws handlers read
    /// through one deliberate door instead of a public field (keeping the DB out
    /// of any external surface). Session logic inside this module uses the field.
    pub(crate) fn db(&self) -> &Db {
        &self.db
    }

    /// The agent plugin registry (read-only, shared). Crate-internal accessor,
    /// same rationale as [`Self::db`].
    pub(crate) fn registry(&self) -> &PluginRegistry {
        &self.registry
    }

    pub fn backend_id(&self) -> &'static str {
        self.backend.id()
    }

    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        self.db.list_sessions()
    }

    /// See [`Db::move_session`].
    pub fn move_session(&self, id: &str, before: Option<&str>) -> Result<()> {
        self.db.move_session(id, before)
    }

    pub fn get_session(&self, id: &str) -> Result<Option<Session>> {
        self.db.get_session(id)
    }

    pub fn get_summary(&self, id: &str) -> Result<Option<SessionSummary>> {
        self.db.get_summary(id)
    }

    pub fn live_handle(&self, id: &str) -> Option<Arc<dyn BackendSession>> {
        self.live.lock().get(id).cloned()
    }

    /// Whether Ctrl-Z typed into session `id` goes to its app (see
    /// [`crate::plugins::AgentPlugin::takes_ctrl_z`]).
    pub fn takes_ctrl_z(&self, id: &str) -> bool {
        self.db
            .get_session(id)
            .ok()
            .flatten()
            .and_then(|s| self.registry.get(&s.agent_plugin_id))
            .is_none_or(|p| p.takes_ctrl_z())
    }

    pub fn live_count(&self) -> usize {
        self.live.lock().len()
    }

    pub fn create_session(self: &Arc<Self>, req: CreateSessionRequest) -> Result<Session> {
        let plugin = self
            .registry
            .get(&req.agent_plugin_id)
            .ok_or_else(|| anyhow!("unknown agent plugin `{}`", req.agent_plugin_id))?;

        let id = match &req.as_copilot {
            Some(seat) => seat.id.clone(),
            None => Uuid::new_v4().to_string(),
        };

        let mut ctx = AgentContext {
            command: req.command.clone(),
            extra_args: req.args.clone(),
            extra_env: req.env.clone(),
            options: req.options.clone(),
            model: req.model.clone(),
        };

        // Validate before creating anything. `resolve_workspace` physically
        // makes the worktree and branch, and an unknown plugin binary or an
        // unapproved custom command used to bail *after* it — leaving a worktree
        // and branch on disk with no DB row: precisely the orphan pair
        // `cleanup_orphan_worktrees` exists to sweep, manufactured by the create
        // path itself.
        //
        // A fork can't be checked this early: its launch line resumes into, or
        // is written as a brief inside, the cwd we haven't resolved yet. That
        // one is covered by the rollback below instead.
        let prechecked = match &req.fork {
            Some(_) => None,
            None => {
                let launch = plugin.build_launch(&ctx)?;
                if launch.requires_approval && !req.approve_custom {
                    bail!("launch requires explicit approval (custom command)");
                }
                Some(launch)
            }
        };

        // A copilot is checked, and its pair's topic opened, before the main
        // session exists: the main session's launch note names both.
        let pair = match &req.copilot {
            Some(spec) if req.as_copilot.is_none() => {
                self.check_copilot(spec, req.workspace_id.as_deref())?;
                let workspace = req.workspace_id.as_deref().unwrap_or_default();
                Some((
                    self.open_pair(&id, plugin.id(), workspace, &spec.agent_plugin_id)?,
                    spec.clone(),
                ))
            }
            _ => None,
        };
        let close_pair = || {
            if let Some((pair, _)) = &pair {
                self.close_pair(pair, req.workspace_id.as_deref().unwrap_or_default());
            }
        };

        // Resolve the working directory and (optionally) an isolated instance.
        // A copilot shares its main session's instead.
        let resolved = match &req.as_copilot {
            Some(seat) => self.copilot_instance(seat),
            None => self.resolve_workspace(&id, &req),
        };
        let (resolved_cwd, instance) = match resolved {
            Ok(r) => r,
            Err(e) => {
                close_pair();
                return Err(e);
            }
        };

        // Past this point a worktree may exist on disk. Every failure from here
        // on has to put it back, so the fallible remainder runs as one unit and
        // any error rolls the instance back before it propagates.
        let created = self.create_in_instance(
            &id,
            &req,
            &plugin,
            &mut ctx,
            prechecked,
            &resolved_cwd,
            instance.as_ref(),
        );
        match created {
            Ok(session) => {
                if let Some((pair, spec)) = pair {
                    self.launch_copilot_soon(pair, spec, &session);
                }
                Ok(session)
            }
            Err(e) => {
                self.rollback_new_instance(instance.as_ref());
                close_pair();
                Err(e)
            }
        }
    }

    /// The half of [`create_session`](Self::create_session) that runs once an
    /// instance may exist on disk. Split out so a single `?` cannot skip the
    /// rollback: every exit from here is either a live session or an error its
    /// caller compensates.
    #[allow(clippy::too_many_arguments)]
    fn create_in_instance(
        self: &Arc<Self>,
        id: &str,
        req: &CreateSessionRequest,
        plugin: &Arc<dyn AgentPlugin>,
        ctx: &mut AgentContext,
        prechecked: Option<crate::plugins::LaunchSpec>,
        resolved_cwd: &str,
        instance: Option<&WorkspaceInstance>,
    ) -> Result<Session> {
        let id = id.to_string();
        // A fork's launch line differs from a fresh session's: either it resumes
        // the origin's conversation natively, or it opens pointed at a brief we
        // write into the working directory we just resolved. Both need the cwd,
        // which is why this happens here and not in `fork_session`.
        let mut launch = match (prechecked, &req.fork) {
            (Some(launch), _) => launch,
            (None, Some(plan)) => self.fork_launch(plugin, ctx, plan, resolved_cwd)?,
            // Unreachable: a non-fork request is always prechecked above.
            (None, None) => plugin.build_launch(ctx)?,
        };

        if launch.requires_approval && !req.approve_custom {
            bail!("launch requires explicit approval (custom command)");
        }

        let risky = risky(plugin.as_ref(), ctx);

        if !Path::new(resolved_cwd).is_dir() {
            bail!("working directory does not exist: {resolved_cwd}");
        }

        // Apply after both fresh and fork launches have been assembled, and
        // before persisting argv / spawning. A fork must use its destination's
        // branch, not instructions remembered from the origin conversation.
        let access = self.agent_access(&id, req.workspace_id.as_deref(), plugin.id(), risky);
        workspace_instructions::apply(
            plugin.id(),
            &mut launch,
            Path::new(resolved_cwd),
            instance.and_then(|inst| inst.branch.as_deref()),
            access.forum.as_ref(),
            access.jobs.as_ref(),
            &self
                .worktree_root
                .join(".instructions")
                .join(format!("{id}.md")),
        )?;
        // Like the instructions, global flags: ahead of any subcommand.
        launch.args.splice(0..0, access.restrict.iter().cloned());

        let now = now_millis();
        let session = Session {
            id: id.clone(),
            agent_plugin_id: plugin.id().to_string(),
            command: launch.command.clone(),
            args: launch.args.clone(),
            env: launch.env.clone(),
            working_directory: resolved_cwd.to_string(),
            workspace_id: req.workspace_id.clone(),
            status: SessionStatus::Starting,
            rows: req.rows,
            cols: req.cols,
            last_event_seq: 0,
            exit_code: None,
            attention_state: AttentionState::None,
            attention_reason: None,
            created_at: now,
            updated_at: now,
            last_activity_at: now,
            risky,
            // Captured later, by the monitor, while this session is alive.
            agent_session_id: None,
            forked_from: req.fork.as_ref().map(|f| f.origin_id.clone()),
            state_since: now,
        };
        self.db.insert_session(&session)?;
        self.note_launched_with(&id, access.jobs.as_ref());
        if let Some(inst) = instance {
            self.db.insert_instance(inst)?;
        }

        // The stored session keeps the command as resolved (`codex.cmd`); what
        // is spawned bypasses an npm shim's cmd.exe (see `direct_launch`).
        let (command, args) = crate::plugins::direct_launch(&launch.command, launch.args);
        let mut env = launch.env;
        env.extend(access.env);
        let spec = BackendSpawnSpec {
            session_id: id.clone(),
            command,
            args,
            env,
            cwd: resolved_cwd.to_string(),
            rows: req.rows,
            cols: req.cols,
        };

        let handle = match self.backend.create(spec) {
            Ok(h) => h,
            Err(e) => {
                // The row stays, as `failed` with a reason — the user asked for
                // this session and deserves to see why it never started. The
                // *worktree* does not: nothing ever ran in it, and the caller's
                // rollback reclaims it (and marks this instance released).
                let now = now_millis();
                let _ = self.db.update_status(&id, SessionStatus::Failed, None, now);
                if plugin.tracks_attention() {
                    let _ = self.db.set_attention(
                        &id,
                        AttentionState::Failed,
                        Some("backend spawn failed"),
                        now,
                    );
                }
                return Err(e.context("backend failed to create session"));
            }
        };

        self.live.lock().insert(id.clone(), handle.clone());
        self.stamp_boot(&id);
        self.db
            .update_status(&id, SessionStatus::Running, None, now_millis())?;

        self.clone()
            .spawn_monitor(id.clone(), handle, session.created_at, Some(plugin.clone()), true);

        self.db
            .get_session(&id)?
            .ok_or_else(|| anyhow!("session vanished after creation"))
    }

    /// Undo the on-disk half of a create that failed after `resolve_workspace`.
    ///
    /// Only the isolated-worktree path builds anything: `shared` and `direct`
    /// instances point at a checkout that existed before this request, and
    /// removing one would evict whoever actually owns it. So the isolation mode
    /// recorded at creation — not the mere presence of an instance — decides
    /// whether there is anything to reclaim.
    ///
    /// Best-effort and idempotent: it runs on a path that is already failing, so
    /// a second failure is logged rather than propagated (it would mask the real
    /// error), and it is safe whether or not the instance row was ever inserted.
    /// `force` is unconditional here: nothing ever ran in this worktree, so the
    /// only thing it can contain is what we put there moments ago.
    fn rollback_new_instance(&self, instance: Option<&WorkspaceInstance>) {
        let Some(inst) = instance else { return };
        if inst.isolation != "worktree" {
            return;
        }
        let ws = match self.db.get_workspace(&inst.workspace_id) {
            Ok(Some(ws)) => ws,
            other => {
                tracing::warn!(
                    instance = %inst.id,
                    path = %inst.path,
                    "cannot roll back new worktree: workspace record unavailable ({other:?})"
                );
                return;
            }
        };
        let root = Path::new(&ws.root_path);
        let path = Path::new(&inst.path);
        if inst.owns_worktree && path.exists() {
            if let Err(e) = workspace::remove_worktree(root, path, true) {
                tracing::warn!(path = %inst.path, "rolling back new worktree failed: {e:#}");
            }
        }
        if let Some(branch) = inst.branch.as_deref().filter(|_| inst.owns_branch) {
            if workspace::branch_exists(root, branch) {
                if let Err(e) = workspace::delete_branch(root, branch, true) {
                    tracing::warn!(%branch, "rolling back new branch failed: {e:#}");
                }
            }
        }
        // No-op when the row was never inserted; when it was (a backend spawn
        // failure), it must not keep claiming a worktree that is now gone.
        let _ = self.db.set_instance_status(&inst.id, "released");
        tracing::info!(
            instance = %inst.id,
            path = %inst.path,
            "rolled back the worktree of a session that failed to start"
        );
    }

    /// End a session: kill the backend child and record `stopped`.
    ///
    /// Guarded. A session whose agent is *working* or *blocked on a prompt* has
    /// a turn in flight, and stopping it there loses that work — one mis-clicked
    /// row and a long-running agent is gone. Such a stop is refused with a typed
    /// [`SessionBusy`] (the API turns it into `409`) unless the caller passes
    /// `force`, which is what the client's "force stop" checkbox sends. Idle,
    /// errored, and unattended sessions stop without ceremony.
    ///
    /// The guard reads the *stored* attention state, so it is the daemon — not
    /// the client's possibly-stale row — that decides whether a session is busy.
    /// Daemon shutdown does not come through here (see
    /// [`shutdown_all_live`](Self::shutdown_all_live)): it tears live sessions
    /// down unconditionally, which is correct — the process is going away either
    /// way, and refusing would leak children.
    ///
    /// Stop also resolves an `indeterminate` session the user wants
    /// to archive instead of recovering. Stopping one kills
    /// whatever the holder may still run under its id and records `stopped`:
    /// the user, having checked the preserved output, decides it is over.
    pub fn stop_session(&self, id: &str, force: bool) -> Result<Session> {
        if !force {
            if let Some(s) = self.db.get_session(id)? {
                if !s.status.is_terminal() && s.attention_state.is_busy() {
                    return Err(SessionBusy(format!(
                        "the agent is {} — stopping now would kill the turn in flight; \
                         use force stop to end it anyway",
                        match s.attention_state {
                            AttentionState::Activity => "still working",
                            _ => "blocked waiting for you",
                        }
                    ))
                    .into());
                }
            }
        }
        enum StopAction {
            Handle(Arc<dyn BackendSession>),
            Detached,
            None,
        }
        let action = {
            let live = self.live.lock();
            if let Some(h) = live.get(id).cloned() {
                // Record intent first (while holding `live`) so the monitor
                // keeps `stopped` on exit and a concurrent reconcile cannot
                // overwrite it back to `running`.
                self.db
                    .update_status(id, SessionStatus::Stopped, None, now_millis())?;
                StopAction::Handle(h)
            } else {
                let s = self
                    .db
                    .get_session(id)?
                    .ok_or_else(|| anyhow!("no such session"))?;
                if !s.status.is_definitively_ended() {
                    // No handle, yet not known to be over (`indeterminate`, or a
                    // live row we hold no handle for — e.g. still adopting at
                    // startup). Record `stopped` under `live` first so an
                    // in-flight `adopt` committing under `live` sees the
                    // terminal row and discards its handle instead of flipping
                    // the row back to `running`. That also drops the
                    // indeterminate advisory badge, as the monitor does for a
                    // user-ended session.
                    let now = now_millis();
                    self.db.update_status(id, SessionStatus::Stopped, None, now)?;
                    self.db.set_attention(id, AttentionState::None, None, now)?;
                    StopAction::Detached
                } else {
                    StopAction::None
                }
            }
        };
        match action {
            StopAction::Handle(h) => h.stop()?,
            StopAction::Detached => self.backend.kill_detached(id),
            StopAction::None => {}
        }
        self.db
            .get_session(id)?
            .ok_or_else(|| anyhow!("session vanished"))
    }

    /// Tear down live backend sessions on daemon shutdown. For an in-process
    /// backend this kills each PTY child so nothing leaks. For an out-of-process
    /// holder (asmux) it does the **opposite**: the children must survive the
    /// daemon, so we detach and leave them running (recorded `running`) to be
    /// re-adopted next start — killing them would defeat durability. Returns how
    /// many sessions were actively stopped (0 for a surviving holder).
    pub fn shutdown_all_live(&self) -> usize {
        // Drain under the lock so nothing else can grab a handle mid-shutdown.
        let handles: Vec<(String, Arc<dyn BackendSession>)> =
            self.live.lock().drain().collect();

        if self.backend.keep_sessions_on_shutdown() {
            // Leave the holder's children running; the socket closing on process
            // exit lets asmux reclaim the attachment. Do NOT stop() or mark them
            // stopped — they stay `running` for adopt-on-restart.
            tracing::info!(
                "holder backend: leaving {} live session(s) running for adopt",
                handles.len()
            );
            return 0;
        }

        let n = handles.len();
        for (id, h) in &handles {
            // Record intent first (like stop_session) so a racing monitor keeps
            // `stopped` rather than reconciling to `failed`.
            let _ = self
                .db
                .update_status(id, SessionStatus::Stopped, None, now_millis());
            if let Err(e) = h.stop() {
                tracing::warn!(session = %id, "failed to stop session on shutdown: {e}");
            }
        }
        n
    }

    /// Has the startup reconcile pass finished? Surfaced on `/health` so a
    /// supervisor or gateway can tell "up but still adopting" from "up".
    pub fn is_ready(&self) -> bool {
        *self.ready_tx.borrow()
    }

    /// Resolve once the startup reconcile pass has finished.
    ///
    /// The HTTP listener binds *before* that pass runs, so between bind and
    /// ready a session the previous daemon left running is in the DB as
    /// `running` but not yet in `live`. Any request that resolves a live handle
    /// must wait here first — otherwise attaching to a perfectly healthy session
    /// takes the not-live path and the client is served a dead, read-only
    /// terminal. Callers should bound the wait (see `api::READY_WAIT`).
    pub async fn wait_until_ready(&self) {
        let mut rx = self.ready_tx.subscribe();
        loop {
            if *rx.borrow_and_update() {
                return;
            }
            if rx.changed().await.is_err() {
                return; // sender lives in `self`, so this is unreachable in practice
            }
        }
    }

    /// Run [`Self::startup_reconcile`] off the boot path, marking the manager
    /// ready when it lands.
    ///
    /// Adoption is a serial holder round-trip per session, so it scales with how
    /// many sessions survived: a restart with 7 live sessions spent 8s here,
    /// during which the daemon had not yet bound its port and `start.sh`'s 6s
    /// health check declared a perfectly healthy daemon dead. Reconciling behind
    /// the listener keeps boot-to-`/health` flat regardless of session count.
    pub fn spawn_startup_reconcile(self: &Arc<Self>) {
        let mgr = self.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = mgr.startup_reconcile() {
                tracing::error!("startup reconcile failed: {e:#}");
            }
            // Ready even when the pass failed: it is done, and making every
            // attach wait on a pass that will not come back is strictly worse.
            mgr.ready_tx.send_replace(true);
        });
    }

    /// Reconcile sessions left live in the DB after a restart.
    ///
    /// - In-process backend: the PTYs are gone, so those rows become `failed`.
    /// - Out-of-process holder: adopt-or-reconcile against `holder_list()` —
    ///   alive in the holder → **adopt** (re-attach, mark `running`); a real exit
    ///   record → `exited`/`failed`; absent from the holder → **`indeterminate`**
    ///   (the holder itself died, so no completion record exists). Then every
    ///   `indeterminate` session whose process provably died with an earlier
    ///   boot of the host is **relaunched in place** (`resume.rs`).
    ///
    /// Blocking (holder RPCs); [`Self::spawn_startup_reconcile`] is how the
    /// daemon runs it.
    pub fn startup_reconcile(self: &Arc<Self>) -> Result<()> {
        let _pass = self.reconcile_pass.lock();
        let repaired = self.repair_duplicate_native_ids()?;
        if repaired > 0 {
            tracing::warn!("repaired {repaired} duplicate agent conversation binding(s)");
        }
        if !self.backend.keep_sessions_on_shutdown() {
            let n = self.db.reconcile_orphans_on_startup(now_millis())?;
            if n > 0 {
                tracing::warn!(
                    "reconciled {n} session(s) to `failed` after restart (in-process backend not recoverable)"
                );
            }
            return Ok(());
        }

        let holder = match self.backend.holder_list() {
            Ok(h) => h,
            Err(e) => {
                tracing::error!("holder list failed ({e:#}); reconciling live sessions to indeterminate");
                for id in self.db.live_session_ids()? {
                    self.reconcile_indeterminate(&id)?;
                }
                return Ok(());
            }
        };
        let in_holder: HashSet<String> = holder.iter().map(|h| h.id.clone()).collect();
        self.reconcile_from_holder(holder)?;
        self.resume_lost_sessions(&in_holder)
    }

    /// Repair duplicates produced by the old Codex matcher, which fell back to
    /// the newest rollout anywhere on the host before a new session had written
    /// its own. Plugins opt in only when they can prove the stored id belongs to
    /// another cwd and can resolve an exact replacement. A changed binding also
    /// invalidates its persisted generated title in the database.
    fn repair_duplicate_native_ids(&self) -> Result<usize> {
        let sessions = self.db.list_sessions()?;
        let mut counts = HashMap::<(String, String), usize>::new();
        for session in &sessions {
            if let Some(native_id) = &session.agent_session_id {
                *counts
                    .entry((session.agent_plugin_id.clone(), native_id.clone()))
                    .or_default() += 1;
            }
        }

        let mut repaired = 0;
        for session in sessions {
            let Some(previous) = session.agent_session_id.as_deref() else {
                continue;
            };
            if counts
                .get(&(session.agent_plugin_id.clone(), previous.to_string()))
                .copied()
                .unwrap_or_default()
                < 2
            {
                continue;
            }
            let Some(plugin) = self.registry.get(&session.agent_plugin_id) else {
                continue;
            };
            let cx = TranscriptContext {
                cwd: PathBuf::from(&session.working_directory),
                started_at_ms: session.created_at,
                native_session_id: Some(previous.to_string()),
            };
            let Some(replacement) = plugin.replacement_native_session_id(&cx) else {
                continue;
            };
            if self
                .db
                .replace_agent_session_id(&session.id, previous, &replacement)?
            {
                tracing::warn!(
                    session = %session.id,
                    old_native_id = %previous,
                    new_native_id = %replacement,
                    "repaired mismatched agent conversation binding"
                );
                repaired += 1;
            }
        }
        Ok(repaired)
    }

    /// Re-run reconciliation after the daemon↔asmux connection dropped and came
    /// back (the supervisor has already re-attached the live sessions). A `list`
    /// after any reconnect catches exits missed while detached
    /// (`asmux-protocol.md` → Liveness). A transient `list` failure here is
    /// *not* treated as "the holder is gone" (unlike startup): the sessions are
    /// almost certainly fine, so we log and wait for the next reconnect.
    ///
    /// Blocking, and serialized against the startup pass — a reconnect during
    /// startup adoption must queue behind it, not race it.
    pub fn reconcile_after_reconnect(self: &Arc<Self>) -> Result<()> {
        let _pass = self.reconcile_pass.lock();
        match self.backend.holder_list() {
            Ok(holder) => self.reconcile_from_holder(holder),
            Err(e) => {
                tracing::warn!("post-reconnect holder list failed ({e:#}); skipping reconcile");
                Ok(())
            }
        }
    }

    /// The shared adopt-or-reconcile decision, run at startup and after every
    /// reconnect. For each session the DB still has live:
    ///
    /// - **alive in the holder, already in `live`** → nothing to do (the
    ///   supervisor re-attached it on reconnect).
    /// - **alive in the holder, not in `live`** → adopt (the startup case).
    /// - **a real exit record** → `exited`/`failed`; if the session was still
    ///   live in `live` (it exited while we were detached), drive the normal exit
    ///   path so the monitor writes its summary and clears it.
    /// - **absent from the holder** → `indeterminate` (no completion record); a
    ///   still-live one has its stream closed so its monitor stops.
    fn reconcile_from_holder(self: &Arc<Self>, holder: Vec<HolderEntry>) -> Result<()> {
        self.reconcile_live_ids(self.db.live_session_ids()?, holder)
    }

    /// [`reconcile_from_holder`](Self::reconcile_from_holder) with the live id
    /// set passed in. Split out so a test can present the one state the DB
    /// cannot be asked for directly: an id the pass is told is live whose row is
    /// no longer there.
    fn reconcile_live_ids(
        self: &Arc<Self>,
        live_ids: Vec<String>,
        holder: Vec<HolderEntry>,
    ) -> Result<()> {
        let by_id: HashMap<String, HolderEntry> =
            holder.into_iter().map(|h| (h.id.clone(), h)).collect();

        let mut adopted = 0usize;
        let mut reconciled = 0usize;
        // Ids the reconcile refused to touch (see the vanished-row arm). Counted
        // so a summary line can never read as a clean pass when it wasn't.
        let mut skipped = 0usize;
        for id in live_ids {
            let in_live = self.live.lock().contains_key(&id);
            match by_id.get(&id) {
                Some(entry) if entry.alive => {
                    if in_live {
                        continue; // already running; the supervisor re-attached it
                    }
                    // `live_session_ids` returned this id moments ago, so a
                    // missing row means the DB changed under the reconcile — an
                    // invariant violation, not a session to guess at. The old
                    // fallback adopted at 24×80 with `created_at = now`, which
                    // turns that violation into a terminal sized wrong for the
                    // program already drawing into it and a fabricated
                    // `duration_ms` in the summary. Say so and leave the id
                    // alone: the row is authoritative, and the next reconcile
                    // gets another chance.
                    let Some(sess) = self.db.get_session(&id)? else {
                        tracing::error!(
                            session = %id,
                            "session row vanished mid-reconcile; not adopting on fabricated defaults"
                        );
                        skipped += 1;
                        continue;
                    };
                    if sess.status.is_terminal() {
                        // Ended (e.g. user clicked Stop after READY_WAIT
                        // expired) while earlier sessions in this pass were
                        // still adopting. Never resurrect a stopped/ended row.
                        tracing::info!(
                            session = %id,
                            status = %sess.status.as_str(),
                            "session already terminal mid-reconcile; skipping adopt"
                        );
                        continue;
                    }
                    let plugin = self.registry.get(&sess.agent_plugin_id);
                    match self.backend.adopt(&id, sess.rows, sess.cols) {
                        Ok(Some(handle)) => {
                            enum Commit {
                                Adopted,
                                AlreadyLive,
                                EndedOrVanished,
                            }
                            let commit = {
                                let mut live = self.live.lock();
                                if live.contains_key(&id) {
                                    Commit::AlreadyLive
                                } else {
                                    match self.db.get_session(&id)? {
                                        Some(current) if !current.status.is_terminal() => {
                                            live.insert(id.clone(), handle.clone());
                                            // Alive now, so it started in this boot. Also stamps
                                            // rows from before `boot_id` existed.
                                            self.stamp_boot(&id);
                                            self.db.update_status(
                                                &id,
                                                SessionStatus::Running,
                                                None,
                                                now_millis(),
                                            )?;
                                            Commit::Adopted
                                        }
                                        _ => Commit::EndedOrVanished,
                                    }
                                }
                            };
                            match commit {
                                Commit::Adopted => {
                                    self.clone().spawn_monitor(
                                        id.clone(),
                                        handle,
                                        sess.created_at,
                                        plugin.clone(),
                                        false,
                                    );
                                    adopted += 1;
                                    tracing::info!(session = %id, "adopted live holder session");
                                }
                                Commit::AlreadyLive => {}
                                Commit::EndedOrVanished => {
                                    // Stopped or deleted while `adopt` was
                                    // replaying cold history: close the
                                    // backend stream so its drain task exits,
                                    // and leave the DB row as it is.
                                    self.backend.end_session_stream(&id, StreamEnd::Vanished);
                                    tracing::info!(
                                        session = %id,
                                        "session ended while adopt was in flight; discarding adopted handle"
                                    );
                                }
                            }
                        }
                        Ok(None) | Err(_) => {
                            let marked = {
                                let live = self.live.lock();
                                !live.contains_key(&id)
                                    && self
                                        .db
                                        .get_session(&id)?
                                        .is_some_and(|s| !s.status.is_terminal())
                                    && {
                                        self.reconcile_indeterminate(&id)?;
                                        true
                                    }
                            };
                            if marked {
                                reconciled += 1;
                            }
                        }
                    }
                }
                Some(entry) => {
                    // The holder has a real completion record.
                    if in_live {
                        // Exited while we were detached: drive the normal exit
                        // path so the monitor finalizes (summary + `live` removal).
                        self.backend.end_session_stream(
                            &id,
                            StreamEnd::Exited {
                                code: entry.exit_code,
                                signal: entry.exit_signal,
                            },
                        );
                        reconciled += 1;
                    } else {
                        let marked = {
                            let live = self.live.lock();
                            if live.contains_key(&id) {
                                false
                            } else if self
                                .db
                                .get_session(&id)?
                                .is_some_and(|s| !s.status.is_terminal())
                            {
                                let (status, code) = if entry.exit_signal != 0 {
                                    (SessionStatus::Failed, None)
                                } else {
                                    (SessionStatus::Exited, Some(entry.exit_code))
                                };
                                self.db.update_status(&id, status, code, now_millis())?;
                                true
                            } else {
                                false
                            }
                        };
                        if marked {
                            reconciled += 1;
                        }
                    }
                }
                None => {
                    // Absent from the holder: it died → outcome unknown. Close a
                    // still-live stream so its monitor stops, then mark the row.
                    let (removed_live, marked) = {
                        let mut live = self.live.lock();
                        let removed = live.remove(&id).is_some();
                        let marked = if self
                            .db
                            .get_session(&id)?
                            .is_some_and(|s| !s.status.is_terminal())
                        {
                            self.reconcile_indeterminate(&id)?;
                            true
                        } else {
                            false
                        };
                        (removed, marked)
                    };
                    if removed_live {
                        self.backend.end_session_stream(&id, StreamEnd::Vanished);
                    }
                    if marked {
                        reconciled += 1;
                    }
                }
            }
        }
        if skipped > 0 {
            tracing::warn!(
                "reconcile: adopted {adopted}, reconciled {reconciled}, \
                 SKIPPED {skipped} session(s) whose rows vanished mid-pass"
            );
        } else {
            tracing::info!("reconcile: adopted {adopted}, reconciled {reconciled} session(s)");
        }
        Ok(())
    }

    /// Mark a session `indeterminate` with the acmux-style advisory. The
    /// advisory badge only applies to agents whose sessions we classify at
    /// all; for a non-tracking agent (plain shell) the `indeterminate` status
    /// already says the daemon doesn't know, and judging the outcome is the
    /// user's job either way.
    fn reconcile_indeterminate(&self, id: &str) -> Result<()> {
        let now = now_millis();
        self.db
            .update_status(id, SessionStatus::Indeterminate, None, now)?;
        let tracks = self
            .db
            .get_session(id)?
            .and_then(|s| self.registry.get(&s.agent_plugin_id))
            .is_none_or(|p| p.tracks_attention());
        if tracks {
            self.db.set_attention(
                id,
                AttentionState::LikelyBlocked,
                Some("no completion record — the session holder exited while this was running; check the preserved output before assuming it finished"),
                now,
            )?;
        }
        Ok(())
    }

    /// Forget the terminal scrollback a fresh attach would replay for a live
    /// session, keeping its current screen. `None` when the session is not
    /// live. The recorded output and the agent's transcript are untouched, so
    /// "Save conversation" still exports everything.
    pub fn clear_terminal_history(&self, id: &str) -> Option<usize> {
        self.live_handle(id).map(|h| h.clear_history())
    }

    pub fn resize_session(&self, id: &str, rows: u16, cols: u16) -> Result<()> {
        if let Some(h) = self.live_handle(id) {
            h.resize(rows, cols)?;
            self.db.set_size(id, rows, cols, now_millis())?;
            Ok(())
        } else {
            bail!("session is not live")
        }
    }

    /// Read the current approval as a provider-neutral button model. This is the
    /// shared controller seam for the web deck and future physical hardware.
    pub fn deck_prompt(&self, id: &str) -> Result<Option<crate::plugins::deck::DeckPrompt>> {
        let session = self
            .db
            .get_session(id)?
            .ok_or_else(|| anyhow!("no such session"))?;
        if !session.attention_state.needs_user() {
            return Ok(None);
        }
        let handle = self
            .live_handle(id)
            .ok_or_else(|| anyhow!("session is not live"))?;
        Ok(crate::plugins::deck::parse_prompt(&handle.screen_text()))
    }

    /// Select one option on the live terminal menu without claiming its single
    /// viewer attachment. The prompt is parsed again at tap time and revision-
    /// checked so a delayed controller cannot answer the wrong question.
    pub fn respond_to_deck_prompt(
        &self,
        id: &str,
        revision: &str,
        option_id: usize,
    ) -> Result<Session> {
        let session = self
            .db
            .get_session(id)?
            .ok_or_else(|| anyhow!("no such session"))?;
        if !session.attention_state.needs_user() {
            bail!("session is not waiting for a response");
        }
        let handle = self
            .live_handle(id)
            .ok_or_else(|| anyhow!("session is not live"))?;
        let prompt = crate::plugins::deck::parse_prompt(&handle.screen_text())
            .ok_or_else(|| anyhow!("the current prompt has no button-addressable choices"))?;
        if prompt.revision != revision {
            return Err(StaleDeckPrompt.into());
        }
        let selected_at = prompt
            .options
            .iter()
            .position(|o| o.id == prompt.selected)
            .ok_or_else(|| anyhow!("selected option is no longer available"))?;
        let target_at = prompt
            .options
            .iter()
            .position(|o| o.id == option_id)
            .ok_or_else(|| anyhow!("no such prompt option"))?;

        let mut input = Vec::new();
        let (sequence, steps) = if target_at >= selected_at {
            (b"\x1b[B".as_slice(), target_at - selected_at)
        } else {
            (b"\x1b[A".as_slice(), selected_at - target_at)
        };
        for _ in 0..steps {
            input.extend_from_slice(sequence);
        }
        input.push(b'\r');
        handle.send_input(&input)?;
        self.note_interaction(id, &input);
        self.acknowledge_attention(id)
    }

    /// Clear the attention flag when the user views/acknowledges a session.
    pub fn acknowledge_attention(&self, id: &str) -> Result<Session> {
        self.db.clear_attention_for_view(id, now_millis())?;
        self.signal_attn_reset(id);
        self.db
            .get_session(id)?
            .ok_or_else(|| anyhow!("no such session"))
    }

    /// The user sent input to a session. Records when (so the monitor can treat
    /// the imminent keystroke echo as *not* the agent working) and whether it
    /// submitted a line, and resolves any pending "blocked" state. Cheap: atomic
    /// stores only; the badge itself updates on the next output or on view.
    pub fn note_interaction(&self, id: &str, data: &[u8]) {
        if let Some(sig) = self.interactions.lock().get(id) {
            // A line the user submits makes the turn theirs: a new prompt, a
            // retry after an error, or a message to a working agent. Enter on
            // an approval doesn't: it lets the turn already running go on.
            if submits(data) && !sig.blocked.load(Ordering::Relaxed) {
                sig.agent_started.store(false, Ordering::Relaxed);
                sig.user_turn_ms.store(now_millis(), Ordering::Relaxed);
            }
        }
        self.note_input(id, data);
    }

    /// ASM typed into a session itself: `for_agent` says whether it did so on
    /// another agent's behalf (see [`Interaction::agent_started`]).
    pub(super) fn note_prompt(&self, id: &str, data: &[u8], for_agent: bool) {
        self.note_input(id, data);
        if let Some(sig) = self.interactions.lock().get(id) {
            sig.agent_started.store(for_agent, Ordering::Relaxed);
        }
    }

    /// Type `text` into session `id` as ASM's own prompt and submit it
    /// (`for_agent` as in [`Self::note_prompt`]). Blocking.
    ///
    /// When the app has asked for bracketed paste, the text goes in as one
    /// paste, the way a terminal pastes. Typed as keys, it arrives faster than
    /// anyone types, and the agent has to guess whether it is a paste. Codex
    /// can still hold part of it as one when the Enter comes. The Enter then
    /// becomes a newline and the prompt stays in the input box. The Enter
    /// follows on its own after [`crate::copilot::SUBMIT_DELAY`].
    pub(super) fn type_prompt(
        &self,
        id: &str,
        handle: &dyn BackendSession,
        text: &str,
        for_agent: bool,
    ) -> Result<()> {
        handle.send_input(&prompt_input(text, handle.bracketed_paste()))?;
        self.note_prompt(id, text.as_bytes(), for_agent);
        std::thread::sleep(crate::copilot::SUBMIT_DELAY);
        handle.send_input(b"\r")?;
        self.note_prompt(id, b"\r", for_agent);
        Ok(())
    }

    /// How many wheel-up reports `id`'s app is holding: how far it has been
    /// scrolled back from its live tail, by any client (see [`wheel`]). An
    /// attaching client reads it, because the app keeps that position after the
    /// client that scrolled it has gone. `0` for a session that isn't live.
    pub fn wheel_owed(&self, id: &str) -> u32 {
        self.interactions
            .lock()
            .get(id)
            .map_or(0, |sig| sig.wheel_up.load(Ordering::Relaxed))
    }

    /// Whether ASM started `id`'s current turn on another agent's behalf.
    pub(super) fn agent_started(&self, id: &str) -> bool {
        self.interactions
            .lock()
            .get(id)
            .is_some_and(|sig| sig.agent_started.load(Ordering::Relaxed))
    }

    fn note_input(&self, id: &str, data: &[u8]) {
        if let Some(sig) = self.interactions.lock().get(id) {
            sig.last_input_ms.store(now_millis(), Ordering::Relaxed);
            if data.contains(&0x1b) {
                let _ = sig
                    .wheel_up
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        Some(wheel::apply(n, data))
                    });
            }
            if submits(data) {
                sig.submitted.store(true, Ordering::Relaxed);
            }
            sig.reset.store(true, Ordering::Relaxed);
        }
    }

    fn signal_attn_reset(&self, id: &str) {
        if let Some(sig) = self.interactions.lock().get(id) {
            sig.reset.store(true, Ordering::Relaxed);
        }
    }
}

/// Whether a launch turns on any of its plugin's danger toggles (skip-permissions,
/// bypass-sandbox, …): the session is badged for it, and a copilot's no-editing
/// flags take it into account ([`crate::copilot::restriction_args`]).
fn risky(plugin: &dyn AgentPlugin, ctx: &AgentContext) -> bool {
    plugin.options().iter().any(|o| o.danger && ctx.opt(&o.key))
}

/// Whether input submits a line: it holds a CR or LF.
fn submits(data: &[u8]) -> bool {
    data.iter().any(|&b| b == b'\r' || b == b'\n')
}

/// The bytes that put `text` in an app's input box: a bracketed paste when
/// `bracketed`, else the text as typed. Escapes are dropped from a paste, so
/// the text can't end it early and have the rest read as keys.
fn prompt_input(text: &str, bracketed: bool) -> Vec<u8> {
    if !bracketed {
        return text.as_bytes().to_vec();
    }
    let mut out = Vec::with_capacity(text.len() + 12);
    out.extend_from_slice(b"\x1b[200~");
    out.extend(text.bytes().filter(|&b| b != 0x1b));
    out.extend_from_slice(b"\x1b[201~");
    out
}

/// Spell the worktree root the way git will report the worktrees under it.
///
/// Instances are matched to worktrees by path *string*: a session sharing a
/// branch's worktree records the path `git worktree list` prints, and both the
/// ownership it inherits and the last-one-out reclaim look that path up against
/// the one the creating session stored. Git prints the real path — symlinks
/// resolved and, on Windows, 8.3 short names (`C:\Users\RUNNER~1\…`) expanded.
/// Built from a root spelled any other way, the owner and its sharers disagree,
/// and archiving the owner reclaims a worktree a sharer is still working in.
fn resolve_worktree_root(root: PathBuf) -> PathBuf {
    // Only an existing path canonicalizes; the first worktree would create it.
    let _ = std::fs::create_dir_all(&root);
    crate::util::canonicalize(&root).unwrap_or(root)
}

/// Best-effort path canonicalization for allowlist comparisons.
fn canonical(p: &str) -> PathBuf {
    crate::util::canonicalize(std::path::Path::new(p)).unwrap_or_else(|_| PathBuf::from(p))
}

/// What an orphan-worktree cleanup removed and what it left (needing `force`).
#[derive(Debug, Default, Serialize)]
pub struct WorktreeCleanupReport {
    /// Worktree directories removed (orphaned, unknown to this daemon).
    pub removed_worktrees: Vec<String>,
    /// Orphaned `asm-session/*` branches deleted.
    pub deleted_branches: Vec<String>,
    /// Worktrees left because they have uncommitted changes (retry with force).
    pub skipped_dirty: Vec<String>,
    /// Branches left because they have unmerged commits (retry with force).
    pub skipped_unmerged: Vec<String>,
}

/// Delete an orphaned branch when it is safe (fully merged) or forced. Records
/// the outcome in `report`.
fn delete_orphan_branch(
    root: &Path,
    branch: &str,
    force: bool,
    report: &mut WorktreeCleanupReport,
) {
    if force || workspace::branch_is_merged(root, branch) {
        // The condition above is our safety gate. Avoid letting `git branch
        // -d` substitute its upstream-based merge policy for that decision.
        if workspace::delete_branch(root, branch, true).is_ok() {
            report.deleted_branches.push(branch.to_string());
        }
    } else if !report.skipped_unmerged.iter().any(|b| b == branch) {
        report.skipped_unmerged.push(branch.to_string());
    }
}

/// Scan an output chunk for a *genuine* terminal bell (a standalone `0x07`),
/// ignoring the BEL that terminates an OSC control string (`ESC ] … BEL`).
/// Agents like Claude Code set the window title to their current task on every
/// redraw — `ESC ] 0 ; <title> BEL` — so a naive `contains(0x07)` reads those
/// title updates as attention bells and pins a working session to "blocked".
///
/// OSC strings end at either BEL or ST (`ESC \`). `in_osc` carries the parser
/// state across chunk boundaries so a title split over two reads (its `ESC ]`
/// in one chunk, its BEL in the next) still isn't miscounted. Only a BEL seen
/// outside an OSC string counts as a real bell.
fn scan_bell(bytes: &[u8], in_osc: &mut bool) -> bool {
    let mut bell = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if *in_osc {
            if b == 0x07 {
                *in_osc = false; // OSC terminator — not an attention bell.
            } else if b == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                *in_osc = false; // ST terminator (ESC \).
                i += 1;
            }
        } else if b == 0x1b && bytes.get(i + 1) == Some(&b']') {
            *in_osc = true; // OSC introducer (ESC ]).
            i += 1;
        } else if b == 0x07 {
            bell = true; // a real, standalone bell.
        }
        i += 1;
    }
    bell
}

/// Bound `tail` to at most `max` bytes by dropping the oldest content.
/// Trims only at a UTF-8 char boundary: a raw byte offset can land in the
/// middle of a multi-byte character and panic `String::split_off`. Because we
/// keep the newest bytes, we advance the cut point forward (yielding slightly
/// fewer than `max` bytes when a boundary straddles the cut), which is always
/// safe since `tail.len()` is itself a valid boundary.
fn trim_tail(tail: &mut String, max: usize) {
    if tail.len() <= max {
        return;
    }
    let mut cut = tail.len() - max;
    while cut < tail.len() && !tail.is_char_boundary(cut) {
        cut += 1;
    }
    *tail = tail.split_off(cut);
}

/// `path` as one word of a command line an agent pastes into a shell: bare when
/// it is plain (the common case reads better), double-quoted otherwise. A
/// Windows path counts as not plain: bare, Git Bash (Claude Code's shell there)
/// would eat its backslashes, and inside double quotes it keeps them.
fn shell_word(path: &str) -> String {
    let plain = !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@%,=".contains(c));
    if plain {
        path.to_string()
    } else {
        format!("\"{}\"", path.replace('"', "\\\""))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Snapshot;
    use std::sync::atomic::AtomicU64;
    use tokio::sync::{broadcast, watch};

    // Attention classification lives in `plugins::attention` (per-provider); its
    // unit tests are colocated there. This module keeps the byte-stream
    // mechanics: bell scanning and tail trimming.

    // ---- bell scanning (OSC title vs. real bell) ----

    #[test]
    fn osc_title_bel_is_not_a_bell() {
        // The real bug: Claude Code sets the window title to its current task on
        // every redraw via `ESC ] 0 ; <title> BEL`. That BEL must NOT read as an
        // attention bell, or an actively-working session shows as "blocked".
        let mut in_osc = false;
        let title = b"\x1b]0;Design multi-hop private network architecture\x07";
        assert!(!scan_bell(title, &mut in_osc));
        assert!(!in_osc, "a complete OSC leaves us outside OSC state");
    }

    #[test]
    fn standalone_bel_is_a_bell() {
        let mut in_osc = false;
        assert!(scan_bell(b"work\x07more", &mut in_osc));
        // A real bell after a title update still registers.
        assert!(scan_bell(b"\x1b]0;title\x07 done\x07", &mut false));
    }

    #[test]
    fn st_terminated_osc_is_not_a_bell() {
        // OSC may also end with ST (`ESC \`) rather than BEL; a following real
        // bell must still count.
        let mut in_osc = false;
        assert!(!scan_bell(b"\x1b]0;title\x1b\\", &mut in_osc));
        assert!(!in_osc);
        assert!(scan_bell(b"\x1b]0;t\x1b\\\x07", &mut false));
    }

    #[test]
    fn osc_title_split_across_chunks_is_not_a_bell() {
        // A title update whose BEL lands in the next read: the carried `in_osc`
        // state keeps the terminator from being miscounted.
        let mut in_osc = false;
        assert!(!scan_bell(b"\x1b]0;Design multi-hop", &mut in_osc));
        assert!(in_osc, "unterminated OSC carries into the next chunk");
        assert!(!scan_bell(b" network architecture\x07", &mut in_osc));
        assert!(!in_osc);
    }

    // ---- tail trimming ----

    #[test]
    fn trim_tail_leaves_short_input_untouched() {
        let mut tail = "short".to_string();
        trim_tail(&mut tail, 4096);
        assert_eq!(tail, "short");
    }

    #[test]
    fn trim_tail_does_not_split_multibyte_chars() {
        // "€" is 3 bytes (0xE2 0x82 0xAC). Build a string whose byte length
        // makes the naive cut (len - max) land inside a "€", the exact case
        // that panicked `split_off` with `is_char_boundary` in production.
        let mut tail = "€".repeat(2000); // 6000 bytes
        trim_tail(&mut tail, 4096);
        assert!(tail.len() <= 4096);
        // Result is still valid UTF-8 made only of whole "€"s.
        assert!(tail.chars().all(|c| c == '€'));
        assert_eq!(tail.len() % 3, 0);
    }

    #[test]
    fn trim_tail_keeps_the_newest_bytes() {
        let mut tail = "a".repeat(4096); // ASCII filler
        tail.push_str("TAILEND");
        trim_tail(&mut tail, 4096);
        assert!(tail.len() <= 4096);
        assert!(tail.ends_with("TAILEND"));
    }

    // ---- mock backend proving the SessionBackend boundary ----

    struct MockSession {
        tx: broadcast::Sender<Arc<[u8]>>,
        status_tx: watch::Sender<BackendStatus>,
        status_rx: watch::Receiver<BackendStatus>,
        seq: AtomicU64,
        /// Canned rendered screen returned by `screen_text` (for screen-based
        /// attention tests); empty for the byte-stream mocks.
        screen: String,
        /// What `bracketed_paste` reports: whether the app asked for pastes.
        bracketed_paste: bool,
        /// Where `send_input` records what was typed, under the session's id.
        input_log: Option<(String, InputLog)>,
    }

    type InputLog = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    impl BackendSession for MockSession {
        fn attach(&self, _replay_cap: usize) -> (Snapshot, broadcast::Receiver<Arc<[u8]>>) {
            (self.snapshot(), self.tx.subscribe())
        }
        fn clear_history(&self) -> usize {
            0
        }
        fn snapshot(&self) -> Snapshot {
            Snapshot {
                rows: 24,
                cols: 80,
                repaint: Arc::from(self.screen.clone().into_bytes().into_boxed_slice()),
                last_seq: self.seq.load(std::sync::atomic::Ordering::SeqCst),
            }
        }
        fn screen_text(&self) -> String {
            self.screen.clone()
        }
        fn bracketed_paste(&self) -> bool {
            self.bracketed_paste
        }
        fn send_input(&self, data: &[u8]) -> Result<()> {
            if let Some((id, log)) = &self.input_log {
                log.lock().push((id.clone(), data.to_vec()));
            }
            Ok(())
        }
        fn resize(&self, _rows: u16, _cols: u16) -> Result<()> {
            Ok(())
        }
        fn stop(&self) -> Result<()> {
            let _ = self.status_tx.send(BackendStatus::Exited(0));
            Ok(())
        }
        fn watch_status(&self) -> watch::Receiver<BackendStatus> {
            self.status_rx.clone()
        }
        fn last_seq(&self) -> u64 {
            self.seq.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// A fresh, running `MockSession` handle — used by both `create` and the
    /// holder `adopt` path.
    fn mock_session() -> Arc<dyn BackendSession> {
        let (tx, _) = broadcast::channel(16);
        let (status_tx, status_rx) = watch::channel(BackendStatus::Running);
        Arc::new(MockSession {
            tx,
            status_tx,
            status_rx,
            seq: AtomicU64::new(0),
            screen: String::new(),
            bracketed_paste: false,
            input_log: None,
        })
    }

    /// One recorded `MockBackend::respawn`: the spec, and the banner it got.
    type Respawn = (BackendSpawnSpec, Vec<u8>);

    /// A `SessionBackend` test double. `Default` is native-like — sessions die on
    /// shutdown and there is no holder. The holder knobs simulate an
    /// out-of-process asmux holder so the startup adopt/reconcile branches can be
    /// driven without a real socket.
    #[derive(Default)]
    struct MockBackend {
        /// Simulate a holder that outlives the daemon (asmux): sessions are left
        /// running on shutdown and offered back through `holder_list`/`adopt`.
        keep_on_shutdown: bool,
        /// Canned `holder_list()` result (only consulted when `keep_on_shutdown`).
        holder: Vec<HolderEntry>,
        /// Make `holder_list()` fail, exercising the "all live → indeterminate" arm.
        holder_list_fails: bool,
        /// Whether `adopt()` yields a live handle (`Some`) or gives up (`None`).
        adopt_ok: bool,
        /// Signalled on entry to `adopt()`, so a test can assert on the state the
        /// daemon serves *while* a pass is still running.
        adopt_entered: Option<tokio::sync::mpsc::UnboundedSender<()>>,
        /// Optional gate that blocks `adopt()` until a test sends `()` (so a
        /// test can interleave `stop_session` deterministically mid-adopt).
        adopt_gate: Option<Mutex<std::sync::mpsc::Receiver<()>>>,
        /// Stand in for the real cost of adoption (a holder round-trip per
        /// session — seconds, for a large set).
        adopt_delay: Duration,
        /// Records `end_session_stream` calls as `(id, "exited"|"vanished")` so the
        /// reconnect-reconcile branches can be asserted without a real holder.
        end_calls: Arc<Mutex<Vec<(String, String)>>>,
        /// Make `create()` fail — the last thing that can go wrong after a
        /// worktree has already been built for the session.
        create_fails: bool,
        /// Records `kill_detached` ids: holder kills issued without a handle.
        detached_kills: Arc<Mutex<Vec<String>>>,
        /// Records `respawn` calls: the spec and the banner it was given.
        respawns: Arc<Mutex<Vec<Respawn>>>,
        /// Make `respawn()` fail, as a full holder or a missing binary would.
        respawn_fails: bool,
        /// Records `create` calls: what each new session's process was given.
        creates: Arc<Mutex<Vec<BackendSpawnSpec>>>,
        /// Records what is typed into sessions `create` made.
        inputs: InputLog,
        /// Whether the apps in sessions `create` makes ask for bracketed paste.
        bracketed_paste: bool,
    }

    impl SessionBackend for MockBackend {
        fn id(&self) -> &'static str {
            "mock"
        }
        fn create(&self, spec: BackendSpawnSpec) -> Result<Arc<dyn BackendSession>> {
            if self.create_fails {
                bail!("mock spawn failure");
            }
            let id = spec.session_id.clone();
            self.creates.lock().push(spec);
            let (tx, _) = broadcast::channel(16);
            let (status_tx, status_rx) = watch::channel(BackendStatus::Running);
            Ok(Arc::new(MockSession {
                tx,
                status_tx,
                status_rx,
                seq: AtomicU64::new(0),
                screen: String::new(),
                bracketed_paste: self.bracketed_paste,
                input_log: Some((id, self.inputs.clone())),
            }))
        }
        fn keep_sessions_on_shutdown(&self) -> bool {
            self.keep_on_shutdown
        }
        fn holder_list(&self) -> Result<Vec<HolderEntry>> {
            if self.holder_list_fails {
                bail!("mock holder_list failure");
            }
            Ok(self.holder.clone())
        }
        fn adopt(
            &self,
            _id: &str,
            _rows: u16,
            _cols: u16,
        ) -> Result<Option<Arc<dyn BackendSession>>> {
            if let Some(tx) = &self.adopt_entered {
                let _ = tx.send(());
            }
            if let Some(gate) = &self.adopt_gate {
                let _ = gate.lock().recv();
            }
            std::thread::sleep(self.adopt_delay);
            Ok(self.adopt_ok.then(mock_session))
        }
        fn end_session_stream(&self, id: &str, outcome: StreamEnd) {
            let kind = match outcome {
                StreamEnd::Exited { .. } => "exited",
                StreamEnd::Vanished => "vanished",
            };
            self.end_calls
                .lock()
                .push((id.to_string(), kind.to_string()));
        }
        fn kill_detached(&self, id: &str) {
            self.detached_kills.lock().push(id.to_string());
        }
        fn respawn(
            &self,
            spec: BackendSpawnSpec,
            banner: &[u8],
        ) -> Result<Arc<dyn BackendSession>> {
            self.respawns.lock().push((spec, banner.to_vec()));
            if self.respawn_fails {
                bail!("mock respawn failure");
            }
            Ok(mock_session())
        }
    }

    fn test_manager() -> (Arc<SessionManager>, PathBuf) {
        test_manager_with(Arc::new(MockBackend::default()))
    }

    fn test_manager_with(backend: Arc<dyn SessionBackend>) -> (Arc<SessionManager>, PathBuf) {
        test_manager_booted(backend, BootInfo::current().clone())
    }

    /// A manager that believes the host is in `boot` — so a test can stage a
    /// reboot by stamping its sessions with some other boot id.
    fn test_manager_booted(
        backend: Arc<dyn SessionBackend>,
        boot: BootInfo,
    ) -> (Arc<SessionManager>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("asm-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.sqlite3")).unwrap();
        let registry = Arc::new(PluginRegistry::with_builtins());
        let mut manager = SessionManager::new(db, registry, backend, dir.join("worktrees"));
        manager.boot = boot;
        (Arc::new(manager), dir)
    }

    /// Seed a session row already marked `running` (as if a prior daemon left it
    /// live), so `startup_reconcile` finds it via `live_session_ids()`.
    fn insert_running(db: &Db, id: &str) {
        insert_running_agent(db, id, "shell");
    }

    fn insert_running_agent(db: &Db, id: &str, agent: &str) {
        insert_with(db, id, agent, |_| {});
    }

    /// [`insert_running_agent`], with the row adjusted by `edit` first.
    fn insert_with(db: &Db, id: &str, agent: &str, edit: impl FnOnce(&mut Session)) {
        let now = now_millis();
        let mut session = Session {
            id: id.to_string(),
            agent_plugin_id: agent.into(),
            command: "sh".into(),
            args: vec![],
            env: vec![],
            working_directory: std::env::temp_dir().to_string_lossy().into_owned(),
            workspace_id: None,
            status: SessionStatus::Running,
            rows: 24,
            cols: 80,
            last_event_seq: 0,
            exit_code: None,
            attention_state: AttentionState::None,
            attention_reason: None,
            created_at: now,
            updated_at: now,
            last_activity_at: now,
            risky: false,
            agent_session_id: None,
            forked_from: None,
            state_since: now,
        };
        edit(&mut session);
        db.insert_session(&session).unwrap();
    }

    fn holder_entry(id: &str, alive: bool, exit_code: i32, exit_signal: i32) -> HolderEntry {
        HolderEntry {
            id: id.to_string(),
            alive,
            exit_code,
            exit_signal,
            pid: 0,
        }
    }

    fn shell_req() -> CreateSessionRequest {
        CreateSessionRequest {
            agent_plugin_id: "shell".into(),
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            command: None,
            args: vec![],
            env: vec![],
            rows: 24,
            cols: 80,
            workspace_id: None,
            approve_custom: false,
            direct_checkout: false,
            branch: None,
            create_branch: false,
            base_ref: None,
            options: vec![],
            model: None,
            fork: None,
            copilot: None,
            as_copilot: None,
        }
    }

    #[tokio::test]
    async fn stop_marks_stopped_and_writes_summary() {
        let (manager, dir) = test_manager();

        let s = manager.create_session(shell_req()).unwrap();
        assert_eq!(s.status, SessionStatus::Running);

        let stopped = manager.stop_session(&s.id, false).unwrap();
        assert_eq!(stopped.status, SessionStatus::Stopped);

        // Let the monitor task observe the backend exit and finalize.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;

        let reloaded = manager.get_session(&s.id).unwrap().unwrap();
        assert_eq!(reloaded.status, SessionStatus::Stopped);

        let summary = manager.get_summary(&s.id).unwrap();
        assert!(summary.is_some(), "a structural summary must be written");
        assert_eq!(summary.unwrap().session_id, s.id);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn busy_session_refuses_stop_without_force() {
        let (manager, dir) = test_manager();
        let s = manager.create_session(shell_req()).unwrap();
        let set = |a| {
            manager
                .db
                .set_attention(&s.id, a, None, now_millis())
                .unwrap()
        };

        // Working, then blocked on a prompt: both have a turn in flight, so the
        // stop is refused and the session is left running untouched.
        for busy in [
            AttentionState::Activity,
            AttentionState::LikelyBlocked,
            AttentionState::ApprovalNeeded,
        ] {
            set(busy);
            let err = manager.stop_session(&s.id, false).unwrap_err();
            assert!(
                err.downcast_ref::<SessionBusy>().is_some(),
                "{busy:?} must refuse an unforced stop, got: {err:#}"
            );
            assert_eq!(
                manager.get_session(&s.id).unwrap().unwrap().status,
                SessionStatus::Running
            );
        }

        // Force is the escape hatch the client's checkbox sends.
        assert_eq!(
            manager.stop_session(&s.id, true).unwrap().status,
            SessionStatus::Stopped
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn idle_silent_and_errored_sessions_stop_unforced() {
        let (manager, dir) = test_manager();
        // Only working and blocked are protected. An idle session never started
        // a turn, a silent one (`none`) has no signal to go on, and an errored
        // one already aborted — stopping is the ordinary way to end all three.
        for a in [
            AttentionState::Idle,
            AttentionState::None,
            AttentionState::Error,
        ] {
            let s = manager.create_session(shell_req()).unwrap();
            manager
                .db
                .set_attention(&s.id, a, None, now_millis())
                .unwrap();
            assert_eq!(
                manager.stop_session(&s.id, false).unwrap().status,
                SessionStatus::Stopped,
                "{a:?} must stop without force"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn shutdown_stops_all_live_sessions() {
        let (manager, dir) = test_manager();

        let a = manager.create_session(shell_req()).unwrap();
        let b = manager.create_session(shell_req()).unwrap();
        assert_eq!(manager.live_count(), 2);

        // Simulate daemon shutdown: every live session must be torn down.
        let stopped = manager.shutdown_all_live();
        assert_eq!(stopped, 2);
        assert_eq!(manager.live_count(), 0, "no live handle may leak");

        // Both are recorded terminal (stopped), so a restart won't need to
        // reconcile them to `failed`.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        for id in [&a.id, &b.id] {
            let s = manager.get_session(id).unwrap().unwrap();
            assert_eq!(s.status, SessionStatus::Stopped);
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- startup_reconcile branches ----
    //
    // These pin every arm of the adopt/reconcile decision that runs when the
    // daemon restarts with sessions still `running` in the DB. They exist so the
    // planned M4 flip of adopt from ring-replay to exact cold-stitch is guarded
    // *before* it lands (today that flip is untested — RF-M4 #4).

    #[tokio::test]
    async fn native_reconcile_marks_live_sessions_failed() {
        // Default mock is native-like: it does not keep sessions on shutdown, so
        // any row still `running` after a restart is unrecoverable → `failed`.
        let (manager, dir) = test_manager();
        insert_running(&manager.db, "s-native");

        manager.startup_reconcile().unwrap();

        let s = manager.get_session("s-native").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Failed);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn holder_alive_and_adoptable_is_adopted_running() {
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            holder: vec![holder_entry("s-adopt", true, 0, 0)],
            adopt_ok: true,
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        insert_running(&manager.db, "s-adopt");

        manager.startup_reconcile().unwrap();

        let s = manager.get_session("s-adopt").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Running, "adopted → running");
        assert!(
            manager.live_handle("s-adopt").is_some(),
            "adopted handle re-attached into the live map"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn startup_reconcile_runs_behind_the_listener_and_gates_live_lookups() {
        // Adoption is serial holder I/O, so it must not sit on the boot path: the
        // daemon binds, then adopts. The cost of that is a window where a
        // survivor is `running` in the DB but not yet in `live` — and an attach
        // landing there would take the not-live path and serve a dead, read-only
        // terminal for a session that is perfectly alive. So: never block the
        // boot, always block the live lookup.
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            holder: vec![holder_entry("s-slow", true, 0, 0)],
            adopt_ok: true,
            adopt_entered: Some(entered_tx),
            adopt_delay: Duration::from_millis(300),
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        insert_running(&manager.db, "s-slow");

        manager.spawn_startup_reconcile();

        // Mid-pass (the mock is parked inside `adopt`): the daemon is already
        // serving — this is what keeps boot-to-`/health` flat no matter how many
        // sessions survived — but it does not yet claim to be ready.
        entered_rx.recv().await.unwrap();
        assert!(!manager.is_ready(), "the pass must not run on the boot path");
        assert!(manager.live_handle("s-slow").is_none(), "not adopted yet");

        // A live-session request parks here rather than reading that empty map.
        manager.wait_until_ready().await;

        assert!(manager.is_ready());
        assert!(
            manager.live_handle("s-slow").is_some(),
            "once the pass lands, the survivor is live and an attach streams it"
        );
        assert_eq!(
            manager.get_session("s-slow").unwrap().unwrap().status,
            SessionStatus::Running
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn holder_alive_but_unadoptable_is_indeterminate() {
        // Alive in the holder, but adopt() cannot recover it → indeterminate.
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            holder: vec![holder_entry("s-noadopt", true, 0, 0)],
            adopt_ok: false,
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        insert_running(&manager.db, "s-noadopt");

        manager.startup_reconcile().unwrap();

        let s = manager.get_session("s-noadopt").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Indeterminate);
        assert!(manager.live_handle("s-noadopt").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn holder_dead_entry_reconciles_to_exit_outcome() {
        // A real completion record from the holder → exited (clean) or failed
        // (signalled), never indeterminate.
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            holder: vec![
                holder_entry("s-exit", false, 7, 0),
                holder_entry("s-signal", false, 0, 9),
            ],
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        insert_running(&manager.db, "s-exit");
        insert_running(&manager.db, "s-signal");

        manager.startup_reconcile().unwrap();

        let exited = manager.get_session("s-exit").unwrap().unwrap();
        assert_eq!(exited.status, SessionStatus::Exited);
        assert_eq!(exited.exit_code, Some(7));

        let signalled = manager.get_session("s-signal").unwrap().unwrap();
        assert_eq!(signalled.status, SessionStatus::Failed, "signalled → failed");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn holder_absent_entry_is_indeterminate() {
        // The session is gone from the holder (the holder itself died), so no
        // completion record exists → indeterminate. The advisory badge flags a
        // tracked agent's session for the user; a shell (non-tracking) gets the
        // indeterminate status but never a badge — its outcome is the user's to
        // judge either way.
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        insert_running_agent(&manager.db, "s-absent", "claude");
        insert_running(&manager.db, "s-absent-shell");

        manager.startup_reconcile().unwrap();

        let s = manager.get_session("s-absent").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Indeterminate);
        assert_eq!(s.attention_state, AttentionState::LikelyBlocked);

        let sh = manager.get_session("s-absent-shell").unwrap().unwrap();
        assert_eq!(sh.status, SessionStatus::Indeterminate);
        assert_eq!(sh.attention_state, AttentionState::None, "shells carry no badge");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Reconcile only revisits `starting`/`running` rows and archive refuses
    /// `indeterminate`, so before stop handled it an indeterminate session could
    /// never leave history (seen live: six rows stranded by one holder restart).
    /// Stopping one is the user's call that it is over: it kills anything the
    /// holder still runs under the id (adopt may have failed on a session the
    /// holder still had alive), records `stopped`, and drops the advisory badge.
    #[tokio::test]
    async fn stopping_an_indeterminate_session_resolves_it() {
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            ..Default::default()
        });
        let kills = backend.detached_kills.clone();
        let (manager, dir) = test_manager_with(backend);
        insert_running_agent(&manager.db, "s-lost", "claude");
        manager.startup_reconcile().unwrap();
        let s = manager.get_session("s-lost").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Indeterminate);
        assert_eq!(s.attention_state, AttentionState::LikelyBlocked);

        // The advisory badge reads as "blocked", but there is no turn in flight
        // to protect — the stop needs no force.
        let s = manager.stop_session("s-lost", false).unwrap();
        assert_eq!(s.status, SessionStatus::Stopped);
        assert_eq!(s.attention_state, AttentionState::None);
        assert_eq!(s.attention_reason, None);
        assert_eq!(kills.lock().as_slice(), ["s-lost".to_string()]);

        // Now definitively ended, and nothing reconciles it back.
        manager.startup_reconcile().unwrap();
        assert_eq!(
            manager.get_session("s-lost").unwrap().unwrap().status,
            SessionStatus::Stopped
        );
        assert_eq!(
            manager.archive_session("s-lost", false).unwrap().status,
            SessionStatus::Archived
        );

        // An already-ended session is left alone: no second kill, no rewrite.
        let s = manager.stop_session("s-lost", false).unwrap();
        assert_eq!(s.status, SessionStatus::Archived);
        assert_eq!(kills.lock().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn holder_list_failure_reconciles_all_indeterminate() {
        // If the holder cannot even be listed, every live session is unknown.
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            holder_list_fails: true,
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        insert_running(&manager.db, "s-a");
        insert_running(&manager.db, "s-b");

        manager.startup_reconcile().unwrap();

        for id in ["s-a", "s-b"] {
            assert_eq!(
                manager.get_session(id).unwrap().unwrap().status,
                SessionStatus::Indeterminate
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- reconcile-after-reconnect branches ----
    //
    // Unlike startup, on a reconnect the live sessions are already in `self.live`
    // (the supervisor re-attached them). `reconcile_from_holder` must leave the
    // survivors alone and only finalize the ones a fresh `list` shows gone.

    /// Put a still-live session into `self.live` (as the supervisor's re-attach
    /// leaves it) and seed a matching running DB row.
    fn insert_live(manager: &Arc<SessionManager>, id: &str) {
        insert_running(&manager.db, id);
        manager.live.lock().insert(id.to_string(), mock_session());
    }

    #[tokio::test]
    async fn reconnect_leaves_live_survivor_running() {
        // Holder still reports it alive AND it's already live → no-op.
        let end_calls = Arc::new(Mutex::new(Vec::new()));
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            adopt_ok: false, // adopt must NOT be called for an already-live session
            end_calls: end_calls.clone(),
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        insert_live(&manager, "s-live");

        manager
            .reconcile_from_holder(vec![holder_entry("s-live", true, 0, 0)])
            .unwrap();

        assert_eq!(
            manager.get_session("s-live").unwrap().unwrap().status,
            SessionStatus::Running
        );
        assert!(manager.live_handle("s-live").is_some());
        assert!(end_calls.lock().is_empty(), "survivor is not finalized");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_row_that_vanished_mid_reconcile_is_skipped_not_fabricated() {
        // The invariant violation the old fallback papered over: the pass is
        // handed an id it was told is live, the holder swears it is alive, and
        // the row is gone. Adopting anyway meant 24×80 geometry and
        // `created_at = now` — a terminal sized wrong for whatever is drawing
        // into it, and a summary whose duration is invented.
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            adopt_ok: true, // would happily hand back a session if asked
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);

        manager
            .reconcile_live_ids(
                vec!["s-ghost".to_string()],
                vec![holder_entry("s-ghost", true, 0, 0)],
            )
            .unwrap();

        assert!(
            manager.live_handle("s-ghost").is_none(),
            "a session with no row must not be adopted"
        );
        assert!(
            manager.get_session("s-ghost").unwrap().is_none(),
            "reconcile must not manufacture a row either"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reconcile_skips_session_stopped_before_adopt() {
        // Reproduces the startup-reconcile race: `live_ids` and `holder` were
        // snapshotted while the session was running, then a `/stop` timed out
        // READY_WAIT, killed the detached child, and wrote `stopped` before
        // reconcile reached this id. Reconcile must not re-adopt it or flip its
        // DB row back to `running`.
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            adopt_ok: true,
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        insert_running(&manager.db, "s-stopped");
        manager
            .db
            .update_status("s-stopped", SessionStatus::Stopped, None, now_millis())
            .unwrap();

        manager
            .reconcile_live_ids(
                vec!["s-stopped".to_string()],
                vec![holder_entry("s-stopped", true, 0, 0)],
            )
            .unwrap();

        assert!(
            manager.live_handle("s-stopped").is_none(),
            "a stopped row must not be re-adopted"
        );
        assert_eq!(
            manager.get_session("s-stopped").unwrap().unwrap().status,
            SessionStatus::Stopped
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reconcile_does_not_overwrite_stopped_row_when_holder_dead_or_absent() {
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        for id in ["s-dead", "s-absent"] {
            insert_running(&manager.db, id);
            manager
                .db
                .update_status(id, SessionStatus::Stopped, None, now_millis())
                .unwrap();
        }

        manager
            .reconcile_live_ids(
                vec!["s-dead".to_string(), "s-absent".to_string()],
                vec![holder_entry("s-dead", false, 0, 9)],
            )
            .unwrap();

        assert_eq!(
            manager.get_session("s-dead").unwrap().unwrap().status,
            SessionStatus::Stopped
        );
        assert_eq!(
            manager.get_session("s-absent").unwrap().unwrap().status,
            SessionStatus::Stopped
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_while_adopt_in_flight_does_not_resurrect_session() {
        // `stop_session` arrives while `backend.adopt` is mid-flight replaying
        // cold history. Once `adopt` returns, reconcile must notice the row is
        // now `stopped`, discard the adopted handle, and tear down its stream.
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let end_calls = Arc::new(Mutex::new(Vec::new()));
        let detached_kills = Arc::new(Mutex::new(Vec::new()));
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            holder: vec![holder_entry("s-race", true, 0, 0)],
            adopt_ok: true,
            adopt_entered: Some(entered_tx),
            adopt_gate: Some(Mutex::new(release_rx)),
            end_calls: end_calls.clone(),
            detached_kills: detached_kills.clone(),
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        insert_running(&manager.db, "s-race");

        let mgr = manager.clone();
        let reconcile = tokio::task::spawn_blocking(move || mgr.startup_reconcile().unwrap());

        entered_rx.recv().await.unwrap();
        let stopped = manager.stop_session("s-race", false).unwrap();
        assert_eq!(stopped.status, SessionStatus::Stopped);
        assert_eq!(detached_kills.lock().as_slice(), &["s-race".to_string()]);

        release_tx.send(()).unwrap();
        reconcile.await.unwrap();

        assert!(
            manager.live_handle("s-race").is_none(),
            "adopted handle must be discarded when stopped mid-adopt"
        );
        assert_eq!(
            manager.get_session("s-race").unwrap().unwrap().status,
            SessionStatus::Stopped,
            "DB row must stay stopped, never flipped back to running"
        );
        assert_eq!(
            end_calls.lock().as_slice(),
            &[("s-race".to_string(), "vanished".to_string())]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn monitor_finalizes_session_already_terminal_at_spawn() {
        // If a backend handle reaches a terminal status before `spawn_monitor`
        // subscribes (e.g. a caught-up tombstone adopted mid-reconcile), the
        // monitor must still finalize the DB row and remove it from `live`.
        let (manager, dir) = test_manager();
        insert_running(&manager.db, "s-early");
        let (tx, _) = broadcast::channel(16);
        let (status_tx, status_rx) = watch::channel(BackendStatus::Running);
        let _ = status_tx.send(BackendStatus::Exited(0));
        let handle: Arc<dyn BackendSession> = Arc::new(MockSession {
            tx,
            status_tx,
            status_rx,
            seq: AtomicU64::new(0),
            screen: String::new(),
            bracketed_paste: false,
            input_log: None,
        });
        manager.live.lock().insert("s-early".into(), handle.clone());

        manager
            .clone()
            .spawn_monitor("s-early".into(), handle, now_millis(), None, false);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let s = manager.get_session("s-early").unwrap().unwrap();
            if s.status == SessionStatus::Exited {
                assert_eq!(s.exit_code, Some(0));
                assert!(manager.live_handle("s-early").is_none());
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "monitor never finalized already-terminal handle (status={:?})",
                s.status
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What a session prints before its monitor attaches is in the snapshot and
    /// never in the stream.
    #[tokio::test]
    async fn a_question_asked_before_the_monitor_attached_is_seen() {
        let (manager, dir) = test_manager();
        let watch_one = |id: &str, seq: u64, just_started: bool| {
            insert_running(&manager.db, id);
            let (tx, _) = broadcast::channel(16);
            let (status_tx, status_rx) = watch::channel(BackendStatus::Running);
            let handle: Arc<dyn BackendSession> = Arc::new(MockSession {
                tx,
                status_tx,
                status_rx,
                seq: AtomicU64::new(seq),
                screen: "Delete 12 files? Do you want to proceed? (y/n) ".into(),
                bracketed_paste: false,
                input_log: None,
            });
            manager.live.lock().insert(id.into(), handle.clone());
            manager.clone().spawn_monitor(id.into(), handle, now_millis(), None, just_started);
        };
        watch_one("s-asks", 1, true);
        watch_one("s-silent", 0, true);
        watch_one("s-adopted", 1, false);

        let state = |id: &str| manager.get_session(id).unwrap().unwrap().attention_state;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while state("s-asks") != AttentionState::ApprovalNeeded {
            assert!(std::time::Instant::now() < deadline, "still {:?}", state("s-asks"));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(state("s-silent"), AttentionState::None, "it has said nothing yet");
        assert_eq!(state("s-adopted"), AttentionState::None, "its screen is old");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reconnect_dead_entry_in_live_drives_exit_path() {
        // Exited while detached: reconcile drives the normal exit path (the
        // monitor writes the summary), so it must call end_session_stream(Exited).
        let end_calls = Arc::new(Mutex::new(Vec::new()));
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            end_calls: end_calls.clone(),
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        insert_live(&manager, "s-exit");

        manager
            .reconcile_from_holder(vec![holder_entry("s-exit", false, 7, 0)])
            .unwrap();

        assert_eq!(
            *end_calls.lock(),
            vec![("s-exit".to_string(), "exited".to_string())]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reconnect_absent_in_live_is_vanished_indeterminate() {
        // The holder no longer knows it (crash/replace): close the stream and
        // mark the row indeterminate, removing it from the live map.
        let end_calls = Arc::new(Mutex::new(Vec::new()));
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            end_calls: end_calls.clone(),
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        insert_live(&manager, "s-gone");

        manager.reconcile_from_holder(vec![]).unwrap();

        assert_eq!(
            *end_calls.lock(),
            vec![("s-gone".to_string(), "vanished".to_string())]
        );
        assert!(manager.live_handle("s-gone").is_none(), "removed from live");
        assert_eq!(
            manager.get_session("s-gone").unwrap().unwrap().status,
            SessionStatus::Indeterminate
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn custom_command_without_approval_is_rejected() {
        let (manager, dir) = test_manager();
        let mut req = shell_req();
        req.agent_plugin_id = "custom_command".into();
        req.command = Some("echo hi".into());
        req.approve_custom = false;

        let err = manager.create_session(req).unwrap_err();
        assert!(err.to_string().contains("approval"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn archive_requires_terminal_state() {
        let (manager, dir) = test_manager();
        let s = manager.create_session(shell_req()).unwrap();
        // Live session cannot be archived.
        assert!(manager.archive_session(&s.id, false).is_err());
        // After stop it can.
        manager.stop_session(&s.id, false).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let archived = manager.archive_session(&s.id, false).unwrap();
        assert_eq!(archived.status, SessionStatus::Archived);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Init a git repo with one commit so it can host managed worktrees.
    fn git_init(path: &Path) {
        let run = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(path)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["commit", "-q", "--allow-empty", "-m", "init"]);
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn ws_req(workspace_id: &str) -> CreateSessionRequest {
        let mut r = shell_req();
        r.workspace_id = Some(workspace_id.to_string());
        r
    }

    #[tokio::test]
    async fn workspace_instructions_are_persisted_for_the_resolved_destination() {
        let (manager, dir) = test_manager_with(Arc::new(MockBackend::default()));
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();
        for plugin_id in ["codex", "claude", "pi", "opencode", "agy"] {
            for direct in [false, true] {
                let mut req = ws_req(&ws.id);
                req.agent_plugin_id = plugin_id.into();
                req.direct_checkout = direct;
                let id = Uuid::new_v4().to_string();
                let (cwd, instance) = manager.resolve_workspace(&id, &req).unwrap();
                let branch = crate::source_control::current_branch(Path::new(&cwd)).unwrap();
                let plugin = manager.registry.get(plugin_id).unwrap();
                // Bypass only binary detection; the real create path still
                // resolves, decorates, persists and spawns through the backend.
                let launch = crate::plugins::LaunchSpec {
                    command: "test-agent".into(),
                    args: vec![],
                    env: vec![],
                    requires_approval: false,
                };
                let session = manager
                    .create_in_instance(
                        &id,
                        &req,
                        &plugin,
                        &mut AgentContext::default(),
                        Some(launch),
                        &cwd,
                        instance.as_ref(),
                    )
                    .unwrap();
                let stored = manager.get_session(&session.id).unwrap().unwrap();
                let text = if plugin_id == "agy" {
                    let at = stored.args.iter().position(|a| a == "--add-dir").unwrap();
                    let folder = Path::new(&stored.args[at + 1]);
                    assert!(
                        !folder.starts_with(&cwd),
                        "agy's instructions must stay outside the worktree"
                    );
                    std::fs::read_to_string(folder.join("AGENTS.md")).unwrap()
                } else if plugin_id == "opencode" {
                    let config: serde_json::Value = serde_json::from_str(&stored.env[0].1).unwrap();
                    std::fs::read_to_string(config["instructions"][0].as_str().unwrap()).unwrap()
                } else if plugin_id == "claude" {
                    let at = stored
                        .args
                        .iter()
                        .position(|a| a == "--append-system-prompt-file")
                        .expect("claude gets an instruction file");
                    let file = Path::new(&stored.args[at + 1]);
                    assert!(
                        !file.starts_with(&cwd),
                        "claude's instructions must stay outside the worktree"
                    );
                    std::fs::read_to_string(file).unwrap()
                } else if plugin_id == "codex" {
                    // A TOML string value: decode it, or a Windows cwd's escaped
                    // backslashes never match the plain path.
                    let value = stored
                        .args
                        .iter()
                        .find_map(|a| a.strip_prefix("developer_instructions="))
                        .expect("codex gets developer_instructions");
                    serde_json::from_str::<String>(value).unwrap()
                } else {
                    stored.args.join(" ")
                };
                assert!(
                    text.contains(&branch),
                    "{plugin_id}: destination branch missing"
                );
                assert!(text.contains(&cwd), "{plugin_id}: destination cwd missing");
                assert_eq!(git_in(Path::new(&cwd), &["status", "--porcelain"]), "");
                manager.stop_session(&id, false).unwrap();
            }
        }
        manager.shutdown_all_live();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Nothing is built until the request is known to be launchable. The bail on
    /// an unapproved custom command used to run *after* `resolve_workspace`, so
    /// a rejected request still left a worktree and branch on disk with no DB
    /// row — the orphan class the sweep exists to clean up, produced by the
    /// create path itself.
    #[tokio::test]
    async fn a_rejected_request_never_creates_a_worktree() {
        let (manager, dir) = test_manager();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();

        let mut req = ws_req(&ws.id);
        req.agent_plugin_id = "custom_command".into();
        req.command = Some("echo hi".into());
        req.approve_custom = false;

        let err = manager.create_session(req).unwrap_err();
        assert!(err.to_string().contains("approval"), "{err:#}");

        assert!(
            !manager.worktree_root.exists()
                || std::fs::read_dir(&manager.worktree_root).unwrap().next().is_none(),
            "a refused create must leave no worktree behind"
        );
        assert!(
            workspace::list_branches(&repo)
                .unwrap()
                .0
                .iter()
                .all(|b| !b.starts_with("asm-session/")),
            "a refused create must leave no session branch behind"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A spawn failure is the one case where the worktree already exists when
    /// things go wrong. The session row stays (as `failed`, with a reason — the
    /// user asked for it and deserves to see why), but the worktree and branch
    /// nothing ever ran in are reclaimed instead of leaked.
    #[tokio::test]
    async fn a_failed_spawn_rolls_back_the_worktree_it_created() {
        let backend = Arc::new(MockBackend {
            create_fails: true,
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();

        let err = manager.create_session(ws_req(&ws.id)).unwrap_err();
        assert!(err.to_string().contains("backend failed"), "{err:#}");

        // The record survives so the failure is visible…
        let failed: Vec<_> = manager
            .list_sessions()
            .unwrap()
            .into_iter()
            .filter(|s| s.status == SessionStatus::Failed)
            .collect();
        assert_eq!(failed.len(), 1, "the failed session must stay in history");

        // …but nothing it created does.
        let inst = manager
            .get_instance_for_session(&failed[0].id)
            .unwrap()
            .expect("instance row was inserted before the spawn attempt");
        assert!(
            !Path::new(&inst.path).exists(),
            "the worktree must be reclaimed, not leaked as an orphan"
        );
        assert_eq!(inst.status, "released");
        if let Some(branch) = inst.branch.as_deref() {
            assert!(
                !workspace::branch_exists(&repo, branch),
                "the branch created for a session that never ran must go too"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn archive_removes_worktree_and_branch() {
        let (manager, dir) = test_manager();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();

        // Managed-worktree session on an auto branch off the clean HEAD.
        let s = manager.create_session(ws_req(&ws.id)).unwrap();
        let inst = manager.get_instance_for_session(&s.id).unwrap().unwrap();
        let branch = inst.branch.clone().unwrap();
        assert!(Path::new(&inst.path).is_dir());
        assert!(workspace::branch_exists(&repo, &branch));

        manager.stop_session(&s.id, false).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        // Branch is merged (points at HEAD) and worktree is clean → archives
        // without force, taking the worktree and branch with it.
        let archived = manager.archive_session(&s.id, false).unwrap();
        assert_eq!(archived.status, SessionStatus::Archived);
        assert!(!Path::new(&inst.path).exists());
        assert!(!workspace::branch_exists(&repo, &branch));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn archive_guards_unmerged_branch_until_forced() {
        let (manager, dir) = test_manager();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();

        let s = manager.create_session(ws_req(&ws.id)).unwrap();
        let inst = manager.get_instance_for_session(&s.id).unwrap().unwrap();
        let branch = inst.branch.clone().unwrap();
        let wt = Path::new(&inst.path);

        // Add a commit on the session branch so it is no longer merged into HEAD.
        git_in(wt, &["commit", "-q", "--allow-empty", "-m", "work"]);

        manager.stop_session(&s.id, false).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        // Non-force archive refuses (unmerged) with a NeedsForce error, leaving
        // the worktree, branch, and status untouched.
        let err = manager.archive_session(&s.id, false).unwrap_err();
        assert!(err.downcast_ref::<NeedsForce>().is_some());
        assert!(workspace::branch_exists(&repo, &branch));
        assert!(wt.is_dir());
        assert_eq!(
            manager.get_session(&s.id).unwrap().unwrap().status,
            SessionStatus::Stopped
        );

        // Forced archive removes both.
        let archived = manager.archive_session(&s.id, true).unwrap();
        assert_eq!(archived.status, SessionStatus::Archived);
        assert!(!wt.exists());
        assert!(!workspace::branch_exists(&repo, &branch));

        let _ = std::fs::remove_dir_all(dir);
    }

    /// ASM decides whether archive is safe relative to the source checkout's
    /// HEAD. `git branch -d` instead prefers a configured upstream and rejects
    /// deletion when that upstream is stale, even after the session branch has
    /// been merged locally. Archive must honor the safety decision it already
    /// made rather than failing after it has removed the worktree.
    #[tokio::test]
    async fn archive_merged_branch_even_when_its_upstream_is_stale() {
        let (manager, dir) = test_manager();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);
        let base = git_in(&repo, &["rev-parse", "HEAD"]);
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();

        let s = manager.create_session(ws_req(&ws.id)).unwrap();
        let inst = manager.get_instance_for_session(&s.id).unwrap().unwrap();
        let branch = inst.branch.clone().unwrap();
        let wt = Path::new(&inst.path);
        git_in(wt, &["commit", "-q", "--allow-empty", "-m", "work"]);

        manager.stop_session(&s.id, false).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        git_in(&repo, &["merge", "-q", "--ff-only", &branch]);

        // Simulate a published session branch whose remote-tracking ref has not
        // caught up. In this state `git branch -d` refuses the local branch even
        // though it is fully contained in the source checkout's HEAD.
        let remote_ref = format!("refs/remotes/origin/{branch}");
        git_in(&repo, &["update-ref", &remote_ref, base.trim()]);
        git_in(
            &repo,
            &["config", &format!("branch.{branch}.remote"), "origin"],
        );
        git_in(
            &repo,
            &[
                "config",
                &format!("branch.{branch}.merge"),
                &format!("refs/heads/{branch}"),
            ],
        );
        assert!(workspace::branch_is_merged(&repo, &branch));

        let archived = manager.archive_session(&s.id, false).unwrap();
        assert_eq!(archived.status, SessionStatus::Archived);
        assert!(!wt.exists(), "worktree reclaimed");
        assert!(!workspace::branch_exists(&repo, &branch), "branch reclaimed");

        let _ = std::fs::remove_dir_all(dir);
    }

    /// An `indeterminate` session is unattachable but **not** known to be over —
    /// its holder died without a completion record, so the process may still be
    /// running as an orphan in its worktree. Every destructive path must refuse
    /// it, matching `isTerminal` in `client/src/status.ts`, which excludes
    /// `indeterminate`. Before this, a direct API call did both. The way out is
    /// the user's explicit stop — the same call the client makes before
    /// archiving one.
    #[tokio::test]
    async fn indeterminate_is_not_a_licence_to_discard_work() {
        let (manager, dir) = test_manager();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();

        let s = manager.create_session(ws_req(&ws.id)).unwrap();
        let inst = manager.get_instance_for_session(&s.id).unwrap().unwrap();
        let branch = inst.branch.clone().unwrap();
        let wt = Path::new(&inst.path);

        // The holder vanished mid-session: no completion record, no live handle.
        manager.live.lock().remove(&s.id);
        manager
            .db
            .update_status(&s.id, SessionStatus::Indeterminate, None, now_millis())
            .unwrap();

        let err = manager.archive_session(&s.id, false).unwrap_err();
        assert!(
            err.to_string().contains("outcome is unknown"),
            "archive must name why it refuses, got: {err:#}"
        );
        // Not even with force: force answers "discard my work", not "the process
        // is gone".
        assert!(manager.archive_session(&s.id, true).is_err());

        let err = manager.cleanup_instance(&s.id, false).unwrap_err();
        assert!(
            err.to_string().contains("definitively ended"),
            "cleanup must refuse too, got: {err:#}"
        );

        let err = manager.remove_workspace(&ws.id).unwrap_err();
        assert!(
            err.to_string().contains("definitively ended"),
            "unregistering the workspace must refuse too, got: {err:#}"
        );

        // Nothing was touched: the worktree and branch a possibly-live agent is
        // still using are exactly where they were.
        assert!(wt.is_dir(), "worktree must survive");
        assert!(workspace::branch_exists(&repo, &branch), "branch must survive");
        assert_eq!(
            manager.get_session(&s.id).unwrap().unwrap().status,
            SessionStatus::Indeterminate
        );

        // Resolving the outcome — by stopping it, the only transition out of
        // `indeterminate` — unblocks them.
        assert_eq!(
            manager.stop_session(&s.id, false).unwrap().status,
            SessionStatus::Stopped
        );
        assert_eq!(
            manager.archive_session(&s.id, true).unwrap().status,
            SessionStatus::Archived
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    /// Archiving a session that ran on a branch the *user* already had must
    /// reclaim the worktree we made for it and leave the branch standing. This
    /// regressed once: teardown inferred "we own this branch" from the isolation
    /// mode, so a session started on `main` deleted `main` on archive.
    #[tokio::test]
    async fn archive_keeps_a_preexisting_branch_it_only_borrowed() {
        let (manager, dir) = test_manager();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);

        // `main` exists but is not the repo's checked-out branch, so the session
        // gets a managed worktree with `main` checked out inside it (rather than
        // sharing the source checkout).
        git_in(&repo, &["branch", "main"]);
        git_in(&repo, &["checkout", "-q", "-b", "other"]);
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();

        let mut req = ws_req(&ws.id);
        req.branch = Some("main".into());
        req.create_branch = false;
        let s = manager.create_session(req).unwrap();
        let inst = manager.get_instance_for_session(&s.id).unwrap().unwrap();
        assert_eq!(inst.branch.as_deref(), Some("main"));
        assert_eq!(inst.isolation, "worktree");
        assert!(inst.owns_worktree, "we created this worktree");
        assert!(!inst.owns_branch, "`main` was the user's, not ours");

        manager.stop_session(&s.id, false).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        // Archive succeeds and takes the worktree — but `main` survives.
        let archived = manager.archive_session(&s.id, false).unwrap();
        assert_eq!(archived.status, SessionStatus::Archived);
        assert!(!Path::new(&inst.path).exists(), "worktree reclaimed");
        assert!(
            workspace::branch_exists(&repo, "main"),
            "archiving a session must never delete a branch it did not create"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    /// `force` widens what we may *discard*, never what we *own*. Forcing the
    /// archive of a session on a borrowed branch — even one carrying unmerged
    /// commits, which is what the `-D` path would silently drop — still keeps it.
    #[tokio::test]
    async fn forced_archive_still_keeps_a_borrowed_branch() {
        let (manager, dir) = test_manager();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);
        git_in(&repo, &["branch", "release"]);
        git_in(&repo, &["checkout", "-q", "-b", "other"]);
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();

        let mut req = ws_req(&ws.id);
        req.branch = Some("release".into());
        req.create_branch = false;
        let s = manager.create_session(req).unwrap();
        let inst = manager.get_instance_for_session(&s.id).unwrap().unwrap();
        let wt = Path::new(&inst.path);

        // Unmerged commit + uncommitted change: both `force` triggers at once.
        git_in(wt, &["commit", "-q", "--allow-empty", "-m", "shipped"]);
        std::fs::write(wt.join("dirty.txt"), "wip").unwrap();

        manager.stop_session(&s.id, false).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let archived = manager.archive_session(&s.id, true).unwrap();
        assert_eq!(archived.status, SessionStatus::Archived);
        assert!(!wt.exists(), "forced archive reclaims our worktree");
        assert!(
            workspace::branch_exists(&repo, "release"),
            "force discards our work, it must not delete the user's branch"
        );
        // The commit made on `release` is still there.
        let log = git_in(&repo, &["log", "-1", "--format=%s", "release"]);
        assert_eq!(log.trim(), "shipped");

        let _ = std::fs::remove_dir_all(dir);
    }

    /// A session dropped into a worktree the user created themselves owns
    /// nothing: archiving releases the claim and leaves the directory and its
    /// branch untouched.
    #[tokio::test]
    async fn archive_leaves_a_worktree_the_user_made() {
        let (manager, dir) = test_manager();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);

        // The user's own worktree, on their own branch — nothing to do with us.
        let theirs = dir.join("their-worktree");
        git_in(
            &repo,
            &["worktree", "add", "-q", "-b", "release", theirs.to_str().unwrap()],
        );
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();

        let mut req = ws_req(&ws.id);
        req.branch = Some("release".into());
        req.create_branch = false;
        let s = manager.create_session(req).unwrap();
        let inst = manager.get_instance_for_session(&s.id).unwrap().unwrap();
        assert_eq!(inst.isolation, "shared");
        // Where git says it is: the real path, which a temp dir need not be
        // spelled as (Windows runners' `%TEMP%` is under `C:\Users\RUNNER~1`).
        assert_eq!(
            Path::new(&inst.path),
            crate::util::canonicalize(&theirs).unwrap().as_path()
        );
        assert!(!inst.owns_worktree && !inst.owns_branch);

        manager.stop_session(&s.id, false).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        manager.archive_session(&s.id, true).unwrap();
        assert!(theirs.is_dir(), "the user's worktree is not ours to remove");
        assert!(workspace::branch_exists(&repo, "release"));

        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- keystroke echo vs. real work (idle-prompt accuracy) ----

    fn mock_handle() -> Arc<dyn BackendSession> {
        mock_handle_with_screen("")
    }

    fn mock_handle_with_screen(screen: &str) -> Arc<dyn BackendSession> {
        let (tx, _) = broadcast::channel(16);
        let (status_tx, status_rx) = watch::channel(BackendStatus::Running);
        Arc::new(MockSession {
            tx,
            status_tx,
            status_rx,
            seq: AtomicU64::new(0),
            screen: screen.to_string(),
            bracketed_paste: false,
            input_log: None,
        })
    }

    #[test]
    fn typing_at_idle_prompt_stays_idle() {
        // The bug: at an idle prompt, the PTY echoes each keystroke as output,
        // which used to read as the agent "working". A keystroke echo (recent
        // input, no line submitted) must leave the prompt idle — and write
        // nothing (`last_write` untouched).
        let (manager, dir) = test_manager();
        let handle = mock_handle();
        let (mut tail, mut last_write, mut last_attn) =
            (String::new(), 0i64, AttentionState::Idle);
        manager.on_output(
            "sid", &handle, b"l", None, &mut tail, &mut last_write, &mut last_attn,
            &mut false, now_millis(), false,
        );
        assert_eq!(last_attn, AttentionState::Idle);
        assert_eq!(last_write, 0, "echo must not record activity");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn submitting_a_line_from_idle_reads_as_working() {
        // Pressing Enter (input contained CR/LF -> `submitted`) hands off to the
        // agent, so its output is real work, not echo.
        let (manager, dir) = test_manager();
        let handle = mock_handle();
        let (mut tail, mut last_write, mut last_attn) =
            (String::new(), 0i64, AttentionState::Idle);
        manager.on_output(
            "sid", &handle, b"thinking...", None, &mut tail, &mut last_write,
            &mut last_attn, &mut false, now_millis(), true,
        );
        assert_eq!(last_attn, AttentionState::Activity);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn spontaneous_output_after_idle_reads_as_working() {
        // Output with no recent input (e.g. the agent resumed on its own) is
        // outside the echo window, so it must read as working — the echo guard
        // only covers keystrokes the user just typed.
        let (manager, dir) = test_manager();
        let handle = mock_handle();
        let (mut tail, mut last_write, mut last_attn) =
            (String::new(), 0i64, AttentionState::Idle);
        let stale_input = now_millis() - ECHO_WINDOW.as_millis() as i64 - 500;
        manager.on_output(
            "sid", &handle, b"progress 40%", None, &mut tail, &mut last_write,
            &mut last_attn, &mut false, stale_input, false,
        );
        assert_eq!(last_attn, AttentionState::Activity);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn echo_guard_does_not_mask_an_approval_prompt() {
        // If what lands at the idle prompt is itself an approval prompt, that is
        // a *block* — the echo timing must not swallow it.
        let (manager, dir) = test_manager();
        let handle = mock_handle();
        let (mut tail, mut last_write, mut last_attn) =
            (String::new(), 0i64, AttentionState::Idle);
        manager.on_output(
            "sid", &handle, b"Proceed? (y/n)", None, &mut tail, &mut last_write,
            &mut last_attn, &mut false, now_millis(), false,
        );
        assert_eq!(last_attn, AttentionState::ApprovalNeeded);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn shell_output_is_never_classified() {
        // Shells opt out of attention tracking (`tracks_attention` = false): the
        // user drives the terminal themselves, so even output that would read as
        // an approval gate for an agent must stay unclassified. Only the
        // activity timestamp is recorded.
        let (manager, dir) = test_manager();
        let shell = manager.registry.get("shell").unwrap();
        let handle = mock_handle();
        let (mut tail, mut last_write, mut last_attn) =
            (String::new(), 0i64, AttentionState::None);
        manager.on_output(
            "sid", &handle, b"Proceed? (y/n)", Some(&shell), &mut tail, &mut last_write,
            &mut last_attn, &mut false, 0, false,
        );
        assert_eq!(last_attn, AttentionState::None);
        assert!(last_write > 0, "activity must still be recorded");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn claude_screen_prompt_blocks_via_on_output() {
        // End-to-end wiring: the Claude plugin opts into screen-based detection,
        // so `on_output` must classify from the handle's rendered screen (not the
        // raw byte tail). The byte chunk here is a spinner-frame redraw — exactly
        // what the tail sees while the prompt sits above a footer — yet the screen
        // shows the approval menu, so it must read as ApprovalNeeded.
        let (manager, dir) = test_manager();
        let claude = manager.registry.get("claude").unwrap();
        let screen = " Do you want to proceed?\n \u{276f} 1. Yes\n   2. No\n\n Esc to cancel \u{b7} Tab to amend";
        let handle = mock_handle_with_screen(screen);
        let (mut tail, mut last_write, mut last_attn) =
            (String::new(), 0i64, AttentionState::Activity);
        manager.on_output(
            "sid", &handle, b"\x1b[35B\xe2\x97\x8f", Some(&claude), &mut tail,
            &mut last_write, &mut last_attn, &mut false, 0, false,
        );
        assert_eq!(last_attn, AttentionState::ApprovalNeeded);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_turn_complete_bell_reads_as_activity_via_on_output() {
        // The reported bug, end-to-end: Codex rings the terminal bell when a turn
        // finishes. The plugin opts out of the bell heuristic and classifies from
        // the screen, so a finished turn (no approval menu) must read as activity
        // — settling to idle — even though the byte chunk carried a real bell.
        let (manager, dir) = test_manager();
        let codex = manager.registry.get("codex").unwrap();
        let screen = "\u{25cf} Committed as ee1d352 \u{2014} done.\n\u{2500} Worked for 10m 19s \u{2500}\u{2500}\n\u{203a} ";
        let handle = mock_handle_with_screen(screen);
        let (mut tail, mut last_write, mut last_attn) =
            (String::new(), 0i64, AttentionState::Activity);
        manager.on_output(
            "sid", &handle, b"done.\x07", Some(&codex), &mut tail, &mut last_write,
            &mut last_attn, &mut false, 0, false,
        );
        assert_eq!(last_attn, AttentionState::Activity);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_approval_screen_blocks_via_on_output() {
        // The other half: a real Codex approval menu on screen must read as a
        // block, so the session is flagged for the user.
        let (manager, dir) = test_manager();
        let codex = manager.registry.get("codex").unwrap();
        let screen = " Would you like to run the following command?\n \u{203a} 1. Yes, proceed (y)\n   2. No, and tell Codex what to do differently (esc)\n Press enter to confirm or esc to cancel";
        let handle = mock_handle_with_screen(screen);
        let (mut tail, mut last_write, mut last_attn) =
            (String::new(), 0i64, AttentionState::Activity);
        manager.on_output(
            "sid", &handle, b"\x1b[2K", Some(&codex), &mut tail, &mut last_write,
            &mut last_attn, &mut false, 0, false,
        );
        assert_eq!(last_attn, AttentionState::ApprovalNeeded);
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- answering a block clears it (view/answer signal) ----

    /// The Codex approval menu, exactly as captured from a live session.
    const CODEX_APPROVAL_SCREEN: &str = " Would you like to run the following command?\n   $ cargo test --workspace\n \u{203a} 1. Yes, proceed (y)\n   2. No, and tell Codex what to do differently (esc)\n Press enter to confirm or esc to cancel";

    #[test]
    fn answering_a_codex_approval_clears_the_block() {
        // The reported bug, replayed from a real capture (session 83ccfca5): the
        // user pressed Enter on a Codex approval and the badge stayed "blocked"
        // until they clicked to another session and back.
        //
        // Codex answers the keypress in *two* chunks, 2ms apart: first a
        // window-title update alone — which leaves the approval menu fully
        // rendered — and only then the erase that clears it. The view/answer
        // signal used to be spent on the first chunk, whose unchanged screen
        // reclassified straight back to `ApprovalNeeded`, so the erase hit the
        // sticky rule with nothing left to release it.
        let (manager, dir) = test_manager();
        let codex = manager.registry.get("codex").unwrap();
        let (mut tail, mut last_write, mut last_attn) =
            (String::new(), 0i64, AttentionState::ApprovalNeeded);
        // The user pressed Enter: input noted, block pending release.
        let sig = Interaction::default();
        sig.reset.store(true, Ordering::Relaxed);
        sig.last_input_ms.store(now_millis(), Ordering::Relaxed);
        sig.submitted.store(true, Ordering::Relaxed);

        // Chunk 1 — `ESC ] 0 ; ⠧ <title> BEL`: the menu is still on screen.
        let titled = mock_handle_with_screen(CODEX_APPROVAL_SCREEN);
        manager.on_chunk(
            "sid", &titled, b"\x1b]0;\xe2\xa0\xa7 sid\x07", Some(&codex), &mut tail,
            &mut last_write, &mut last_attn, &mut false, &sig,
        );
        assert_eq!(
            last_attn,
            AttentionState::ApprovalNeeded,
            "the prompt is still rendered, so this chunk is still a block"
        );

        // Chunk 2 — `ESC[?2026h ESC[19;1H ESC[J`: the menu is gone, and the
        // signal must still be live to release the sticky block.
        let cleared = mock_handle_with_screen(
            "\u{25e6} Working (3s \u{2022} esc to interrupt)\n\u{203a} Write tests for @filename",
        );
        manager.on_chunk(
            "sid", &cleared, b"\x1b[?2026h\x1b[19;1H\x1b[J", Some(&codex), &mut tail,
            &mut last_write, &mut last_attn, &mut false, &sig,
        );
        assert_eq!(last_attn, AttentionState::Activity);
        assert!(
            !sig.reset.load(Ordering::Relaxed),
            "leaving the blocked state spends the signal"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn redraw_after_the_signal_is_spent_stays_sticky() {
        // The guard on the above: once the block *has* been released, the signal
        // is gone and the sticky rule is back on duty — a later approval must not
        // be demoted by the redraw noise that follows it.
        let (manager, dir) = test_manager();
        let codex = manager.registry.get("codex").unwrap();
        let (mut tail, mut last_write, mut last_attn) =
            (String::new(), 0i64, AttentionState::ApprovalNeeded);
        let sig = Interaction::default(); // no view, no answer

        // A spinner repaint under a live approval menu: still blocked.
        let handle = mock_handle_with_screen(CODEX_APPROVAL_SCREEN);
        manager.on_chunk(
            "sid", &handle, b"\x1b[2K", Some(&codex), &mut tail, &mut last_write,
            &mut last_attn, &mut false, &sig,
        );
        assert_eq!(last_attn, AttentionState::ApprovalNeeded);

        // Codex scrolled the menu off on its own (no answer from the user): the
        // sticky rule holds the block until the user actually deals with it.
        let scrolled = mock_handle_with_screen("\u{203a} Write tests for @filename");
        manager.on_chunk(
            "sid", &scrolled, b"\x1b[2K", Some(&codex), &mut tail, &mut last_write,
            &mut last_attn, &mut false, &sig,
        );
        assert_eq!(last_attn, AttentionState::ApprovalNeeded);
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- stalled-on-error settle (working -> error, not idle) ----

    #[test]
    fn idle_settle_with_stalled_error_screen_reads_as_error() {
        // The reported bug: the API died mid-turn, Claude printed "API Error: …"
        // and froze — no bell, no prompt — and the silence timer settled the
        // session to a calm "idle". The settle must consult the plugin's screen
        // check and land on Error instead.
        let (manager, dir) = test_manager();
        let claude = manager.registry.get("claude").unwrap();
        let screen = "\
\u{25cf} API Error: Server error mid-response. The response above may be incomplete.\n\
\n\
✻ Worked for 32m 22s\n\
\n\
────────────────────\n\
\u{276f} \n\
────────────────────\n\
  ⏵⏵ bypass permissions on · ← for agents";
        let handle = mock_handle_with_screen(screen);
        let sig = Interaction::default();
        let mut last_attn = AttentionState::Activity;
        manager.on_idle("sid", &handle, Some(&claude), &mut last_attn, &sig);
        assert_eq!(last_attn, AttentionState::Error);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn idle_settle_with_clean_screen_reads_as_idle() {
        let (manager, dir) = test_manager();
        let claude = manager.registry.get("claude").unwrap();
        let screen = "\
\u{25cf} Done. All tests pass.\n\
\n\
✻ Worked for 3s\n\
\n\
────────────────────\n\
\u{276f} \n\
────────────────────\n\
  ? for shortcuts";
        let handle = mock_handle_with_screen(screen);
        let sig = Interaction::default();
        let mut last_attn = AttentionState::Activity;
        manager.on_idle("sid", &handle, Some(&claude), &mut last_attn, &sig);
        assert_eq!(last_attn, AttentionState::Idle);
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- still-working settle (stays working, does not go idle) ----

    #[test]
    fn codex_idle_settle_waiting_on_sub_agent_stays_working() {
        // The reported bug, end-to-end: Codex is blocked in `wait_agent` — nothing
        // to do itself, so the PTY goes quiet and the silence timer fires — but the
        // turn is still in flight. The settle must read the screen and hold the
        // session at Activity instead of calling it idle.
        let (manager, dir) = test_manager();
        let codex = manager.registry.get("codex").unwrap();
        let screen = "\
\u{2022} Waiting for agents\n\
\u{25e6} Working (49s \u{2022} esc to interrupt) \u{b7} 1 background terminal running \u{b7} /ps to view\n\
\u{203a} Run /review on my current changes";
        let handle = mock_handle_with_screen(screen);
        let sig = Interaction::default();
        let mut last_attn = AttentionState::Activity;
        manager.on_idle("sid", &handle, Some(&codex), &mut last_attn, &sig);
        assert_eq!(last_attn, AttentionState::Activity);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_idle_settle_with_background_terminal_stays_working() {
        // The other half: the turn ended, but the background terminal it started
        // is still running — quiet, yet not done, so it must not settle to idle.
        let (manager, dir) = test_manager();
        let codex = manager.registry.get("codex").unwrap();
        let screen = "\
\u{2022} Started it.\n\
\u{2500} Worked for 5m 50s \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
  1 background terminal running \u{b7} /ps to view \u{b7} /stop to close\n\
\u{203a} Run /review on my current changes";
        let handle = mock_handle_with_screen(screen);
        let sig = Interaction::default();
        let mut last_attn = AttentionState::Activity;
        manager.on_idle("sid", &handle, Some(&codex), &mut last_attn, &sig);
        assert_eq!(last_attn, AttentionState::Activity);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_idle_settle_after_finished_turn_reads_as_idle() {
        // The guard on the two above: with nothing in flight and nothing left
        // running, a finished Codex turn must still settle to idle — otherwise the
        // session would never hand back to the user.
        let (manager, dir) = test_manager();
        let codex = manager.registry.get("codex").unwrap();
        let screen = "\
\u{2022} Ran sleep 25\n\
\u{2022} Command completed successfully.\n\
\u{203a} Run /review on my current changes\n\
  gpt-5.6-sol xhigh \u{b7} ~/dev/agent-workspace";
        let handle = mock_handle_with_screen(screen);
        let sig = Interaction::default();
        let mut last_attn = AttentionState::Activity;
        manager.on_idle("sid", &handle, Some(&codex), &mut last_attn, &sig);
        assert_eq!(last_attn, AttentionState::Idle);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn background_noise_does_not_clear_error() {
        // The captured stall had "1 shell still running": a background
        // command's later output under a dead turn must not demote the error
        // back to "working" — it is sticky until the user views or types.
        let (manager, dir) = test_manager();
        let handle = mock_handle();
        let (mut tail, mut last_write, mut last_attn) =
            (String::new(), 0i64, AttentionState::Error);
        manager.on_output(
            "sid", &handle, b"bg command output", None, &mut tail, &mut last_write,
            &mut last_attn, &mut false, 0, false,
        );
        assert_eq!(last_attn, AttentionState::Error);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn existing_branch_shares_worktree() {
        let (manager, dir) = test_manager();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();

        // First session gets its own managed worktree on an auto branch.
        let a = manager.create_session(ws_req(&ws.id)).unwrap();
        let inst_a = manager.get_instance_for_session(&a.id).unwrap().unwrap();
        let branch = inst_a.branch.clone().unwrap();
        assert_eq!(inst_a.isolation, "worktree");

        // Second session pointed at that branch shares the first's worktree
        // instead of failing with git's "already checked out".
        let mut req = ws_req(&ws.id);
        req.branch = Some(branch.clone());
        req.create_branch = false;
        let b = manager.create_session(req).unwrap();
        let inst_b = manager.get_instance_for_session(&b.id).unwrap().unwrap();

        assert_eq!(inst_b.isolation, "shared");
        assert_eq!(inst_b.path, inst_a.path, "sharer runs in the owner's worktree");
        assert_eq!(inst_b.branch.as_deref(), Some(branch.as_str()));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn shared_worktree_survives_until_last_session_leaves() {
        let (manager, dir) = test_manager();
        assert_shared_worktree_survives_until_last_session_leaves(&manager, &dir).await;
    }

    /// Git reports worktree paths resolved, so a worktree root reached through
    /// a symlink (as through an 8.3 short name on Windows) is not how git spells
    /// the worktrees under it. The owner and its sharer must still record one
    /// path, or archiving the owner reclaims the worktree out from under the
    /// sharer.
    #[cfg(unix)]
    #[tokio::test]
    async fn shared_worktree_survives_under_a_symlinked_worktree_root() {
        let dir = std::env::temp_dir().join(format!("asm-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let manager = Arc::new(SessionManager::new(
            Db::open(&dir.join("test.sqlite3")).unwrap(),
            Arc::new(PluginRegistry::with_builtins()),
            Arc::new(MockBackend::default()),
            dir.join("link").join("worktrees"),
        ));
        assert_shared_worktree_survives_until_last_session_leaves(&manager, &dir).await;
    }

    async fn assert_shared_worktree_survives_until_last_session_leaves(
        manager: &Arc<SessionManager>,
        dir: &Path,
    ) {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);
        let ws = manager
            .register_workspace("repo".into(), repo.to_string_lossy().into_owned())
            .unwrap();

        let a = manager.create_session(ws_req(&ws.id)).unwrap();
        let inst_a = manager.get_instance_for_session(&a.id).unwrap().unwrap();
        let branch = inst_a.branch.clone().unwrap();
        let wt = inst_a.path.clone();

        let mut req = ws_req(&ws.id);
        req.branch = Some(branch.clone());
        let b = manager.create_session(req).unwrap();
        assert_eq!(
            manager.get_instance_for_session(&b.id).unwrap().unwrap().path,
            wt
        );

        // Archive the owner first while the sharer is still active: the shared
        // worktree and branch must survive — the sharer is still using them.
        manager.stop_session(&a.id, false).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        manager.archive_session(&a.id, false).unwrap();
        assert!(Path::new(&wt).is_dir(), "worktree kept while a sharer lives");
        assert!(
            workspace::branch_exists(&repo, &branch),
            "branch kept while a sharer lives"
        );

        // The last session out reclaims both.
        manager.stop_session(&b.id, false).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        manager.archive_session(&b.id, false).unwrap();
        assert!(!Path::new(&wt).exists(), "last session removes the worktree");
        assert!(
            !workspace::branch_exists(&repo, &branch),
            "last session deletes the branch"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- Relaunch after a host restart (resume.rs) --------------------------

    /// The boot every reboot test runs "after".
    fn rebooted() -> BootInfo {
        BootInfo {
            id: Some("boot-after".into()),
            started_at_ms: Some(now_millis() - 3_600_000),
        }
    }

    /// A holder backend that has just come up empty — what a reboot leaves.
    fn fresh_holder() -> Arc<MockBackend> {
        Arc::new(MockBackend {
            keep_on_shutdown: true,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn a_session_lost_to_a_reboot_comes_back_in_place() {
        let backend = fresh_holder();
        let (manager, dir) = test_manager_booted(backend.clone(), rebooted());
        insert_running(&manager.db, "s-shell");
        manager.db.set_boot_id("s-shell", "boot-before").unwrap();

        manager.startup_reconcile().unwrap();

        // Same id, live again, and nothing left of the indeterminate advisory.
        let s = manager.get_session("s-shell").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Running);
        assert_eq!(s.attention_state, AttentionState::None);
        assert!(manager.live_handle("s-shell").is_some());

        let calls = backend.respawns.lock();
        assert_eq!(calls.len(), 1);
        let (spec, banner) = &calls[0];
        assert_eq!(spec.session_id, "s-shell");
        assert_eq!(spec.cwd, s.working_directory);
        assert!(String::from_utf8_lossy(banner).contains("host restarted"));

        // Restamped: the next restart in this boot adopts it, never relaunches it.
        assert_eq!(
            manager.db.get_boot_id("s-shell").unwrap().as_deref(),
            Some("boot-after")
        );
        // The row records the line that is running now.
        assert_eq!(s.command, spec.command);
        assert_eq!(s.args, spec.args);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The holder died but the host did not: its children may still be running
    /// in the worktree, so a relaunch could put two agents in one directory.
    #[tokio::test]
    async fn a_holder_lost_in_the_same_boot_is_not_relaunched() {
        let backend = fresh_holder();
        let (manager, dir) = test_manager_booted(backend.clone(), rebooted());
        insert_running(&manager.db, "s-same-boot");
        manager.db.set_boot_id("s-same-boot", "boot-after").unwrap();
        // Unstamped and created after the boot: no proof either.
        insert_running(&manager.db, "s-legacy-new");

        manager.startup_reconcile().unwrap();

        for id in ["s-same-boot", "s-legacy-new"] {
            let s = manager.get_session(id).unwrap().unwrap();
            assert_eq!(s.status, SessionStatus::Indeterminate, "{id}");
        }
        assert!(backend.respawns.lock().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Rows from before `boot_id` existed were spawned exactly once, at
    /// `created_at`: created before this boot means gone. This is also how the
    /// sessions already `indeterminate` when the daemon is upgraded come back.
    #[tokio::test]
    async fn an_unstamped_session_from_before_the_boot_is_relaunched() {
        let backend = fresh_holder();
        let (manager, dir) = test_manager_booted(backend.clone(), rebooted());
        insert_with(&manager.db, "s-legacy", "shell", |s| {
            s.status = SessionStatus::Indeterminate;
            s.created_at = 1000;
        });

        manager.startup_reconcile().unwrap();

        let s = manager.get_session("s-legacy").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Running);
        assert_eq!(backend.respawns.lock().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A custom command acts the moment it starts, so it is never re-run
    /// unattended — it stays indeterminate and says why.
    #[tokio::test]
    async fn a_custom_command_is_never_rerun_after_a_reboot() {
        let backend = fresh_holder();
        let (manager, dir) = test_manager_booted(backend.clone(), rebooted());
        insert_running_agent(&manager.db, "s-custom", "custom_command");
        manager.db.set_boot_id("s-custom", "boot-before").unwrap();

        manager.startup_reconcile().unwrap();

        let s = manager.get_session("s-custom").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Indeterminate);
        assert!(
            s.attention_reason
                .as_deref()
                .is_some_and(|r| r.contains("never re-run unattended")),
            "{:?}",
            s.attention_reason
        );
        assert!(backend.respawns.lock().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Most reasons a relaunch fails pass (the binary isn't on PATH yet, the
    /// holder is full), so the row is left exactly as it was and the next start
    /// tries again.
    #[tokio::test]
    async fn a_failed_relaunch_is_retried_on_the_next_start() {
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            respawn_fails: true,
            ..Default::default()
        });
        let (manager, dir) = test_manager_booted(backend.clone(), rebooted());
        insert_running_agent(&manager.db, "s-flaky", "shell");
        manager.db.set_boot_id("s-flaky", "boot-before").unwrap();
        let before = manager.get_session("s-flaky").unwrap().unwrap();

        manager.startup_reconcile().unwrap();
        manager.startup_reconcile().unwrap();

        let s = manager.get_session("s-flaky").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Indeterminate);
        assert_eq!(s.args, before.args, "the old launch line is kept");
        assert_eq!(
            manager.db.get_boot_id("s-flaky").unwrap().as_deref(),
            Some("boot-before"),
            "still provably lost, so still a candidate"
        );
        assert_eq!(backend.respawns.lock().len(), 2, "tried on both starts");
        assert!(manager.live_handle("s-flaky").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_session_whose_directory_is_gone_is_not_relaunched() {
        let backend = fresh_holder();
        let (manager, dir) = test_manager_booted(backend.clone(), rebooted());
        insert_with(&manager.db, "s-gone", "claude", |s| {
            s.working_directory = "/nonexistent/asm-test".into();
        });
        manager.db.set_boot_id("s-gone", "boot-before").unwrap();

        manager.startup_reconcile().unwrap();

        let s = manager.get_session("s-gone").unwrap().unwrap();
        assert_eq!(s.status, SessionStatus::Indeterminate);
        assert!(s
            .attention_reason
            .as_deref()
            .is_some_and(|r| r.contains("working directory")));
        assert!(backend.respawns.lock().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn manual_recovery_checks_each_confirmed_id_and_is_safe_to_retry() {
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            holder: vec![holder_entry("held", true, 0, 0)],
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend.clone());
        for id in ["held", "lost", "unselected", "stopped", "custom"] {
            let plugin = if id == "custom" { "custom_command" } else { "shell" };
            insert_with(&manager.db, id, plugin, |s| s.status = SessionStatus::Indeterminate);
        }
        manager.stop_session("stopped", false).unwrap();
        let ids = ["custom", "held", "stopped", "lost", "lost", "unknown"].map(String::from);
        let report = manager.resume_indeterminate(ids.to_vec()).unwrap();
        assert_eq!(report.resumed, ["lost"]);
        assert_eq!(report.failed.len(), 4);
        assert!(report.failed["held"].contains("holder"));
        assert!(report.failed["custom"].contains("never re-run"));
        assert!(manager.live_handle("lost").is_some());
        assert_eq!(manager.db.indeterminate_session_ids().unwrap().len(), 3);
        assert!(manager.resume_indeterminate(ids.to_vec()).unwrap().resumed.is_empty());
        let calls = backend.respawns.lock();
        assert_eq!(calls.len(), 1);
        assert!(String::from_utf8_lossy(&calls[0].1).contains("manual recovery"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn manual_recovery_requires_a_successful_holder_check() {
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            holder_list_fails: true,
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend.clone());
        insert_with(&manager.db, "lost", "shell", |s| s.status = SessionStatus::Indeterminate);
        assert!(manager.resume_indeterminate(vec!["lost".into()]).is_err());
        assert!(backend.respawns.lock().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An agent with a recorded conversation is relaunched onto it — natively,
    /// not forked, and with the flags it was started with.
    #[tokio::test]
    async fn an_agent_resumes_its_own_conversation_with_its_flags() {
        if crate::plugins::builtin::ClaudePlugin.detect_binary().is_none() {
            return; // building the launch line needs the binary
        }
        let backend = fresh_holder();
        let (manager, dir) = test_manager_booted(backend.clone(), rebooted());
        insert_with(&manager.db, "s-claude", "claude", |s| {
            s.args = ["--dangerously-skip-permissions", "--model", "opus"]
                .map(String::from)
                .to_vec();
            s.agent_session_id = Some("conv-1".into());
        });
        manager.db.set_boot_id("s-claude", "boot-before").unwrap();

        manager.startup_reconcile().unwrap();

        let calls = backend.respawns.lock();
        let (spec, banner) = &calls[0];
        let resume = spec.args.iter().position(|a| a == "--resume").unwrap();
        assert_eq!(spec.args[resume + 1], "conv-1");
        assert!(spec.args.iter().any(|a| a == "--dangerously-skip-permissions"));
        assert!(spec.args.windows(2).any(|w| w == ["--model", "opus"]));
        assert!(!spec.args.iter().any(|a| a == "--fork-session"));
        assert!(String::from_utf8_lossy(banner).contains("resumed the Claude Code conversation"));
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- the workspace forum ----

    /// `claude`, without needing Claude Code installed: what the forum note
    /// keys on is the plugin id.
    struct FakeClaude;

    impl crate::plugins::AgentPlugin for FakeClaude {
        fn id(&self) -> &'static str {
            "claude"
        }
        fn display_name(&self) -> &'static str {
            "Fake Claude"
        }
        fn supported_platforms(&self) -> &'static [&'static str] {
            &["linux", "macos", "windows"]
        }
        fn detect_binary(&self) -> Option<String> {
            Some("fake-claude".into())
        }
        fn build_launch(&self, _ctx: &AgentContext) -> Result<crate::plugins::LaunchSpec> {
            Ok(crate::plugins::LaunchSpec {
                command: "fake-claude".into(),
                args: vec![],
                env: vec![],
                requires_approval: false,
            })
        }
    }

    fn env_of<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// The forum note a session was launched with, if any. Claude's is in the
    /// file its launch line names; the other agents carry it in their argv.
    fn forum_note_of(s: &Session) -> Option<String> {
        let note = match s.args.iter().position(|a| a == "--append-system-prompt-file") {
            Some(at) => std::fs::read_to_string(&s.args[at + 1]).unwrap(),
            None => s.args.iter().find(|a| a.contains("Workspace forum"))?.clone(),
        };
        note.contains("Workspace forum").then_some(note)
    }

    fn forum_workspace(manager: &SessionManager, dir: &Path) -> PathBuf {
        let root = dir.join("shared");
        std::fs::create_dir_all(&root).unwrap();
        manager
            .db
            .insert_workspace(&crate::domain::Workspace {
                id: "ws1".into(),
                name: "shared".into(),
                root_path: root.to_string_lossy().into_owned(),
                is_git: false,
                created_at: 1,
            })
            .unwrap();
        manager.set_agent_api(AgentApi {
            url: "http://127.0.0.1:4600".into(),
            cli: PathBuf::from("/opt/asm dir/asm-daemon"),
        });
        root
    }

    #[tokio::test]
    async fn a_workspace_session_is_given_its_forum() {
        let backend = Arc::new(MockBackend::default());
        let dir = std::env::temp_dir().join(format!("asm-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let manager = Arc::new(SessionManager::new(
            Db::open(&dir.join("test.sqlite3")).unwrap(),
            Arc::new(PluginRegistry::with_agents(vec![Arc::new(FakeClaude)])),
            backend.clone(),
            dir.join("worktrees"),
        ));
        let root = forum_workspace(&manager, &dir);
        let root_str = root.to_string_lossy().into_owned();

        let s = manager
            .create_session(CreateSessionRequest {
                agent_plugin_id: "claude".into(),
                cwd: root_str.clone(),
                workspace_id: Some("ws1".into()),
                ..shell_req()
            })
            .unwrap();

        // The process gets the CLI's environment…
        let spec = backend.creates.lock().last().cloned().unwrap();
        let token = manager.db.agent_token(&s.id, 0).unwrap();
        assert_eq!(env_of(&spec.env, ENV_SESSION_ID), Some(s.id.as_str()));
        assert_eq!(env_of(&spec.env, ENV_DAEMON_URL), Some("http://127.0.0.1:4600"));
        assert_eq!(env_of(&spec.env, ENV_AGENT_TOKEN), Some(token.as_str()));
        // …the stored launch line, which the API serves, never holds the token…
        assert!(!format!("{:?}", s.env).contains(&token));
        assert!(!s.args.iter().any(|a| a.contains(&token)));
        // …and the agent is told how to use it, with a command it can paste.
        let note = forum_note_of(&s).unwrap();
        assert!(note.contains("ASM workspace \"shared\""));
        assert!(note.contains("`\"/opt/asm dir/asm-daemon\" forum unread`"), "{note}");

        // A session outside any workspace has no forum. It still gets a token,
        // which the job queue takes.
        let loose = manager
            .create_session(CreateSessionRequest {
                agent_plugin_id: "claude".into(),
                cwd: root_str,
                ..shell_req()
            })
            .unwrap();
        let spec = backend.creates.lock().last().cloned().unwrap();
        assert!(env_of(&spec.env, ENV_AGENT_TOKEN).is_some());
        assert_eq!(forum_note_of(&loose), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_relaunched_session_keeps_its_forum_token() {
        let backend = fresh_holder();
        let (manager, dir) = test_manager_booted(backend.clone(), rebooted());
        let root = forum_workspace(&manager, &dir);
        insert_with(&manager.db, "s-ws", "shell", |s| {
            s.workspace_id = Some("ws1".into());
            s.working_directory = root.to_string_lossy().into_owned();
        });
        manager.db.set_boot_id("s-ws", "boot-before").unwrap();
        let token = manager.db.agent_token("s-ws", 0).unwrap();

        manager.startup_reconcile().unwrap();

        let calls = backend.respawns.lock();
        assert_eq!(calls.len(), 1);
        let (spec, _) = &calls[0];
        assert_eq!(env_of(&spec.env, ENV_AGENT_TOKEN), Some(token.as_str()), "the same token");
        assert_eq!(env_of(&spec.env, ENV_SESSION_ID), Some("s-ws"));
        let s = manager.get_session("s-ws").unwrap().unwrap();
        assert!(!format!("{:?}", s.env).contains(&token), "not written back to the row");
        drop(calls);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A session the holder kept from before the forum has no token in its
    /// environment. A process inside it gets the session's token by asking,
    /// and only for the session it really runs in.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_process_in_a_session_without_a_token_claims_its_own() {
        // This test's parent stands in for an old session's root process, so
        // the test runs "inside" it. A child of the test is the root of a
        // session outside any workspace.
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let backend = Arc::new(MockBackend {
            keep_on_shutdown: true,
            holder: vec![
                HolderEntry {
                    pid: std::os::unix::process::parent_id(),
                    ..holder_entry("s-old", true, 0, 0)
                },
                HolderEntry {
                    pid: child.id(),
                    ..holder_entry("s-loose", true, 0, 0)
                },
            ],
            adopt_ok: true,
            ..Default::default()
        });
        let (manager, dir) = test_manager_with(backend);
        let root = forum_workspace(&manager, &dir);
        insert_with(&manager.db, "s-old", "claude", |s| {
            s.workspace_id = Some("ws1".into());
            s.working_directory = root.to_string_lossy().into_owned();
        });
        insert_running(&manager.db, "s-loose");
        manager.startup_reconcile().unwrap();
        assert!(manager.live_handle("s-old").is_some(), "adopted");

        let claim = manager.claim_agent_access(std::process::id()).unwrap();
        assert_eq!(claim.session_id, "s-old");
        assert_eq!(
            claim.token,
            manager.db.agent_token("s-old", 0).unwrap(),
            "minted on the first claim, and kept"
        );
        let loose = manager.claim_agent_access(child.id()).unwrap();
        assert_eq!(loose.session_id, "s-loose", "a session needs no workspace to run jobs");
        assert!(matches!(manager.claim_agent_access(1), Err(ClaimError::NoSession)));

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cli_path_is_quoted_only_when_a_shell_would_mangle_it() {
        assert_eq!(shell_word("/home/u/.local/bin/asm-daemon"), "/home/u/.local/bin/asm-daemon");
        assert_eq!(shell_word("/opt/my apps/asm-daemon"), "\"/opt/my apps/asm-daemon\"");
        assert_eq!(
            shell_word(r"C:\Users\me\asm-daemon.exe"),
            r#""C:\Users\me\asm-daemon.exe""#
        );
        assert_eq!(shell_word("/x/a\"b"), "\"/x/a\\\"b\"");
    }


    // ---- copilots ----

    /// `codex`, without needing Codex installed: a second agent to pair with.
    struct FakeCodex;

    impl crate::plugins::AgentPlugin for FakeCodex {
        fn id(&self) -> &'static str {
            "codex"
        }
        fn display_name(&self) -> &'static str {
            "Fake Codex"
        }
        fn supported_platforms(&self) -> &'static [&'static str] {
            &["linux", "macos", "windows"]
        }
        fn detect_binary(&self) -> Option<String> {
            Some("fake-codex".into())
        }
        fn options(&self) -> Vec<crate::plugins::AgentOption> {
            vec![crate::plugins::AgentOption {
                key: "bypass_approvals".into(),
                label: "Bypass approvals & sandbox".into(),
                description: String::new(),
                danger: true,
                default: false,
            }]
        }
        fn option_args(&self, key: &str) -> Vec<String> {
            match key {
                "bypass_approvals" => vec!["--dangerously-bypass-approvals-and-sandbox".into()],
                _ => Vec::new(),
            }
        }
        fn build_launch(&self, ctx: &AgentContext) -> Result<crate::plugins::LaunchSpec> {
            Ok(crate::plugins::LaunchSpec {
                command: "fake-codex".into(),
                args: ctx
                    .options
                    .iter()
                    .filter(|(_, on)| *on)
                    .flat_map(|(key, _)| self.option_args(key))
                    .collect(),
                env: vec![],
                requires_approval: false,
            })
        }
    }

    /// A manager whose registry has a shell, Claude and Codex, with the forum's
    /// workspace registered.
    fn pair_manager() -> (Arc<SessionManager>, Arc<MockBackend>, PathBuf, String) {
        pair_manager_with(MockBackend::default())
    }

    fn pair_manager_with(backend: MockBackend) -> (Arc<SessionManager>, Arc<MockBackend>, PathBuf, String) {
        let backend = Arc::new(backend);
        let dir = std::env::temp_dir().join(format!("asm-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let shell = PluginRegistry::with_builtins().get("shell").unwrap();
        let manager = Arc::new(SessionManager::new(
            Db::open(&dir.join("test.sqlite3")).unwrap(),
            Arc::new(PluginRegistry::with_agents(vec![
                shell,
                Arc::new(FakeClaude),
                Arc::new(FakeCodex),
            ])),
            backend.clone(),
            dir.join("worktrees"),
        ));
        let root = forum_workspace(&manager, &dir).to_string_lossy().into_owned();
        (manager, backend, dir, root)
    }

    fn with_copilot(root: &str, agent: &str) -> CreateSessionRequest {
        CreateSessionRequest {
            agent_plugin_id: "claude".into(),
            cwd: root.into(),
            workspace_id: Some("ws1".into()),
            copilot: Some(CopilotSpec {
                agent_plugin_id: agent.into(),
                model: None,
                options: Vec::new(),
            }),
            ..shell_req()
        }
    }

    /// Start a Claude session with a Codex copilot; returns (main, copilot).
    fn start_pair(manager: &Arc<SessionManager>, root: &str) -> (Session, Session) {
        let main = manager.create_session(with_copilot(root, "codex")).unwrap();
        let pair = manager.db.copilots_of(&main.id).unwrap().pop().unwrap();
        let copilot = manager.get_session(&pair.copilot_id).unwrap().expect("launched at once");
        (main, copilot)
    }

    fn typed_into(backend: &MockBackend, id: &str) -> Vec<String> {
        backend
            .inputs
            .lock()
            .iter()
            .filter(|(to, _)| to == id)
            .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
            .collect()
    }

    fn set_sig(manager: &SessionManager, id: &str, idle: bool, working: bool) {
        let sigs = manager.interactions.lock();
        let sig = sigs.get(id).expect("a live session has a signal");
        sig.idle.store(idle, Ordering::Relaxed);
        sig.working.store(working, Ordering::Relaxed);
    }

    /// An agent session in the forum workspace, idle at its prompt.
    fn forum_agent(manager: &Arc<SessionManager>, root: &str, agent: &str) -> Session {
        let s = manager
            .create_session(CreateSessionRequest {
                agent_plugin_id: agent.into(),
                cwd: root.into(),
                workspace_id: Some("ws1".into()),
                ..shell_req()
            })
            .unwrap();
        set_sig(manager, &s.id, true, false);
        s
    }

    /// Who `s` posts as: a copilot signs as one.
    fn author(manager: &SessionManager, s: &Session) -> crate::forum::Author {
        if manager.db.copilot_seat(&s.id).unwrap().is_some() {
            crate::forum::Author::copilot(&s.id, &s.agent_plugin_id)
        } else {
            crate::forum::Author::session(&s.id, &s.agent_plugin_id)
        }
    }

    /// A topic opened by `by`, or by the user, the way the routes write it.
    fn post(manager: &SessionManager, by: Option<&Session>, title: &str, body: &str) -> i64 {
        let Some(by) = by else {
            let (thread, _) = manager
                .db
                .forum_create_thread("ws1", &crate::forum::Author::user(), "question", title, body, now_millis())
                .unwrap();
            return thread.id;
        };
        let author = author(manager, by);
        let (thread, _, _) = manager
            .forum_agent_post(&by.id, |db| {
                db.forum_create_thread("ws1", &author, "question", title, body, now_millis())
                    .map(Some)
            })
            .unwrap()
            .unwrap();
        thread.id
    }

    /// `by` replies in `thread` as its CLI would. Whether its tags prompt no one.
    fn reply(manager: &SessionManager, by: &Session, thread: i64, body: &str) -> bool {
        let author = author(manager, by);
        let (_, _, quiet) = manager
            .forum_agent_post(&by.id, |db| {
                db.forum_reply("ws1", thread, &author, "answer", body, now_millis())
            })
            .unwrap()
            .unwrap();
        quiet
    }

    fn set_blocked(manager: &SessionManager, id: &str, blocked: bool) {
        manager.interactions.lock()[id].blocked.store(blocked, Ordering::Relaxed);
    }

    /// What was prompted into `id`: each line typed, without the Enter after it.
    fn prompts(backend: &MockBackend, id: &str) -> Vec<String> {
        let typed = typed_into(backend, id);
        assert!(typed.iter().skip(1).step_by(2).all(|t| t == "\r"), "{typed:?}");
        typed.into_iter().step_by(2).collect()
    }

    #[tokio::test]
    async fn the_users_post_prompts_every_idle_agent_in_its_workspace() {
        let (manager, backend, dir, root) = pair_manager();
        let a = forum_agent(&manager, &root, "claude");
        let b = forum_agent(&manager, &root, "codex");
        let shell = forum_agent(&manager, &root, "shell");
        let loose = manager
            .create_session(CreateSessionRequest {
                agent_plugin_id: "claude".into(),
                cwd: root.clone(),
                ..shell_req()
            })
            .unwrap();
        set_sig(&manager, &loose.id, true, false);
        // Posts from before the first look prompt no one: a restarted daemon
        // doesn't replay the forum.
        post(&manager, None, "Old news", "From before.");
        let t0 = now_millis() + 60_000;
        manager.forum_tick(t0);
        assert!(backend.inputs.lock().is_empty());

        let topic = post(&manager, None, "Training strategy", "What could we be overlooking?");
        set_sig(&manager, &b.id, false, true);
        manager.forum_tick(t0 + 5_000);
        let got = prompts(&backend, &a.id);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(
            got[0].starts_with(&format!(
                "[ASM] Forum of workspace \"shared\": the user posted in #{topic} \"Training strategy\""
            )),
            "{}",
            got[0]
        );
        assert!(got[0].contains("`\"/opt/asm dir/asm-daemon\" forum unread`"), "{}", got[0]);
        assert!(prompts(&backend, &b.id).is_empty(), "busy: it waits");
        assert!(typed_into(&backend, &shell.id).is_empty(), "a shell takes no prompts");
        assert!(typed_into(&backend, &loose.id).is_empty(), "outside the workspace");

        set_sig(&manager, &b.id, true, false);
        manager.forum_tick(t0 + 10_000);
        assert_eq!(prompts(&backend, &b.id).len(), 1, "free: its turn");
        manager.forum_tick(t0 + 15_000);
        assert_eq!(prompts(&backend, &a.id).len() + prompts(&backend, &b.id).len(), 2, "once each");

        // A post by the user that tags a session is for that session only.
        post(&manager, None, "Just you", &format!("{} can you check this?", crate::forum::tag(&b.id)));
        manager.forum_tick(t0 + 60_000);
        assert_eq!(prompts(&backend, &a.id).len(), 1);
        assert_eq!(prompts(&backend, &b.id).len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_prompt_goes_in_as_a_paste_when_the_app_asks_for_pastes() {
        let (manager, backend, dir, root) = pair_manager_with(MockBackend {
            bracketed_paste: true,
            ..Default::default()
        });
        let a = forum_agent(&manager, &root, "codex");
        let t0 = now_millis() + 60_000;
        manager.forum_tick(t0);
        let topic = post(&manager, None, "Training strategy", "What could we be overlooking?");
        manager.forum_tick(t0 + 5_000);
        let typed = typed_into(&backend, &a.id);
        assert_eq!(typed.len(), 2, "{typed:?}");
        assert!(
            typed[0].starts_with(&format!(
                "\x1b[200~[ASM] Forum of workspace \"shared\": the user posted in #{topic}"
            )),
            "{typed:?}"
        );
        assert!(typed[0].ends_with("\x1b[201~"), "{typed:?}");
        assert_eq!(typed[1], "\r", "Enter on its own, after the paste");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pasted_prompt_cannot_end_its_paste_early() {
        assert_eq!(prompt_input("hi", false), b"hi");
        assert_eq!(prompt_input("a\x1b[201~\rb", true), b"\x1b[200~a[201~\rb\x1b[201~");
    }

    #[tokio::test]
    async fn an_agents_post_prompts_only_the_sessions_it_tags_within_an_allowance() {
        let (manager, backend, dir, root) = pair_manager();
        let a = forum_agent(&manager, &root, "claude");
        let b = forum_agent(&manager, &root, "claude");
        let c = forum_agent(&manager, &root, "codex");
        let t0 = now_millis() + 60_000;
        manager.forum_tick(t0);
        let tags = |ids: &[&Session]| {
            ids.iter().map(|s| crate::forum::tag(&s.id)).collect::<Vec<_>>().join(" ")
        };

        // A tags B, and itself; C isn't tagged.
        let topic = post(&manager, Some(&a), "Schema change", &format!("{} does this break you?", tags(&[&b, &a])));
        manager.forum_tick(t0 + 1_000);
        let got = prompts(&backend, &b.id);
        assert_eq!(got.len(), 1);
        assert!(got[0].contains(&format!("claude ({}) tagged you in #{topic}", &a.id[..8])), "{}", got[0]);
        assert!(typed_into(&backend, &a.id).is_empty() && typed_into(&backend, &c.id).is_empty());

        // Tagged again a minute later: it waits out the gap between agents' prompts.
        post(&manager, Some(&a), "Another", &tags(&[&b]));
        manager.forum_tick(t0 + 61_000);
        assert_eq!(prompts(&backend, &b.id).len(), 1, "too soon");
        let gap = crate::forum::AGENT_PROMPT_GAP.as_millis() as i64;
        manager.forum_tick(t0 + 1_000 + gap);
        assert_eq!(prompts(&backend, &b.id).len(), 2, "after the gap");

        // What it reads on its own isn't prompted.
        post(&manager, Some(&c), "Read already", &tags(&[&b]));
        manager.forum_tick(t0 + 2_000 + gap);
        manager.db.forum_take_unread("ws1", &b.id, 40).unwrap();
        manager.forum_tick(t0 + 1_000 + 2 * gap);
        assert_eq!(prompts(&backend, &b.id).len(), 2, "it read the post itself");

        // An hour holds a few such prompts, then they wait…
        let mut now = t0 + 1_000 + 2 * gap;
        for n in 0..crate::forum::AGENT_PROMPTS_PER_HOUR {
            post(&manager, Some(&c), &format!("Ping {n}"), &tags(&[&b]));
            now += gap;
            manager.forum_tick(now);
        }
        let capped = prompts(&backend, &b.id).len();
        assert!(capped < 2 + crate::forum::AGENT_PROMPTS_PER_HOUR, "the hour's allowance ran out");
        // …but the user's post doesn't.
        post(&manager, None, "From the user", &tags(&[&b]));
        manager.forum_tick(now + 1_000);
        let last = prompts(&backend, &b.id);
        assert_eq!(last.len(), capped + 1);
        assert!(last.last().unwrap().contains("the user posted in"), "{last:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn notify_prompts_the_chosen_sessions_even_about_what_they_read() {
        let (manager, backend, dir, root) = pair_manager();
        let a = forum_agent(&manager, &root, "claude");
        let b = forum_agent(&manager, &root, "codex");
        let shell = forum_agent(&manager, &root, "shell");
        let t0 = now_millis() + 60_000;
        manager.forum_tick(t0);
        let topic = post(&manager, Some(&a), "Plan", "Untagged: nobody is prompted.");
        manager.forum_tick(t0 + 1_000);
        assert!(backend.inputs.lock().is_empty());
        manager.db.forum_take_unread("ws1", &b.id, 40).unwrap();

        let reachable: Vec<String> = manager
            .forum_promptable("ws1")
            .unwrap()
            .into_iter()
            .map(|p| p.session_id)
            .collect();
        assert!(reachable.contains(&a.id) && reachable.contains(&b.id) && !reachable.contains(&shell.id));

        let out = manager
            .forum_notify("ws1", topic, &[b.id.clone(), shell.id.clone(), "nope".into()])
            .unwrap();
        assert_eq!(out.queued, std::slice::from_ref(&b.id));
        assert_eq!(out.skipped, [shell.id.clone(), "nope".to_string()]);
        manager.forum_tick(t0 + 2_000);
        let got = prompts(&backend, &b.id);
        assert_eq!(got.len(), 1);
        assert!(got[0].contains(&format!("the user asks you to look at #{topic} \"Plan\"")), "{}", got[0]);
        assert!(got[0].contains(&format!("(`read {topic}`)")), "{}", got[0]);
        assert!(manager.forum_notify("ws1", 999, std::slice::from_ref(&b.id)).is_err(), "no such topic");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_archived_topic_drops_the_prompts_owed_for_it() {
        let (manager, backend, dir, root) = pair_manager();
        let a = forum_agent(&manager, &root, "claude");
        let b = forum_agent(&manager, &root, "codex");
        let t0 = now_millis() + 60_000;
        manager.forum_tick(t0);

        // The user posts while A is busy, then archives the topic before A is
        // free: A is owed nothing it could answer.
        let topic = post(&manager, None, "Settled", "No need to reply.");
        let open = post(&manager, None, "Still open", "Thoughts?");
        set_sig(&manager, &a.id, false, true);
        manager.forum_tick(t0 + 1_000);
        assert_eq!(prompts(&backend, &b.id).len(), 1, "B was free");
        manager.db.forum_set_archived("ws1", topic, true, t0 + 1_500).unwrap();
        set_sig(&manager, &a.id, true, false);
        manager.forum_tick(t0 + 2_000);
        let got = prompts(&backend, &a.id);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].contains(&format!("#{open} \"Still open\"")), "{}", got[0]);
        assert!(!got[0].contains(&format!("#{topic} ")), "the archived one is dropped: {}", got[0]);

        // Notify is refused for it, and works again once it is unarchived.
        let err = manager.forum_notify("ws1", topic, std::slice::from_ref(&b.id)).unwrap_err();
        assert!(err.downcast_ref::<crate::forum::TopicArchived>().is_some(), "{err:#}");
        manager.db.forum_set_archived("ws1", topic, false, t0 + 3_000).unwrap();
        let out = manager.forum_notify("ws1", topic, std::slice::from_ref(&b.id)).unwrap();
        assert_eq!(out.queued, std::slice::from_ref(&b.id));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_answer_to_a_tag_prompts_no_one() {
        let (manager, backend, dir, root) = pair_manager();
        let a = forum_agent(&manager, &root, "claude");
        let b = forum_agent(&manager, &root, "codex");
        let tag = |s: &Session| crate::forum::tag(&s.id);
        let t0 = now_millis() + 60_000;
        manager.forum_tick(t0);

        // A asks B, in a turn of its own: B is prompted, and told to answer
        // without tagging.
        let topic = post(&manager, Some(&a), "Schema", &format!("{} does this break you?", tag(&b)));
        manager.forum_tick(t0 + 1_000);
        let got = prompts(&backend, &b.id);
        assert_eq!(got.len(), 1);
        assert!(got[0].contains("answer without tagging"), "{}", got[0]);

        // B's answer tags A back, and so does a topic B opens in that turn:
        // neither prompts A.
        assert!(reply(&manager, &b, topic, &format!("{} no, it doesn't.", tag(&a))));
        post(&manager, Some(&b), "Follow-up", &format!("{} and the migration?", tag(&a)));
        assert!(!reply(&manager, &b, topic, "Untagged: nothing to hold back."));
        manager.forum_tick(t0 + 2_000);
        // Enter on an approval inside that turn doesn't make it the user's.
        set_blocked(&manager, &b.id, true);
        manager.note_interaction(&b.id, b"\r");
        set_blocked(&manager, &b.id, false);
        assert!(reply(&manager, &b, topic, &tag(&a)));
        manager.forum_tick(t0 + 3_000);
        assert!(typed_into(&backend, &a.id).is_empty(), "the exchange ended with the answer");

        // A line the user submits makes B's turn theirs: its tags work again.
        manager.note_interaction(&b.id, b"\r");
        assert!(!reply(&manager, &b, topic, &format!("{} one more thing.", tag(&a))));
        manager.forum_tick(t0 + 4_000);
        let got = prompts(&backend, &a.id);
        assert_eq!(got.len(), 1);
        assert!(got[0].contains(&format!("codex ({}) tagged you in #{topic}", &b.id[..8])), "{}", got[0]);
        assert!(reply(&manager, &a, topic, &tag(&b)), "A answers in a turn a tag started");

        // A turn the user's post starts is the user's, even with a tag owed
        // beside it.
        post(&manager, None, "For everyone", "Status, please.");
        manager.forum_tick(t0 + 5_000);
        assert_eq!(prompts(&backend, &a.id).len(), 2);
        assert!(!reply(&manager, &a, topic, &tag(&b)), "A's tags work in the user's turn");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_copilot_and_its_main_session_answer_each_other_once() {
        let (manager, backend, dir, root) = pair_manager();
        let (main, copilot) = start_pair(&manager, &root);
        let thread = manager.db.copilot_seat(&copilot.id).unwrap().unwrap().thread_id;
        set_sig(&manager, &main.id, true, false);
        set_sig(&manager, &copilot.id, true, false);
        let t0 = now_millis() + 60_000;
        manager.forum_tick(t0);

        // Both are told how to reach the other.
        let note = |s: &Session| forum_note_of(s).unwrap();
        assert!(note(&main).contains(&format!("Tag it (`@{}`) only to ask", &copilot.id[..8])));
        assert!(note(&copilot).contains(&format!("tag it (`@{}`)", &main.id[..8])));
        let tag_main = format!("@{}", &main.id[..8]);
        let tag_copilot = format!("@{}", &copilot.id[..8]);

        // The user's turn of the main agent ends: the copilot reviews it, and
        // its tag prompts the main agent.
        manager.copilot_turn_ended(&main.id);
        manager.copilot_tick(t0);
        let reviews = prompts(&backend, &copilot.id);
        assert_eq!(reviews.len(), 1);
        assert!(!reviews[0].contains("prompt no one"), "{}", reviews[0]);
        assert!(!reply(&manager, &copilot, thread, &format!("{tag_main} the parser drops the last line.")));
        manager.forum_tick(t0 + 1_000);
        let got = prompts(&backend, &main.id);
        assert_eq!(got.len(), 1);
        assert!(got[0].contains(&format!("codex copilot ({}) tagged you in #{thread}", &copilot.id[..8])));

        // Its answer tags the copilot back: that prompts no one.
        assert!(reply(&manager, &main, thread, &format!("Not a bug: see the test. {tag_copilot}")));
        manager.forum_tick(t0 + 2_000);
        assert_eq!(prompts(&backend, &copilot.id).len(), 1);

        // The answering turn ends: the copilot reviews it, but can't tag.
        manager.copilot_turn_ended(&main.id);
        manager.copilot_tick(t0 + 3_000);
        let reviews = prompts(&backend, &copilot.id);
        assert_eq!(reviews.len(), 2);
        assert!(reviews[1].contains("prompt no one: post untagged"), "{}", reviews[1]);
        assert!(reply(&manager, &copilot, thread, &format!("{tag_main} it still drops it.")));
        let gap = crate::forum::AGENT_PROMPT_GAP.as_millis() as i64;
        manager.forum_tick(t0 + 2 * gap);
        assert_eq!(prompts(&backend, &main.id).len(), 1, "the exchange ended");

        // The user's next turn of the main agent starts a new one.
        manager.note_interaction(&main.id, b"\r");
        manager.copilot_turn_ended(&main.id);
        manager.copilot_tick(t0 + 2 * gap);
        let reviews = prompts(&backend, &copilot.id);
        assert_eq!(reviews.len(), 3);
        assert!(!reviews[2].contains("prompt no one"), "{}", reviews[2]);
        assert!(!reply(&manager, &copilot, thread, &format!("{tag_main} the fix missed a case.")));
        manager.forum_tick(t0 + 2 * gap + 1_000);
        assert_eq!(prompts(&backend, &main.id).len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_session_can_start_with_a_copilot_that_reads_its_directory() {
        let (manager, backend, dir, root) = pair_manager();
        let (main, copilot) = start_pair(&manager, &root);
        let pair = manager.db.copilot_seat(&copilot.id).unwrap().unwrap();
        assert_eq!(pair.main_id, main.id);
        assert_eq!(copilot.agent_plugin_id, "codex");
        assert_eq!(copilot.workspace_id.as_deref(), Some("ws1"));

        // It works in the main session's directory, sharing without owning it.
        assert_eq!(copilot.working_directory, main.working_directory);
        let inst = manager.db.get_instance_for_session(&copilot.id).unwrap().unwrap();
        assert!(!inst.owns_worktree && !inst.owns_branch);

        // The main agent is told about its copilot and where its reviews go…
        let short = |id: &str| id[..8].to_string();
        let main_note = forum_note_of(&main).unwrap();
        assert!(
            main_note.contains(&format!("`codex copilot ({})` is this session's copilot", short(&copilot.id))),
            "{main_note}"
        );
        assert!(main_note.contains(&format!("forum topic #{}", pair.thread_id)));
        // …and the copilot about its role, with its editing taken away.
        assert_eq!(&copilot.args[..2], ["--sandbox", "read-only"]);
        let note = copilot.args.iter().find(|a| a.contains("Workspace forum")).unwrap();
        assert!(note.contains(&format!("copilot of the session `claude ({})`", short(&main.id))));
        assert!(note.contains("pilot`"));
        // Both get the forum's environment.
        let specs = backend.creates.lock().clone();
        assert_eq!(specs.len(), 2);
        assert_eq!(env_of(&specs[1].env, ENV_SESSION_ID), Some(copilot.id.as_str()));

        // The pair's topic exists, opened by the copilot.
        let (thread, posts) = manager
            .db
            .forum_thread("ws1", pair.thread_id, None)
            .unwrap()
            .unwrap();
        assert_eq!(thread.title, format!("Copilot review: claude ({})", short(&main.id)));
        assert_eq!(posts[0].author_label, format!("codex copilot ({})", short(&copilot.id)));

        // A second copilot is refused while this one runs.
        let again = manager.start_copilot(&main.id, CopilotSpec {
            agent_plugin_id: "codex".into(),
            model: None,
            options: Vec::new(),
        });
        assert!(again.unwrap_err().to_string().contains("already has a copilot"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_copilot_can_start_without_its_permission_prompts() {
        let (manager, _backend, dir, root) = pair_manager();
        let mut req = with_copilot(&root, "codex");
        req.copilot.as_mut().unwrap().options = vec![("bypass_approvals".into(), true)];
        let main = manager.create_session(req).unwrap();
        let pair = manager.db.copilots_of(&main.id).unwrap().pop().unwrap();
        let copilot = manager.get_session(&pair.copilot_id).unwrap().unwrap();

        // The toggle is the copilot's alone, and it is badged for it.
        assert!(copilot.args.iter().any(|a| a == "--dangerously-bypass-approvals-and-sandbox"));
        assert!(copilot.risky && !main.risky);
        assert!(!main.args.iter().any(|a| a.starts_with("--dangerously")));
        // Codex's bypass replaces its sandbox, so no read-only flag claims one,
        // and the note still tells it to change nothing.
        assert!(!copilot.args.iter().any(|a| a == "--sandbox"), "{:?}", copilot.args);
        let note = copilot.args.iter().find(|a| a.contains("Workspace forum")).unwrap();
        assert!(note.contains("Change nothing"));

        // Started later, from the Details panel, it takes the toggle too.
        manager.stop_session(&copilot.id, true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !manager.get_session(&copilot.id).unwrap().unwrap().status.is_terminal() {
            assert!(std::time::Instant::now() < deadline, "the copilot didn't stop");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let later = manager
            .start_copilot(
                &main.id,
                CopilotSpec {
                    agent_plugin_id: "codex".into(),
                    model: None,
                    options: vec![("bypass_approvals".into(), true)],
                },
            )
            .unwrap();
        let later = manager.get_session(&later.copilot_id).unwrap().unwrap();
        assert!(later.risky);
        assert!(!later.args.iter().any(|a| a == "--sandbox"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_copilot_request_that_cannot_work_starts_nothing() {
        let (manager, backend, dir, root) = pair_manager();
        // No workspace: no forum to review in.
        let mut loose = with_copilot(&root, "codex");
        loose.workspace_id = None;
        let e = manager.create_session(loose).unwrap_err();
        assert!(e.to_string().contains("needs a registered workspace"), "{e}");
        // A shell takes no instructions.
        let e = manager.create_session(with_copilot(&root, "shell")).unwrap_err();
        assert!(e.to_string().contains("can't be a copilot"), "{e}");
        assert!(backend.creates.lock().is_empty(), "the main session never started either");
        assert!(manager.db.forum_threads("ws1", None).unwrap().is_empty(), "and no topic was left");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_copilot_is_asked_to_review_each_finished_turn_once_it_is_free() {
        let (manager, backend, dir, root) = pair_manager();
        let (main, copilot) = start_pair(&manager, &root);
        let thread = manager.db.copilot_seat(&copilot.id).unwrap().unwrap().thread_id;
        let t0 = now_millis();

        // A turn ends while the copilot is busy: the request waits.
        manager.copilot_turn_ended(&main.id);
        set_sig(&manager, &copilot.id, false, true);
        manager.copilot_tick(t0);
        assert!(typed_into(&backend, &copilot.id).is_empty());
        assert!(manager.copilot_defers_capture(&copilot.id), "no transcript of its own yet");

        // Free: one request, then Enter on its own.
        set_sig(&manager, &copilot.id, true, false);
        manager.copilot_tick(t0 + 1_000);
        let typed = typed_into(&backend, &copilot.id);
        assert_eq!(typed.len(), 2, "{typed:?}");
        assert!(typed[0].starts_with(&format!("[ASM] claude ({}) finished a turn", &main.id[..8])));
        assert!(typed[0].contains(&format!("#{thread}")) && !typed[0].contains('\r'));
        assert_eq!(typed[1], "\r");
        assert!(typed_into(&backend, &main.id).is_empty(), "nothing is ever typed into the main agent");

        // Owed nothing more, it is left alone.
        manager.copilot_tick(t0 + 2_000);
        assert_eq!(typed_into(&backend, &copilot.id).len(), 2);

        // The user typing to the copilot holds the next request back.
        manager.copilot_turn_ended(&main.id);
        let typed_at = t0 + 10_000;
        manager.interactions.lock()[&copilot.id]
            .last_input_ms
            .store(typed_at, Ordering::Relaxed);
        manager.copilot_tick(typed_at + 3_000);
        assert_eq!(typed_into(&backend, &copilot.id).len(), 2, "held while they type");
        let grace = crate::copilot::USER_TYPING_GRACE.as_millis() as i64;
        manager.copilot_tick(typed_at + grace);
        assert_eq!(typed_into(&backend, &copilot.id).len(), 4, "delivered once they stop");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_copilot_whose_topic_is_archived_is_asked_for_no_review() {
        let (manager, backend, dir, root) = pair_manager();
        let (main, copilot) = start_pair(&manager, &root);
        let thread = manager.db.copilot_seat(&copilot.id).unwrap().unwrap().thread_id;
        set_sig(&manager, &copilot.id, true, false);
        let t0 = now_millis();

        // Archived: a finished turn owes it nothing, even after the topic opens.
        manager.db.forum_set_archived("ws1", thread, true, t0).unwrap();
        manager.copilot_turn_ended(&main.id);
        manager.copilot_tick(t0 + 1_000);
        assert!(typed_into(&backend, &copilot.id).is_empty(), "nowhere to post a review");
        manager.db.forum_set_archived("ws1", thread, false, t0 + 2_000).unwrap();
        manager.copilot_tick(t0 + 3_000);
        assert!(typed_into(&backend, &copilot.id).is_empty(), "the dropped request stays dropped");

        // Open again: the next finished turn is reviewed.
        manager.copilot_turn_ended(&main.id);
        manager.copilot_tick(t0 + 4_000);
        let typed = typed_into(&backend, &copilot.id);
        assert_eq!(typed.len(), 2, "{typed:?}");
        assert!(typed[0].contains(&format!("#{thread}")), "{}", typed[0]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_long_turn_gets_a_checkpoint_review() {
        let (manager, backend, dir, root) = pair_manager();
        let (main, copilot) = start_pair(&manager, &root);
        set_sig(&manager, &copilot.id, true, false);
        set_sig(&manager, &main.id, false, true);
        let t0 = now_millis();
        let every = crate::copilot::CHECKPOINT_EVERY.as_millis() as i64;

        manager.copilot_tick(t0);
        manager.copilot_tick(t0 + every - 1_000);
        assert!(typed_into(&backend, &copilot.id).is_empty(), "not yet");
        manager.copilot_tick(t0 + every);
        let typed = typed_into(&backend, &copilot.id);
        assert_eq!(typed.len(), 2);
        assert!(typed[0].contains("has been working for 10 minutes"), "{}", typed[0]);
        // The clock restarts from that look.
        manager.copilot_tick(t0 + every + 60_000);
        assert_eq!(typed_into(&backend, &copilot.id).len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_copilot_ends_and_is_archived_with_its_session() {
        let (manager, _backend, dir, root) = pair_manager();
        let (main, copilot) = start_pair(&manager, &root);

        manager.stop_session(&main.id, true).unwrap();
        // The main session's monitor ends the copilot when it sees the exit.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let c = manager.get_session(&copilot.id).unwrap().unwrap();
            if c.status.is_definitively_ended() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "copilot still {:?}", c.status);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The pair's main session is now no copilot's: nothing to restart.
        assert!(manager.current_copilot(&main.id).unwrap().is_none());

        manager.archive_session(&main.id, false).unwrap();
        let c = manager.get_session(&copilot.id).unwrap().unwrap();
        assert_eq!(c.status, SessionStatus::Archived);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_relaunched_copilot_keeps_its_role_and_restrictions() {
        let backend = fresh_holder();
        let (manager, dir) = test_manager_booted(backend.clone(), rebooted());
        let root = forum_workspace(&manager, &dir).to_string_lossy().into_owned();
        for (id, agent) in [("main-1", "shell"), ("cop-1", "codex")] {
            insert_with(&manager.db, id, agent, |s| {
                s.workspace_id = Some("ws1".into());
                s.working_directory = root.clone();
            });
            manager.db.set_boot_id(id, "boot-before").unwrap();
        }
        // A second pair, whose copilot was started skipping its approvals.
        for (id, agent) in [("main-2", "shell"), ("cop-2", "codex")] {
            insert_with(&manager.db, id, agent, |s| {
                s.workspace_id = Some("ws1".into());
                s.working_directory = root.clone();
                if id == "cop-2" {
                    s.args = vec!["--dangerously-bypass-approvals-and-sandbox".into()];
                }
            });
            manager.db.set_boot_id(id, "boot-before").unwrap();
        }
        manager.db.insert_copilot("cop-1", "main-1", "codex", 5, 0).unwrap();
        manager.db.insert_copilot("cop-2", "main-2", "codex", 6, 0).unwrap();

        manager.startup_reconcile().unwrap();

        let calls = backend.respawns.lock();
        let Some((spec, _)) = calls.iter().find(|(s, _)| s.session_id == "cop-1") else {
            return; // no `codex` on this host, so the copilot can't be relaunched here
        };
        assert_eq!(&spec.args[..2], ["--sandbox", "read-only"]);
        assert!(spec.args.iter().any(|a| a.contains("copilot of the session `shell (main-1)`")));
        // The one started without approvals comes back so, and without the
        // sandbox flag its bypass would override.
        let (spec, _) = calls.iter().find(|(s, _)| s.session_id == "cop-2").unwrap();
        assert!(spec.args.iter().any(|a| a == "--dangerously-bypass-approvals-and-sandbox"));
        assert!(!spec.args.iter().any(|a| a == "--sandbox"), "{:?}", spec.args);
        assert!(spec.args.iter().any(|a| a.contains("copilot of the session `shell (main-2)`")));
        drop(calls);
        let _ = std::fs::remove_dir_all(dir);
    }
}
