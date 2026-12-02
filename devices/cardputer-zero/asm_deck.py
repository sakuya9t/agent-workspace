#!/usr/bin/env python3
"""ASM Deck for the M5Stack Cardputer Zero.

A keyboard-driven, 320x170 version of the web client's /deck: it lists the live
agent sessions of one or more ASM daemons, puts the ones that need you first,
and answers an agent's numbered approval menu with a key press.

It talks to the same authenticated daemon API as the web deck (docs/deck.md):
  GET  /api/events                     push channel; "sessions" = list changed
  GET  /api/sessions, /api/workspaces  the list itself, workspace names
  GET  /api/sessions/:id/deck          the approval menu, or {"prompt": null}
  POST /api/sessions/:id/deck/respond  {revision, option_id}

The daemon parses terminals and sends the keystrokes; this app only maps keys
to option ids. It draws straight to the framebuffer (RGB565) and reads the
keyboard through evdev, so it runs under the stock APPLaunch launcher with only
the Python, Pillow and numpy the OS image already ships.

Config: ~/.config/asm-deck/config.json (override with ASM_DECK_CONFIG)
  {"daemons": [{"name": "desktop", "url": "http://host:4600", "token": "..."}],
   "sound": true}
Enroll from the device itself:  asm_deck.py enroll URL ENROLLMENT_TOKEN|- [NAME]
(devices/cardputer-zero/install.sh does this for you from the ASM host.)
"""

import base64
import fcntl
import json
import os
import select
import signal
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from urllib.parse import urlsplit

W, H = 320, 170

# Palette shared with the web deck (client/src/styles.css, .deck-shell).
BG = (8, 11, 14)
SURFACE = (16, 21, 26)
EDGE = (36, 45, 53)
INK = (232, 240, 242)
MUTED = (127, 144, 151)
DIM = (74, 86, 92)
MINT = (94, 226, 198)
AMBER = (255, 180, 84)
RED = (255, 107, 100)
BLUE = (117, 160, 255)

CONFIG_PATH = os.environ.get(
    "ASM_DECK_CONFIG", os.path.expanduser("~/.config/asm-deck/config.json")
)
FB_DEVICE = os.environ.get("APPLAUNCH_LINUX_FBDEV_DEVICE", "/dev/fb0")
ALERT_SOUND = "/usr/share/APPLaunch/share/audio/Ding2.wav"

FONT_SANS = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"
FONT_BOLD = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"
FONT_MONO = "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"
FONT_CJK = "/usr/share/APPLaunch/share/font/NotoSansCJK-Regular.ttc"

NEEDS_YOU = ("approval_needed", "likely_blocked", "error")
STATE_LABEL = {
    "approval_needed": "approval",
    "likely_blocked": "waiting",
    "error": "error",
    "activity": "working",
    "idle": "idle",
    "none": "quiet",
}

# Linux evdev key codes (linux/input-event-codes.h).
KEY_ESC, KEY_BACKSPACE, KEY_ENTER, KEY_KPENTER, KEY_SPACE = 1, 14, 28, 96, 57
KEY_Q, KEY_R, KEY_M, KEY_J, KEY_K = 16, 19, 50, 36, 37
KEY_F, KEY_X, KEY_Z, KEY_C = 33, 45, 44, 46
KEY_UP, KEY_DOWN, KEY_LEFT, KEY_RIGHT = 103, 108, 105, 106
KEY_PAGEUP, KEY_PAGEDOWN = 104, 109
EV_KEY = 1
# The launcher's navigation aliases (cp0_keyboard_navigation_contract.h):
# F/X/Z/C are the arrow diamond on a keyboard without dedicated arrows.
NAV = {
    KEY_UP: "up", KEY_F: "up", KEY_K: "up",
    KEY_DOWN: "down", KEY_X: "down", KEY_J: "down",
    KEY_LEFT: "left", KEY_Z: "left", KEY_PAGEUP: "left",
    KEY_RIGHT: "right", KEY_C: "right", KEY_PAGEDOWN: "right",
    KEY_ENTER: "enter", KEY_KPENTER: "enter", KEY_SPACE: "enter",
    KEY_ESC: "back", KEY_BACKSPACE: "back",
    KEY_Q: "quit", KEY_R: "refresh", KEY_M: "mute",
}
# KEY_1..KEY_9 are 2..10.
DIGITS = {code: code - 1 for code in range(2, 11)}

LIST_GAP_S = 1.5  # at most one list fetch per this many seconds per daemon
POLL_S = 30.0  # refetch even without a push hint, in case one was missed
PROMPT_POLL_S = 1.0
SPIN_S = 0.25  # spinner frame time; only the spinner patches are redrawn


def log(*parts):
    print("[asm-deck]", *parts, file=sys.stderr, flush=True)


# --------------------------------------------------------------------------
# Config
# --------------------------------------------------------------------------


def load_config():
    try:
        with open(CONFIG_PATH) as f:
            cfg = json.load(f)
    except FileNotFoundError:
        return {"daemons": [], "sound": True}
    cfg.setdefault("daemons", [])
    cfg.setdefault("sound", True)
    return cfg


