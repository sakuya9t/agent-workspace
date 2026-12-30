use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};

use super::conversation;
use super::file_links;
use super::fork;
use super::title;
use super::usage::{self, AgentUsage, TranscriptContext};
use super::{
    attention, find_in_path, AgentContext, AgentModel, AgentOption, AgentPlugin,
    ConflictResolveSpec, HeadlessSpec, LaunchSpec,
};
use crate::domain::AttentionState;

const ALL_PLATFORMS: &[&str] = &["linux", "macos", "windows"];

/// The full set of built-in agent plugins registered at startup.
pub fn all() -> Vec<Arc<dyn AgentPlugin>> {
    vec![
        Arc::new(ShellPlugin),
        Arc::new(CodexPlugin),
        Arc::new(ClaudePlugin),
        Arc::new(OpencodePlugin),
        Arc::new(PiPlugin),
        Arc::new(AgyPlugin),
        Arc::new(CustomCommandPlugin),
    ]
}

/// Default interactive shell. Handy for smoke tests and the alpha loop.
pub struct ShellPlugin;

impl AgentPlugin for ShellPlugin {
    fn id(&self) -> &'static str {
        "shell"
    }
    fn display_name(&self) -> &'static str {
        "Shell"
    }
    fn supported_platforms(&self) -> &'static [&'static str] {
        ALL_PLATFORMS
    }
    fn detect_binary(&self) -> Option<String> {
        Some(default_shell())
    }
    // A shell has no turns to classify — the user is the one driving it.
    fn tracks_attention(&self) -> bool {
        false
    }
    fn takes_ctrl_z(&self) -> bool {
        true
    }
    fn build_launch(&self, ctx: &AgentContext) -> Result<LaunchSpec> {
        let command = default_shell();
        let args = if cfg!(target_os = "windows") {
            // PowerShell's copyright/upgrade banner is noise in a session.
            let mut a = Vec::new();
            if is_powershell(&command) {
                a.push("-NoLogo".to_string());
            }
            a.extend(ctx.extra_args.clone());
            a
        } else {
            // Interactive login shell.
            let mut a = vec!["-i".to_string()];
            a.extend(ctx.extra_args.clone());
            a
        };
        Ok(LaunchSpec {
            command,
            args,
            env: ctx.extra_env.clone(),
            requires_approval: false,
        })
    }
}

/// Codex CLI agent.
pub struct CodexPlugin;

impl AgentPlugin for CodexPlugin {
    fn id(&self) -> &'static str {
        "codex"
    }
    fn display_name(&self) -> &'static str {
        "Codex"
    }
    fn supported_platforms(&self) -> &'static [&'static str] {
        ALL_PLATFORMS
    }
    fn detect_binary(&self) -> Option<String> {
        find_in_path("codex")
    }
    fn supports_models(&self) -> bool {
        true
    }
    fn model_args(&self, model: &str) -> Vec<String> {
        vec!["-m".to_string(), model.to_string()]
    }
    fn models(&self) -> Vec<AgentModel> {
        // This is the same catalog the TUI's `/model` picker reads. The app
        // server accounts for the installed Codex version, auth and rollout
        // state, so a curated list here would inevitably drift.
        list_codex_models(self.detect_binary().as_deref())
    }
    fn detect_default_model(&self) -> Option<String> {
        detect_codex_model()
    }
    // Codex rings the terminal bell on *turn completion*, not only on approval
    // prompts, so the bell can't be trusted as a "needs you" signal — a finished
    // turn would read as blocked and stick there. Attention is driven off the
    // rendered screen instead (see `codex_attention`), so the bell is left off.
    fn attention_uses_screen(&self) -> bool {
        true
    }
    fn attention(&self, screen: &str, bell: bool) -> (AttentionState, Option<String>) {
        attention::codex_attention(screen, bell)
    }
    // Codex goes quiet while it is still working — blocked in `wait_agent` on a
    // sub-agent, or with a background terminal outliving the turn that started
    // it — so the silence timer alone would settle a busy session to idle.
    fn idle_busy(&self, screen: &str) -> bool {
        attention::codex_still_working(screen)
    }
    fn usage(&self, cx: &TranscriptContext) -> Option<AgentUsage> {
        usage::codex_usage(cx)
    }
    fn conversation(&self, cx: &TranscriptContext) -> Option<String> {
        conversation::codex_conversation(cx)
    }
    fn title(&self, cx: &TranscriptContext) -> Option<String> {
        title::codex_session_title(cx)
    }
    fn native_session_id(&self, cx: &TranscriptContext) -> Option<String> {
        fork::codex_native_id(cx)
    }
    fn replacement_native_session_id(&self, cx: &TranscriptContext) -> Option<String> {
        usage::codex_replacement_native_id(cx)
    }
    fn digest(&self, cx: &TranscriptContext) -> Option<String> {
        fork::codex_digest(cx)
    }
    fn file_links(&self, cx: &TranscriptContext) -> Option<Vec<file_links::FileLink>> {
        file_links::codex_file_links(cx)
    }
    fn seed_prompt_args(&self, prompt: &str) -> Option<Vec<String>> {
        // `codex <prompt>` — a bare positional is the opening message.
        Some(vec![prompt.to_string()])
    }
    // `native_fork_requires_same_cwd` stays false: rollouts live under
    // `~/.codex/sessions/**` and are addressed by uuid, so unlike Claude, Codex
    // resumes fine from a brand-new worktree.
    fn options(&self) -> Vec<AgentOption> {
        vec![AgentOption {
            key: "bypass_approvals".into(),
            label: "Bypass approvals & sandbox".into(),
            description:
                "Launch with --dangerously-bypass-approvals-and-sandbox: no approval prompts and no sandbox."
                    .into(),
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
    fn build_launch(&self, ctx: &AgentContext) -> Result<LaunchSpec> {
        cli_launch(self, ctx)
    }
    /// `codex -C <cwd> fork <id> <prompt>` — `fork` is a subcommand (after the
    /// global cwd override), so unlike Claude's flags it has to precede the
    /// danger/model flags and positionals. This is the reason forking is a whole
    /// plugin method rather than a few extra args contributed to `build_launch`.
    fn build_fork(
        &self,
        ctx: &AgentContext,
        native_id: &str,
        seed: &str,
        cwd: &Path,
    ) -> Option<Result<LaunchSpec>> {
        Some(self.detect_binary().ok_or_else(|| anyhow!("`codex` binary not found in PATH")).map(
            |command| {
                LaunchSpec {
                    command,
                    args: codex_fork_args(ctx, native_id, seed, cwd),
                    env: ctx.extra_env.clone(),
                    requires_approval: false,
                }
            },
        ))
    }
    /// `codex -C <cwd> resume <id>` — the same shape as [`build_fork`], minus the
    /// seed: `resume` carries the conversation on under its own id.
    fn build_resume(
        &self,
        ctx: &AgentContext,
        native_id: &str,
        cwd: &Path,
    ) -> Option<Result<LaunchSpec>> {
        Some(self.detect_binary().ok_or_else(|| anyhow!("`codex` binary not found in PATH")).map(
            |command| LaunchSpec {
                command,
                args: codex_resume_args(ctx, native_id, cwd),
                env: ctx.extra_env.clone(),
                requires_approval: false,
            },
        ))
    }
    fn headless(&self, prompt: &str, out: &Path) -> Option<HeadlessSpec> {
        // `-o` writes just the final message. Without it the answer arrives on
        // stdout wrapped in progress output and a token-usage footer.
        // Summaries run in an empty temporary directory, deliberately outside
        // any repository. Codex otherwise refuses before generating an answer.
        Some(HeadlessSpec {
            command: self.detect_binary()?,
            args: vec![
                "exec".into(),
                "--skip-git-repo-check".into(),
                "--color".into(),
                "never".into(),
                "-o".into(),
                out.to_string_lossy().into_owned(),
                prompt.to_string(),
            ],
            output_file: Some(out.to_path_buf()),
        })
    }
    fn conflict_resolver(&self, prompt: &str) -> Option<ConflictResolveSpec> {
        // `exec` is codex's non-interactive mode; the bypass flag lets it edit the
        // conflicted files and run git in the worktree without stopping to ask.
        Some(ConflictResolveSpec {
            command: self.detect_binary()?,
            args: vec![
                "exec".into(),
                "--dangerously-bypass-approvals-and-sandbox".into(),
                "--color".into(),
                "never".into(),
                prompt.to_string(),
            ],
        })
    }
}

/// Claude Code CLI agent.
pub struct ClaudePlugin;

impl AgentPlugin for ClaudePlugin {
    fn id(&self) -> &'static str {
        "claude"
    }
    fn display_name(&self) -> &'static str {
        "Claude Code"
    }
    fn supported_platforms(&self) -> &'static [&'static str] {
        ALL_PLATFORMS
    }
    fn detect_binary(&self) -> Option<String> {
        find_in_path("claude")
    }
    fn supports_models(&self) -> bool {
        true
    }
    fn model_args(&self, model: &str) -> Vec<String> {
        vec!["--model".to_string(), model.to_string()]
    }
    fn models(&self) -> Vec<AgentModel> {
        // Claude takes a short alias for the latest of each family, or a full model
        // id via "Custom…". Aliases are stable where ids churn, so the curated list
        // is aliases only.
        ["fable", "opus", "sonnet", "haiku"]
            .iter()
            .map(|a| AgentModel::plain(a))
            .collect()
    }
    fn detect_default_model(&self) -> Option<String> {
        detect_claude_model()
    }
    fn bell_means_attention(&self) -> bool {
        true
    }
    fn attention_uses_screen(&self) -> bool {
        true
    }
    fn attention(&self, screen: &str, bell: bool) -> (AttentionState, Option<String>) {
        attention::claude_attention(screen, bell)
    }
    fn idle_error(&self, screen: &str) -> Option<String> {
        attention::claude_idle_error(screen)
    }
    fn usage(&self, cx: &TranscriptContext) -> Option<AgentUsage> {
        usage::claude_usage(cx)
    }
    fn conversation(&self, cx: &TranscriptContext) -> Option<String> {
        conversation::claude_conversation(cx)
    }
    fn title(&self, cx: &TranscriptContext) -> Option<String> {
        title::claude_session_title(cx)
    }
    fn native_session_id(&self, cx: &TranscriptContext) -> Option<String> {
        fork::claude_native_id(cx)
    }
    fn digest(&self, cx: &TranscriptContext) -> Option<String> {
        fork::claude_digest(cx)
    }
    fn seed_prompt_args(&self, prompt: &str) -> Option<Vec<String>> {
        // `claude <prompt>` — a bare positional is the opening message.
        Some(vec![prompt.to_string()])
    }
    // `~/.claude/projects/<encoded-cwd>/`: a resume from a different directory
    // looks in a different project and finds nothing.
    fn native_fork_requires_same_cwd(&self) -> bool {
        true
    }
    fn options(&self) -> Vec<AgentOption> {
        vec![AgentOption {
            key: "skip_permissions".into(),
            label: "Skip permission prompts".into(),
            description:
                "Launch with --dangerously-skip-permissions: Claude Code won't ask before edits or commands."
                    .into(),
            danger: true,
            default: false,
        }]
    }
    fn option_args(&self, key: &str) -> Vec<String> {
        match key {
            "skip_permissions" => vec!["--dangerously-skip-permissions".into()],
            _ => Vec::new(),
        }
    }
    fn build_launch(&self, ctx: &AgentContext) -> Result<LaunchSpec> {
        cli_launch(self, ctx)
    }
    /// `claude --resume <id> --fork-session <prompt>`. `--fork-session` is what
    /// keeps this a fork: it gives the new session its own id, so the origin's
    /// transcript is never appended to.
    ///
    /// Claude finds a resumed conversation by cwd, so this only works when the
    /// fork runs in the origin's directory. A fork onto a *new* worktree is a new
    /// cwd, and the caller falls back to the brief — see `SessionManager::fork_session`.
    fn build_fork(
        &self,
        ctx: &AgentContext,
        native_id: &str,
        seed: &str,
        _cwd: &Path,
    ) -> Option<Result<LaunchSpec>> {
        Some(self.detect_binary().ok_or_else(|| anyhow!("`claude` binary not found in PATH")).map(
            |command| {
                let mut args = claude_resume_args(ctx, native_id);
                args.push("--fork-session".to_string());
                args.push(seed.to_string());
                LaunchSpec {
                    command,
                    args,
                    env: ctx.extra_env.clone(),
                    requires_approval: false,
                }
            },
        ))
    }
    /// `claude --resume <id>`: without `--fork-session` Claude keeps the
    /// conversation's own id and appends to its transcript. Like a fork, this
    /// only finds the conversation from the session's own directory — which an
    /// in-place resume is, by definition.
    fn build_resume(
        &self,
        ctx: &AgentContext,
        native_id: &str,
        _cwd: &Path,
    ) -> Option<Result<LaunchSpec>> {
        Some(self.detect_binary().ok_or_else(|| anyhow!("`claude` binary not found in PATH")).map(
            |command| LaunchSpec {
                command,
                args: claude_resume_args(ctx, native_id),
                env: ctx.extra_env.clone(),
                requires_approval: false,
            },
        ))
    }
    fn headless(&self, prompt: &str, _out: &Path) -> Option<HeadlessSpec> {
        // `-p` prints the final answer to stdout, clean.
        Some(HeadlessSpec {
            command: self.detect_binary()?,
            args: vec!["-p".into(), prompt.to_string()],
            output_file: None,
        })
    }
    fn conflict_resolver(&self, prompt: &str) -> Option<ConflictResolveSpec> {
        // `-p` runs headless; skip-permissions lets it rewrite the conflicted
        // files and run git in the worktree without prompting.
        Some(ConflictResolveSpec {
            command: self.detect_binary()?,
            args: vec![
                "-p".into(),
                prompt.to_string(),
                "--dangerously-skip-permissions".into(),
            ],
        })
    }
}

