# ASM Deck for the M5Stack Cardputer Zero

A keyboard version of the web client's [`/deck`](../../docs/deck.md) for the
Cardputer Zero: a Raspberry Pi CM0 handheld running Debian, with a 320×170 LCD,
a small keyboard and the vendor's APPLaunch launcher. It lists the live agent
sessions of one or more ASM daemons, puts the ones waiting for you first, and
answers an agent's numbered approval menu with a key press.

## Install

From a machine with this repository and ssh access to the Cardputer:

```sh
devices/cardputer-zero/install.sh pi@<cardputer-ip>
```

It builds `asm-deck_<version>_all.deb`, copies it over and installs it with sudo
(you are asked for the Cardputer's password). "ASM Deck" then appears in the
launcher. Remove it with `ssh pi@<cardputer-ip> sudo dpkg -r asm-deck`.

## Log in

The daemon must listen off-loopback, for example
`scripts/start.sh --bind 0.0.0.0:4600`. Open ASM Deck. With no daemon set up it
asks for two things:

- **Daemon address**: the daemon's `ip:port` as the Cardputer reaches it, for
  example `192.168.1.20:4600`. The port is required. A full `http://` or
  `https://` URL with a port also works.
- **Enrollment token**: run `asm-daemon token` (or `scripts/token.sh`) on the
  daemon's host, or read it in the web client's Connections dialog.

Enter connects. The app checks that the address answers, then trades the
enrollment token for a device token of its own. It keeps only that device
token; the enrollment token is not stored. A wrong token or an unreachable
address is reported on the same screen.

`L` in the list opens the login screen again, with the current address filled
in: to point the device at another daemon, or to log in again after its token
was revoked. Logging in replaces the configured daemon. Logging in to the same
daemon again revokes this device's previous record there.

`O` in the list logs out, after a confirmation (Enter; any other key cancels).
The device revokes its own record on the daemon with its token, forgets the
token and returns to the login screen. If the daemon can't be reached, the
token is forgotten anyway and the app says to revoke the device on the daemon.
From a shell on the device: `asm-deck logout`.

To log in from the install instead, pass the address. You are asked for the
token, or it is read from a pipe:

```sh
devices/cardputer-zero/install.sh --daemon 192.168.1.20:4600 pi@<cardputer-ip>
scripts/token.sh | devices/cardputer-zero/install.sh --daemon 192.168.1.20:4600 pi@<cardputer-ip>
```

The device talks plain HTTP to the daemon on the LAN with its own device token,
like any enrolled client. To cut it off, find its id with
`GET /api/auth/devices` (it enrolls under the device's hostname) and
`POST /api/auth/devices/<id>/revoke`.

## Keys

| Screen | Key | Action |
| --- | --- | --- |
| List | `F`/`X` (or arrows, `K`/`J`) | move up / down |
| List | `Z`/`C` | page up / down |
| List | `Enter` | open the session |
| List | `L` | log in: change the daemon, or log in again |
| List | `O`, then `Enter` | log out |
| List | `Esc`, `Q` | quit (holding `Esc` also makes the launcher kill the app) |
| Session | `1`–`9` | answer with that option |
| Session | `F`/`X`, `Enter` | move the pointer, answer with it |
| Session | `Esc`, `Z`, `Q` | back to the list |
| Any | `M` | sound on/off for new "needs you" sessions |
| Any | `R` | refresh now |
| Login | `Tab`, `↑`/`↓` | switch field |
| Login | `Enter` | next field, then connect |
| Login | `Esc` | back to the list (quit when no daemon is set up) |

`F`/`X`/`Z`/`C` are the launcher's own arrow aliases; on the login screen they
type letters. The built-in keyboard sends each symbol as its own key code (`:`
is 80, `.` is 91). The app reads them from the device's keymap,
`/usr/share/keymaps/tca8418_keypad_m5stack_keymap.map`, as the launcher does.
A USB keyboard types the usual US layout. Only the arrows repeat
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
- **Battery** is the fuel gauge's charge (`/sys/class/power_supply/bq27220-0`),
  read every 20 s and shown at the right of every header: amber at 20% or
  less, red at 10% or less, mint while charging.
- **Config** is `~/.config/asm-deck/config.json` on the device (mode 0600):
  `{"daemons": [{"name", "url", "token", "server_id", "device_id"}], "sound": true}`.
  The login screen manages one daemon. To watch several at once, add them from
  a shell on the device: `asm-deck enroll ADDRESS TOKEN|- [NAME]` adds one and
  keeps the others.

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
