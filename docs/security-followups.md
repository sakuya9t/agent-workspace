# Security Follow-Ups (Hardening Backlog)

Next-step guidance for security gaps that are **known and accepted for the
current MVP** but must be addressed before this is exposed on untrusted
networks or multi-user hosts. Ordered roughly by priority. Keep this list in
sync as items land.

The MVP already discloses (see `architecture.md` → Security Model): terminal
logs can contain secrets, logs live on the daemon host, retention is
conservative, and encryption-at-rest + production redaction are deferred. The
items below are additional, tracked here so we don't forget.

## 1. Transport encryption — DECIDED (2026-07-12): the LAN is plaintext by design

- **What:** off-loopback HTTP + WebSocket is plaintext. Device bearer tokens,
  terminal input/output, and diffs travel unencrypted over the LAN. This is a
  **decision, not a gap**: the user chooses the network trust boundary by
  binding off-loopback, and the encrypted remote path is an **SSH local
  port-forward** (or, in the future, the relay — see below).

### TLS was built end to end and reverted the same day — read this before reopening

The full implementation landed as `1dcb15e` (relay rustls + agent `wss://` +
daemon-terminated HTTPS + script/wizard/client support, test-covered) and was
reverted to `ebc381b` by `a36fdfa`. Not because the code failed — because the
**design cannot satisfy the product's constraints**, and every workaround
violates one of them:

1. **Daemon-terminated TLS with a self-signed certificate is unreachable by
   construction.** A LAN daemon is reached by IP; no public CA certifies
   `192.168.x.x`, so its certificate is necessarily self-signed. The client
   connects to a daemon with a **cross-origin `fetch`** (the URL typed into the
   Connections dialog from whatever page the client is on), and a browser
   refuses an untrusted certificate there with **no interstitial and no API to
   accept it** — an opaque `TypeError`, indistinguishable from a dead host.
   Turning it on made the daemon unreachable in the exact journey it was meant
   to protect. (The interstitial only exists for top-level navigations, i.e.
   only when the daemon itself serves the page — not the supported journey.)
2. **Every escape from (1) is a browser-trusted certificate for a NAME, and
   both ways to get one were rejected:**
   - *A public name* (free dynamic-DNS like duckdns.org, or an owned domain,
     + ACME DNS-01 for a name resolving to the LAN IP — the `*.plex.direct`
     pattern). Works, zero device-side setup — but it makes the LAN daemon
     depend on an external account, a public DNS record, a CT-logged hostname
     and a renewal pipeline. **Rejected: no external dependencies.**
   - *A private CA* (self-hosted root issuing for a local name or IP). No
     external anything — but the root must be installed and fully trusted on
     **every connecting device**, forever (per-device ceremony, extra hoops on
     iOS/Android). **Rejected: no per-device setup; the connect journey — one
     URL in the Add-daemon dialog — is immutable.**
3. **Verdict: browser-trusted / no-external-dependency / journey-unchanged are
   mutually exclusive on a bare LAN.** That is WebPKI policy (public CAs are
   forbidden from certifying private IPs and local-only names), not a tooling
   gap. So the LAN direct path is plaintext, deliberately, and the product
   stops pretending otherwise.

**When encryption returns, it returns at the relay (R5).** A deployed relay has
a real hostname and can hold a real ACME certificate; the browser sees only
that cert, so there is zero ceremony and the journey is unchanged (add relay
URL + key in the UI). The reverted implementation — agent `wss://` dialing,
relay rustls, refusal of plaintext-to-remote-relay — worked and was
test-covered; resurrect it from `1dcb15e` when R5 lands rather than rebuilding.
Until then, keep the SSH-tunnel recommendation prominent, and never route the
fix through the daemon's own listener again.

## 2. `/api/fs/list` exposes the whole host filesystem — HIGH