/// opencode CLI agent (the default `opencode` TUI in the session's cwd).
pub struct OpencodePlugin;

impl AgentPlugin for OpencodePlugin {
    fn id(&self) -> &'static str {
        "opencode"
    }
    fn display_name(&self) -> &'static str {
        "opencode"
    }
    fn supported_platforms(&self) -> &'static [&'static str] {
        ALL_PLATFORMS
    }
    fn detect_binary(&self) -> Option<String> {
        find_in_path("opencode")
    }
    fn supports_models(&self) -> bool {
        true
    }
    fn model_args(&self, model: &str) -> Vec<String> {
        vec!["--model".to_string(), model.to_string()]
    }
    // opencode aggregates models across every configured provider and, unlike
    // Claude/Codex, can list them (`opencode models`) — so the dropdown shows the
    // real set on this host (`provider/model`) rather than a curated guess.
    fn models(&self) -> Vec<AgentModel> {
        list_opencode_models(self.detect_binary().as_deref())
    }
    fn detect_default_model(&self) -> Option<String> {
        detect_opencode_model()
    }
    fn bell_means_attention(&self) -> bool {
        true
    }
    fn title(&self, cx: &TranscriptContext) -> Option<String> {
        title::opencode_session_title(cx)
    }
    fn options(&self) -> Vec<AgentOption> {
        vec![AgentOption {
            key: "auto_approve".into(),
            label: "Auto-approve permissions".into(),
            description:
                "Launch with --auto: opencode auto-approves any permission that isn't explicitly denied."
                    .into(),
            danger: true,
            default: false,
        }]
    }
    fn option_args(&self, key: &str) -> Vec<String> {
        match key {
            "auto_approve" => vec!["--auto".into()],
            _ => Vec::new(),
        }
    }
    fn build_launch(&self, ctx: &AgentContext) -> Result<LaunchSpec> {
        cli_launch(self, ctx)
    }
    fn seed_prompt_args(&self, prompt: &str) -> Option<Vec<String>> {
        // opencode's *positional* is a project directory, not a prompt — passing
        // the brief there makes it `chdir` into the prompt text and die with
        // "Failed to change directory to …". The opening message goes through the
        // TUI's `--prompt` flag instead.
        Some(vec!["--prompt".to_string(), prompt.to_string()])
    }
    // No `digest` / `native_session_id`: opencode keeps its conversation in a
    // SQLite db rather than a per-cwd transcript, so both need a schema read we
    // haven't written. A forked opencode session therefore gets the brief, and a
    // fork *of* one falls back to its raw terminal stream. It can still act as
    // the summarizer for other agents' forks, which is what `headless` is for.
    fn headless(&self, prompt: &str, _out: &Path) -> Option<HeadlessSpec> {
        Some(HeadlessSpec {
            command: self.detect_binary()?,
            args: vec!["run".into(), prompt.to_string()],
            output_file: None,
        })
    }
    fn conflict_resolver(&self, prompt: &str) -> Option<ConflictResolveSpec> {
        // `run` is opencode's non-interactive mode; `--auto` auto-approves the
        // edits and git commands it needs to resolve the conflict in the worktree.
        Some(ConflictResolveSpec {
            command: self.detect_binary()?,
            args: vec!["run".into(), "--auto".into(), prompt.to_string()],
        })
    }
}

/// pi CLI agent (the `pi` TUI in the session's cwd).
///
/// pi is the odd one out on guardrails: it has **no sandbox and no per-tool
/// approval prompts** — its built-in `bash`, `edit` and `write` tools run with
/// the user's own permissions the moment the model calls them (see pi's
/// `docs/security.md`). There is therefore no danger flag to offer, because
/// there is no guardrail to disable; the toggle below runs in the other
/// direction, handing pi a read-only tool set.
pub struct PiPlugin;