def save_config(cfg):
    os.makedirs(os.path.dirname(CONFIG_PATH), exist_ok=True)
    tmp = CONFIG_PATH + ".tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump(cfg, f, indent=2)
    os.replace(tmp, CONFIG_PATH)


def enroll(url, enrollment_token, name):
    """Exchange the daemon's enrollment token for a device token and save it.
    Keeps a saved token that still works, so re-running an install does not
    pile up device records on the daemon. A token of "-" is read from stdin."""
    url = url.rstrip("/")
    cfg = load_config()
    for d in cfg["daemons"]:
        if d.get("url", "").rstrip("/") == url and d.get("token"):
            try:
                http_json(url, d["token"], "GET", "/api/workspaces", timeout=10)
            except HttpError as e:
                if e.status != 401:
                    raise
            else:
                d["name"] = name
                save_config(cfg)
                print(f"already enrolled with {url}; kept the saved token")
                return
    if enrollment_token == "-":
        enrollment_token = sys.stdin.readline().strip()
    body = json.dumps(
        {"enrollment_token": enrollment_token, "device_name": socket.gethostname()}
    ).encode()
    req = urllib.request.Request(
        url + "/api/auth/enroll", data=body, headers={"Content-Type": "application/json"}
    )
    with urllib.request.urlopen(req, timeout=10) as r:
        reply = json.load(r)
    cfg["daemons"] = [d for d in cfg["daemons"] if d.get("url", "").rstrip("/") != url]
    cfg["daemons"].append({"name": name, "url": url, "token": reply["device_token"]})
    save_config(cfg)
    print(f"enrolled as device {reply['device_id']}; saved {CONFIG_PATH}")


# --------------------------------------------------------------------------
# Daemon client
# --------------------------------------------------------------------------


class HttpError(Exception):
    def __init__(self, status, message):
        super().__init__(f"HTTP {status}: {message}")
        self.status = status


def http_json(base, token, method, path, body=None, timeout=10):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(base + path, data=data, method=method)
    req.add_header("Authorization", "Bearer " + token)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return json.load(r)
    except urllib.error.HTTPError as e:
        try:
            message = json.load(e).get("error", e.reason)
        except Exception:
            message = e.reason
        raise HttpError(e.code, message) from None


class WebSocket:
    """Just enough RFC 6455 client for the daemon's /api/events channel."""

    def __init__(self, url, headers, timeout=10):
        u = urlsplit(url)
        secure = u.scheme in ("https", "wss")
        port = u.port or (443 if secure else 80)
        sock = socket.create_connection((u.hostname, port), timeout=timeout)
        if secure:
            sock = ssl.create_default_context().wrap_socket(sock, server_hostname=u.hostname)
        key = base64.b64encode(os.urandom(16)).decode()
        path = (u.path or "/") + ("?" + u.query if u.query else "")
        lines = [
            f"GET {path} HTTP/1.1",
            f"Host: {u.netloc}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {key}",
            "Sec-WebSocket-Version: 13",
        ] + [f"{k}: {v}" for k, v in headers.items()]
        sock.sendall(("\r\n".join(lines) + "\r\n\r\n").encode())
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = sock.recv(4096)
            if not chunk:
                raise ConnectionError("closed during handshake")
            buf += chunk
            if len(buf) > 65536:
                raise ConnectionError("oversized handshake")
        head, self.buf = buf.split(b"\r\n\r\n", 1)
        self.message = b""
        status = head.split(b"\r\n", 1)[0].decode(errors="replace")
        if " 101 " not in status + " ":
            code = int(status.split()[1]) if len(status.split()) > 1 else 0
            raise HttpError(code, status)
        self.sock = sock

    def _frame(self):
        """Parse one whole frame from the buffer, or None if it is incomplete.
        Nothing is consumed until the frame is complete, so a read timeout
        mid-frame loses nothing."""
        b = self.buf
        if len(b) < 2:
            return None
        n, at = b[1] & 0x7F, 2
        if n == 126:
            if len(b) < 4:
                return None
            n, at = struct.unpack("!H", b[2:4])[0], 4
        elif n == 127:
            if len(b) < 10:
                return None
            n, at = struct.unpack("!Q", b[2:10])[0], 10
        mask = b""
        if b[1] & 0x80:
            mask, at = b[at:at + 4], at + 4
        if len(b) < at + n:
            return None
        payload = b[at:at + n]
        if mask:
            payload = bytes(c ^ mask[i % 4] for i, c in enumerate(payload))
        self.buf = b[at + n:]
        return b[0] & 0x80, b[0] & 0x0F, payload

    def send(self, opcode, payload=b""):
        mask = os.urandom(4)
        n = len(payload)
        if n < 126:
            head = struct.pack("!BB", 0x80 | opcode, 0x80 | n)
        elif n < 65536:
            head = struct.pack("!BBH", 0x80 | opcode, 0x80 | 126, n)
        else:
            head = struct.pack("!BBQ", 0x80 | opcode, 0x80 | 127, n)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        self.sock.sendall(head + mask + masked)

    def recv_text(self):
        """Next text message; answers pings on the way. Raises socket.timeout."""
        while True:
            frame = self._frame()
            if frame is None:
                chunk = self.sock.recv(65536)
                if not chunk:
                    raise ConnectionError("socket closed")
                self.buf += chunk
                continue
            fin, opcode, payload = frame
            if opcode == 0x9:
                self.send(0xA, payload)
            elif opcode == 0x8:
                raise ConnectionError("server closed the event channel")
            elif opcode in (0x0, 0x1, 0x2):
                self.message += payload
                if fin:
                    text, self.message = self.message.decode(errors="replace"), b""
                    return text

    def close(self):
        try:
            self.send(0x8)
        except OSError:
            pass
        self.sock.close()


