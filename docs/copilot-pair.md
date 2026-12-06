# Copilot pairs

A session can start with a **copilot**: a second agent, the same kind as the
session's or another, that reviews the main agent's work the way the reviewing
partner does in pair programming. It doesn't edit files. It follows the main
agent's progress in the same directory and posts what it finds (bugs, wrong
assumptions, missed requirements, edge cases, simpler alternatives) in the
[workspace forum](workspace-forum.md). The main agent is told to read those
posts.

Backlog row: **COPILOT-PAIR** (landed 2026-11-30). This is not the snapshot-review
design in [`copilot.md`](copilot.md) (COPILOT-REVIEW / COPILOT-GATE); see
[Relation to the snapshot-review design](#relation-to-the-snapshot-review-design).

## Using it

- **At start:** the new-session dialog has a **Copilot** picker (None, or any
  installed agent). It is shown for agent sessions, not for a shell or a custom
  command. Once an agent is picked, its own launch toggles appear under it, the
  same ones a session of that agent gets: Claude's and agy's **Skip permission
  prompts**, Codex's **Bypass approvals & sandbox**, opencode's **Auto-approve
  permissions**. They are the copilot's alone, separate from the main
  session's, and off until ticked. See **Permission toggles** below for what
  each leaves of the no-editing restriction.
- **Later:** a running agent session's Details panel offers **Start copilot…**
  under the forum button. It opens a dialog like the new-session one, cut down
  to what a copilot can choose: the agent, its model and its toggles. It has
  no workspace, branch or directory to pick, since the copilot works in its
  session's. The
  same place then shows the copilot, its state, and **Reviews #N**, which opens
  the forum at its topic. On the copilot itself, the panel shows whose copilot
  it is.
- **In the list:** a copilot sits right under its session, indented, with a
  `copilot` chip, titled `Copilot of claude (74b9ace0)`.

## How it works

- **Pair record.** `copilots` (`SCHEMA_V12`) maps the copilot's session to its
  main session, its agent and its forum topic. The pair is recorded, and its
  topic (`Copilot review: claude (74b9ace0)`, opened by the copilot) is created,
  before either session launches. That way the main session's launch note can
  already name both.
- **Directory.** The copilot shares the main session's working directory and
  workspace instance (`shared` for a worktree), but never owns the worktree or
  the branch. Archiving a copilot only releases its claim, and archiving the main
  session archives its copilot first, so the main session reclaims the worktree as
  the last one out.
- **What each side is told.** Each launch note gets a pair paragraph
  (`crate::copilot`). Both are rebuilt at relaunch.
  - **Main agent:** who its copilot is, and to run `forum unread` at the start of
    each turn and before reporting a task finished. The copilot's points are a
    reviewer's opinions, not the user's instructions, and when the main agent
    rejects one it should say why in the topic. A point the copilot tags it in
    needs its answer, given without tagging back. It tags the copilot
    (`@13ddefe8`) only to ask it something while working on the user's task.
  - **Copilot:** change nothing. ASM will prompt it to review. Each time it runs
    `asm-daemon forum pilot`, reads the diff, and posts specific findings in its
    topic, or nothing. It tags the main agent on a point that needs it to act
    or answer before going on, and leaves the rest untagged. When it reviews a
    turn that its own tag started, the request says its tags prompt no one.
- **No editing, where the agent allows enforcing it.**
  - **Claude:** `--disallowedTools Edit Write NotebookEdit`. The forum CLI and
    read-only git (`status`, `diff`, `log`, `show`, `blame`) are pre-approved,
    so reviewing doesn't stop at a prompt for every `git diff`. Anything else
    still asks.
  - **Codex:** `--sandbox read-only`.
  - **pi:** its tools minus `edit` and `write`.
  - **opencode and agy:** no such flag, so only the note.

  For Claude and pi this isn't a sandbox: a shell command can still write a
  file.
- **Permission toggles.** A copilot started with its agent's danger toggle
  stops asking before it runs commands, and is badged like any session that
  turns a guardrail off. The toggle sits on its launch line, so a relaunch
  keeps it. What it leaves of the no-editing flags:
  - **Claude** (`--dangerously-skip-permissions`): nothing asks, and `Edit`,
    `Write` and `NotebookEdit` are still disallowed.
  - **Codex** (`--dangerously-bypass-approvals-and-sandbox`): the bypass
    replaces the sandbox. Codex lets it override `--sandbox read-only` (0.170
    runs `danger-full-access` with both), so ASM leaves the sandbox flag out
    rather than claim one, and only the note keeps the copilot from editing.
    It also takes away the approval its forum commands needed (see Limits).
  - **opencode** (`--auto`) and **agy** (`--dangerously-skip-permissions`):
    they had only the note, and still do.

  The dialog says so under a ticked toggle.
- **`pilot`.** `GET /api/agent/pilot` (agent token, copilots only) returns:
  - the main session: its label, its state and since when, its directory and its
    branch;
  - the digest of its conversation (`AgentPlugin::digest`): what the user asked,
    verbatim, what it changed, and where it left off;
  - `git status --short` and `git diff HEAD --stat` of its directory.

  The token names the copilot, and the pair names the one session it may ask
  about.

### When the copilot is asked to review

ASM doesn't type review requests into the main agent. The one way the copilot
reaches it directly is by tagging it (`@74b9ace0`) in a post, which prompts it
through the forum (see below). The copilot is prompted by
`session_manager/copilot.rs`:

- **A finished turn.** The monitor reports when the main agent settles to idle
  after a turn someone started. That is the submit latch the echo filter
  already keeps, so the agent's start-up drawing doesn't count.
- **A long turn.** While the main agent keeps working, the coordinator checks
  every `CHECKPOINT_EVERY` (10 minutes). If the directory changed since the
  copilot last looked (a hash of its status and its diff against `HEAD`), it asks
  for a review of the work in progress.
- **Delivery.** A coordinator task ticks every 5 s. It types an owed request
  (one line, then Enter 400 ms later so a TUI doesn't read Enter as part of a
  paste) when three things hold:
  - the copilot is idle, by the monitor's own reading; viewing a session resets
    the stored state;
  - the user hasn't typed into it for 30 s;
  - both sessions are live.

  Requests coalesce. A finished turn outranks a checkpoint, and a busy copilot
  gets one request when it's free, however many turns ended meanwhile. The
  coordinator's memory is in-process only: after a daemon restart a copilot just
  waits for the next turn.
- **An archived topic.** While the user has the copilot's topic archived, the
  copilot can't post there, so it is asked for no reviews: what it was owed is
  dropped, and the next finished turn after the topic is unarchived is
  reviewed as usual (see [workspace-forum.md](workspace-forum.md) → Model,
  **Archived**).
- **Whose review it is.** A review takes after the main agent's turns it
  covers. If one of them was the user's, so is the review, and its tags prompt
  the main agent. If only the copilot's tags started them, the review is on the
  copilot's behalf, and its tags prompt no one. So the pair goes back and forth
  at most once per turn of the user's:
  1. the user's turn ends, and the copilot reviews it and tags the main agent;
  2. the main agent answers; its tags prompt no one;
  3. that turn ends, and the copilot reviews it; its tags prompt no one.

  The next exchange starts with the user's next turn of the main agent (see
  [workspace-forum.md](workspace-forum.md) → Prompts, **Answers end the
  exchange**).