impl AgentPlugin for PiPlugin {
    fn id(&self) -> &'static str {
        "pi"
    }
    fn display_name(&self) -> &'static str {
        "pi"
    }
    fn supported_platforms(&self) -> &'static [&'static str] {
        ALL_PLATFORMS
    }
    fn detect_binary(&self) -> Option<String> {
        find_in_path("pi")
    }
    fn supports_models(&self) -> bool {
        true
    }
    fn model_args(&self, model: &str) -> Vec<String> {
        // `--model` also accepts a bare pattern and a `:<thinking>` suffix, so a
        // free-text "Custom…" entry works as well as a listed `provider/id`.
        vec!["--model".to_string(), model.to_string()]
    }
    // Like opencode, pi fronts many providers and can list what this host is
    // actually logged into (`pi --list-models`), so the dropdown shows the real
    // catalog rather than a curated guess. That list is the one pi stored when
    // it last asked its providers, so it needs refreshing.
    fn models(&self) -> Vec<AgentModel> {
        list_pi_models(self.detect_binary().as_deref())
    }
    fn models_refreshable(&self) -> bool {
        true
    }
    fn refresh_models(&self) -> Vec<AgentModel> {
        refresh_pi_models(self.detect_binary().as_deref())
    }
    fn detect_default_model(&self) -> Option<String> {
        detect_pi_model()
    }
    // `bell_means_attention` stays off: every 0x07 pi emits terminates an OSC
    // sequence (OSC 133 prompt marks, OSC 52 clipboard writes) — it never rings
    // a real bell. See `attention::pi`.
    fn attention_uses_screen(&self) -> bool {
        true
    }
    fn attention(&self, screen: &str, bell: bool) -> (AttentionState, Option<String>) {
        attention::pi_attention(screen, bell)
    }
    fn usage(&self, cx: &TranscriptContext) -> Option<AgentUsage> {
        usage::pi_usage(cx)
    }
    fn conversation(&self, cx: &TranscriptContext) -> Option<String> {
        conversation::pi_conversation(cx)
    }
    fn title(&self, cx: &TranscriptContext) -> Option<String> {
        title::pi_session_title(cx)
    }
    fn native_session_id(&self, cx: &TranscriptContext) -> Option<String> {
        fork::pi_native_id(cx)
    }
    fn digest(&self, cx: &TranscriptContext) -> Option<String> {
        fork::pi_digest(cx)
    }
    fn seed_prompt_args(&self, prompt: &str) -> Option<Vec<String>> {
        // `pi <prompt>` — trailing positionals are the opening message(s).
        Some(vec![prompt.to_string()])
    }
    // `native_fork_requires_same_cwd` stays false: `pi --fork <id>` looks the id
    // up in the current project first and then across every project, so a fork
    // resolves from a brand-new worktree.
    fn options(&self) -> Vec<AgentOption> {
        vec![AgentOption {
            key: "read_only".into(),
            label: "Read-only tools".into(),
            description: "Launch with --tools read,grep,find,ls: pi can inspect the repo but \
                          cannot edit files or run commands. pi has no sandbox or approval \
                          prompts, so without this its edits and shell commands run unattended."
                .into(),
            danger: false,
            default: false,
        }]
    }
    fn option_args(&self, key: &str) -> Vec<String> {
        match key {
            "read_only" => vec!["--tools".into(), PI_READ_ONLY_TOOLS.into()],
            _ => Vec::new(),
        }
    }
    fn build_launch(&self, ctx: &AgentContext) -> Result<LaunchSpec> {
        let command = self
            .detect_binary()
            .ok_or_else(|| anyhow!("`{}` binary not found in PATH", self.id()))?;
        Ok(LaunchSpec {
            command,
            args: pi_launch_args(ctx),
            env: ctx.extra_env.clone(),
            requires_approval: false,
        })
    }
    /// `pi --fork <id> <prompt>`: `--fork` copies the origin's conversation into
    /// a *new* session file rooted at this process's cwd, so the origin's own
    /// file is never appended to and the fork records the worktree it now runs in.
    fn build_fork(
        &self,
        ctx: &AgentContext,
        native_id: &str,
        seed: &str,
        _cwd: &Path,
    ) -> Option<Result<LaunchSpec>> {
        Some(
            self.detect_binary()
                .ok_or_else(|| anyhow!("`pi` binary not found in PATH"))
                .map(|command| LaunchSpec {
                    command,
                    args: pi_fork_args(ctx, native_id, seed),
                    env: ctx.extra_env.clone(),
                    requires_approval: false,
                }),
        )
    }
    /// `pi --session <id>`: reopens the conversation's own session file, which
    /// `--session` looks up in the current project — the session's own cwd here.
    fn build_resume(
        &self,
        ctx: &AgentContext,
        native_id: &str,
        _cwd: &Path,
    ) -> Option<Result<LaunchSpec>> {
        Some(
            self.detect_binary()
                .ok_or_else(|| anyhow!("`pi` binary not found in PATH"))
                .map(|command| LaunchSpec {
                    command,
                    args: pi_resume_args(ctx, native_id),
                    env: ctx.extra_env.clone(),
                    requires_approval: false,
                }),
        )
    }
    fn headless(&self, prompt: &str, _out: &Path) -> Option<HeadlessSpec> {
        // `-p` prints the final answer to stdout and exits. `--no-session` keeps
        // the summarizer out of pi's session store: the caller runs this in a
        // throwaway directory, so the file it would leave behind is a session
        // directory named after a temp path that no longer exists.
        Some(HeadlessSpec {
            command: self.detect_binary()?,
            args: pi_headless_args(prompt),
            output_file: None,
        })
    }
    fn conflict_resolver(&self, prompt: &str) -> Option<ConflictResolveSpec> {
        // No bypass flag to pass — pi's edit/write/bash tools never stop to ask.
        // The session is kept (unlike `headless`): this runs in the user's real
        // worktree, so `pi -c` there replays what the auto-resolve did.
        Some(ConflictResolveSpec {
            command: self.detect_binary()?,
            args: vec!["-p".into(), prompt.to_string()],
        })
    }
}

/// Flags every pi launch opens with: the tool allowlist when the user asked for
/// a read-only session (pi's own default set otherwise), then the model override.
fn pi_common_args(ctx: &AgentContext) -> Vec<String> {
    let mut args = enabled_option_args(&PiPlugin, ctx);
    if let Some(model) = ctx.model.as_deref() {
        args.extend(PiPlugin.model_args(model));
    }
    args
}

/// `pi [--tools …] [--model …] <extra args>`.
fn pi_launch_args(ctx: &AgentContext) -> Vec<String> {
    let mut args = pi_common_args(ctx);
    args.extend(ctx.extra_args.clone());
    args
}

/// `pi [--tools …] [--model …] --fork <id> <seed>`. The seed is a trailing
/// positional, so every flag has to precede it.
fn pi_fork_args(ctx: &AgentContext, native_id: &str, seed: &str) -> Vec<String> {
    let mut args = pi_common_args(ctx);
    args.push("--fork".to_string());
    args.push(native_id.to_string());
    args.push(seed.to_string());
    args
}

/// `pi [--tools …] [--model …] --session <id>`.
fn pi_resume_args(ctx: &AgentContext, native_id: &str) -> Vec<String> {
    let mut args = pi_common_args(ctx);
    args.push("--session".to_string());
    args.push(native_id.to_string());
    args
}

/// `pi -p --no-session <prompt>`: print the answer and exit, saving nothing.
fn pi_headless_args(prompt: &str) -> Vec<String> {
    vec!["-p".into(), "--no-session".into(), prompt.to_string()]
}

/// pi's built-in tools that cannot change anything: no `edit`, `write` or `bash`.
/// `grep`/`find`/`ls` are off in pi's own default set, so naming them here buys
/// back the searching a read-only session still needs.
const PI_READ_ONLY_TOOLS: &str = "read,grep,find,ls";

/// Antigravity CLI agent (the `agy` TUI in the session's cwd).
///
/// agy reports its own state over OSC 7501, which is what attention reads (see
/// `attention::agy`) — but only to a terminal that answers its support probe,
/// so every launch sets [`AGY_OSC_ENV`]. Its conversations are global by id, so
/// `--conversation <id>` reopens one from any directory; that is the in-place
/// resume. There is no native *fork*: agy branches a conversation only through
/// its `/fork` slash command, which takes no opening message, so a fork into agy
/// is seeded with the brief like opencode.
pub struct AgyPlugin;

/// Forces OSC 7501 status reports on. agy otherwise probes the terminal
/// (`OSC 7501 ; ?`) and stays silent when — as with xterm.js — nothing answers.
const AGY_OSC_ENV: &str = "AGY_CLI_OSC7501";

