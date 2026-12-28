# Session-list push channel (`GET /api/events`)

Status: **implemented 2026-12-01** (backlog **LIST-PUSH**). Daemon + client.
Test: `scripts/session-events-test.mjs` (sandboxed, daemon + headless Chrome);
units in `api/ws.rs`, `db.rs`, `plugins/title.rs`.

## Request

> The IN USE state of a session now refreshes slowly. Is that a polling model?
> Can we change that to pubsub model so it's arriving more timely?

## What was actually slow (measured 2026-12-01, live install)

The list was purely polled. Every client fetched `/api/sessions` every 1.5 s,
measured from the end of the previous fetch. "In use" was computed at read time
from the attachment registry, so it could never be fresher than the last
completed fetch.

The fetch itself had become the problem. `/api/sessions` returned all 414
sessions, 394 of them archived. For each one it asked the agent plugin for a
title, and that read the session's transcript once the 30 s title cache had
expired. That meant every claude JSONL, plus a walk of the whole 11 GB
`~/.codex/sessions` tree for each codex session. The live daemon read **47 GB**
in its first 2.5 minutes. One request in four took over a second, and the worst
took 15–18 s. Each slow request held back the next poll by the same amount.

A/B test on a sandbox copy of the same 415 session rows, 75 requests 1 s apart:

| | p50 | p95 | max | > 1 s | bytes read |
| --- | --- | --- | --- | --- | --- |
| before | 0.09 s | 18.0 s | 27.1 s | 21 | 31.6 GB |
| skip archived, read ended once | 0.08 s | 2.5 s | 9.0 s | 6 | 1.8 GB |
| + live titles refreshed off-request | 0.07 s | 0.08 s | 0.09 s | 0 | 1.5 GB, all on a background thread |

The first request after a daemon start still read every non-archived title
once (8 s on that data; 27 s before). Since 2026-12-27 a read stops at the
title ([below](#design)), and that request takes 0.15 s.

## Design

Two fixes, independent of each other.

**1. The list answers without reading transcripts.** (`agent_title` in
`api/mod.rs`, `cached` in `plugins/title.rs`)

- Archived sessions are never read. Every view hides them.
- Ended sessions are read once and kept. The key includes `updated_at`, and a
  resume rewrites it.
- Live sessions answer from the cache even after it expires. A single
  `asm-title-refresh` thread re-reads expired ones, one at a time.
- A read never covers a whole transcript (`transcript_title` in
  `plugins/title.rs`, `plugins/jsonl.rs`). The first one searches back from the
  end of the file to the last title, which in practice is within its last
  30 KB. Later ones look only at the lines appended since. A session without a
  title is searched from its start to its first prompt, once. A file that got
  shorter or was created anew is read afresh.

  Transcripts had grown to 1.75 GB for 13 live Claude sessions by 2026-12-27,
  and re-reading them took half a CPU. The same 26 live sessions, measured for
  68 s on sandbox copies side by side:

  | | title thread's CPU | read | daemon's RAM |
  | --- | --- | --- | --- |
  | before | 36% of a core | 3.4 GB | 66 to 802 MB |
  | after | 0.07% of a core | 1.7 MB | 41 to 45 MB |

**2. Changes are pushed.** `GET /api/events` is a WebSocket. It sends JSON text
frames from server to client, each tagged by `t`:

| frame | when | client does |
| --- | --- | --- |
| `{"t":"hello","v":1,"attached":[ids]}` | first frame | takes the set; re-fetches the list once to catch up |
| `{"t":"attached","ids":[ids]}` | a session joins or leaves the attached set (not on takeover) | replaces the set; **no fetch** |
| `{"t":"jobs","running":n,"waiting":n,"needs":n,"asks":[{"kind":"review","num":n,"job":"6 (render)","service":null,"session":"<id>"}],"sessions":{"<id>":{"running":n,"paused":n,"waiting":n,"ram":bytes,"ram_asked":bytes}}}` | after `hello`, and when the host's [job queue](job-queue.md) changed; `{"t":"jobs","elsewhere":true}` if another daemon keeps it; never on a host without a queue | shows the counts on the Jobs button, and a badge on the row of each session with jobs; re-fetches an open Jobs view |
| `{"t":"sessions"}` | a list-visible DB write: session created, status, attention state, title, native id, workspace instance, workspace, copilot pairing | re-fetches the list |

- `attached` always carries the whole set, so the client can never apply a
  stale delta. A lagged subscriber loses nothing.
- `sessions` is a hint, not data. It comes from a coalescing `watch` counter
  in `Db` (`subscribe_changes`). Each socket paces it to at most one per
  second: the first change after a quiet second goes out at once, and the rest
  fold into one trailing hint. Output that leaves the state unchanged never
  fires it. `update_activity` fires when `state_since` was restamped or the
  shown attention state differs from what it writes. The second case is the
  agent's state coming back after a terminal attach cleared it: the clear
  keeps the row's clock, so nothing is restamped. A terminal attach's
  attention clear fires only if a badge was showing.
- Clients ignore unknown `t` values, so new frame types need no version bump.
  Bump `v` only for a change an old client would misread.
- Anything the client sends only counts as a sign that it is still there. Pings
  and the idle timeout match the terminal stream (15 s / 40 s).
- Auth, relay and gateway work unchanged. It is an ordinary `/api` WebSocket:
  `?access_token=` / `?relay_key=`, the vite `/api` proxy with `ws: true`, and
  the relay's byte-level data streams.

**Client.** `useDaemonEvents` is mounted once in `App`, so it also covers the
deck route. It keeps one socket per connected daemon. `useDaemonStates`
overlays the pushed set onto each polled session's `attached`. The push wins,
because a poll already in flight could otherwise bring back the old value.

While a daemon's socket is open, its list poll drops from 1.5 s to a 10 s
fallback. The fallback covers what no push announces: an agent renaming itself
mid-run, and the "last active" clock. If the socket is down, or the daemon is
older and has no `/api/events`, the 1.5 s poll comes back. The client retries
with backoff up to every 30 s.

A hint-driven fetch first joins any fetch already in flight, because that one
may predate the change, and then fetches once more. Hints that arrive in the
meantime collapse into that extra fetch.

Measured in `session-events-test`: "in use" appears 5–7 ms after another
client attaches and clears in about 22 ms, with no list fetch. A stopped
session leaves the live list in about 20 ms.

## Not done

- **The list payload is still the whole table.** That is 441 KB per fetch on
  the live install, mostly archived rows the client discards. Fewer fetches
  make this matter less, but over a relay to a phone it is the next cost.
  Candidate fix: `?archived=0` or a separate archive endpoint.
- **A Codex title still costs a walk of the rollout tree**, about 12 ms per
  session and re-read with 1,680 rollouts. Caching the resolved path per
  session would save it.
- **Push transport for MOB-PUSH.** Web Push for attention could reuse
  `Db::subscribe_changes` as its trigger. The delivery side (relay as carrier,
  subscriptions) is still unbuilt.