class Daemon(threading.Thread):
    """Keeps one daemon's live sessions current; wakes the UI on change."""

    def __init__(self, conf, wake):
        super().__init__(daemon=True)
        self.name_ = conf.get("name") or urlsplit(conf["url"]).hostname
        self.base = conf["url"].rstrip("/")
        self.token = conf["token"]
        self.wake = wake
        self.lock = threading.Lock()
        self.sessions = []  # live sessions only
        self.workspaces = {}
        self.online = False
        self.error = "connecting"
        self.loaded = False
        self.refetch = threading.Event()

    def call(self, method, path, body=None, timeout=10):
        return http_json(self.base, self.token, method, path, body, timeout)

    def fetch(self):
        sessions = self.call("GET", "/api/sessions", timeout=20)["sessions"]
        live = [s for s in sessions if s.get("status") in ("running", "starting")]
        if any(s.get("workspace_id") not in self.workspaces for s in live):
            ws = self.call("GET", "/api/workspaces")["workspaces"]
            self.workspaces = {w["id"]: w["name"] for w in ws}
        with self.lock:
            self.sessions = live
            self.online, self.error, self.loaded = True, "", True
        self.wake()

    def set_offline(self, error):
        with self.lock:
            changed = self.online or self.error != error
            self.online, self.error = False, error
        if changed:
            self.wake()

    def run(self):
        backoff = 2.0
        while True:
            ws = None
            try:
                self.fetch()
                try:
                    ws = WebSocket(
                        self.base + "/api/events",
                        {"Authorization": "Bearer " + self.token},
                    )
                except HttpError as e:
                    if e.status != 404:
                        raise
                    log(self.name_, "has no /api/events; polling")
                backoff = 2.0
                self.listen(ws)
            except HttpError as e:
                self.set_offline("token rejected" if e.status == 401 else str(e))
            except (OSError, ValueError, KeyError) as e:
                self.set_offline(short_error(e))
            finally:
                if ws:
                    ws.close()
            time.sleep(backoff)
            backoff = min(backoff * 2, 30.0)

    def listen(self, ws):
        """Fetch on each push hint (paced), on demand, and every POLL_S."""
        last_fetch = time.monotonic()
        pending = False
        poll = POLL_S if ws else 3.0
        if ws:
            ws.sock.settimeout(0.5)
        while True:
            if ws:
                try:
                    frame = json.loads(ws.recv_text())
                    if frame.get("t") in ("hello", "sessions"):
                        pending = True
                except socket.timeout:
                    pass
            else:
                time.sleep(0.5)
            if self.refetch.is_set():
                self.refetch.clear()
                pending, last_fetch = True, 0.0
            now = time.monotonic()
            if (pending and now - last_fetch >= LIST_GAP_S) or now - last_fetch >= poll:
                pending = False
                last_fetch = now
                self.fetch()

    def snapshot(self):
        with self.lock:
            return list(self.sessions), self.online, self.error, self.loaded


def short_error(e):
    if isinstance(e, urllib.error.URLError):
        e = e.reason
    if isinstance(e, ConnectionRefusedError):
        return "connection refused"
    if isinstance(e, (socket.timeout, TimeoutError)):
        return "timed out"
    text = str(e) or type(e).__name__
    return text[:60]


# --------------------------------------------------------------------------
# Display and keyboard
# --------------------------------------------------------------------------


class Framebuffer:
    def __init__(self, path):
        self.fd = os.open(path, os.O_RDWR)
        stride_path = f"/sys/class/graphics/{os.path.basename(os.path.realpath(path))}/stride"
        try:
            with open(stride_path) as f:
                self.stride = int(f.read())
        except OSError:
            self.stride = W * 2

    @staticmethod
    def rgb565(img):
        import numpy as np

        a = np.asarray(img, dtype=np.uint16)
        px = ((a[..., 0] >> 3) << 11) | ((a[..., 1] >> 2) << 5) | (a[..., 2] >> 3)
        return px.astype("<u2").tobytes()

    def show(self, img, box=None):
        """Write the whole image, or only box=(x0, y0, x1, y1) of it."""
        x0, y0, x1, y1 = box or (0, 0, W, H)
        data = self.rgb565(img.crop((x0, y0, x1, y1)) if box else img)
        row = (x1 - x0) * 2
        if not box and self.stride == row:
            os.pwrite(self.fd, data, 0)
            return
        for i, y in enumerate(range(y0, y1)):
            os.pwrite(self.fd, data[i * row:(i + 1) * row], y * self.stride + x0 * 2)