impl AgentPlugin for AgyPlugin {
    fn id(&self) -> &'static str {
        "agy"
    }
    fn display_name(&self) -> &'static str {
        "Antigravity"
    }
    fn supported_platforms(&self) -> &'static [&'static str] {
        ALL_PLATFORMS
    }
    fn detect_binary(&self) -> Option<String> {
        find_in_path("agy")
    }
    fn supports_models(&self) -> bool {
        true
    }
    fn model_args(&self, model: &str) -> Vec<String> {
        // `--model` takes an id (`gemini-4-argon-high`) or its label
        // (`Gemini 4 Argon (High)`), so a free-text "Custom…" entry can be either.
        vec!["--model".to_string(), model.to_string()]
    }
    // `agy models` lists what this account can use right now — it varies by
    // plan and sign-in method — so the dropdown shows the real set.
    fn models(&self) -> Vec<AgentModel> {
        list_agy_models(self.detect_binary().as_deref())
    }
    fn detect_default_model(&self) -> Option<String> {
        detect_agy_model()
    }
    // `bell_means_attention` stays off and `attention_uses_screen` too: agy
    // rings no bells, and its OSC 7501 status is in the output, not on screen.
    fn attention(&self, tail: &str, bell: bool) -> (AttentionState, Option<String>) {
        attention::agy_attention(tail, bell)
    }
    fn usage(&self, cx: &TranscriptContext) -> Option<AgentUsage> {
        usage::agy_usage(cx)
    }
    fn conversation(&self, cx: &TranscriptContext) -> Option<String> {
        conversation::agy_conversation(cx)
    }
    fn title(&self, cx: &TranscriptContext) -> Option<String> {
        title::agy_session_title(cx)
    }
    fn native_session_id(&self, cx: &TranscriptContext) -> Option<String> {
        fork::agy_native_id(cx)
    }
    fn digest(&self, cx: &TranscriptContext) -> Option<String> {
        fork::agy_digest(cx)
    }
    fn seed_prompt_args(&self, prompt: &str) -> Option<Vec<String>> {
        // agy takes no positional prompt: `-i` sends it as the first message and
        // stays interactive (`-p` would print one answer and exit).
        Some(vec!["-i".to_string(), prompt.to_string()])
    }
    fn options(&self) -> Vec<AgentOption> {
        vec![AgentOption {
            key: "skip_permissions".into(),
            label: "Skip permission prompts".into(),
            description: "Launch with --dangerously-skip-permissions: Antigravity won't ask before \
                          any command or edit. Its default auto mode already runs edits and \
                          commands it judges safe without asking."
                .into(),
            danger: true,
            default: false,
        }]
    }
    fn option_args(&self, key: &str) -> Vec<String> {
        match key {
            "skip_permissions" => vec!["--dangerously-skip-permissions".into()],
            _ => Vec::new(),
        }
    }
    fn build_launch(&self, ctx: &AgentContext) -> Result<LaunchSpec> {
        let command = self
            .detect_binary()
            .ok_or_else(|| anyhow!("`agy` binary not found in PATH"))?;
        let mut args = agy_common_args(ctx);
        args.extend(ctx.extra_args.clone());
        Ok(LaunchSpec {
            command,
            args,
            env: agy_env(ctx),
            requires_approval: false,
        })
    }
    /// `agy --conversation <id>`: reopens the conversation under its own id,
    /// showing its history, and waits.
    fn build_resume(
        &self,
        ctx: &AgentContext,
        native_id: &str,
        _cwd: &Path,
    ) -> Option<Result<LaunchSpec>> {
        Some(
            self.detect_binary()
                .ok_or_else(|| anyhow!("`agy` binary not found in PATH"))
                .map(|command| LaunchSpec {
                    command,
                    args: agy_resume_args(ctx, native_id),
                    env: agy_env(ctx),
                    requires_approval: false,
                }),
        )
    }
    fn headless(&self, prompt: &str, _out: &Path) -> Option<HeadlessSpec> {
        // `-p` prints the final answer to stdout and exits. It does leave a
        // conversation in agy's history, as `codex exec` leaves a rollout.
        Some(HeadlessSpec {
            command: self.detect_binary()?,
            args: vec!["-p".into(), prompt.to_string()],
            output_file: None,
        })
    }
    fn conflict_resolver(&self, prompt: &str) -> Option<ConflictResolveSpec> {
        // Headless, with every edit and git command it needs approved up front.
        Some(ConflictResolveSpec {
            command: self.detect_binary()?,
            args: vec![
                "-p".into(),
                prompt.to_string(),
                "--dangerously-skip-permissions".into(),
            ],
        })
    }
}

/// `[--dangerously-skip-permissions] [--model …]`, which every agy launch opens with.
fn agy_common_args(ctx: &AgentContext) -> Vec<String> {
    let mut args = enabled_option_args(&AgyPlugin, ctx);
    if let Some(model) = ctx.model.as_deref() {
        args.extend(AgyPlugin.model_args(model));
    }
    args
}

/// `agy [flags] --conversation <id>`.
fn agy_resume_args(ctx: &AgentContext, native_id: &str) -> Vec<String> {
    let mut args = agy_common_args(ctx);
    args.push("--conversation".to_string());
    args.push(native_id.to_string());
    args
}

/// The user's env with OSC 7501 status turned on — unless they set
/// [`AGY_OSC_ENV`] themselves. A relaunch replays the env a session persisted,
/// which already carries it, so it is never doubled up either.
fn agy_env(ctx: &AgentContext) -> Vec<(String, String)> {
    let mut env = ctx.extra_env.clone();
    if !env.iter().any(|(k, _)| k == AGY_OSC_ENV) {
        env.insert(0, (AGY_OSC_ENV.to_string(), "on".to_string()));
    }
    env
}

/// Arbitrary user-provided command. Requires explicit approval to launch.
pub struct CustomCommandPlugin;

impl AgentPlugin for CustomCommandPlugin {
    fn id(&self) -> &'static str {
        "custom_command"
    }
    fn display_name(&self) -> &'static str {
        "Custom Command"
    }
    fn supported_platforms(&self) -> &'static [&'static str] {
        ALL_PLATFORMS
    }
    fn detect_binary(&self) -> Option<String> {
        None
    }
    fn takes_ctrl_z(&self) -> bool {
        true
    }
    fn build_launch(&self, ctx: &AgentContext) -> Result<LaunchSpec> {
        let command = ctx
            .command
            .clone()
            .ok_or_else(|| anyhow!("custom_command requires a `command`"))?;
        let resolved = find_in_path(&command).unwrap_or(command);
        Ok(LaunchSpec {
            command: resolved,
            args: ctx.extra_args.clone(),
            env: ctx.extra_env.clone(),
            requires_approval: true,
        })
    }
}

/// The argv of every option toggle `ctx` enables, in the plugin's own order.
fn enabled_option_args(plugin: &dyn AgentPlugin, ctx: &AgentContext) -> Vec<String> {
    plugin
        .options()
        .iter()
        .filter(|o| ctx.opt(&o.key))
        .flat_map(|o| plugin.option_args(&o.key))
        .collect()
}

/// The `build_launch` shape shared by the CLI agents (codex/claude/opencode):
/// the detected binary, the enabled option flags (each has one, a danger
/// flag), then the user's extra args/env. These plugins' ids double as their
/// binary names.
fn cli_launch(plugin: &dyn AgentPlugin, ctx: &AgentContext) -> Result<LaunchSpec> {
    let command = plugin
        .detect_binary()
        .ok_or_else(|| anyhow!("`{}` binary not found in PATH", plugin.id()))?;
    let mut args = enabled_option_args(plugin, ctx);
    if let Some(model) = ctx.model.as_deref() {
        args.extend(plugin.model_args(model));
    }
    args.extend(ctx.extra_args.clone());
    Ok(LaunchSpec {
        command,
        args,
        env: ctx.extra_env.clone(),
        requires_approval: false,
    })
}

fn codex_fork_args(ctx: &AgentContext, native_id: &str, seed: &str, cwd: &Path) -> Vec<String> {
    // A persisted Codex conversation includes its original cwd. Without an
    // explicit override, `codex fork` restores that cwd even though the daemon
    // spawned the process in a new worktree: the TUI displays the source
    // directory and the agent edits and commits there. `-C` makes the session
    // manager's resolved fork destination win.
    let mut args = codex_subcommand_args(ctx, "fork", cwd);
    args.push(native_id.to_string());
    args.push(seed.to_string());
    args
}

/// `codex -C <cwd> resume [flags] <id>`. `-C` for the same reason as a fork:
/// the rollout remembers a cwd, and the session manager's is the one that holds.
fn codex_resume_args(ctx: &AgentContext, native_id: &str, cwd: &Path) -> Vec<String> {
    let mut args = codex_subcommand_args(ctx, "resume", cwd);
    args.push(native_id.to_string());
    args
}

/// `-C <cwd> <subcommand> [option flags] [-m <model>]`, the head both of
/// Codex's conversation-reloading launches share.
fn codex_subcommand_args(ctx: &AgentContext, subcommand: &str, cwd: &Path) -> Vec<String> {
    let mut args = vec![
        "-C".to_string(),
        cwd.to_string_lossy().into_owned(),
        subcommand.to_string(),
    ];
    args.extend(enabled_option_args(&CodexPlugin, ctx));
    if let Some(model) = ctx.model.as_deref() {
        args.extend(CodexPlugin.model_args(model));
    }
    args
}

/// `[option flags] [--model <m>] --resume <id>` — a fork appends
/// `--fork-session <seed>`, an in-place resume stops here.
fn claude_resume_args(ctx: &AgentContext, native_id: &str) -> Vec<String> {
    let mut args = enabled_option_args(&ClaudePlugin, ctx);
    if let Some(model) = ctx.model.as_deref() {
        args.extend(ClaudePlugin.model_args(model));
    }
    args.push("--resume".to_string());
    args.push(native_id.to_string());
    args
}

/// The interactive shell a "Shell" session runs. On Windows that is PowerShell
/// (7 if installed, else the inbox 5.1), not `%COMSPEC%` — which is `cmd.exe`
/// on every Windows host, whatever the user actually works in. `cmd.exe` stays
/// the last resort; any other shell (Git Bash, nushell…) is a custom command.
fn default_shell() -> String {
    if cfg!(target_os = "windows") {
        find_in_path("pwsh")
            .or_else(|| find_in_path("powershell"))
            .or_else(|| std::env::var("COMSPEC").ok())
            .unwrap_or_else(|| "cmd.exe".to_string())
    } else {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string())
    }
}

fn is_powershell(command: &str) -> bool {
    let stem = Path::new(command)
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase());
    matches!(stem.as_deref(), Some("pwsh" | "powershell"))
}

// ---- Model detection (which model each agent is configured to default to) ----
//
// All best-effort and display-only: the value only preselects the dropdown's
// "Default" entry, which launches with no model flag, so a stale or wrong read
// here never changes how a session actually starts (see `AgentContext::model`).