- **What:** the directory-picker endpoint lets any loopback client or enrolled
  device browse the daemon host's directory tree (directories only, but
  arbitrary paths). Combined with workspace registration (any client can
  register any root) and `custom_command`, this is broad host access.
  `/api/fs/mkdir` (the picker's "new folder" button) shares the trust model and
  adds a write: any authed client can create a directory anywhere the daemon
  user can (single path component, no traversal — but the parent is arbitrary).
- **Guidance:** constrain browsing + workspace registration to a server-side
  configured set of allowed roots that a client cannot expand without host-side
  approval; treat "browse anywhere" as an explicit, host-granted capability.
  Enforce the workspace allowlist for the picker, not just for raw-cwd sessions.
  The same allowed-roots check must gate `mkdir`'s parent.
- **Related (image preview):** `GET /api/sessions/:id/scm/file` serves a changed
  file's raw bytes so the diff panel can show image previews. It is deliberately
  narrow: `guard_path` blocks `..`/absolute paths, the working-tree read is
  canonicalized and confined to the session `cwd` (a repo symlink pointing
  outside is refused), and only bytes that magic-sniff as PNG/JPEG/GIF/WebP are
  returned. The residual exposure is the same as the picker's: `cwd` itself is
  host-chosen, so the allowed-roots work above also bounds what this endpoint can
  ever reach.
- **Related (terminal host-file links, 2026-11-26):** `POST
  /api/sessions/:id/files/stat` + `GET …/files/download` let an authed client
  read **any regular file the daemon user can read** — the point of the feature
  is a screenshot an agent left in `/tmp`, outside every workspace. This is
  deliberately *not* confined: the same device token (or loopback trust) can
  already start a shell session and `cat` the file, so it adds no capability,
  and SEC-2's allowed roots would not change that while shells exist. What it
  does guard: only regular files (no FIFO that blocks, no `/dev/zero` that never
  ends), and every download is `application/octet-stream` +
  `Content-Disposition: attachment` + `nosniff`, so an agent-written `.html`
  opened by navigation (tokenless on loopback) downloads instead of running
  with the daemon's origin. If a future mode ever grants a client *less* than
  shell access (read-only viewers, SEC-6), these two routes must be gated with it.
- **Related (HTML page preview, 2026-12-23):** `POST
  /api/sessions/:id/files/page` issues a ticket, and `GET
  /api/preview/<ticket>/…` serves a page and the files around it as what they
  are, so that a report shows with its images, scripts and videos. A video or
  sound clicked in the terminal plays from such an address too. The page's own
  requests can't carry a device token, so **the ticket is the credential**: 256
  random bits, kept in memory, good for 12 hours after its last use, and dropped
  by a restart or by revoking any device. A page may hold scripts from anywhere
  (one saved from the web, say), so it is trusted less than the client:
  - `Content-Security-Policy: sandbox` without `allow-same-origin` gives it an
    opaque origin, in the dialog and in a tab of its own: no access to the
    client's storage, tokens or DOM.
  - `require_auth` answers 403 to `Origin: null` on every other `/api` route,
    loopback included. Without that, permissive CORS (item 5) and loopback trust
    (item 6) would hand the page the whole API. **Keep this check if either
    changes.**
  - A ticket reaches the session's directory, or only the page's own folder if
    the page is elsewhere; symlinks are followed first, and hidden files
    (`.env`, `.git`, `.ssh`) are refused.
  - It may load from `https:` (fonts, script CDNs), not from plain `http:`,
    which is the local network. So a hostile page can still send out what it can
    read: non-hidden files under that directory whose names it guesses.
  Not offered through a relay, which wants its key on every request.
- **Related (previews in source control, 2026-12-27):** `POST
  /api/sessions/:id/scm/page` issues the same kind of ticket for one side of a
  changed page, video or sound. For the working tree it is the ticket above. For
  a commit it reads the files around the page from git, at that commit only: the
  commit must be a bare hash, `guard_path` blocks `..` and absolute paths, and
  hidden files are refused as on disk. A blob is held in memory while it is
  sent, so one over 100 MB is refused, by its size, before it is read.
- **Related (workspace forum agent tokens, 2026-11-27):** every session in a
  registered workspace gets `ASM_AGENT_TOKEN` in its process environment. The
  token is never put in the stored launch line the API serves. It is the *only*
  credential `/api/agent/forum/…` accepts: neither loopback trust nor a device
  token stands in for it, because the token is what names the calling session
  (the author) and confines it to its own workspace's forum. It opens no other
  route. Any process in that session can post as it, which is the intent. The
  token is stored in plaintext in `agent_tokens`, like device tokens today
  (item 4). Forum text written by one agent is read by others: the forum
  paragraph tells agents that peers' posts are views, not their user's
  instructions. That is guidance, not an enforcement boundary, just as the
  branch note isn't. See [`workspace-forum.md`](workspace-forum.md).
- **Related (agent token claim, 2026-12-01):** a session process that has no
  `ASM_AGENT_TOKEN` (one started by a daemon older than the forum and kept
  alive by the holder) can get its session's token from
  `POST /api/agent/claim`. It sends its pid. The route takes no token, but
  only loopback-trusted callers may use it, never the relay tunnel. The daemon
  follows that pid's parents in `/proc` to a live session's root process and
  returns that session's token. A loopback caller can name any pid, so it can
  get the token of any session in a workspace. That is no escalation: the same
  caller already has the whole client API, including typing into any session
  (item 6). The walk only keeps honest callers' posts attributed to the right
  session.
- **Related (copilot pairs, 2026-11-30):** a copilot's agent token also opens
  `GET /api/agent/pilot`. That route returns its main session's conversation
  digest (the user's prompts, verbatim) and its directory's git status. It is
  scoped by the `copilots` pair: a token reaches only the one session its
  copilot follows. A Claude copilot is launched with the forum CLI and read-only
  git (`status`, `diff`, `log`, `show`, `blame`) pre-approved through
  `--allowedTools`. `git grep` is left out because `--open-files-in-pager` runs a
  program of the caller's choosing. The restriction is a convenience, not a
  boundary: `git diff --output=…` can still write a file, and the copilot shares
  the main session's writable worktree. See [`copilot-pair.md`](copilot-pair.md).

## 3. Enrollment token is a static, non-expiring shared secret — MEDIUM

- **What:** one long-lived enrollment token mints device tokens for anyone who
  can reach `POST /api/auth/enroll` with it. No expiry or use limit.
- **Partial mitigation (2026-09-28):** it can now be *rotated by hand* — set
  `ASM_ENROLLMENT_TOKEN` (Config dialog, `--enrollment-token`, or
  `startup.conf`, ≥16 chars) and restart; already-enrolled devices keep working.
- **Guidance:** one-time / short-TTL enrollment codes, an owner-approval step
  for new devices, token rotation, and rate-limiting on the enroll endpoint.

## 4. Tokens stored in plaintext at rest — MEDIUM

- **What:** device tokens and the enrollment token are stored as plaintext in
  SQLite. DB read = full account takeover.
- **Guidance:** store only a hash of device tokens (compare hash on auth);
  fold into the broader encryption-at-rest work; add secret redaction for
  terminal logs and summaries.

## 5. Permissive CORS — MEDIUM

- **What:** the daemon uses `CorsLayer::permissive()` (any origin). Risk is
  limited because auth uses bearer tokens (not auto-sent cookies), but any web
  page can call the API and would succeed if it obtained a token.
- **Guidance:** restrict allowed origins to the configured client origin(s);
  never enable credentialed CORS; keep tokens out of URLs where avoidable
  (the WS `?access_token=` is a pragmatic exception — scope/short-TTL it later).

## 6. Loopback is fully trusted — MEDIUM (context-dependent)

- **What:** any process able to originate a loopback connection gets full,
  tokenless access. Fine for a single-user personal host; broad on shared or
  multi-user machines.
- **Guidance:** offer an optional "always require a token" mode that disables
  loopback trust; document the multi-user caveat.

## 7. No auth rate-limiting / lifecycle audit log — LOW

- **What:** enroll and token checks aren't rate-limited; persisted lifecycle
  audit events (create/attach/input/stop/delete) listed in the docs aren't
  emitted yet. Partial progress on 2026-07-21: terminal attachment open/close
  lifetimes are now logged at DEBUG for diagnosis, but they are not the durable,
  queryable audit log this item requires.
- **Guidance:** add rate-limiting on `/api/auth/*`; emit and persist the
  lifecycle audit events; surface them in diagnostics.

## 8. Terminal-escape policy is client-side only — LOW

- **What:** OSC 52 / OSC 8 / title-sequence policy is planned at the xterm.js
  layer; the daemon currently stores and replays raw bytes without a
  capture-side escape filter, and the parser hasn't been fuzzed.
- **OSC 8 link policy (2026-12-15):** only `http:`/`https:` targets are links
  (xterm's default filter; `allowNonHttpProtocols` stays off). The client owns
  their click (`client/src/terminalLinks.ts`): hovering shows the real
  destination as the tooltip, since the drawn label can say anything, and a
  click opens it in a new tab with `noopener,noreferrer`. The press is never
  reported to the TUI. xterm's `confirm()` before opening is gone: the tooltip
  shows the destination first, and the link opens in its own tab.
- **OSC 8 file links (2026-12-29):** a `file://` target on this host is a link
  too (agy draws its file links that way). It goes the way of a printed path,
  not of a web link: the daemon confirms it names a regular file before anything
  is underlined, the tooltip shows the file's real name, and a click previews or
  downloads it through the routes in section 2. The browser never navigates to
  it. Every other scheme (`javascript:`, `file://otherhost/…`) is still no link.
- **Guidance:** enforce dangerous-sequence policy at capture/replay too, and
  add the hostile-escape fuzz tests called for in the plan.

## 9. Agent permission-skipping toggles — LOW (by design, user-gated)

- **What:** the new-session dialog exposes per-agent "danger" toggles that
  inject guardrail-disabling flags (`claude --dangerously-skip-permissions`,
  `codex --dangerously-bypass-approvals-and-sandbox`). When enabled, the agent
  edits files and runs commands with no approval prompt and (for codex) no
  sandbox, inside the session's worktree/cwd on the daemon host.
- **Current mitigation:** off by default; each toggle is opt-in per session,
  rendered with a "dangerous" affordance, and the exact flag is persisted in the
  session's `args` (auditable). Sessions started this way carry a persisted
  `risky` flag (schema v4) and are surfaced with an **⚠ UNSAFE badge** in the
  session list plus a warning banner in the details panel. Isolation still comes
  from the per-session Git worktree.
- **Guidance:** consider a host-level policy to disable these toggles (env/config
  allowlist) and fold their use into the lifecycle audit log (item 7).
  Re-evaluate once the worktree is the only isolation boundary (a bypassed
  sandbox can still reach anything the daemon user can).

## 10. Usage endpoint reads agent credentials and calls out — LOW

- **What:** `GET /api/sessions/:id/usage` for Claude sessions reads the CLI's
  own `~/.claude/.credentials.json` and makes an outbound HTTPS call to
  `api.anthropic.com/api/oauth/usage` (the same call Claude Code's `/usage`
  makes) to report account-wide rate-limit windows. The token never leaves the
  daemon or appears in responses/logs; results are cached ~30s.
- **Current mitigation:** best-effort and read-only — no token refresh, no
  writes to the credentials file; a missing/expired token just omits the
  rate-limit rows.
- **pi sessions (2026-12-21):** the same route reads pi's `auth.json` (or the
  provider's API-key environment variable) and asks the session's model provider
  what is left on the account, for the providers listed in
  `plugins/provider_usage.rs`. A credential goes only to that provider's own
  host, never to an endpoint overridden in pi's `models.json`. Nothing is
  written: an expired OAuth login is reported, not renewed, and a key stored as
  a `!command` is not run. Results, failures included, are cached 60s.
  `POST /api/plugins/pi/models/refresh` is separate: there pi itself contacts
  its providers and updates its own `models-store.json`, as its TUI does on
  start.
- **Guidance:** if a "no outbound network" deployment mode is added, gate these
  fetches behind it.

## 11. Gateway→downstream trust relies on a non-loopback hop — LOW (topology-dependent)

- **What:** a downstream reached through a gateway (R4) is dialed by the gateway
  at its ordinary listener, so the downstream makes its own loopback-trust
  decision from the **gateway's** source address. In the intended deployment the
  gateway reaches the downstream over the private network — a non-loopback hop —
  so the downstream enforces its device token on relayed traffic and the R2
  invariant ("relayed traffic never inherits loopback trust") holds by topology.
  A downstream **co-located on the gateway host** (a loopback hop) would instead
  grant loopback trust to gatewayed traffic, i.e. tokenless access for any client
  that can reach the gateway through the relay. (This is also why
  `scripts/gateway-test.mjs`, which emulates the gateway and downstream on
  127.0.0.x, cannot assert downstream token enforcement across the hop — it
  proves the relay-key gate instead, and documents the caveat inline.)
- **Current mitigation:** the gateway model exists for **egress-less**
  downstreams (the downstream cannot reach the relay while the gateway can),
  which implies a network boundary between them; co-location is a degenerate
  configuration.
- **Guidance:** ship the item-6 "always require a token" mode and recommend it on
  any downstream that shares a host (or loopback range) with its gateway; fold
  into item 1's off-loopback story.

## 12. Startup config is editable over the API — LOW (no new reach)

- **What:** `PUT /api/config` (daemon) and `PUT /__asm/config` (the Vite UI
  server) rewrite the host's saved startup config (`<data_dir>/startup.conf`):
  which components run, bind address, enrollment token, relay registration,
  bundled relay, managed UI, build profile — and `POST …/apply` makes the host
  run a flagless `scripts/start.sh` on it right away (e.g. rebinding to
  `0.0.0.0`, setting a known enrollment token, or registering to an
  attacker-chosen relay).
- **Current mitigation:** no reach beyond what the caller already has. The
  daemon endpoint sits behind the normal `/api` auth (loopback trust or an
  enrolled device token) — a caller that passes it can already spawn a shell on
  the host. The Vite endpoint is reachable by whoever can load that UI, who can
  already drive the daemon it proxies to (loopback-trusted or token-injected);
  it refuses cross-origin and non-JSON writes (`Origin` must match `Host`,
  `Sec-Fetch-Site` must not be cross-site) so a foreign page in the user's
  browser cannot post to it (the same checks guard its `/apply`). Applying runs
  only the install's own `scripts/apply-config.sh` → `start.sh` with no
  caller-supplied arguments, and only in a process the scripts launched (a
  hand-started daemon refuses); the holder is never restarted. Secrets (the enrollment token, relay keys, the UI proxy token)
  are write-only over both endpoints; the file is `0600` and git-ignored; a
  configured enrollment token must be ≥16 characters (the daemon refuses to
  start with a weaker one); and asmux strips all of them from agent session
  environments (they used to leak there via the scripts' exports).
- **Guidance:** when item 6 ("always require a token") lands, gate these
  endpoints like the rest of `/api`; consider logging config writes in the item-7
  audit log.

## 13. Windows holder pipe: default DACL, and the name can be squatted — LOW (multi-user hosts only)

- **What:** on Windows the daemon↔asmux transport is a named pipe,
  `\.\pipe\asmux-<hash of the socket path>` (see `asmux::socket`). It is
  created with the default security descriptor rather than an explicit
  owner-only ACL, and its name is predictable. Another local account could
  create that name *before* the holder starts; the holder would then refuse to
  start (it requires the first instance), but a daemon started meanwhile would
  connect to the impostor and send it session `create` requests — commands,
  args, cwd and env.
- **Current mitigation:** remote (SMB) clients are rejected. The default DACL
  grants full control only to the creating user, SYSTEM and Administrators and
  *read* to everyone else; driving the holder needs write access to send
  `hello`, so no other non-admin account can control a live holder — the
  practical equivalent of the Unix socket's `0600`. The first pipe instance is
  created with `FILE_FLAG_FIRST_PIPE_INSTANCE`, so nobody can attach a second
  server to a live holder's name. Squatting needs a second interactive account
  on the same machine, and on a single-user workstation there is none.
- **Guidance:** before supporting shared Windows hosts, (a) create the pipe
  with an explicit DACL for the current user SID only, and (b) have the daemon
  verify the server end (`GetNamedPipeServerProcessId` → that process's token
  user equals ours) before sending anything. Both need Win32 FFI the
  `#![forbid(unsafe_code)]` holder cannot host, so they belong in a small
  sibling crate, the way `asmux-wire` hosts the generated FlatBuffers code.