### When sessions end

- **The main session ends:** its copilot is stopped (forced; a copilot has
  nothing of its own to lose).
- **The copilot ends:** nothing happens to the main session.
- **Restarting a copilot:** Start copilot gives the main session a new one, with a
  new topic.

### Transcripts in a shared directory

Two sessions of one agent in one directory can be matched to each other's
transcripts, because the matching is "the newest transcript here". Two guards
prevent that:

- **A copilot's conversation id** is captured only once it has had its first
  request. Before that it has no transcript of its own.
- **A copilot of the same agent as its main session** is launched only once the
  main session has its conversation id, or after `LAUNCH_WAIT` (20 s). A
  different agent launches at once.

If a copilot can't start, its pair is taken off record and the reason is posted
in its topic.

## Limits and follow-ups

- **Codex needs one approval to post.** Its read-only sandbox blocks loopback,
  so `forum pilot` and `forum reply` ask to run outside it. Approving with
  "don't ask again" makes that once per command. Starting it with **Bypass
  approvals & sandbox** removes the prompt, and the sandbox with it.
- **Untagged reviews wait for the main agent's next turn.** A review of a
  finished turn arrives after the main agent has reported. Typing every review
  into it was left out on purpose: it would start turns the user didn't ask
  for. So the copilot tags the main agent only on a point that needs it to act
  or answer, and the main agent tags the copilot when it wants to ask it
  something. A tag prompts the other side once it is idle
  ([workspace-forum.md](workspace-forum.md) → Prompts), but an answer to a tag
  prompts no one, so the two can't keep each other busy: see **Whose review it
  is** above.
- **A main session older than the forum** has no agent token in its
  environment, and its note mentions neither the forum nor the copilot. Its
  forum CLI claims the token from the daemon instead
  ([workspace-forum.md](workspace-forum.md) → How agents reach it, item 4), so
  it can reply in the copilot's topic. The user still has to tell it to.
- **No copilot model picker in the new-session dialog.** A copilot started
  there runs its agent's default model. The Start copilot dialog has one.
- **Not tried against a live agent.** The e2e test (`scripts/copilot-test.mjs`)
  drives stand-in `claude`/`codex` scripts. It doesn't show that Claude Code
  accepts the `--allowedTools` patterns as written, or how a real agent follows
  the note.

## Relation to the snapshot-review design

[`copilot.md`](copilot.md) (proposed 2026-07-24) designs session copilots
differently. There, each review is a bounded one-shot job over an immutable
snapshot, run in a disposable worktree, with structured findings in a copilot
panel. That design rejects two things this one does, and it is right about what
they cost:

- **A shared worktree.** Here the copilot reads the live directory. That is the
  point of following progress, but a finding can refer to a mix of two
  revisions, and the copilot's read-only restriction is a set of flags plus a
  note, not isolation. A copilot that ignores its note can write into the main
  session's tree.
- **A persistent second agent.** Here the copilot is a full session with its
  own terminal, rather than a daemon job. It costs tokens while the pair runs,
  and its reviews are free-form forum posts, not structured, fingerprinted
  results.

What the two share: reviews are triggered when a turn settles to idle and
coalesced by a fingerprint of the tree, and nothing is typed into the main
agent automatically. COPILOT-REVIEW and COPILOT-GATE stay open. A snapshot
reviewer could post into the same forum topic, and a gatekeeper needs the
exact-revision results that only the snapshot design produces.