/// `$XDG_CONFIG_HOME`, else `~/.config`.
fn config_home() -> Option<PathBuf> {
    match std::env::var("XDG_CONFIG_HOME") {
        Ok(x) if !x.is_empty() => Some(PathBuf::from(x)),
        _ => Some(usage::home_dir()?.join(".config")),
    }
}

/// Claude's default model: `$ANTHROPIC_MODEL` wins (it overrides the CLI at
/// runtime), else the `"model"` field of `~/.claude/settings.json`.
fn detect_claude_model() -> Option<String> {
    if let Ok(m) = std::env::var("ANTHROPIC_MODEL") {
        let m = m.trim();
        if !m.is_empty() {
            return Some(m.to_string());
        }
    }
    let text = std::fs::read_to_string(usage::home_dir()?.join(".claude").join("settings.json"))
        .ok()?;
    parse_claude_settings_model(&text)
}

/// Codex's default model: the top-level `model` key of `~/.codex/config.toml`.
fn detect_codex_model() -> Option<String> {
    let text =
        std::fs::read_to_string(usage::home_dir()?.join(".codex").join("config.toml")).ok()?;
    parse_codex_config_model(&text)
}

/// opencode's default model: the `"model"` field of the user's global config.
/// opencode also reads project-local config and `$OPENCODE_CONFIG`, but the
/// daemon can't know the eventual cwd here, so the user default is the best
/// "current model" to preselect.
fn detect_opencode_model() -> Option<String> {
    let dir = config_home()?.join("opencode");
    for name in ["opencode.json", "opencode.jsonc"] {
        if let Ok(text) = std::fs::read_to_string(dir.join(name)) {
            if let Some(m) = parse_opencode_config_model(&text) {
                return Some(m);
            }
        }
    }
    None
}

/// pi's default model: `defaultModel` from its global settings, qualified with
/// `defaultProvider` when there is one (`--model` takes `provider/id`). pi also
/// reads a project-local `.pi/settings.json`, but the daemon can't know the
/// eventual cwd here, so the user default is the best "current model" to
/// preselect.
fn detect_pi_model() -> Option<String> {
    let text = std::fs::read_to_string(usage::pi_agent_dir()?.join("settings.json")).ok()?;
    parse_pi_settings_model(&text)
}

/// agy's default model: the `"model"` its `/model` picker saves to
/// `settings.json`. agy stores the label it showed (`Gemini 4 Argon (Medium)`),
/// which is also what the dropdown's "Default" entry should read.
fn detect_agy_model() -> Option<String> {
    let text = std::fs::read_to_string(usage::agy_data_dir()?.join("settings.json")).ok()?;
    parse_agy_settings_model(&text)
}

fn parse_agy_settings_model(json: &str) -> Option<String> {
    // Windows editors may save it with a BOM, which agy itself accepts.
    let v: serde_json::Value = serde_json::from_str(json.trim_start_matches('\u{feff}')).ok()?;
    non_empty(v.get("model")?.as_str()?)
}

/// Pull `defaultModel` (and `defaultProvider`) out of pi's `settings.json`.
fn parse_pi_settings_model(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let model = non_empty(v.get("defaultModel")?.as_str()?)?;
    match v.get("defaultProvider").and_then(|p| p.as_str()).and_then(non_empty) {
        // Already qualified (`anthropic/claude-sonnet-4-5`) — don't double it up.
        Some(_) if model.contains('/') => Some(model),
        Some(provider) => Some(format!("{provider}/{model}")),
        None => Some(model),
    }
}

/// Pull `"model"` out of Claude's `settings.json`.
fn parse_claude_settings_model(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    non_empty(v.get("model")?.as_str()?)
}

/// Pull the top-level `model = "…"` out of Codex's `config.toml` without a full
/// TOML parser: scan until the first table header, since a `model` under a
/// `[profiles.*]`/`[tui.*]` section is not the default one.
fn parse_codex_config_model(toml: &str) -> Option<String> {
    for raw in toml.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            break;
        }
        // Must be exactly the `model` key: after stripping it, the remainder has
        // to begin with `=` (so `model_reasoning_effort` and the like don't match).
        if let Some(rest) = line.strip_prefix("model") {
            let rest = rest.trim_start();
            if let Some(value) = rest.strip_prefix('=') {
                return toml_string_value(value);
            }
        }
    }
    None
}

/// The string inside a TOML `= "…"` / `= '…'` assignment, ignoring any trailing
/// inline comment. Returns `None` for non-string values (which we don't expect
/// for `model`).
fn toml_string_value(s: &str) -> Option<String> {
    let s = s.trim();
    let mut chars = s.chars();
    let quote = match chars.next()? {
        q @ ('"' | '\'') => q,
        _ => return None,
    };
    let rest = &s[quote.len_utf8()..];
    let end = rest.find(quote)?;
    non_empty(&rest[..end])
}

/// Pull `"model"` out of an opencode config, tolerating JSONC comments.
fn parse_opencode_config_model(text: &str) -> Option<String> {
    let stripped = strip_jsonc_comments(text);
    let v: serde_json::Value = serde_json::from_str(&stripped).ok()?;
    non_empty(v.get("model")?.as_str()?)
}

/// Strip `//` and `/* */` comments from JSONC, leaving comment-looking sequences
/// *inside* strings alone (so a `"https://…"` value survives).
pub(super) fn strip_jsonc_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let c = bytes[i];
        if in_string {
            out.push(c as char);
            if c == b'\\' && i + 1 < bytes.len() {
                out.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if c == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' => {
                in_string = true;
                out.push('"');
                i += 1;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            _ => {
                out.push(c as char);
                i += 1;
            }
        }
    }
    out
}

// ---- Codex model enumeration (`codex app-server`, `model/list`) ----

