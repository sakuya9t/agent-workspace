# ASM Deck for the M5Stack Cardputer Zero

A keyboard version of the web client's [`/deck`](../../docs/deck.md) for the
Cardputer Zero: a Raspberry Pi CM0 handheld running Debian, with a 320×170 LCD,
a small keyboard and the vendor's APPLaunch launcher. It lists the live agent
sessions of one or more ASM daemons, puts the ones waiting for you first, and
answers an agent's numbered approval menu with a key press.

## Install

Run on the ASM host, with the daemon bound off-loopback (for example
`scripts/start.sh --bind 0.0.0.0:4600`):

```sh
devices/cardputer-zero/install.sh pi@<cardputer-ip>
```

It builds `asm-deck_<version>_all.deb`, copies it over, installs it with sudo
(you are asked for the Cardputer's password), and enrolls the device with the
daemon. The enrollment token comes from the daemon over loopback and reaches
the device on stdin. "ASM Deck" then appears in the launcher. Re-running the
script upgrades the app and keeps a working enrollment. Options: `--daemon URL`
if the device reaches the daemon by another address, `--name NAME` for the
label. Remove the app with `ssh pi@<cardputer-ip> sudo dpkg -r asm-deck`.

The device needs nothing beyond its stock image (Python 3, Pillow, numpy). It
talks plain HTTP to the daemon on the LAN with its own device token, like any
enrolled client. To cut it off, find its id with `GET /api/auth/devices` (it
enrolls under the device's hostname) and `POST /api/auth/devices/<id>/revoke`.

## Keys

| Screen | Key | Action |
| --- | --- | --- |
| List | `F`/`X` (or arrows, `K`/`J`) | move up / down |
| List | `Z`/`C` | page up / down |
| List | `Enter` | open the session |
| List | `Esc`, `Q` | quit (holding `Esc` also makes the launcher kill the app) |
| Session | `1`–`9` | answer with that option |
| Session | `F`/`X`, `Enter` | move the pointer, answer with it |
| Session | `Esc`, `Z`, `Q` | back to the list |
| Any | `M` | sound on/off for new "needs you" sessions |
| Any | `R` | refresh now |

`F`/`X`/`Z`/`C` are the launcher's own arrow aliases. Only the arrows repeat
while held: a held `Enter` or digit sends one answer, never a second one to the
next prompt.

## How it works

- **One file, no extra dependencies.** `asm_deck.py` draws with Pillow into
  `/dev/fb0` (RGB565 via numpy) and reads every evdev keyboard directly. The
  launcher stops drawing and stops its screensaver while a child app runs, and
  repaints itself when the app exits.
- **Push, not polling.** The full session list is about 460 KB and takes
  0.3–0.5 s to fetch and parse on the CM0. So the app listens on
  `/api/events` (a small stdlib WebSocket client) and refetches only on a
  `sessions` hint, at most once every 1.5 s, plus every 30 s as a safety net.
  A daemon without `/api/events` is polled every 3 s.
- **The daemon does the terminal work.** The session screen shows
  `GET /api/sessions/:id/deck` (refreshed every second while open), and an
  answer is `POST …/deck/respond` with the prompt's revision. A stale revision
  gets HTTP 409 and the app re-reads the prompt. The daemon serves a prompt
  only while it rates the session as waiting for the user; otherwise the
  session screen says what the session is doing.
- **Config** is `~/.config/asm-deck/config.json` on the device (mode 0600):
  `{"daemons": [{"name", "url", "token"}], "sound": true}`. List several
  daemons to watch them all at once. `asm-deck enroll URL TOKEN|- [NAME]` adds
  one from the device itself.

Measured on the device against a daemon with 3 working and 14 idle sessions:
about 50 MB RSS and 2.8% of one core on average over 38 s, start-up included.
A full frame costs about 50 ms on the CM0, so a working session's spinner
(4 fps) redraws only its own 13×13 patch. A full frame is drawn only when
something changes, and every 5 s to keep the ages current.

## Testing on the device

Running the app over ssh while the launcher is up makes the two fight over the
framebuffer. Physical key presses also reach both. An e2e run needs:

- the app started with `ASM_DECK_KEYBOARD=<uinput event node>`, so it reads only
  a virtual keyboard;
- every process holding `/dev/fb0` paused with SIGSTOP (with a watchdog that
  resumes it);
- screenshots read back from `/dev/fb0`.

Afterwards `systemctl --user restart APPLaunch.service` repaints the launcher.
The approval flow was checked against a throwaway daemon whose session runs a
Claude-style numbered menu. Cursor plus Enter answered option 3 exactly once
while Enter was held with auto-repeat. A digit answered option 2 while the
pointer was on option 1.
