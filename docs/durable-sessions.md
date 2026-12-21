# Durable Sessions via an Out-of-Process Session Holder ("asmux")

Status: **M1–M3 landed; M4 Stage A + B landed; M4 Stage C + M5 pending.** The
standalone holder (`crates/asmux` + `crates/asmux-wire`), the daemon-side
`SidecarBackend` over an async client, and adopt-on-restart are all implemented
and tested — sessions survive a daemon restart end-to-end
(`scripts/durable-restart-test.mjs`). **M4 Stage A** added the daemon↔asmux
reconnect supervisor (dial → hello → re-attach → drain, exponential backoff), a
10 s idle watchdog + heartbeat, in-place backpressure resync, a `list`-reconcile
after every reconnect, and the `Holder` trait that makes all of it testable.
**M4 Stage B** made adopt **exact via cold-stitch**: seed `vt100` + the
raw-history ring from the daemon's SQLite cold history, then
`attach FromCursor(consumed)` for the un-drained tail, with a visible gap marker
when the ring wrapped — so a session whose output outgrew the 2 MiB holder ring is
reconstructed exactly after a restart (proven: the cold-stitch discriminator in
`durable-restart-test.mjs`). **Host reboot** no longer strands sessions: the ones
it provably killed are relaunched in place at startup, resuming their agents'
own conversations ([Host reboot: resume in place](#host-reboot-resume-in-place),
`scripts/reboot-resume-test.mjs`). Remaining: M4 **Stage C** (soft-reboot, `purge`,
metadata RPCs, `readBuffer`, orphan UI, periodic snapshot store) and M5 Windows.
Adapts the "acmux" design (from the agent-conductor project) to this codebase.

Locked decisions: sidecar crate/binary named **`asmux`**; wire encoding is
**FlatBuffers** (schema frozen once shipped); **one holder for all sessions**
(bounded + recoverable, see [Failure domain](#failure-domain-blast-radius));
**single-attacher with takeover**; `vt100` lives in the **daemon**, not asmux.
The frozen wire contract lives in [`asmux-protocol.md`](asmux-protocol.md).
Deployment topology (two-container Docker) lives in
[`deployment.md`](deployment.md).

## The two questions this answers

1. **Can we persist metadata to pick up where we left off?** Yes — but the
   metadata alone isn't enough; the *live PTY process* must also survive. The
   answer is a two-tier model: SQLite (cold, survives everything) plus a
   long-lived sidecar (hot, holds the live PTYs across daemon restarts).
2. **Can we separate the daemon from a tmux-like process that never stops?**
   Yes. A dedicated `asmux` sidecar owns the PTY master fds and stays up while
   `asm-daemon` restarts (crash / upgrade / hash rotation).

## Why the current backend can't do it

`backend/native.rs` runs each PTY **in-process**. When the daemon exits, its
PTY master fds close, the kernel sends `SIGHUP`, and the agent/shell dies. The
`vt100` state and reader thread die with it. So on restart there is nothing to
adopt — `reconcile_orphans_on_startup` marks live rows `failed` because the
processes are already gone.

## The split (the important part for *this* repo)

acmux keeps the sidecar a **dumb buffered pipe** and puts the smart terminal
state in the client. We already have the smart part — the `vt100` parser and
ANSI-repaint snapshots live in the daemon. So:

| | asmux sidecar (never restarts) | asm-daemon (restarts freely) |
| --- | --- | --- |
| owns | PTY master fd, child pid, **raw-byte cursor ring buffer**, k/v metadata | `vt100` parser, ANSI-repaint snapshots, SQLite event log, all lifecycle logic |
| survives daemon restart? | **yes** | n/a |
| survives its own crash? | no (that's why it must never panic) | yes |
| survives host reboot? | no | records persist; live PTYs gone → sessions relaunched in place |

Crucially, **`vt100` stays in the daemon, not the sidecar.** A malformed escape
that panics `vt100` must never take down the process holding everyone's PTYs
(`native.rs` already wraps `vt100` in `catch_unwind` for this reason).

## Failure domain (blast radius)

One holder for all sessions means one crash or OOM loses **all** live PTYs,
rather than one sidecar per session. The cost is bounded so a boom loses
**liveness, not history**:

- **Never-crash discipline** (see [`asmux-protocol.md`](asmux-protocol.md) →
  Never-crash invariants) removes panics; process control via `nix`/`portable_pty`
  under `#![forbid(unsafe_code)]`, fallible `try_reserve`, no `vt100` in asmux.
- **Hard total-memory cap** across all rings (`MEMORY_LIMIT` on `create`) so the
  holder can't be OOM-killed by unbounded ring growth.
- **Two-tier recovery.** The daemon continuously drains `SessionOutput` into
  SQLite (cold history) + periodic `(vt100 snapshot, cursor)` pairs, so after an
  asmux crash the live PTYs are gone (sessions reconcile to **`indeterminate`**;
  see [Reconciliation states](#reconciliation-states)) but every session's
  history and last-known screen remain viewable.
  As a best-effort second line, a **dedicated flush thread** (never the reader
  path — mmap stores can block under the very memory pressure that precedes an
  OOM) copies each ring + metadata to a **version-stamped** file under
  `<runtime_dir>` (non-blocking, never authoritative) so even output the daemon
  hadn't drained is salvageable.

## Persistence tiers (answers Q1)

| Tier | Holds | Survives daemon restart | Survives host reboot |
| --- | --- | --- | --- |
| SQLite (`asm-daemon`) | session records, metadata, cold terminal history, `(snapshot, cursor)` pairs | yes | yes |
| asmux ring buffer | live PTY + recent raw output + live metadata | yes | no |
| asmux best-effort flush | last ring tail + metadata (crash salvage only) | n/a | no |

On daemon start: reconnect to asmux → `session.list` → match each live session
against its SQLite row → **adopt** (see below); reconcile the rest. If asmux
itself is gone, live sessions reconcile to `indeterminate` (the mid-flight
outcome is unknown, not a proven failure — see
[Reconciliation states](#reconciliation-states)) — and if it went because the
host rebooted, they are then relaunched in place
([Host reboot](#host-reboot-resume-in-place)).

### Adoption runs *behind* the listener

That pass is **one serial holder round-trip per session**, so its cost scales
with how many sessions survived — a restart with 7 live sessions spent 8 s in it.
It therefore runs **after** the daemon binds its port, not before: boot-to-
`/health` stays flat no matter how many sessions are being adopted. Doing it the
other way round meant `/health` did not answer until the last session was
adopted, and `start.sh`'s 6 s health check pronounced a perfectly healthy daemon
dead (seen on 2026-07-12).

The price is a window — bound → ready — in which a survivor is `running` in
SQLite but not yet in the daemon's `live` map. An attach landing there would
otherwise fall through to the read-only history path and show a **live agent as a
dead terminal**, so requests that resolve a live handle
(`stream`/`stop`/`resize`/`paste`) park until the pass lands
(`SessionManager::wait_until_ready`, gated in `api::await_startup_reconcile`).
Everything else — `/health`, the session list, auth — answers immediately, which
is the entire point. `/health` reports `"reconciling": true` for the duration, so
a supervisor can tell *up but still adopting* from *up*.

## Adopt invariant (the headline "terminal intact" promise)

"Zero-flicker resume" needs **more than a persisted cursor.** After a daemon
restart the `vt100` state at that cursor died with the daemon; replaying raw
bytes from the last cursor cannot rebuild a full-screen TUI (alt-screen entry,
modes, colours, cursor position all happened earlier). Replaying from `tail`
instead starts mid-escape-sequence and misses everything pre-tail. So the adopt
contract is explicit:

> The daemon persists a **`(vt100 snapshot, snapshot_cursor)` pair atomically**
> and tracks its **last consumed cursor** (`consumed ≥ snapshot_cursor`, since it
> drains output continuously). To adopt: seed `vt100` from the latest snapshot,
> replay `snapshot_cursor..consumed` from the daemon's **own SQLite cold
> history**, then `attach FromCursor(consumed)` for `consumed..head` off the
> ring. The screen is reconstructed **exactly** — *provided the ring still covers
> `consumed`* (`tail ≤ consumed`).

- **Attach from `consumed`, not `snapshot_cursor`.** The daemon already holds
  `snapshot_cursor..consumed` in cold storage, so it only needs the ring to still
  hold from `consumed` forward — minimising the window in which a gap can occur.
- **Gap fallback.** If the daemon was
  down long enough that the ring **wrapped past `consumed`** (`tail > consumed`),
  the bytes `consumed..tail` are gone from *both* tiers — asmux dropped them and
  the daemon never saw them. `attach FromCursor(consumed)` then returns
  `BUFFER_GAP`; the daemon renders an explicit **gap marker** (the existing
  dropped-range mechanism, `requirements.md` → gap markers) for the lost span and
  resyncs `FromEarliest` into a fresh `vt100`. That is **approximate** (it starts
  mid-escape-sequence) until the live app repaints — the daemon can nudge one via
  the resize-repaint trigger. asmux never synthesizes a snapshot; gap recovery is
  entirely daemon-side.
- **Cadence (write-amplification):** snapshot **periodically** — every ~N KiB of
  output or ~T seconds, whichever first — and **on clean detach**, *not* per
  output chunk. Between snapshots, adopt replays at most one interval's worth of
  bytes, which is cheap and bounded.
- The snapshot is the daemon's existing ANSI-repaint form (already emitted by
  `BackendSession::attach() -> (Snapshot, …)` and stored for exited-session
  history), written durably and paired with the ring cursor it corresponds to.
- **This is an M3 acceptance criterion** (scoped to the no-gap path), because
  "terminal intact after restart"
  hinges entirely on it (see M3 below).

## Fit against the existing `SessionBackend` trait

acmux maps cleanly onto our traits — a new `SidecarBackend` implements
`SessionBackend`; a `SidecarSession` implements `BackendSession`:

| Trait method | asmux RPC |
| --- | --- |
| `create(spec)` | `session.create` → uuid + record |
| `adopt(id)` | `session.list` + load `(snapshot, cursor)` + `session.attach FromCursor` |
| `attach()` | `session.attach` (cursor replay → seed `vt100`) then live `SessionOutput` |
| `send_input()` | `SessionInput` (data-plane frame) |
| `resize()` | `session.resize` (SIGWINCH) |
| `stop()` | `session.kill` |
| `watch_status()` | `session.exited` event → `BackendStatus` |
| `last_seq()` | ring buffer `head_cursor` |

The daemon-side event log (`db.events()`), attention classifier, monitor task,
summaries, worktrees, and the whole HTTP/WS API stay **backend-agnostic**.

## Wire protocol

Length-prefixed binary FlatBuffers frames over a **Unix domain socket** at
`<runtime_dir>/asmux.sock` (`0600`, parent dir `0700`). Full framing, schema,
RPC semantics, error codes, cursor/replay rules, backpressure, and the
never-crash lints are specified in [`asmux-protocol.md`](asmux-protocol.md) —
that document is the frozen contract; this one is the rationale.

### Socket ownership: the path is a live resource, not a lock file

A holder's socket path is the only way to reach the PTYs it owns, and **unlinking
it is silently destructive**: the running asmux keeps its listener fd open, so it
logs nothing and dies none the wiser, but nobody can dial it by path again. Its
sessions are then lost at the next daemon restart, with no completion record —
they reconcile to `indeterminate`.

So asmux **probes before it unlinks** (`crates/asmux/src/socket.rs`):

| at the path | meaning | action |
| --- | --- | --- |
| nothing | clean start | bind |
| a file, nobody answers | the owner died without cleanup | unlink, bind |
| **someone answers** | **a live holder owns it** | **refuse, exit non-zero** |

`ASMUX_TAKEOVER=1` overrides the refusal — displacing a holder must be asked for,
never inferred.

This is not defensive theatre. On **2026-07-12** an e2e test inherited the dev
host's ambient `ASMUX_SOCK` (the daemon resolves it *before* `ASM_RUNTIME_DIR`,
so the test's private runtime dir was ignored), unlinked and rebound the real
holder's socket, and then removed it on exit. The real holder ran on, orphaned
and unreachable; the next daemon boot failed with *"asmux socket is unavailable
and ASM_ASMUX_AUTOSPAWN=0"*, the orphan was killed to recover, and **six live
sessions died**. The guard above makes that specific failure impossible; the test
side is fixed in `scripts/lib/testenv.mjs` (see [`setup.md`](setup.md) → Tests).

Key semantics that matter to the daemon:

- **Single-attacher with takeover** — the daemon is the one attacher; a new
  attach (e.g. from a fresh daemon after restart) supersedes the old one.
- **`SessionExited` reaches only the attached connection**, so the daemon issues
  `list` after **any** (re)connect — not just at startup — to catch exits it
  missed while detached (the 10 s heartbeat watchdog + laptop suspend/resume make
  brief detaches routine, not rare).
- **Per-session backpressure**: a slow session is evicted with
  `SessionDetached{Backpressure}` and resynced via `attach FromCursor(last)`;
  one noisy session never disturbs the others.

## Ring buffer & cursors (seamless reconnect)

Per session: a fixed-capacity ring (default 2 MiB, range 16 KiB–32 MiB) with a
monotonic `head_cursor` = total bytes ever written (never an in-ring offset).
`attach FromCursor(n)` replays `n..head`; `n` older than `tail` returns
`BUFFER_GAP`, `n > head` returns `INVALID_ARGUMENT` (drift detection). The daemon
remembers the last cursor it consumed and pairs it with a `vt100` snapshot (see
[Adopt invariant](#adopt-invariant-the-headline-terminal-intact-promise)); after
a restart it seeds `vt100` from the snapshot and re-attaches from that cursor, so
the client terminal continues with zero flicker.

## Lifecycle matrix

| Event | Effect |
| --- | --- |
| daemon crash / hash rotation | asmux untouched; daemon reconnects, `list`, re-adopts every session from `(snapshot, cursor)` |
| asmux crash | live PTYs lost → rows reconciled **`indeterminate`** (no completion record; outcome unknown), **but history + last screen preserved** (SQLite cold tier; best-effort ring flush) |
| user stops a session | `session.kill`; ring kept as a tombstone (bounded, LRU-evicted) for late reads until `purge` |
| soft-reboot (binary drift) | daemon detects `binary_sha256` mismatch, warns "restart loses sessions", user confirms → `SIGTERM` asmux → respawn |
| host reboot | everything hot gone; live SQLite records reconcile to **`indeterminate`**, then each one the reboot provably killed is **relaunched in place** — same id, worktree and history; agents resume their own conversation ([Host reboot](#host-reboot-resume-in-place)) |

## Reconciliation states

When the daemon can't confirm how a live session ended, it must not fake
certainty. Three outcomes:

- **`exited` / `failed`** — a real completion record exists: a `kill` tombstone or
  a `SessionExited` with an `exit_code`. The outcome is known.
- **`indeterminate`** — the holder died while the session was running
  (asmux crash, host reboot), so **no completion record was ever persisted.** The
  child may have finished successfully microseconds before the crash, been
  killed, or — rarely — still be running as an orphan. We can't tell, so we don't
  assert `failed`.

An `indeterminate` session carries an advisory:

> *No completion record — the session holder exited while this was running. It may
> have finished, been killed, or (rarely) still be running. Check the preserved
> output before assuming.*

The two-tier recovery is what makes "check the preserved output" actionable: the
SQLite cold tier (and the best-effort ring flush) hold the last-known screen and
recent bytes to inspect.

### Manual recovery after holder loss

Open **History** and choose **Resume All** beside the affected host. First check
that the old processes have ended. A surviving agent could edit the same files
as the new one. Confirming relaunches the listed indeterminate sessions in place
using the same rules as reboot recovery below, including the original permission
settings. A **manual recovery** banner marks the new process in each terminal.
The client lists any failures so you can address them and retry.

`POST /api/sessions/resume-indeterminate` takes the confirmed snapshot
`{"ids":["…"],"confirm_no_orphans":true}` and returns `resumed` (IDs) and
`failed` (ID to reason). The daemon serializes recovery with reconciliation,
requires a successful holder listing, and skips sessions known to the holder,
already live, or no longer indeterminate. The holder cannot detect orphaned
processes outside it.

To discard a session, **Archive** asks for confirmation, stops any process
the holder still has under its ID, then archives the session and cleans up
its worktree. Both paths are covered by `scripts/indeterminate-archive-test.mjs`.

## Host reboot: resume in place

A reboot is the one holder loss with a certain outcome: nothing from the previous
boot is still running. So the sessions it took down are not left
`indeterminate` — startup relaunches each one **in place**, under its own id, in
its own worktree, with its terminal history intact
(`crates/daemon/src/session_manager/resume.rs`).

**The proof** is the kernel's per-boot random id
(`/proc/sys/kernel/random/boot_id`), stamped on a session (`sessions.boot_id`,
SCHEMA_V10) whenever its process starts — create, adopt and relaunch. A session
stamped with another boot provably died with it. A row from before the column
existed was spawned exactly once, at `created_at`, so it counts as dead when it
was created more than a minute before this boot (`/proc/stat` `btime`); the
margin absorbs wall-clock correction. Without proof — the holder crashed or was
killed in *this* boot, or the platform has no boot id (non-Linux today) —
nothing changes: the session stays `indeterminate`, because its children can
outlive the holder and a relaunch would put a second agent in the same worktree.

**The relaunch**, for each `indeterminate` session that is proven dead and that
the (new) holder doesn't know:

| Session | Relaunched as |
| --- | --- |
| claude / codex / pi with a captured conversation id | its own conversation, natively and **not forked** — `claude --resume <id>`, `codex -C <cwd> resume <id>`, `pi --session <id>` (`AgentPlugin::build_resume`) |
| Antigravity with a captured conversation id | `agy --conversation <id>` |
| any other agent, a shell | a fresh launch in the same directory |
| custom command | **not relaunched** — stays `indeterminate`, saying why |

Options and an explicit model are read back from the persisted launch line, each
matched by the exact argv its plugin emits (`AgentPlugin::option_args` /
`model_args`), so a skip-permissions session comes back skip-permissions; the
workspace instructions are re-applied as on create, and the row's launch line is
replaced by the one now running. Nothing is sent to the relaunched process: an
agent comes back showing its history and **waits**. That is the rule that
excludes custom commands — starting one is itself an action.

**The terminal continues** rather than restarting (`SessionBackend::respawn`):
the emulator is seeded from cold history like an adopt, a banner is written and
persisted after it (`[asm: the host restarted · resumed the … conversation]`,
preceded by a mode reset — main screen, scroll region, mouse/paste reporting off
— with the cursor kept below the old output), and new output is numbered past
the last persisted event. `backend_cursor` is reset to 0: the new holder stream
starts over, and the cursor only ever advances, so the dead holder's value would
otherwise point a later adopt past the new stream's end.

**Failure is retried.** A relaunch that fails (agent binary not on the daemon's
`PATH` yet, holder full, worktree gone) leaves the row exactly as it was —
`indeterminate`, still stamped with the old boot, with the reason as its
advisory — so the next daemon start tries again.

Proof: `scripts/reboot-resume-test.mjs` (stages a reboot by killing the holder
and rewinding `boot_id`; shell, fake-`claude` and custom-command sessions; then a
plain daemon restart must adopt the relaunched session with its history exactly
once) and the `resume` / `startup_reconcile` unit tests.

## Startup / reconnect state machine

```
live_rows = DB sessions in ('starting','running')
sidecar   = session.list over asmux (spawn asmux first if the socket is dead)
# HelloResponse.instance_id distinguishes "same holder I adopted before" from a
# fresh one after a crash/recreate (binary_sha256 is drift detection only).

for row in live_rows:
    if row.id in sidecar and its child is alive:
        seed vt100 from persisted (snapshot, snapshot_cursor)
        stitch snapshot_cursor..consumed from cold history
        attach FromCursor(consumed)            # BUFFER_GAP -> gap marker + FromEarliest
    elif row.id in sidecar:                    # child exited; asmux has a real record
        reconcile from exit_code (exited/failed)
    else:                                      # asmux has no record (crash/reboot)
        reconcile (indeterminate)              # no completion record -> outcome unknown
for row in DB sessions in ('indeterminate') not in sidecar:
    if row.boot_id is from an earlier boot:    # the reboot killed it: nothing to orphan
        relaunch in place (resume its conversation, else fresh; never a custom command)
for s in sidecar:
    if s has no owning DB row:  surface as orphan; owner adopts or kills
# on ANY later reconnect (not just startup): re-run session.list to catch missed exits
```

## Cross-platform

asmux runs on all three OSes, which is a concrete win over tmux:

| | Linux/macOS | Windows |
| --- | --- | --- |
| PTY | `portable_pty` openpty | ConPTY (via `portable_pty`); a waiter thread reaps the child and closes the pseudoconsole, since ConPTY never EOFs on its own |
| IPC | `tokio::net::UnixListener` | a **named pipe** (tokio has no AF_UNIX on Windows), `\\.\pipe\asmux-<hash of the socket path>`; first-instance + reject-remote; default DACL (owner/SYSTEM/admins write) — see security-followups.md → 13 |
| detach | new process group (`asm_launch::detach`) | `CREATE_NO_WINDOW` + new group + job breakaway where allowed (`asm_launch::detach`) |
| kill | `nix::sys::signal::kill` (safe wrapper; **not** `libc::kill` under `forbid(unsafe)`) | `portable_pty` `Child::kill` / `TerminateProcess` |

A `tmux` backend can still exist as a *peer* (not nested) behind the same trait
for users who prefer tmux's server; asmux is the default.

The same daemon-restarts-freely / asmux-never-restarts split maps onto a
**two-container** Docker topology so that a *daemon image update* re-adopts live
sessions instead of dropping them — see [`deployment.md`](deployment.md).

## Incremental milestones

- **M1 — asmux core (standalone). _Done._** New crates `crates/asmux` (holder)
  and `crates/asmux-wire` (planus-generated FlatBuffers types, split out so the
  holder keeps `#![forbid(unsafe_code)]`). UDS server at `<runtime_dir>/asmux.sock`
  (`0600`, dir `0700`); `Session` = portable_pty master + cursor ring buffer +
  child pid; a reader thread feeding the ring and a **separate writer thread** so
  a stalled child can't block the connection; reaper; total-memory cap with
  tombstone-LRU eviction; the full frozen RPC/event/data surface
  (`hello/create/list/attach/detach/input/output/resize/kill/purge/
  updateMetadata/readBuffer/heartbeat` + `SessionExited`/`SessionDetached`/
  `Error`); single-attacher-with-takeover; bounded input queue (`INPUT_OVERFLOW`);
  per-session backpressure eviction; dedicated-thread heartbeats. The never-crash
  lints are enforced (clippy clean). Verified end-to-end by an in-process
  integration test driving a real `cat` PTY through the whole lifecycle
  (`crates/asmux/tests/e2e.rs`); no daemon changes.
  _Deferred to later milestones:_ the 10 s idle watchdog and `binary_sha256`
  population land in M4; round-robin writer fairness across sessions (M1 gives
  per-session eviction + a shared bounded data channel) is a hardening follow-up;
  the best-effort crash-salvage ring flush is optional and not yet built.
- **M2 — SidecarBackend in asm-daemon. _Done._** `SidecarBackend`/`SidecarSession`
  (`crates/daemon/src/backend/sidecar.rs`) implement the existing
  `SessionBackend`/`BackendSession` traits over an async `AsmuxClient`
  (`backend/asmux_client.rs`): one UDS multiplexes all sessions, with a
  reader/writer task pair (the reader is isolated because `read_frame` isn't
  cancellation-safe) demuxing RPC replies vs per-session output/exit. The `vt100`
  emulator stays in the daemon, fed by a per-session **drain task**; sync trait
  methods bridge to the async client via `block_in_place`. Behind
  `ASM_BACKEND=sidecar` (default stays `native`). Auto-spawn asmux if the socket
  is dead — **and outside the daemon's kill zone** (a new process group;
  `ASM_ASMUX_AUTOSPAWN=0` disables it for the peer-container case). Under systemd,
  `KillMode=control-group` (the default) would still take asmux down with the
  daemon's cgroup, so production must spawn via `systemd-run --user --scope` (or a
  separate user unit) — plain group-detach/`setsid` does **not** escape a cgroup.
  The shutdown path is the critical inversion: for a holder backend the daemon
  **detaches and leaves the children running** instead of killing them.
- **M3 — adopt-on-restart. _Done (ring-replay adopt; exact cold-stitch is a
  follow-up)._** `SessionBackend::adopt` + `SessionManager::startup_reconcile`
  replace the blanket `reconcile_orphans_on_startup`; schema **v5** adds
  `sessions.backend_cursor` (the persisted `consumed` cursor). On restart the
  daemon reconnects the holder, `list`s it, and for each live DB row: **adopts**
  if the holder still has it alive (re-`attach FromEarliest`, replay the ring into
  a fresh daemon `vt100`, mark `running`); reconciles `exited`/`failed` from a real
  exit record; or marks **`indeterminate`** if the holder no longer knows it (no
  completion record). Duplicate `create` is idempotent (holder-side launch
  fingerprint). **Verified end-to-end** by `scripts/durable-restart-test.mjs`:
  create → `SIGTERM` daemon → restart → session still `running`, screen
  reconstructed (marker present), still accepts input. _The M3 ring-replay
  follow-up (exact cold-stitch) landed as M4 Stage B — see below._
- **M4 — hardening.**
  - **Stage A — _Done._** The daemon↔asmux connection now has a single owner: a
    **supervisor task** in `AsmuxClient` (dial → `hello` → re-attach every routed
    session `FromCursor(last_cursor)` → drain the command channel) that reconnects
    with exponential backoff (100 ms→5 s) on any drop, plus a **10 s idle
    watchdog** (asmux's 1 Hz heartbeat keeps it fed; ten seconds of silence tears
    the wedged socket down) and an outbound heartbeat. The public handle
    (`cmd_tx`, `routes`, `pending`) is stable across reconnects, so drain tasks
    keep their route and resume seamlessly. `sidecar.rs`'s `Detached` arm now
    **resyncs in place** on a backpressure eviction (`attach FromCursor`) instead
    of ending the stream. A `list`-reconcile runs after **every** reconnect
    (`SessionManager::reconcile_after_reconnect` → the shared
    `reconcile_from_holder`), catching exits missed while detached. `AsmuxClient`
    now implements a `Holder` trait so the reconnect/reconcile paths are
    unit-testable; a `MockHolder`-free unit suite covers the reconcile branches
    and an in-process-asmux test covers a real forced-drop → reconnect → resume.
    (This absorbed RF-M4 #2 — the reconnect-supervisor home + `Holder` trait.)
  - **Stage B — _Done._** Adopt is now **exact via cold-stitch**. `backend_cursor`
    is made exact by advancing it in the same transaction as the terminal-event
    batch (`EventMsg.head_cursor` → `write_batch`), replacing the throttled drain
    write, so it is the true end of cold history. `adopt` then seeds a fresh
    `vt100` **and** the raw-history ring from cold history (`read_events_after`),
    continues the sequence from the exact `max_event_seq` (not the throttled
    `last_event_seq`, which would collide under `INSERT OR IGNORE`), and
    `attach FromCursor(consumed)` for the un-drained tail `(consumed..head]`. If
    the ring wrapped past `consumed` (`BUFFER_GAP`), it renders a visible **gap
    marker** (`render_gap_marker`) for the lost span and resyncs `FromEarliest`.
    So a session whose output outgrew the 2 MiB ring is reconstructed exactly —
    proven by the cold-stitch discriminator in `durable-restart-test.mjs` (emit a
    marker, then > 2 MiB of filler, restart, assert the marker survives).
    _Deferred to Stage C:_ the periodic `(snapshot, cursor)` store that would
    bound cold-history replay cost on adopt (Stage B replays full cold history,
    correct and fine for realistic session sizes on a one-time adopt).
  - **Stage C — pending.** Soft-reboot (hash drift + confirm), orphan
    surfacing/adopt, `purge`, metadata RPCs, `readBuffer`/`readLog`, and the
    periodic `(snapshot, cursor)` store.
- **M5 — Windows. _Core done (2026-11-03)._** ConPTY sessions + named-pipe
  transport behind `asmux::socket`; adopt-on-restart verified on Windows by
  `scripts/durable-restart-test.mjs`. Explicit owner-only pipe ACL pending
  (security-followups.md → 13). See setup.md → Windows.

## Decisions

Settled: **asmux** name; **FlatBuffers** encoding; **single holder** (bounded +
recoverable); **single-attacher with takeover**; **`vt100` in the daemon**. Ring
default **2 MiB** (range 16 KiB–32 MiB) with a total-memory cap. asmux ring =
hot/live replay; SQLite = cold/exited history + `(snapshot, cursor)` pairs —
keep both (the ring is not durable across host reboot and shouldn't try to be).

Also settled at the protocol layer (see
[`asmux-protocol.md`](asmux-protocol.md) → Resolved protocol decisions):
`planus` codegen; per-session backpressure; idempotent `create`; bounded input
queue; `FromEarliest` attach; `kill` idempotent on a dead session.

Deferred: whether/how **multiple sessions may share one branch** (collides with
Git's one-worktree-per-branch rule — tracked in the branch/worktree model, not
asmux); **concurrent multi-device attach** (superseded by single-attacher for
v1; a v2 semantic change if revived). Done: `architecture.md` updated to move the
VT emulator into the daemon and record the single-holder / single-attacher
divergences.