/// Ask Codex's app server for the picker-visible catalog used by `/model`.
///
/// The server is a long-lived JSONL process, so this cannot use `run_capture`:
/// initialize the connection, page through `model/list`, then terminate it once
/// all pages arrive. Empty on an absent/older Codex, protocol error or timeout;
/// the dialog still retains its detected default and "Custom…" escape hatch.
fn list_codex_models(binary: Option<&str>) -> Vec<AgentModel> {
    let Some(bin) = binary else {
        return Vec::new();
    };

    let mut child = match super::agent_command(bin, &["app-server".to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return Vec::new(),
    };
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Vec::new();
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Vec::new();
    };

    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) {
                if tx.send(message).is_err() {
                    break;
                }
            }
        }
    });

    let result = (|| {
        write_json_line(
            &mut stdin,
            &serde_json::json!({
                "method": "initialize",
                "id": 0,
                "params": {
                    "clientInfo": {
                        "name": "agent_session_manager",
                        "title": "Agent Session Manager",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
        )?;
        write_json_line(
            &mut stdin,
            &serde_json::json!({ "method": "initialized", "params": {} }),
        )?;

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut request_id = 1_i64;
        let mut cursor: Option<String> = None;
        let mut models = Vec::new();

        loop {
            let mut params = serde_json::json!({
                "limit": 100,
                "includeHidden": false
            });
            if let Some(cursor) = &cursor {
                params["cursor"] = serde_json::Value::String(cursor.clone());
            }
            write_json_line(
                &mut stdin,
                &serde_json::json!({
                    "method": "model/list",
                    "id": request_id,
                    "params": params
                }),
            )?;

            let response = loop {
                let remaining = deadline.checked_duration_since(Instant::now())?;
                let message = rx.recv_timeout(remaining).ok()?;
                if message.get("id").and_then(|id| id.as_i64()) == Some(request_id) {
                    break message;
                }
            };
            if response.get("error").is_some() {
                return None;
            }

            let (page, next_cursor) = parse_codex_model_page(response.get("result")?)?;
            for model in page {
                if !models.iter().any(|existing: &AgentModel| existing.id == model.id) {
                    models.push(model);
                }
            }
            let Some(next_cursor) = next_cursor else {
                return Some(models);
            };
            cursor = Some(next_cursor);
            request_id += 1;
        }
    })();

    // Closing stdin and killing the long-lived server both unblock its stdout
    // reader. Always reap it so a model-dropdown request cannot leak a process.
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    result.unwrap_or_default()
}

fn write_json_line(stdin: &mut impl Write, value: &serde_json::Value) -> Option<()> {
    serde_json::to_writer(&mut *stdin, value).ok()?;
    stdin.write_all(b"\n").ok()?;
    stdin.flush().ok()
}

/// Parse one `model/list` result. Use `model` as the CLI flag value (falling
/// back to `id` for older catalogs) and `displayName` as the friendly label.
fn parse_codex_model_page(
    result: &serde_json::Value,
) -> Option<(Vec<AgentModel>, Option<String>)> {
    let models = result
        .get("data")?
        .as_array()?
        .iter()
        .filter(|entry| entry.get("hidden").and_then(|v| v.as_bool()) != Some(true))
        .filter_map(|entry| {
            let id = entry
                .get("model")
                .and_then(|v| v.as_str())
                .or_else(|| entry.get("id").and_then(|v| v.as_str()))
                .and_then(non_empty)?;
            let label = entry
                .get("displayName")
                .and_then(|v| v.as_str())
                .and_then(non_empty)
                .unwrap_or_else(|| id.clone());
            Some(AgentModel { id, label })
        })
        .collect();
    let cursor = result
        .get("nextCursor")
        .and_then(|v| v.as_str())
        .and_then(non_empty);
    Some((models, cursor))
}

// ---- opencode model enumeration (`opencode models`) ----

/// List opencode's available models by running `opencode models`. Empty on any
/// failure (missing binary, error exit, timeout) — the dropdown then falls back
/// to the detected default plus a free-text "Custom…".
fn list_opencode_models(binary: Option<&str>) -> Vec<AgentModel> {
    let Some(bin) = binary else {
        return Vec::new();
    };
    let cmd = super::agent_command(bin, &["models".to_string()]);
    match run_capture(cmd, Duration::from_secs(10)) {
        Some(out) => parse_opencode_models_output(&out),
        None => Vec::new(),
    }
}

/// Parse `opencode models` stdout: one `provider/model` per line.
fn parse_opencode_models_output(stdout: &str) -> Vec<AgentModel> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && l.contains('/') && !l.contains(char::is_whitespace))
        .map(AgentModel::plain)
        .collect()
}

// ---- pi model enumeration (`pi --list-models`) ----

/// List the models pi can reach on this host by running `pi --list-models`: the
/// catalogs in its `models-store.json`, for the providers it has a login for.
/// Empty on any failure (missing binary, error exit, timeout) — the dropdown
/// then falls back to the detected default plus a free-text "Custom…".
fn list_pi_models(binary: Option<&str>) -> Vec<AgentModel> {
    let Some(bin) = binary else {
        return Vec::new();
    };
    let cmd = super::agent_command(bin, &["--list-models".to_string()]);
    // Current versions only read the stored catalogs, but older ones refresh them
    // over the network first, with a 15s bound; allow for that plus startup.
    match run_capture(cmd, Duration::from_secs(25)) {
        Some(out) => parse_pi_models_output(&out),
        None => Vec::new(),
    }
}

/// How long a refreshed catalog counts as current. Covers several clients (or
/// dialogs) asking at about the same time.
const PI_REFRESH_TTL: Duration = Duration::from_secs(60);

/// Have pi ask every provider it is logged into for its models, which updates
/// pi's own `models-store.json`, and return them. The stored list on failure.
fn refresh_pi_models(binary: Option<&str>) -> Vec<AgentModel> {
    static REFRESHED: Mutex<Option<Instant>> = Mutex::new(None);
    let Some(bin) = binary else {
        return Vec::new();
    };
    // Held throughout, so that concurrent requests share one refresh.
    let mut refreshed = REFRESHED.lock().unwrap_or_else(|e| e.into_inner());
    if refreshed.is_none_or(|at| at.elapsed() >= PI_REFRESH_TTL) {
        if let Some(report) = run_pi_model_refresh(bin) {
            for (provider, error) in &report.errors {
                tracing::warn!(%provider, %error, "pi could not refresh a model catalog");
            }
            *refreshed = Some(Instant::now());
            return report.models;
        }
        tracing::warn!("refreshing pi's model catalogs failed; using the stored list");
    }
    list_pi_models(binary)
}

#[derive(Debug, PartialEq)]
struct PiModelReport {
    models: Vec<AgentModel>,
    /// Providers whose catalog could not be refreshed, with pi's reason. Their
    /// models are still listed, from the last good catalog.
    errors: Vec<(String, String)>,
}

/// Run `pi_models.js` inside pi (see there for why it takes a script).
fn run_pi_model_refresh(bin: &str) -> Option<PiModelReport> {
    // Also pi's cwd, so that no project's `.pi` settings apply.
    let dir = std::env::temp_dir().join(format!("asm-pi-models-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).ok()?;
    let script = dir.join("pi_models.js");
    let out = std::fs::write(&script, include_str!("pi_models.js"))
        .ok()
        .and_then(|()| {
            let mut cmd = super::agent_command(
                bin,
                &[
                    // The script loads the user's extensions itself.
                    "--no-extensions".to_string(),
                    "-e".to_string(),
                    script.to_string_lossy().into_owned(),
                    // Never reached: the script exits first. It is what keeps pi
                    // from opening its TUI or waiting for a prompt.
                    "--list-models".to_string(),
                ],
            );
            cmd.current_dir(&dir);
            // Well past the script's own 15s bound: killing pi while it renews
            // an OAuth login could lose the new token.
            run_capture(cmd, Duration::from_secs(40))
        });
    let _ = std::fs::remove_dir_all(&dir);
    parse_pi_model_report(&out?)
}

/// Find the script's report in pi's stdout, which extensions may write to too.
fn parse_pi_model_report(stdout: &str) -> Option<PiModelReport> {
    let report = stdout.lines().rev().find_map(|line| {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        v["asm_pi_models"].is_array().then_some(v)
    })?;
    let models = report["asm_pi_models"]
        .as_array()?
        .iter()
        .filter_map(|m| {
            let (provider, id) = (m["provider"].as_str()?, m["id"].as_str()?);
            Some(AgentModel::plain(&format!("{provider}/{id}")))
        })
        .collect();
    let errors = report["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let text = |key: &str| Some(e[key].as_str()?.to_string());
            Some((text("provider")?, text("message")?))
        })
        .collect();
    Some(PiModelReport { models, errors })
}

/// Parse `pi --list-models` stdout: a padded table whose rows are
/// `provider  model  context  max-out  thinking  images`. Only the provider and
/// model matter — joined into the `provider/id` form `--model` takes.
///
/// The `thinking`/`images` columns are the anchor: they are always `yes`/`no`,
/// which the header row and pi's "no models available" advice are not, so a
/// column count alone can't mistake either for a model.
fn parse_pi_models_output(stdout: &str) -> Vec<AgentModel> {
    stdout
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            let [provider, model, _context, _max_out, thinking, images] = cols[..] else {
                return None;
            };
            let flag = |c: &str| c == "yes" || c == "no";
            (flag(thinking) && flag(images))
                .then(|| AgentModel::plain(&format!("{provider}/{model}")))
        })
        .collect()
}

// ---- agy model enumeration (`agy models`) ----

/// List the models this agy account can use by running `agy models`. Empty on
/// any failure (missing binary, signed out, timeout) — the dropdown then falls
/// back to the detected default plus a free-text "Custom…".
fn list_agy_models(binary: Option<&str>) -> Vec<AgentModel> {
    let Some(bin) = binary else {
        return Vec::new();
    };
    let cmd = super::agent_command(bin, &["models".to_string()]);
    // It asks the server, so allow for a slow network as well as startup.
    match run_capture(cmd, Duration::from_secs(20)) {
        Some(out) => parse_agy_models_output(&out),
        None => Vec::new(),
    }
}

/// Parse `agy models` stdout: one `<id>\t<label>` row per model. Its spinner
/// goes to stderr, and anything without the tab is not a row.
fn parse_agy_models_output(stdout: &str) -> Vec<AgentModel> {
    stdout
        .lines()
        .filter_map(|line| {
            let (id, label) = line.split_once('\t')?;
            let (id, label) = (id.trim(), label.trim());
            if id.is_empty() || id.contains(char::is_whitespace) {
                return None;
            }
            Some(AgentModel {
                id: id.to_string(),
                label: if label.is_empty() { id } else { label }.to_string(),
            })
        })
        .collect()
}

/// Run a command and capture its stdout as a UTF-8 string, killing it if it runs
/// past `timeout`. `None` on spawn failure or timeout. Used off the async runtime.
fn run_capture(cmd: Command, timeout: Duration) -> Option<String> {
    run_capture_with_status(cmd, timeout).map(|(_, out)| out)
}

/// Like [`run_capture`], but also requires a zero exit status.
pub(super) fn run_capture_ok(cmd: Command, timeout: Duration) -> Option<String> {
    let (ok, out) = run_capture_with_status(cmd, timeout)?;
    ok.then_some(out)
}

fn run_capture_with_status(mut cmd: Command, timeout: Duration) -> Option<(bool, String)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        let _ = tx.send(s);
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    // The reader finishes once the pipe closes (on exit or kill).
    let out = rx.recv_timeout(Duration::from_secs(1)).ok();
    let _ = reader.join();
    Some((status?.success(), out?))
}

