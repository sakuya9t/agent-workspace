# Agent Deck

**Status:** implemented in `90735f6` (2026-07-22); controller API and web UI
below are current as of 2026-07-24.

`/deck` is a button-first control surface for phones and Stream Deck-shaped
screens. It deliberately does not replace the terminal: it shows live sessions
that are working or blocked, collapses idle sessions into one count, and opens
the terminal when a prompt cannot be represented safely as buttons.

The web UI supports 2×4, 4×4, and 4×6 grids. The selected layout is stored in
`asm.deckLayout`. Pagination is part of the button grid, so changing the number
of keys does not change the session or approval model.

## Controller API

A hardware controller can use the same authenticated daemon API as the web UI:

- `GET /api/sessions` — filter live sessions to `attention_state=activity` or a
  needs-user state (`likely_blocked`, `approval_needed`, `error`). Count the
  remaining live sessions as idle.
- `GET /api/sessions/:id/deck` — returns `{ "prompt": null }` when the visible
  terminal state is not safely button-addressable, otherwise:

  ```json
  {
    "prompt": {
      "revision": "8903fc2a136d32d1",
      "question": "Would you like to run the following command?",
      "detail": "Reason: Run the test suite.\n$ cargo test --workspace",
      "options": [
        { "id": 1, "label": "Yes, proceed" },
        { "id": 2, "label": "Yes, and don't ask again" },
        { "id": 3, "label": "No" }
      ],
      "selected": 1
    }
  }
  ```

- `POST /api/sessions/:id/deck/respond` with
  `{ "revision": "…", "option_id": 2 }` — re-reads the live terminal, rejects
  a stale revision with HTTP 409, and sends the required arrow keys plus Enter.
  It does not claim the session's WebSocket attachment, so a terminal viewer is
  not disconnected.

The daemon owns terminal/provider parsing and keystroke generation. A physical
device only maps keys to option ids; it never needs to parse ANSI or know how a
particular agent renders approvals.

Web keys expose stable `data-deck-action` values (`session:*`,
`approval:option:*`, `page:*`, and summary/navigation actions). These are useful
for automation and mirror the action names a hardware adapter should use.

## Cardputer Zero

`devices/cardputer-zero/` is a hardware controller built on this API for the
M5Stack Cardputer Zero. That is a Pi CM0 handheld with a 320×170 LCD and a
keyboard, running the vendor's APPLaunch launcher. Its list puts sessions that
need you first, then working, then idle sessions (dimmed). The session screen
shows `GET …/deck`, and digits `1`–`9` (or the cursor plus Enter) post
`…/deck/respond`. It follows the list through `/api/events` instead of
polling, because the full session list is large for a CM0. It logs in on the
device itself: you type the daemon's `ip:port` and its enrollment token, and
`O` logs it out again (revoking its device record). Its header shows the
device's battery. Install, login, keys and measurements:
[`devices/cardputer-zero/README.md`](../devices/cardputer-zero/README.md).