EVIOCGBIT_KEY = 0x80604521  # EVIOCGBIT(EV_KEY, 96 bytes)
EVENT = struct.Struct("llHHi")


def open_keyboards():
    """Every evdev device that has Esc and Enter (the built-in keyboard or a USB
    one), or only $ASM_DECK_KEYBOARD when that is set."""
    only = os.environ.get("ASM_DECK_KEYBOARD")
    paths = [only] if only else [
        "/dev/input/" + n for n in sorted(os.listdir("/dev/input")) if n.startswith("event")
    ]
    fds = []
    for path in paths:
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK)
        except OSError:
            continue
        bits = bytearray(96)
        try:
            fcntl.ioctl(fd, EVIOCGBIT_KEY, bits)
        except OSError:
            os.close(fd)
            continue
        has = lambda code: bits[code // 8] >> (code % 8) & 1
        if has(KEY_ESC) and has(KEY_ENTER):
            fds.append(fd)
        else:
            os.close(fd)
    return fds


def read_keys(fd):
    """(code, value) for key presses and auto-repeats waiting on fd."""
    out = []
    try:
        data = os.read(fd, EVENT.size * 64)
    except BlockingIOError:
        return out
    except OSError:
        return None  # device went away
    for i in range(0, len(data) - EVENT.size + 1, EVENT.size):
        _, _, etype, code, value = EVENT.unpack_from(data, i)
        if etype == EV_KEY and value in (1, 2):
            out.append((code, value))
    return out


class Fonts:
    def __init__(self):
        from PIL import ImageFont

        def load(path, size):
            try:
                return ImageFont.truetype(path, size)
            except OSError:
                return ImageFont.load_default()

        self.load = load
        self.cache = {}

    def get(self, kind, size, text=""):
        if any(ord(ch) >= 0x2E80 for ch in text):
            kind = "cjk"
        key = (kind, size)
        if key not in self.cache:
            path = {"sans": FONT_SANS, "bold": FONT_BOLD, "mono": FONT_MONO, "cjk": FONT_CJK}[kind]
            self.cache[key] = self.load(path, size)
        return self.cache[key]


# --------------------------------------------------------------------------
# UI
# --------------------------------------------------------------------------


def group(session):
    attention = session.get("attention_state") or "none"
    if attention in NEEDS_YOU:
        return 0
    if attention == "activity" or session.get("status") == "starting":
        return 1
    return 2


def tone(session):
    attention = session.get("attention_state") or "none"
    if attention == "error":
        return RED
    if attention in NEEDS_YOU:
        return AMBER
    if group(session) == 1:
        return MINT
    return DIM


def state_label(session):
    if session.get("status") == "starting":
        return "starting"
    return STATE_LABEL.get(session.get("attention_state") or "none", "quiet")


def title_of(session):
    return (
        session.get("title")
        or os.path.basename((session.get("working_directory") or "").rstrip("/"))
        or session["id"][:8]
    )


def age(ms, now):
    if not ms:
        return ""
    s = max(0, int(now - ms / 1000))
    if s < 60:
        return f"{s}s"
    if s < 3600:
        return f"{s // 60}m"
    if s < 86400:
        return f"{s // 3600}h"
    return f"{s // 86400}d"


class Item:
    __slots__ = ("daemon", "session")

    def __init__(self, daemon, session):
        self.daemon, self.session = daemon, session

    @property
    def key(self):
        return (self.daemon.base, self.session["id"])


class App:
    ROW_H = 30
    HEAD_H = 20

    def __init__(self, cfg, fb):
        from PIL import Image, ImageDraw

        self.Image, self.ImageDraw = Image, ImageDraw
        self.cfg = cfg
        self.fb = fb
        self.fonts = Fonts()
        self.rfd, self.wfd = os.pipe()
        os.set_blocking(self.wfd, False)
        self.daemons = [Daemon(d, self.wake) for d in cfg["daemons"] if d.get("url") and d.get("token")]
        self.items = []
        self.cursor = 0
        self.scroll = 0
        self.detail = None  # Item being viewed
        self.prompt = None  # {"revision", "question", "detail", "options", "selected"} or None
        self.prompt_key = None
        self.prompt_state = "idle"  # idle | loading | ready | none | error
        self.prompt_cursor = 0
        self.prompt_lock = threading.Lock()
        self.prompt_wake = threading.Event()
        self.toast = None  # (text, color, until)
        self.flash_until = 0.0
        self.seen_needy = None  # keys needing attention at the last refresh
        self.running = True
        self.spin = 0
        self.sending = False
        self.frame = None  # the last full frame, for spinner-only updates
        self.spinners = []  # (x, y, color, background) of each visible spinner

    # ---- plumbing -------------------------------------------------------

    def wake(self):
        try:
            os.write(self.wfd, b"x")
        except BlockingIOError:
            pass

    def drain_wake(self):
        try:
            while os.read(self.rfd, 4096):
                pass
        except BlockingIOError:
            pass

    def say(self, text, color=INK, seconds=2.0):
        self.toast = (text, color, time.monotonic() + seconds)

    def start(self):
        os.set_blocking(self.rfd, False)
        for d in self.daemons:
            d.start()
        threading.Thread(target=self.prompt_loop, daemon=True).start()

    # ---- model ----------------------------------------------------------

    def refresh_items(self):
        items = []
        for d in self.daemons:
            sessions, _, _, _ = d.snapshot()
            items.extend(Item(d, s) for s in sessions)
        # Stable within a group (newest session first): rows move only when a
        # session changes group, not every time an agent prints something.
        items.sort(key=lambda it: (group(it.session), -(it.session.get("created_at") or 0)))
        selected = self.items[self.cursor].key if self.items and self.cursor < len(self.items) else None
        self.items = items
        keys = [it.key for it in items]
        self.cursor = keys.index(selected) if selected in keys else min(self.cursor, max(0, len(items) - 1))

        needy = {it.key for it in items if group(it.session) == 0}
        if self.seen_needy is not None and needy - self.seen_needy:
            self.alert()
        if all(d.loaded for d in self.daemons):
            self.seen_needy = needy

        if self.detail:
            match = [it for it in items if it.key == self.detail.key]
            if match:
                self.detail = match[0]
            else:
                self.detail = None
                self.say("Session ended", MUTED)

    def alert(self):
        self.flash_until = time.monotonic() + 1.2
        if self.cfg.get("sound", True) and os.path.exists(ALERT_SOUND):
            try:
                subprocess.Popen(
                    ["aplay", "-q", ALERT_SOUND],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
            except OSError:
                pass

    # ---- prompt worker --------------------------------------------------

    def prompt_loop(self):
        """While a session is open, keep its approval menu current."""
        while True:
            self.prompt_wake.wait(PROMPT_POLL_S)
            self.prompt_wake.clear()
            item = self.detail
            if not item:
                continue
            try:
                reply = item.daemon.call("GET", f"/api/sessions/{item.session['id']}/deck", timeout=5)
                prompt, state = reply.get("prompt"), "ready" if reply.get("prompt") else "none"
            except (HttpError, OSError, ValueError) as e:
                prompt, state = None, "error"
                log("deck prompt:", short_error(e))
            with self.prompt_lock:
                if self.detail is None or self.detail.key != item.key:
                    continue
                new_revision = (prompt or {}).get("revision") != (self.prompt or {}).get("revision")
                self.prompt, self.prompt_state = prompt, state
                if prompt and new_revision:
                    ids = [o["id"] for o in prompt["options"]]
                    sel = prompt.get("selected")
                    self.prompt_cursor = ids.index(sel) if sel in ids else 0
            self.wake()

    def respond(self, option_id):
        item, prompt = self.detail, self.prompt
        if not item or not prompt or self.sending:
            return
        self.sending = True
        label = next((o["label"] for o in prompt["options"] if o["id"] == option_id), "")
        self.say(f"Sending {option_id}…", MUTED, 5)
        self.render()

        def send():
            try:
                item.daemon.call(
                    "POST",
                    f"/api/sessions/{item.session['id']}/deck/respond",
                    {"revision": prompt["revision"], "option_id": option_id},
                )
                self.say(f"Sent: {label}", MINT)
                if self.detail and self.detail.key == item.key:
                    self.detail = None
                item.daemon.refetch.set()
            except HttpError as e:
                if e.status == 409:
                    self.say("Prompt changed, check again", AMBER)
                else:
                    self.say(short_error(e), RED, 3)
                self.prompt_wake.set()
            except (OSError, ValueError) as e:
                self.say(short_error(e), RED, 3)
            self.sending = False
            self.wake()

        threading.Thread(target=send, daemon=True).start()

    # ---- input ----------------------------------------------------------

    def on_key(self, code):
        action = NAV.get(code)
        if self.detail:
            self.on_detail_key(code, action)
        else:
            self.on_list_key(action)
        if action == "mute":
            self.cfg["sound"] = not self.cfg.get("sound", True)
            try:
                save_config(self.cfg)
            except OSError:
                pass
            self.say("Sound on" if self.cfg["sound"] else "Sound off", INK)
        elif action == "refresh":
            for d in self.daemons:
                d.refetch.set()
            self.say("Refreshing…", MUTED, 1)

    def on_list_key(self, action):
        n = len(self.items)
        if action == "up" and n:
            self.cursor = (self.cursor - 1) % n
        elif action == "down" and n:
            self.cursor = (self.cursor + 1) % n
        elif action == "left" and n:
            self.cursor = max(0, self.cursor - self.visible_rows())
        elif action == "right" and n:
            self.cursor = min(n - 1, self.cursor + self.visible_rows())
        elif action == "enter" and n:
            self.open(self.items[self.cursor])
        elif action in ("back", "quit"):
            self.running = False

    def open(self, item):
        with self.prompt_lock:
            self.detail = item
            self.prompt, self.prompt_state, self.prompt_cursor = None, "loading", 0
        self.prompt_wake.set()

    def on_detail_key(self, code, action):
        prompt = self.prompt if self.prompt_state == "ready" else None
        if action in ("back", "quit") or action == "left":
            self.detail = None
            return
        if not prompt:
            return
        ids = [o["id"] for o in prompt["options"]]
        if code in DIGITS and DIGITS[code] in ids:
            self.respond(DIGITS[code])
        elif action == "up":
            self.prompt_cursor = (self.prompt_cursor - 1) % len(ids)
        elif action == "down":
            self.prompt_cursor = (self.prompt_cursor + 1) % len(ids)
        elif action == "enter":
            self.respond(ids[self.prompt_cursor])

    # ---- drawing helpers ------------------------------------------------

    def fit(self, draw, text, font_kind, size, width):
        font = self.fonts.get(font_kind, size, text)
        if draw.textlength(text, font=font) <= width:
            return text, font
        lo, hi = 0, len(text)
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if draw.textlength(text[:mid] + "…", font=font) <= width:
                lo = mid
            else:
                hi = mid - 1
        return text[:lo].rstrip() + "…", font

    def text(self, draw, xy, text, font_kind, size, fill, width=None, anchor="la"):
        if width is not None:
            text, font = self.fit(draw, text, font_kind, size, width)
        else:
            font = self.fonts.get(font_kind, size, text)
        draw.text(xy, text, font=font, fill=fill, anchor=anchor)

    def wrap(self, draw, text, font_kind, size, width, max_lines):
        """Greedy word wrap (character wrap for unspaced scripts), ellipsized
        when it runs past max_lines."""
        lines = []
        for para in text.splitlines():
            font = self.fonts.get(font_kind, size, para)
            sep = " " if " " in para else ""
            line = ""
            for word in (para.split(" ") if sep else list(para)):
                trial = line + sep + word if line else word
                if draw.textlength(trial, font=font) <= width or not line:
                    line = trial
                else:
                    lines.append(line)
                    line = word
            lines.append(line)
        if len(lines) > max_lines:
            lines = lines[:max_lines]
            lines[-1] = lines[-1] + "…"
        return [self.fit(draw, line, font_kind, size, width)[0] for line in lines]

    def visible_rows(self):
        return (H - self.HEAD_H) // self.ROW_H

    # ---- screens --------------------------------------------------------

    def render(self):
        img = self.Image.new("RGB", (W, H), BG)
        draw = self.ImageDraw.Draw(img)
        self.spinners = []
        now = time.time()
        if not self.daemons:
            self.draw_setup(draw)
        elif self.detail:
            self.draw_detail(draw, now)
        else:
            self.draw_list(draw, now)
        self.draw_toast(draw)
        self.fb.show(img)
        self.frame = img

    def tick_spinners(self):
        """Advance only the spinners: a few 13x13 patches instead of a ~50 ms
        full frame, so a list of working agents costs almost no CPU."""
        draw = self.ImageDraw.Draw(self.frame)
        for x, y, color, bg in self.spinners:
            draw.rectangle([x - 6, y - 6, x + 6, y + 6], fill=bg)
            self.draw_spinner(draw, x, y, color)
            self.fb.show(self.frame, (x - 6, y - 6, x + 7, y + 7))

    def draw_header(self, draw, title, right):
        flashing = time.monotonic() < self.flash_until
        draw.rectangle([0, 0, W, self.HEAD_H - 1], fill=(58, 40, 14) if flashing else SURFACE)
        draw.line([0, self.HEAD_H - 1, W, self.HEAD_H - 1], fill=EDGE)
        # Four-square mark, as on the web deck's wordmark.
        for i, (dx, dy) in enumerate(((0, 0), (5, 0), (0, 5), (5, 5))):
            draw.rectangle([6 + dx, 5 + dy, 9 + dx, 8 + dy], fill=MINT if i != 3 else AMBER)
        self.text(draw, (21, 10), title, "bold", 11, INK, width=150, anchor="lm")
        x = W - 6
        for text, color in reversed(right):
            font = self.fonts.get("sans", 10)
            draw.text((x, 10), text, font=font, fill=color, anchor="rm")
            x -= draw.textlength(text, font=font) + 7

    def draw_counts(self):
        counts = [0, 0, 0]
        for it in self.items:
            counts[group(it.session)] += 1
        parts = []
        if counts[0]:
            parts.append((f"{counts[0]} need you", AMBER))
        if counts[1]:
            parts.append((f"{counts[1]} working", MINT))
        if counts[2]:
            parts.append((f"{counts[2]} idle", MUTED))
        if not self.cfg.get("sound", True):
            parts.append(("mute", DIM))
        offline = [d.name_ for d in self.daemons if not d.snapshot()[1]]
        if offline and self.items:
            parts.insert(0, (f"{', '.join(offline)} offline", RED))
        return parts

    def draw_list(self, draw, now):
        offline = [d for d in self.daemons if not d.snapshot()[1]]
        right = self.draw_counts()
        self.draw_header(draw, "Agents", right)
        top = self.HEAD_H
        if not self.items:
            if offline and len(offline) == len(self.daemons):
                d = offline[0]
                self.text(draw, (W // 2, 70), f"Can't reach {d.name_}", "bold", 14, RED, anchor="mm")
                self.text(draw, (W // 2, 92), d.snapshot()[2], "sans", 11, MUTED, width=300, anchor="mm")
                self.text(draw, (W // 2, 112), d.base, "mono", 10, DIM, width=300, anchor="mm")
            elif not all(d.snapshot()[3] for d in self.daemons):
                self.text(draw, (W // 2, 92), "Connecting…", "sans", 13, MUTED, anchor="mm")
            else:
                self.text(draw, (W // 2, 84), "No live sessions", "bold", 14, INK, anchor="mm")
                self.text(draw, (W // 2, 106), "Start one in ASM and it shows up here", "sans", 10, MUTED, anchor="mm")
            return

        rows = self.visible_rows()
        if self.cursor < self.scroll:
            self.scroll = self.cursor
        elif self.cursor >= self.scroll + rows:
            self.scroll = self.cursor - rows + 1
        self.scroll = max(0, min(self.scroll, max(0, len(self.items) - rows)))
        multi = len(self.daemons) > 1
        for row, it in enumerate(self.items[self.scroll:self.scroll + rows]):
            idx = self.scroll + row
            s = it.session
            y = top + row * self.ROW_H
            color = tone(s)
            g = group(s)
            if idx == self.cursor:
                draw.rounded_rectangle([3, y + 2, W - 6, y + self.ROW_H - 1], radius=5, fill=SURFACE, outline=EDGE)
            draw.rounded_rectangle([7, y + 6, 9, y + self.ROW_H - 4], radius=1, fill=color)
            self.draw_glyph(draw, 21, y + 11, s, color)
            if g == 1:
                self.spinners.append((21, y + 11, color, SURFACE if idx == self.cursor else BG))
            title = title_of(s)
            when = age(s.get("state_since") or s.get("last_activity_at"), now)
            label = state_label(s)
            font_r = self.fonts.get("sans", 10)
            right_w = draw.textlength(when, font=font_r)
            self.text(draw, (30, y + 11), title, "bold" if g < 2 else "sans", 12, INK if g < 2 else MUTED,
                      width=W - 48 - right_w, anchor="lm")
            draw.text((W - 12, y + 11), when, font=font_r, fill=color if g < 2 else DIM, anchor="rm")
            workspace = it.daemon.workspaces.get(s.get("workspace_id"), "")
            meta = " · ".join(p for p in (workspace, s.get("agent_plugin_id"), it.daemon.name_ if multi else "") if p)
            label_w = draw.textlength(label, font=font_r)
            draw.text((W - 12, y + 23), label, font=font_r, fill=color if g < 2 else DIM, anchor="rm")
            self.text(draw, (30, y + 23), meta, "sans", 10, MUTED if g < 2 else DIM, width=W - 50 - label_w, anchor="lm")
        if len(self.items) > rows:
            track = H - top - 6
            bar = max(12, track * rows // len(self.items))
            pos = top + 3 + (track - bar) * self.scroll // max(1, len(self.items) - rows)
            draw.rounded_rectangle([W - 3, pos, W - 1, pos + bar], radius=1, fill=EDGE)

    def draw_glyph(self, draw, x, y, session, color):
        g = group(session)
        if g == 0:
            # Attention: a filled diamond.
            draw.polygon([(x, y - 5), (x + 5, y), (x, y + 5), (x - 5, y)], fill=color)
        elif g == 1:
            self.draw_spinner(draw, x, y, color)
        else:
            draw.ellipse([x - 3, y - 3, x + 3, y + 3], outline=color, width=1)

    def draw_spinner(self, draw, x, y, color):
        # Working: a ring with a moving gap.
        start = (self.spin * 45) % 360
        draw.arc([x - 5, y - 5, x + 5, y + 5], start=start, end=start + 270, fill=color, width=2)

    def draw_detail(self, draw, now):
        it = self.detail
        s = it.session
        color = tone(s)
        self.draw_header(draw, title_of(s), [(state_label(s), color), (age(s.get("state_since"), now), MUTED)])
        y = self.HEAD_H + 4
        workspace = it.daemon.workspaces.get(s.get("workspace_id"), "")
        meta = " · ".join(p for p in (workspace, s.get("agent_plugin_id"), s.get("branch")) if p)
        self.text(draw, (8, y), meta, "sans", 10, MUTED, width=W - 16)
        y += 15

        prompt = self.prompt if self.prompt_state == "ready" else None
        if not prompt:
            if self.prompt_state == "loading":
                msg, sub = "Reading the terminal…", ""
            elif group(s) == 0:
                msg = "Needs you in the terminal"
                sub = s.get("attention_reason") or "This prompt can't be answered from the deck. Open ASM on a computer."
            elif group(s) == 1:
                msg, sub = "Working…", f"Last output {age(s.get('last_activity_at'), now)} ago"
            else:
                msg, sub = "Idle", f"Quiet for {age(s.get('state_since') or s.get('last_activity_at'), now)}"
            if self.prompt_state == "error":
                sub = "Couldn't read the prompt; retrying"
            self.text(draw, (8, y + 12), msg, "bold", 14, color if group(s) < 2 else INK)
            for i, line in enumerate(self.wrap(draw, sub, "sans", 11, W - 16, 4)):
                self.text(draw, (8, y + 36 + i * 15), line, "sans", 11, MUTED)
            self.text(draw, (8, H - 8), "esc back", "sans", 9, DIM, anchor="lm")
            return

        options = prompt["options"]
        opt_h = 18
        max_opts = min(len(options), 5)
        question = self.wrap(draw, prompt.get("question") or "Approval requested", "bold", 12, W - 16, 2)
        for line in question:
            self.text(draw, (8, y), line, "bold", 12, INK)
            y += 16
        space = H - y - max_opts * opt_h - 4
        detail_lines = max(0, space // 13)
        if detail_lines and prompt.get("detail"):
            for line in self.wrap(draw, prompt["detail"], "mono", 10, W - 16, detail_lines):
                self.text(draw, (8, y), line, "mono", 10, MUTED)
                y += 13
        y = H - max_opts * opt_h - 2
        first = max(0, min(self.prompt_cursor - max_opts + 1, len(options) - max_opts))
        for i, opt in enumerate(options[first:first + max_opts]):
            idx = first + i
            oy = y + i * opt_h
            on = idx == self.prompt_cursor
            if on:
                draw.rounded_rectangle([4, oy, W - 5, oy + opt_h - 2], radius=4, fill=SURFACE, outline=BLUE)
            key = str(opt["id"]) if opt["id"] <= 9 else "·"
            draw.rounded_rectangle([8, oy + 2, 21, oy + opt_h - 4], radius=3, fill=EDGE)
            draw.text((15, oy + opt_h // 2 - 1), key, font=self.fonts.get("bold", 10), fill=INK, anchor="mm")
            self.text(draw, (28, oy + opt_h // 2 - 1), opt["label"], "sans", 11, INK if on else MUTED,
                      width=W - 40, anchor="lm")

    def draw_setup(self, draw):
        self.draw_header(draw, "ASM Deck", [("not set up", AMBER)])
        lines = [
            "No daemon configured.",
            "On the ASM host, run:",
            "  devices/cardputer-zero/install.sh",
            "or on this device:",
            "  asm-deck enroll URL TOKEN",
        ]
        for i, line in enumerate(lines):
            kind = "mono" if line.startswith("  ") else "sans"
            self.text(draw, (10, 34 + i * 20), line.strip() if kind == "sans" else line, kind, 11,
                      INK if i == 0 else MUTED, width=W - 20)

    def draw_toast(self, draw):
        if not self.toast:
            return
        text, color, until = self.toast
        if time.monotonic() > until:
            self.toast = None
            return
        font = self.fonts.get("bold", 11, text)
        tw = min(W - 20, draw.textlength(text, font=font) + 20)
        x0 = (W - tw) // 2
        draw.rounded_rectangle([x0, H - 26, x0 + tw, H - 6], radius=8, fill=(24, 31, 37), outline=color)
        self.text(draw, (W // 2, H - 16), text, "bold", 11, color, width=tw - 14, anchor="mm")

    # ---- main loop ------------------------------------------------------

    def animating(self):
        if self.detail:
            return False
        rows = self.items[self.scroll:self.scroll + self.visible_rows()]
        return any(group(it.session) == 1 for it in rows)

    def run(self):
        keyboards = open_keyboards()
        if not keyboards:
            log("no keyboard found")
        self.start()
        self.refresh_items()
        self.render()
        last_full = last_spin = time.monotonic()
        while self.running:
            if self.animating():
                timeout = SPIN_S
            elif self.toast or time.monotonic() < self.flash_until:
                timeout = 0.3
            else:
                timeout = 5.0
            try:
                ready, _, _ = select.select(keyboards + [self.rfd], [], [], timeout)
            except InterruptedError:
                continue
            dirty = False
            for fd in ready:
                if fd == self.rfd:
                    self.drain_wake()
                    self.refresh_items()
                    dirty = True
                    continue
                keys = read_keys(fd)
                if keys is None:
                    keyboards.remove(fd)
                    os.close(fd)
                    continue
                for code, value in keys:
                    if value == 2 and NAV.get(code) not in ("up", "down", "left", "right"):
                        continue
                    self.on_key(code)
                    dirty = True
            now = time.monotonic()
            overlay = self.toast or now < self.flash_until
            if dirty or overlay or now - last_full >= 5.0:
                # 5 s: keeps the ages current.
                self.render()
                last_full = last_spin = now
            elif self.animating() and now - last_spin >= SPIN_S - 0.01:
                self.spin += 1
                self.tick_spinners()
                last_spin = now


def main(argv):
    if len(argv) >= 4 and argv[1] == "enroll":
        name = argv[4] if len(argv) > 4 else urlsplit(argv[2]).hostname
        enroll(argv[2], argv[3], name)
        return 0
    if len(argv) > 1:
        print(__doc__)
        return 2

    def stop(*_):
        raise SystemExit(0)

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    # No blanking on exit: the launcher repaints the whole screen as soon as
    # its child returns.
    App(load_config(), Framebuffer(FB_DEVICE)).run()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