/// `Some(trimmed)` if a string has non-whitespace content, else `None`.
fn non_empty(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_with_model(model: &str) -> AgentContext {
        AgentContext {
            model: Some(model.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn model_args_per_agent() {
        assert_eq!(ClaudePlugin.model_args("opus"), vec!["--model", "opus"]);
        assert_eq!(OpencodePlugin.model_args("a/b"), vec!["--model", "a/b"]);
        assert_eq!(CodexPlugin.model_args("gpt-5"), vec!["-m", "gpt-5"]);
        assert_eq!(PiPlugin.model_args("a/b"), vec!["--model", "a/b"]);
        // A plain shell has no model selector.
        assert!(ShellPlugin.model_args("x").is_empty());
        assert!(!ShellPlugin.supports_models());
    }

    #[test]
    fn seed_prompt_encoding_is_per_agent() {
        // Claude and Codex read a bare positional as the opening message.
        assert_eq!(ClaudePlugin.seed_prompt_args("read the brief"), Some(vec!["read the brief".into()]));
        assert_eq!(CodexPlugin.seed_prompt_args("read the brief"), Some(vec!["read the brief".into()]));
        // opencode's positional is a project *directory*: a bare prompt would be
        // taken as a path and the launch would die with "Failed to change
        // directory to …", so its seed must go through `--prompt`.
        assert_eq!(
            OpencodePlugin.seed_prompt_args("read the brief"),
            Some(vec!["--prompt".into(), "read the brief".into()])
        );
        // pi reads trailing positionals as the opening message, like Claude/Codex.
        assert_eq!(PiPlugin.seed_prompt_args("read the brief"), Some(vec!["read the brief".into()]));
        // agy has no positional prompt; `-i` sends one and stays interactive.
        assert_eq!(
            AgyPlugin.seed_prompt_args("read the brief"),
            Some(vec!["-i".into(), "read the brief".into()])
        );
        // A shell must not be seeded at all — it would run the brief as a script.
        assert_eq!(ShellPlugin.seed_prompt_args("read the brief"), None);
    }

    #[test]
    fn build_launch_injects_model_after_danger_flag() {
        // Skipping detect_binary-dependent asserts when the CLI is absent: the
        // arg ordering is what we care about, and that needs the binary present.
        if ClaudePlugin.detect_binary().is_none() {
            return;
        }
        let spec = ClaudePlugin.build_launch(&ctx_with_model("sonnet")).unwrap();
        let i = spec.args.iter().position(|a| a == "--model").expect("has --model");
        assert_eq!(spec.args[i + 1], "sonnet");
    }

    #[test]
    fn build_launch_without_model_has_no_flag() {
        if ClaudePlugin.detect_binary().is_none() {
            return;
        }
        let spec = ClaudePlugin.build_launch(&AgentContext::default()).unwrap();
        assert!(!spec.args.iter().any(|a| a == "--model"));
    }

    #[test]
    fn claude_fork_puts_model_before_resume() {
        if ClaudePlugin.detect_binary().is_none() {
            return;
        }
        let spec = ClaudePlugin
            .build_fork(&ctx_with_model("opus"), "conv-1", "hi", Path::new("/workspace/fork"))
            .unwrap()
            .unwrap();
        let model_at = spec.args.iter().position(|a| a == "--model").unwrap();
        let resume_at = spec.args.iter().position(|a| a == "--resume").unwrap();
        assert!(model_at < resume_at, "model flag must precede --resume");
        assert_eq!(spec.args[model_at + 1], "opus");
    }

    #[test]
    fn codex_fork_forces_the_resolved_cwd_and_puts_model_before_positionals() {
        let args = codex_fork_args(
            &ctx_with_model("gpt-x"),
            "conv-1",
            "hi",
            Path::new("/workspace/fork"),
        );
        // `codex -C <new-worktree> fork -m <model> <id> <seed>`: the explicit
        // cwd overrides the source conversation's persisted cwd, and -m remains
        // before the id/seed positionals.
        let m = args.iter().position(|a| a == "-m").unwrap();
        let id = args.iter().position(|a| a == "conv-1").unwrap();
        assert_eq!(&args[..3], ["-C", "/workspace/fork", "fork"]);
        assert!(m < id);
        assert_eq!(args[m + 1], "gpt-x");
    }

    #[test]
    fn pi_read_only_option_swaps_the_tool_set() {
        // Off (the default): pi launches with its own tool set, no allowlist.
        assert!(pi_launch_args(&AgentContext::default()).is_empty());

        let ctx = AgentContext {
            options: vec![("read_only".into(), true)],
            model: Some("anthropic/claude-sonnet-4-5".into()),
            ..Default::default()
        };
        let args = pi_launch_args(&ctx);
        let tools = args.iter().position(|a| a == "--tools").expect("has --tools");
        // No edit/write/bash in the allowlist — that is the point of the toggle.
        assert_eq!(args[tools + 1], "read,grep,find,ls");
        let model = args.iter().position(|a| a == "--model").unwrap();
        assert!(tools < model, "tool set precedes the model flag: {args:?}");
    }

    #[test]
    fn pi_launch_never_requires_approval() {
        if PiPlugin.detect_binary().is_none() {
            return;
        }
        assert!(!PiPlugin.build_launch(&AgentContext::default()).unwrap().requires_approval);
    }

    #[test]
    fn pi_fork_passes_the_origin_id_then_the_seed() {
        let args = pi_fork_args(&ctx_with_model("openai/gpt-4o"), "conv-1", "hi");
        let fork_at = args.iter().position(|a| a == "--fork").unwrap();
        let model_at = args.iter().position(|a| a == "--model").unwrap();
        assert!(model_at < fork_at, "model flag must precede --fork: {args:?}");
        // `--fork <id>` then the opening message, which pi reads as a positional.
        assert_eq!(args[fork_at + 1], "conv-1");
        assert_eq!(args[fork_at + 2], "hi");
        // No `-C`-style cwd override, unlike Codex: pi roots the forked session
        // at this process's cwd, which is already the destination worktree.
        assert!(!args.iter().any(|a| a.starts_with('/')), "{args:?}");
    }

    /// An in-place resume reloads the conversation under its own id and opens
    /// waiting: no fork flag, no seed prompt — and the session's flags intact.
    #[test]
    fn resume_reloads_the_conversation_without_forking_or_prompting() {
        let skip = AgentContext {
            options: vec![("skip_permissions".into(), true)],
            model: Some("opus".into()),
            ..Default::default()
        };
        assert_eq!(
            claude_resume_args(&skip, "conv-1"),
            ["--dangerously-skip-permissions", "--model", "opus", "--resume", "conv-1"]
        );

        let bypass = AgentContext {
            options: vec![("bypass_approvals".into(), true)],
            model: Some("gpt-x".into()),
            ..Default::default()
        };
        assert_eq!(
            codex_resume_args(&bypass, "conv-2", Path::new("/w")),
            [
                "-C",
                "/w",
                "resume",
                "--dangerously-bypass-approvals-and-sandbox",
                "-m",
                "gpt-x",
                "conv-2"
            ]
        );

        let read_only = AgentContext {
            options: vec![("read_only".into(), true)],
            ..Default::default()
        };
        assert_eq!(
            pi_resume_args(&read_only, "conv-3"),
            ["--tools", PI_READ_ONLY_TOOLS, "--session", "conv-3"]
        );

        let agy = AgentContext {
            options: vec![("skip_permissions".into(), true)],
            model: Some("gemini-4-argon-high".into()),
            ..Default::default()
        };
        assert_eq!(
            agy_resume_args(&agy, "conv-4"),
            [
                "--dangerously-skip-permissions",
                "--model",
                "gemini-4-argon-high",
                "--conversation",
                "conv-4"
            ]
        );

        // No conversation to reload: the caller relaunches these fresh.
        for plugin in [&ShellPlugin as &dyn AgentPlugin, &OpencodePlugin, &CustomCommandPlugin] {
            assert!(plugin
                .build_resume(&AgentContext::default(), "x", Path::new("/w"))
                .is_none());
        }
    }

    /// Each option is spelled once, in `option_args`; the launch lines are built
    /// from it, which is what lets a persisted line be read back for it.
    #[test]
    fn agy_launch_turns_on_its_status_reports_without_overriding_the_user() {
        let ctx = AgentContext {
            options: vec![("skip_permissions".into(), true)],
            model: Some("Gemini 3.8 Flash (Low)".into()),
            extra_args: vec!["-i".into(), "read the brief".into()],
            extra_env: vec![("K".into(), "V".into())],
            ..Default::default()
        };
        let mut args = agy_common_args(&ctx);
        args.extend(ctx.extra_args.clone());
        // Flags first; the seed (a fork's `-i`) rides along after them.
        assert_eq!(
            args,
            [
                "--dangerously-skip-permissions",
                "--model",
                "Gemini 3.8 Flash (Low)",
                "-i",
                "read the brief"
            ]
        );
        assert_eq!(
            agy_env(&ctx),
            [("AGY_CLI_OSC7501".into(), "on".into()), ("K".into(), "V".into())]
        );
        // A user's own setting wins, and a relaunch's persisted env isn't doubled.
        let off = AgentContext {
            extra_env: vec![("AGY_CLI_OSC7501".into(), "off".into())],
            ..Default::default()
        };
        assert_eq!(agy_env(&off), off.extra_env);
        let replayed = AgentContext {
            extra_env: agy_env(&AgentContext::default()),
            ..Default::default()
        };
        assert_eq!(agy_env(&replayed).len(), 1);
    }

    #[test]
    fn agy_forks_by_brief_and_summarizes_headless() {
        // `/fork` takes no opening message, so there is no native fork to offer.
        assert!(AgyPlugin
            .build_fork(&AgentContext::default(), "x", "seed", Path::new("/w"))
            .is_none());
        assert!(!AgyPlugin.attention_uses_screen());
        assert!(!AgyPlugin.bell_means_attention());
        if let Some(h) = AgyPlugin.headless("summarize", Path::new("/dev/null")) {
            assert_eq!(h.args, ["-p", "summarize"]);
            assert!(h.output_file.is_none());
        }
    }

    #[test]
    fn parse_agy_settings_reads_the_saved_model() {
        assert_eq!(
            parse_agy_settings_model(
                "\u{feff}{\"model\": \"Gemini 4 Argon (Medium)\", \"trustedWorkspaces\": []}"
            )
            .as_deref(),
            Some("Gemini 4 Argon (Medium)")
        );
        // Never picked one: agy uses its built-in default.
        assert_eq!(parse_agy_settings_model(r#"{"trustedWorkspaces": ["/w"]}"#), None);
        assert_eq!(parse_agy_settings_model(r#"{"model": "  "}"#), None);
        assert_eq!(parse_agy_settings_model("not json"), None);
    }

    #[test]
    fn parse_agy_models_reads_id_and_label_rows() {
        let out = "gemini-4-carbon-medium\tGemini 4 Carbon (Medium)\n\
                   gemini-pro-orchestrator\tOrchestrator (Carbon)\n\
                   Fetching available models...\n\
                   bare-id\t\n";
        let models = parse_agy_models_output(out);
        let pairs: Vec<_> = models.iter().map(|m| (m.id.as_str(), m.label.as_str())).collect();
        assert_eq!(
            pairs,
            [
                ("gemini-4-carbon-medium", "Gemini 4 Carbon (Medium)"),
                ("gemini-pro-orchestrator", "Orchestrator (Carbon)"),
                ("bare-id", "bare-id"),
            ]
        );
        assert!(parse_agy_models_output("").is_empty());
    }

    #[test]
    fn every_option_has_the_flag_its_launch_line_carries() {
        for plugin in all() {
            for option in plugin.options() {
                let flag = plugin.option_args(&option.key);
                assert!(!flag.is_empty(), "{}:{} has no flag", plugin.id(), option.key);
                let ctx = AgentContext {
                    options: vec![(option.key.clone(), true)],
                    ..Default::default()
                };
                assert_eq!(enabled_option_args(plugin.as_ref(), &ctx), flag);
            }
        }
    }

    #[test]
    fn pi_headless_keeps_the_summarizer_out_of_the_session_store() {
        // The caller runs this in a throwaway directory, so a saved session would
        // leave a session dir named after a temp path that no longer exists.
        let args = pi_headless_args("summarize this");
        assert_eq!(args, vec!["-p", "--no-session", "summarize this"]);
    }

    #[test]
    fn parse_pi_settings_qualifies_the_model_with_its_provider() {
        assert_eq!(
            parse_pi_settings_model(r#"{"defaultProvider":"anthropic","defaultModel":"claude-sonnet-4-5"}"#)
                .as_deref(),
            Some("anthropic/claude-sonnet-4-5")
        );
        // Already qualified — not doubled up.
        assert_eq!(
            parse_pi_settings_model(r#"{"defaultProvider":"openai","defaultModel":"openai/gpt-4o"}"#)
                .as_deref(),
            Some("openai/gpt-4o")
        );
        // Model alone is still usable: `--model` takes a bare pattern too.
        assert_eq!(
            parse_pi_settings_model(r#"{"defaultModel":"sonnet"}"#).as_deref(),
            Some("sonnet")
        );
        assert_eq!(parse_pi_settings_model(r#"{"theme":"dark"}"#), None);
        assert_eq!(parse_pi_settings_model("not json"), None);
    }

    #[test]
    fn parse_pi_models_reads_the_table_and_skips_its_header() {
        let out = "\
provider   model              context  max-out  thinking  images
anthropic  claude-sonnet-4-5  200K     64K      yes       yes
openai     gpt-4o             128K     16K      no        yes
";
        let ids: Vec<_> = parse_pi_models_output(out)
            .iter()
            .map(|m| m.id.clone())
            .collect();
        assert_eq!(ids, vec!["anthropic/claude-sonnet-4-5", "openai/gpt-4o"]);
    }

    #[test]
    fn pi_model_report_is_found_among_other_output() {
        let out = concat!(
            "an extension's own chatter\n",
            "{\"unrelated\":true}\n",
            r#"{"asm_pi_models":[{"provider":"ollama-cloud","id":"glm-5.4"},{"provider":"openrouter","id":"z-ai/glm-5"}],"errors":[{"provider":"deepseek","message":"timed out"}]}"#,
            "\nmore chatter\n",
        );
        let report = parse_pi_model_report(out).expect("report");
        let ids: Vec<&str> = report.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["ollama-cloud/glm-5.4", "openrouter/z-ai/glm-5"]);
        assert_eq!(report.errors, [("deepseek".to_string(), "timed out".to_string())]);

        // Nothing logged in is a report of no models, not a failed refresh.
        let none = parse_pi_model_report(r#"{"asm_pi_models":[],"errors":[]}"#).expect("report");
        assert!(none.models.is_empty());
        // What an older pi prints when it can't load the script.
        assert_eq!(parse_pi_model_report("provider  model  context\n"), None);
    }

    #[test]
    fn parse_pi_models_ignores_advice_when_nothing_is_logged_in() {
        // What `pi --list-models` actually prints with no provider configured.
        let out = "No models available. Use /login to log into a provider via OAuth or API key. See:\n  /x/docs/providers.md\n";
        assert!(parse_pi_models_output(out).is_empty());
    }

    #[test]
    fn parse_claude_settings_reads_model() {
        assert_eq!(
            parse_claude_settings_model(r#"{"model":"opus[1m]","other":1}"#).as_deref(),
            Some("opus[1m]")
        );
        assert_eq!(parse_claude_settings_model(r#"{"other":1}"#), None);
        assert_eq!(parse_claude_settings_model(r#"{"model":""}"#), None);
        assert_eq!(parse_claude_settings_model("not json"), None);
    }

    #[test]
    fn parse_codex_config_reads_top_level_model() {
        let toml = "model = \"gpt-5.6-sol\"\nmodel_reasoning_effort = \"xhigh\"\n[tui]\nmodel = \"nope\"\n";
        assert_eq!(parse_codex_config_model(toml).as_deref(), Some("gpt-5.6-sol"));
        // `model_reasoning_effort` must not be mistaken for `model`.
        assert_eq!(
            parse_codex_config_model("model_reasoning_effort = \"high\"\n"),
            None
        );
        // A trailing inline comment is ignored.
        assert_eq!(
            parse_codex_config_model("model = 'o3' # default\n").as_deref(),
            Some("o3")
        );
        // A `model` under a section is not the default.
        assert_eq!(parse_codex_config_model("[profiles.x]\nmodel = \"z\"\n"), None);
    }

    #[test]
    fn parse_opencode_config_tolerates_jsonc() {
        let jsonc = "{\n  // a comment with a // slash\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"model\": \"anthropic/claude-x\" /* inline */\n}\n";
        assert_eq!(
            parse_opencode_config_model(jsonc).as_deref(),
            Some("anthropic/claude-x")
        );
        // No model set (the real default on this box) → None.
        assert_eq!(
            parse_opencode_config_model("{ \"$schema\": \"https://opencode.ai/config.json\" }"),
            None
        );
    }

    #[test]
    fn strip_jsonc_keeps_urls_inside_strings() {
        let s = strip_jsonc_comments("{\"u\":\"https://x/y\"}");
        assert!(s.contains("https://x/y"), "url survived: {s}");
    }

    #[test]
    fn parse_opencode_models_filters_to_provider_slash_model() {
        let out = "opencode/big-pickle\nollama-cloud/glm-5\n\n  \nsome header line\n";
        let models = parse_opencode_models_output(out);
        let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["opencode/big-pickle", "ollama-cloud/glm-5"]);
    }

    #[test]
    fn parse_codex_model_list_uses_cli_ids_and_display_names() {
        let result = serde_json::json!({
            "data": [
                {
                    "id": "catalog-entry-1",
                    "model": "gpt-5.4",
                    "displayName": "GPT-5.4",
                    "hidden": false,
                    "isDefault": true
                },
                {
                    "id": "gpt-5.4-mini",
                    "displayName": null,
                    "hidden": false
                },
                {
                    "id": "internal-model",
                    "displayName": "Internal",
                    "hidden": true
                },
                {
                    "id": "",
                    "displayName": "Invalid"
                }
            ],
            "nextCursor": "page-2"
        });
        let (models, cursor) = parse_codex_model_page(&result).unwrap();
        assert_eq!(cursor.as_deref(), Some("page-2"));
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gpt-5.4");
        assert_eq!(models[0].label, "GPT-5.4");
        assert_eq!(models[1].id, "gpt-5.4-mini");
        assert_eq!(models[1].label, "gpt-5.4-mini");
    }

    #[cfg(unix)]
    #[test]
    fn codex_models_uses_initialized_app_server_and_follows_pages() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("asm-codex-models-{}", uuid::Uuid::new_v4()));
        let binary = dir.join("codex");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &binary,
            r#"#!/bin/sh
state=0
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) state=1 ;;
    *'"method":"initialized"'*) [ "$state" = 1 ] || exit 2; state=2 ;;
    *'"method":"model/list"'*)
      [ "$state" = 2 ] || exit 3
      case "$line" in
        *'"cursor":"page-2"'*)
          printf '%s\n' '{"id":2,"result":{"data":[{"id":"gpt-b","displayName":"GPT B"}],"nextCursor":null}}'
          exit 0
          ;;
        *)
          printf '%s\n' '{"id":1,"result":{"data":[{"id":"gpt-a","displayName":"GPT A"}],"nextCursor":"page-2"}}'
          ;;
      esac
      ;;
  esac
done
"#,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&binary).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&binary, permissions).unwrap();

        let models = list_codex_models(binary.to_str());
        let _ = std::fs::remove_dir_all(&dir);

        let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["gpt-a", "gpt-b"]);
        assert_eq!(models[0].label, "GPT A");
        assert_eq!(models[1].label, "GPT B");
    }
}
