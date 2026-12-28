import { UploadProgress } from "./UploadProgress";
import { useEffect, useRef, useState, type ChangeEvent, type MutableRefObject } from "react";
import { Terminal as XTerm } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { streamUrl, api, MAX_ATTACHMENT_BYTES, type HostFile } from "../api";
import { Target } from "../connectionStore";
import { useUiStore } from "../store";
import { copyText } from "../clipboard";
import { glog } from "../gestureLog";
import { ALT_DOWN, ALT_UP, CtrlLatch, SOFT_RETURN, TerminalHandle } from "../terminalTypes";
import { useIsPhone } from "../useIsPhone";
import { useIsTouch } from "../useIsTouch";
import { useTerminalPaste } from "../useTerminalPaste";
import { AudioPreviewModal } from "./AudioPreviewModal";
import { ImagePreviewModal } from "./ImagePreviewModal";
import { PagePreviewModal } from "./PagePreviewModal";
import { VideoPreviewModal } from "./VideoPreviewModal";
import { PasteSheet } from "./PasteSheet";
import { TermControlPanel } from "./TermControlPanel";
import { formatBytes, formatFileSize } from "../format";
import { triggerDownload } from "../download";
import { baseName, imageType, isAudio, isHtmlPage, isVideo } from "../paths";
import { attachTerminalLinks } from "../terminalLinks";
import { replayBytes, scrollbackLines, useTerminalPrefs } from "../terminalPrefs";
import i18n from "../i18n";

/** WS close code the daemon uses when another client takes over the session. */
const CLOSE_SUPERSEDED = 4001;

type StreamState = "loading" | "ready" | "reconnecting";

/** Map a single typed character to its control byte (Ctrl-A → \x01, etc.); pass
 *  anything else (multi-char sequences, non-mappable keys) through untouched. */
function toCtrl(s: string): string {
  if (s.length !== 1) return s;
  const c = s.charCodeAt(0);
  if (c >= 0x61 && c <= 0x7a) return String.fromCharCode(c - 0x60); // a-z → ^A-^Z
  if (c >= 0x40 && c <= 0x5f) return String.fromCharCode(c - 0x40); // @A-Z[\]^_ → ^@-^_
  if (c === 0x20) return "\x00"; // space → ^@ (NUL)
  return s;
}

/**
 * Copying the terminal selection lives on ⌘-C (macOS) and Ctrl-Shift-C
 * (Windows/Linux) so plain Ctrl-C stays SIGINT to the agent. macOS ⌘-C is
 * served natively by xterm's own `copy`-event listener; elsewhere the native
 * copy gesture *is* Ctrl-C, so we claim the Ctrl-Shift-C chord instead —
 * hence the platform split. Paste is the mirror image: ⌘-V is already native on
 * macOS, while on Windows/Linux we take Ctrl-V away from xterm (it would send
 * ^V) so the browser's own paste runs — the only paste that carries an image.
 * See the key handler below.
 */
const isMac = /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent);

interface Props {
  target: Target;
  sessionId: string;
  live: boolean;
  /** Receive an imperative handle when the terminal mounts, and null on
   *  unmount, so shell controls can inject input over the same WS path. */
  onReady?: (handle: TerminalHandle | null) => void;
  /** Mobile Ctrl latch, read on each typed key; when armed/locked the next
   *  soft-keyboard key is transformed to its control code. */
  ctrlRef?: MutableRefObject<CtrlLatch>;
  /** Called after an "armed" one-shot latch is consumed, so the bar resets. */
  onCtrlConsumed?: () => void;
  /** Fires when the view leaves / returns to the live tail, so a shell can offer
   *  a jump-to-end affordance (the mobile pill). See the scroll-state block. */
  onScrollState?: (scrolledAway: boolean) => void;
}

/**
 * xterm.js terminal bound to one session's WebSocket stream.
 *
 * The server owns terminal history and resume: on attach it sends a snapshot
 * repaint (first binary frame) followed by live output. For live sessions we
 * forward keystrokes and resize; for terminal sessions we render the replayed
 * history read-only. Live sockets auto-reconnect after transient loss.
 */
export function TerminalView({
  target,
  sessionId,
  live,
  onReady,
  ctrlRef,
  onCtrlConsumed,
  onScrollState,
}: Props) {
  const containerRef = useRef<HTMLDivElement>(null);
  // Reached from inside the WS effect without becoming effect dependencies
  // (which would tear down and rebuild the terminal on every render).
  const onReadyRef = useRef(onReady);
  onReadyRef.current = onReady;
  const onCtrlConsumedRef = useRef(onCtrlConsumed);
  onCtrlConsumedRef.current = onCtrlConsumed;
  const onScrollStateRef = useRef(onScrollState);
  onScrollStateRef.current = onScrollState;
  // The live socket, mirrored out of the effect so the component-scope image
  // upload can inject over it without the effect's listeners depending on it.
  const wsRef = useRef<WebSocket | null>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);
  const errorTimerRef = useRef<number | undefined>(undefined);
  // The same handle the shell gets from onReady, kept here too so the touch
  // overlay's own buttons can reach the effect-local xterm (paste writes over
  // the socket; copy reads the selection through copySelRef's receipt path).
  const handleRef = useRef<TerminalHandle | null>(null);
  const copySelRef = useRef<() => void>(() => {});
  // "Clear history": effect-local, because it has to re-attach the socket.
  const clearHistoryRef = useRef<() => void>(() => {});
  // Whether a full-screen TUI (claude, vim) holds the alternate buffer. Such an
  // app keeps its own history and the terminal has none to clear, so the Clear
  // button explains that instead of pretending to do something.
  const [altScreen, setAltScreen] = useState(false);
  const isTouch = useIsTouch();
  const isPhone = useIsPhone();
  // Scrolled back from the live tail. The phone shell reads this out through
  // onScrollState to drive its own jump pill; we also keep it here so an iPad —
  // touch on the DESKTOP shell, hence no wheel and no scrollbar — gets the same
  // jump affordance (rendered below, gated `isTouch && !isPhone`). Fed by the
  // scroll-state block inside the WS effect.
  const [scrolledAway, setScrolledAway] = useState(false);
  // A newly mounted xterm is visually indistinguishable from a dead session
  // until its first snapshot arrives. Keep that adoption/attach interval
  // explicit; after a successful paint, later disconnects use a compact badge
  // so existing terminal contents remain visible while the socket reconnects.
  const [streamState, setStreamState] = useState<StreamState>("loading");

  // The iPad control panel's Ctrl latch. The phone shell hands TerminalView a
  // latch through ctrlRef; the desktop shell (an iPad) hands it none, so we own
  // one here and feed it into the same soft-keyboard transform (see sendTyped).
  // panelCtrlRef mirrors the state so the effect-local sendTyped can read it
  // without becoming a dependency (which would rebuild the terminal).
  const [panelCtrl, setPanelCtrl] = useState<CtrlLatch>("off");
  const panelCtrlRef = useRef<CtrlLatch>("off");
  panelCtrlRef.current = panelCtrl;
  const cyclePanelCtrl = () =>
    setPanelCtrl((c) => (c === "off" ? "armed" : c === "armed" ? "locked" : "off"));
  // Named to stay clear of the effect-local `onPaste` DOM listener below, which
  // handles a *native* paste event (images/files) rather than a button tap.
  const {
    onPaste: onPasteTapped,
    pasteSheet,
    submitPaste,
    closePasteSheet,
  } = useTerminalPaste(handleRef);
  // Transient status for an in-flight / failed image paste or a copy receipt,
  // shown as a small overlay (never written into the terminal, which a TUI
  // would repaint over).
  const [uploads, setUploads] = useState<Record<string, { label: string; fraction: number }>>({});
  const nextUpload = useRef(0);
  const [pasteStatus, setPasteStatus] = useState<{
    kind: "busy" | "ok" | "error";
    msg: string;
  } | null>(null);

  const showError = (msg: string) => {
    setPasteStatus({ kind: "error", msg });
    if (errorTimerRef.current) window.clearTimeout(errorTimerRef.current);
    errorTimerRef.current = window.setTimeout(() => setPasteStatus(null), 4000);
  };

  // Upload a pasted/dropped/picked file of ANY type, then inject its stored path
  // over the live socket as prompt text — the drag-and-drop-equivalent the agent
  // loads on submit. An image is just the common case: a PDF, a zip or a CSV is
  // as useful to the agent, and it reads them from the same path. The upload
  // finishes BEFORE the path is injected, so a slow or dropped link never leaves
  // a dangling reference in the prompt. Lifted to component scope so the 📎
  // button and the terminal's paste/drop listeners share one implementation.
  const uploadAndInject = async (file: Blob, name?: string) => {
    if (!live) return;
    // Pre-check the size the daemon enforces anyway, so a too-big file fails
    // instantly and legibly instead of after a long upload ending in a 413.
    if (file.size > MAX_ATTACHMENT_BYTES) {
      showError(
        i18n.t("terminal.attachTooLarge", {
          size: formatBytes(file.size),
          max: formatBytes(MAX_ATTACHMENT_BYTES),
        }),
      );
      return;
    }
    const isImage = file.type.startsWith("image/");
    const id = ++nextUpload.current;
    const label = name
      ? i18n.t("terminal.uploadingNamed", { name })
      : i18n.t("terminal.uploadingImage");
    const onProgress = (fraction: number) =>
      setUploads((active) => ({ ...active, [id]: { label, fraction } }));
    try {
      const r = await api.uploadAttachment(target, sessionId, file, name, onProgress);
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        // Keep the verified image wording for images (docs/image-paste.md
        // proved Claude Code loads exactly this form); everything else says
        // "attached file", which is the same bare-path-in-prose shape.
        const key = isImage ? "terminal.pastedImageRef" : "terminal.attachedFileRef";
        ws.send(JSON.stringify({ t: "i", d: i18n.t(key, { path: r.relative_path }) }));
      }
    } catch (e) {
      showError(i18n.t("terminal.pasteFailed", { message: (e as Error).message }));
    } finally {
      setUploads((active) => {
        const remaining = { ...active };
        delete remaining[id];
        return remaining;
      });
    }
  };
  // The effect's DOM listeners reach the latest closure through this ref, so
  // they never become an effect dependency (which would rebuild the terminal).
  const uploadRef = useRef(uploadAndInject);
  uploadRef.current = uploadAndInject;

  // A host-file link was clicked: fetch the file (the daemon's auth rides the
  // fetch, which a bare <a href> couldn't carry) and hand it to the browser.
  // `resolved` is the exact file the hover's stat found, so a changed cwd
  // can't make the click fetch something else.
  const downloadHostFile = async (file: HostFile) => {
    const name = baseName(file.resolved);
    setPasteStatus({ kind: "busy", msg: i18n.t("terminal.downloadingFile", { name }) });
    try {
      const { blob, filename } = await api.downloadHostFile(target, sessionId, file.resolved);
      triggerDownload(blob, filename ?? name);
      setPasteStatus(null);
    } catch (e) {
      showError(i18n.t("terminal.downloadFailed", { message: (e as Error).message }));
    }
  };
  /** The image, HTML page, video or sound a clicked path opened. */
  const [preview, setPreview] = useState<HostFile | null>(null);
  /** What shows `file` in place; null if it can only be downloaded. */
  const previewFor = (file: HostFile) => {
    if (imageType(file.resolved)) return ImagePreviewModal;
    // The rest not through a relay: see `api.hostPreviewUrl`.
    if (target.relayKey) return null;
    if (isHtmlPage(file.resolved)) return PagePreviewModal;
    if (isVideo(file.resolved)) return VideoPreviewModal;
    if (isAudio(file.resolved)) return AudioPreviewModal;
    return null;
  };
  const PreviewModal = preview && previewFor(preview);
  const openHostFile = (file: HostFile) => {
    if (previewFor(file)) setPreview(file);
    else void downloadHostFile(file);
  };
  const openFileRef = useRef(openHostFile);
  openFileRef.current = openHostFile;

  const onPickFile = (e: ChangeEvent<HTMLInputElement>) => {
    const f = e.target.files?.[0];
    if (f) void uploadAndInject(f, f.name);
    e.target.value = ""; // let the same file be picked again next time
  };

  useEffect(() => {
    const container = containerRef.current;
    if (!container) return;

    const term = new XTerm({
      fontFamily:
        'ui-monospace, SFMono-Regular, Menlo, Monaco, "Cascadia Code", "Roboto Mono", monospace',
      fontSize: 13,
      // Re-derived from the per-browser history limit once the width is known
      // (applyScrollback below); this only covers the first paint.
      scrollback: scrollbackLines(useTerminalPrefs.getState().historyChars, 80),
      cursorBlink: live,
      // macOS-native gesture for selecting while a TUI holds mouse reporting
      // (Shift+drag is also honored — see the shouldForceSelection patch below).
      macOptionClickForcesSelection: true,
      // Defaults ON for macOS, where it quietly REPLACES the user's selection
      // with the word under the pointer on right-click — and the context-menu
      // copy below then faithfully "succeeds" on that single word.
      rightClickSelectsWord: false,
      theme: {
        background: "#0b0e14",
        foreground: "#c7d0e0",
        cursor: "#7aa2f7",
        selectionBackground: "#33467c",
      },
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(container);
    safeFit(fit);

    // Paths the session prints become links to the file on the host (an image
    // or HTML page opens in a preview, anything else downloads), and its OSC 8
    // web links open in a new tab (terminalLinks.ts). Registered before the
    // listeners below so its capture-phase press handler sees a click on a
    // link first.
    const termLinks = attachTerminalLinks(term, container, {
      stat: (paths) => api.statHostFiles(target, sessionId, paths),
      labels: () => api.hostFileLinks(target, sessionId),
      open: (file) => openFileRef.current(file),
      title: (file) =>
        i18n.t(previewFor(file) ? "terminal.previewFileTitle" : "terminal.downloadFileTitle", {
          name: baseName(file.resolved),
          size: formatFileSize(file.size),
        }),
      // noopener: the page must not get a handle on this tab.
      openUrl: (url) => void window.open(url, "_blank", "noopener,noreferrer"),
      urlTitle: (url) => i18n.t("terminal.openLinkTitle", { url }),
    });

    // The history limit is in characters (terminalPrefs.ts); xterm counts lines.
    // Re-derive on every width change and whenever the setting changes — a
    // smaller scrollback drops the oldest lines on the spot, so lowering the
    // limit also relieves a terminal that is already full.
    const applyScrollback = () => {
      const lines = scrollbackLines(useTerminalPrefs.getState().historyChars, term.cols);
      if (term.options.scrollback !== lines) term.options.scrollback = lines;
    };
    applyScrollback();
    const resizeSub = term.onResize(applyScrollback);
    const unsubPrefs = useTerminalPrefs.subscribe(applyScrollback);

    // WORKAROUND (@xterm/xterm 5.5.0): the Viewport schedules deferred
    // syncScrollArea() calls (a post-open setTimeout, plus dimensions-change and
    // sync-scrollbar events). If the terminal is torn down while one is still
    // queued — StrictMode's dev double-mount, or a live/session switch or a
    // reconnect in prod — it runs after dispose and reads renderService
    // .dimensions, whose renderer is already gone, throwing "Cannot read
    // properties of undefined (reading 'dimensions')". Swallow that post-dispose
    // throw; the terminal is gone, so there is nothing left to sync.
    const viewport = (
      term as unknown as { _core?: { viewport?: { syncScrollArea?: (bufferChanged?: boolean) => void } } }
    )._core?.viewport;
    if (viewport?.syncScrollArea) {
      const syncScrollArea = viewport.syncScrollArea.bind(viewport);
      viewport.syncScrollArea = (bufferChanged?: boolean) => {
        try {
          syncScrollArea(bufferChanged);
        } catch {
          /* fired after dispose — safe to ignore */
        }
      };
    }

    // WORKAROUND (@xterm/xterm 5.5.0): while a TUI holds mouse reporting the
    // selection service is disabled, and only a "forced" selection can happen.
    // Upstream forces on Shift+drag everywhere EXCEPT macOS, where it only
    // offers Option+drag (behind macOptionClickForcesSelection) — so on a Mac,
    // Shift+drag over an agent's TUI selected nothing at all. We document
    // Shift+drag as THE selection gesture, so widen the predicate to accept
    // Shift on every platform. The mouse-reporting mousedown path consults the
    // same predicate, so a forced drag is also kept away from the app.
    const core = (
      term as unknown as {
        _core?: {
          _selectionService?: {
            shouldForceSelection?: (e: MouseEvent) => boolean;
            clearSelection?: () => void;
            disable?: () => void;
          };
          coreMouseService?: {
            triggerMouseEvent?: (ev: { button: number; action: number }) => boolean;
          };
          coreService?: {
            triggerDataEvent?: (data: string, wasUserInput?: boolean) => void;
          };
        };
      }
    )._core;
    const selection = core?._selectionService;
    if (selection?.shouldForceSelection) {
      const shouldForceSelection = selection.shouldForceSelection.bind(selection);
      selection.shouldForceSelection = (e: MouseEvent) => e.shiftKey || shouldForceSelection(e);
    }

    // WORKAROUND (@xterm/xterm 5.5.0): a Shift+drag selection under mouse
    // reporting died before it could be copied, three ways — all downstream of
    // "any user input clears the selection", where a report TO the app counts
    // as user input:
    //  1. Under ?1003h (any-motion tracking — Claude Code runs this) merely
    //     MOVING the mouse after releasing the drag sends a motion report.
    //  2. A wheel scroll or a focus in/out report (?1004h) does the same.
    //  3. Re-asserting mouse modes — which Claude Code does on every redraw,
    //     spinner ticks included — fires onProtocolChange (the setter doesn't
    //     dedupe same-value writes), whose handler disable()s the selection
    //     service, and disable() clears too.
    // Suppress the clear for exactly those synchronous paths. Real button
    // presses still dismiss the highlight, and real keystrokes still clear via
    // the keyboard path, so click-to-deselect UX is unchanged.
    const coreMouse = core?.coreMouseService;
    const coreSvc = core?.coreService;
    if (
      selection?.clearSelection &&
      selection.disable &&
      coreMouse?.triggerMouseEvent &&
      coreSvc?.triggerDataEvent
    ) {
      let passiveInput = false;
      const guard = <A extends unknown[], R>(fn: (...args: A) => R, isPassive: (...args: A) => boolean) => {
        return (...args: A): R => {
          const prev = passiveInput;
          passiveInput = prev || isPassive(...args);
          try {
            return fn(...args);
          } finally {
            passiveInput = prev;
          }
        };
      };
      coreMouse.triggerMouseEvent = guard(
        coreMouse.triggerMouseEvent.bind(coreMouse),
        (ev) => ev.action === 32 /* move */ || ev.button === 4 /* wheel */,
      );
      coreSvc.triggerDataEvent = guard(
        coreSvc.triggerDataEvent.bind(coreSvc),
        (data) => data === "\x1b[I" || data === "\x1b[O", // focus reports
      );
      selection.disable = guard(selection.disable.bind(selection), () => true);
      const clearSelection = selection.clearSelection.bind(selection);
      selection.clearSelection = () => {
        if (!passiveInput) clearSelection();
      };
    }

    let mounted = true;
    let ws: WebSocket | null = null;
    let reconnectTimer: number | undefined;
    let hasPainted = false;
    setStreamState("loading");

    const sendResize = () => {
      if (live && ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ t: "r", rows: term.rows, cols: term.cols }));
      }
    };

    const connect = () => {
      if (!mounted) return;
      // Whether this attach is the user opening the session, or a later one (a
      // reconnect, Clear history's re-attach) under a view already on screen.
      const opening = !hasPainted;
      // The replay budget is read per connect, so a changed limit takes effect
      // on the next attach without rebuilding the terminal.
      const socket = new WebSocket(
        streamUrl(target, sessionId, {
          replayBytes: replayBytes(useTerminalPrefs.getState().historyChars),
          wheel: live,
        }),
      );
      socket.binaryType = "arraybuffer";
      ws = socket;
      wsRef.current = socket;

      socket.onopen = () => {
        // The attach snapshot replays scrollback history. Drop what this
        // terminal already holds so a reconnect doesn't append a second copy.
        // The alternate buffer has no scrollback (and its snapshot carries
        // none), so leave the normal buffer's history alone while a TUI owns
        // the screen.
        if (term.buffer.active.type === "normal") term.clear();
        // The wheel-up count is NOT reset here: the app keeps its scroll across
        // attaches. The daemon's wheel frame (below) replaces it with the count
        // from every client; from a daemon too old to send one, the count this
        // view kept is still the best guess.
        scheduleScrollCheck();
        safeFit(fit);
        sendResize();
      };
      socket.onmessage = (ev) => {
        // On a live socket output is always binary, so text is a control frame.
        if (live && typeof ev.data === "string" && ev.data.startsWith('{"t":')) {
          onControl(socket, ev.data, opening);
          return;
        }
        hasPainted = true;
        setStreamState("ready");
        if (typeof ev.data === "string") term.write(ev.data);
        else term.write(new Uint8Array(ev.data as ArrayBuffer));
      };
      socket.onclose = (ev) => {
        if (ev.code === CLOSE_SUPERSEDED) {
          // Taken over by another client — do NOT reconnect (that would start a
          // takeover ping-pong). Show why, then clear the selection so the
          // session can be reclaimed from the sidebar (which prompts again).
          term.write("\r\n\x1b[33m[" + i18n.t("terminal.takenOver") + "]\x1b[0m\r\n");
          setStreamState("ready");
          reconnectTimer = window.setTimeout(() => {
            if (mounted) useUiStore.getState().setActive(null);
          }, 1800);
          return;
        }
        if (mounted && live) {
          // Transient loss: reconnect; the snapshot repaints current state.
          setStreamState(hasPainted ? "reconnecting" : "loading");
          reconnectTimer = window.setTimeout(connect, 1000);
        }
      };
      socket.onerror = () => socket.close();
    };

    // Raw send — used by the key bar handle (explicit control codes) and as the
    // base for typed input.
    //
    // `batch`, when open, collects instead of sending: a jump-to-end (below)
    // synthesizes one wheel event per report the app is owed, and each would
    // otherwise be its own WS frame and its own pty write. Collected, the whole
    // burst leaves as one.
    let batch: string[] | null = null;
    const sendRaw = (d: string) => {
      if (batch) {
        batch.push(d);
        return true;
      }
      if (mounted && live && ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ t: "i", d }));
        return true;
      }
      return false;
    };
    // Soft-keyboard input honors a Ctrl latch; an "armed" one-shot is consumed
    // after a single key (bar/panel buttons send raw and bypass this). The phone
    // shell owns the latch (ctrlRef); on the desktop shell (iPad) it's ours, fed
    // from the control panel through panelCtrlRef.
    const sendTyped = (d: string) => {
      const latchRef = ctrlRef ?? panelCtrlRef;
      const latch = latchRef.current;
      if (latch && latch !== "off") {
        if (latch === "armed") {
          if (ctrlRef) onCtrlConsumedRef.current?.();
          else {
            panelCtrlRef.current = "off"; // immediate, so a fast second key isn't caught
            setPanelCtrl("off");
          }
        }
        sendRaw(toCtrl(d));
      } else {
        sendRaw(d);
      }
    };

    const dataSub = term.onData(sendTyped);

    // --- Text replaced in place (iOS dictation) ---
    // xterm forwards an `insertText` input event's `data` as if it were newly
    // typed, which assumes the text was appended. iOS dictation does not append.
    // It streams its running guess, and WebKit swaps each new guess in for the
    // previous one: it selects the old text in xterm's hidden textarea and
    // inserts over it (WebPage::replaceDictatedText). These are plain
    // beforeinput/input events with no composition events, so xterm sent every
    // guess in full: dictating "test test 123" reached the pty as
    // "tetesttest testtest test 12test test 123test test 123".
    //
    // So compare the textarea before and after each insertion. When it was a
    // plain append, leave the event to xterm. Otherwise send what actually
    // changed: one DEL per replaced character past the common prefix, then the
    // new tail. The guesses then arrive as "te", "st", " test", " 12", "3", and
    // the final guess (identical to the last one) adds nothing. The pty line
    // ends with the replaced text, because xterm's textarea only ever gains
    // what it also sent.
    //
    // Mirrors xterm's own condition for sending: a key held down means xterm
    // leaves the event to its keydown/composition path, so we do too.
    let keyHeld = false;
    let beforeInsert: string | null = null;
    const onKeyDownCapture = () => {
      keyHeld = true;
    };
    const onKeyUpCapture = () => {
      keyHeld = false;
    };
    const onBeforeInputCapture = (e: Event) => {
      const ev = e as InputEvent;
      const ta = term.textarea;
      beforeInsert =
        ta && ev.target === ta && ev.inputType === "insertText" && !ev.isComposing ? ta.value : null;
    };
    const onInputCapture = (e: Event) => {
      const ev = e as InputEvent;
      const before = beforeInsert;
      beforeInsert = null;
      const ta = term.textarea;
      if (before === null || !ta || ev.target !== ta || ev.inputType !== "insertText") return;
      if (!ev.data || ev.isComposing || keyHeld) return;
      const after = ta.value;
      if (after === before + ev.data) return; // appended: xterm's own path is right
      // Capture phase on an ancestor, so xterm's listener on the textarea never
      // runs. It would send the whole guess again.
      e.stopPropagation();
      let p = 0;
      while (p < before.length && p < after.length && before[p] === after[p]) p++;
      // Never split a surrogate pair: back up to the start of the character.
      if (p > 0 && /[\uD800-\uDBFF]/.test(before[p - 1])) p--;
      const removed = Array.from(before.slice(p)).length;
      const out = "\x7f".repeat(removed) + after.slice(p);
      glog("replace", `${JSON.stringify(before.slice(p))}→${JSON.stringify(after.slice(p))}`);
      if (out) term.input(out, true);
    };

    // --- Copy selection to the OS clipboard ---
    // Selection requires Shift+drag while a TUI holds the mouse (it captures
    // plain drags for its own mouse reporting); a plain shell selects on drag.
    // The clipboard has no observable state, so flash the outcome over the
    // terminal — a silent success is indistinguishable from "copy is broken".
    const flash = (kind: "ok" | "error", msg: string) => {
      setPasteStatus({ kind, msg });
      if (errorTimerRef.current) window.clearTimeout(errorTimerRef.current);
      errorTimerRef.current = window.setTimeout(
        () => setPasteStatus(null),
        kind === "ok" ? 1500 : 4000,
      );
    };
    const copySelection = async () => {
      const sel = term.getSelection();
      // Only the touch overlay's Copy can land here empty — the key chords and
      // the context menu all guard on hasSelection() — and on a tablet, where
      // selecting means a long-press drag that's easy to miss, a Copy that did
      // nothing at all reads as a broken button. Say what's missing instead.
      if (!sel) {
        flash("error", i18n.t("terminal.nothingSelected"));
        return;
      }
      const ok = await copyText(sel);
      flash(ok ? "ok" : "error", i18n.t(ok ? "terminal.copied" : "terminal.copyFailed"));
    };
    copySelRef.current = () => void copySelection();

    // --- Clear history --------------------------------------------------------
    // The daemon re-seeds this session's replay source with just the current
    // screen (POST …/clear-history), then we re-attach: the fresh snapshot is
    // that screen and nothing behind it, so the clear holds across reloads,
    // reconnects and other devices. Re-attaching instead of erasing in place
    // also keeps the output stream intact — an erase injected mid-stream could
    // land inside a split escape sequence and print its tail as text. Nothing
    // recorded is touched: "Save conversation" still exports everything.
    let clearing = false;
    const reattach = () => {
      if (!mounted || !live) return;
      if (reconnectTimer) window.clearTimeout(reconnectTimer);
      const old = ws;
      if (old) {
        old.onclose = null;
        old.onmessage = null;
        old.onerror = null;
        if (old.readyState === WebSocket.CONNECTING) old.onopen = () => old.close();
        else {
          old.onopen = null;
          try {
            old.close();
          } catch {
            /* ignore */
          }
        }
      }
      connect();
    };
    const clearHistory = async () => {
      if (clearing) return;
      if (term.buffer.active.type === "alternate") {
        flash("error", i18n.t("terminal.clearHistoryAppOwned"));
        return;
      }
      clearing = true;
      try {
        await api.clearTerminalHistory(target, sessionId);
        if (!mounted) return;
        reattach();
        flash("ok", i18n.t("terminal.historyCleared"));
      } catch (e) {
        if (mounted) flash("error", i18n.t("terminal.clearHistoryFailed", { message: (e as Error).message }));
      } finally {
        clearing = false;
      }
    };
    clearHistoryRef.current = () => void clearHistory();

    // Copy: on Windows/Linux we claim Ctrl-Shift-C here and leave Ctrl-C to xterm
    // so it still forwards \x03 (SIGINT). macOS ⌘-C needs nothing from us: xterm
    // doesn't cancel the ⌘-C keydown, so the browser fires a native `copy` event
    // that xterm's own listener serves from the selection — synchronously, which
    // also covers insecure contexts.
    //
    // Paste: only the browser's *native* paste carries an image — the image lives
    // in the `paste` event's clipboardData, which `onPaste` below uploads. So a
    // paste gesture is useful to us only if it reaches the browser uncancelled.
    // macOS ⌘-V does, which is why image paste worked there and nowhere else:
    //   - plain Ctrl-V: xterm maps it to ^V and preventDefault()s, so Chrome
    //     skips its paste command and NO paste event ever fires;
    //   - Ctrl-Shift-V: Chrome's *paste-as-plain-text*, whose clipboardData is
    //     stripped to text — an image-only clipboard arrives empty.
    // Windows was therefore left with no way to paste an image at all. So claim
    // Ctrl-V and hand it straight back to the browser. This spends ^V (readline's
    // quoted-insert, vim's visual-block) on Windows/Linux, the same trade Windows
    // Terminal and VS Code's terminal make — vim's own Ctrl-Q is the way back.
    term.attachCustomKeyEventHandler((e) => {
      if (e.type !== "keydown") return true;
      // xterm 5 maps Alt+Up/Down to Ctrl+Up/Down on non-Mac platforms.
      // Agent TUIs use the actual Alt chords to open queued follow-up inputs.
      if (
        (e.key === "ArrowUp" || e.key === "ArrowDown") &&
        e.altKey &&
        !e.ctrlKey &&
        !e.shiftKey &&
        !e.metaKey &&
        !e.isComposing
      ) {
        sendRaw(e.key === "ArrowUp" ? ALT_UP : ALT_DOWN);
        e.preventDefault();
        return false;
      }
      // Soft return, every platform. xterm maps Shift+Enter to a bare CR —
      // byte-identical to Enter — so the chord every agent's own footer
      // advertises for "newline" was silently sending the message instead.
      // Claim it and send ESC+CR (see SOFT_RETURN); plain Enter never reaches
      // this branch and still submits. IME composition is left alone: there
      // Enter belongs to the candidate list, not to us.
      if (
        e.key === "Enter" &&
        e.shiftKey &&
        !e.ctrlKey &&
        !e.altKey &&
        !e.metaKey &&
        !e.isComposing
      ) {
        // Raw, not typed: this is a hardware chord, so it must not consume the
        // soft-keyboard Ctrl latch (which targets the NEXT single key).
        sendRaw(SOFT_RETURN);
        e.preventDefault();
        return false; // swallow: don't let xterm forward it as a CR
      }
      if (isMac || !e.ctrlKey || e.altKey || e.metaKey) return true;
      if (e.shiftKey && (e.key === "c" || e.key === "C") && term.hasSelection()) {
        void copySelection();
        e.preventDefault();
        return false; // swallow: don't let xterm forward it as input
      }
      if (!e.shiftKey && (e.key === "v" || e.key === "V")) {
        // Deliberately no preventDefault: xterm must not send ^V, but the
        // browser MUST still run its paste command — that is what fires the
        // `paste` event (image → onPaste; text → xterm's own paste listener).
        return false;
      }
      return true;
    });

    // A right-click on a selection must never be REPORTED to a mouse-tracking
    // TUI: xterm clears the selection on any user input — and the report IS
    // user input — wiping it before contextmenu fires, so the copy below would
    // read "". Swallow the press in capture phase (xterm's bubble listeners on
    // a descendant never see it); the browser still fires contextmenu.
    const onMouseDownCapture = (e: MouseEvent) => {
      // A touch selection has just been made: this is the compatibility mousedown
      // the browser synthesizes from the lift, and xterm would clear on it.
      if (holdSelection) {
        e.preventDefault();
        e.stopPropagation();
        return;
      }
      if (e.button === 2 && term.hasSelection()) e.stopPropagation();
    };
    // Right-click copies on every platform (the "universal" affordance), then
    // clears the selection so the NEXT right-click falls through to the
    // browser menu — whose Paste works even in insecure contexts (xterm parks
    // its hidden textarea under the cursor for exactly that).
    const onContextMenu = (e: MouseEvent) => {
      // A long-press can raise contextmenu too; that's our selection gesture, not
      // a right-click, so swallow it rather than copy-and-clear what it just made.
      if (gesture === "select" || holdSelection) {
        e.preventDefault();
        return;
      }
      if (!term.hasSelection()) return; // nothing selected: leave the default
      void copySelection();
      term.clearSelection();
      e.preventDefault();
    };

    // --- File paste / drop --- (the upload+inject itself lives at component
    // scope in `uploadAndInject`, reached here via `uploadRef` so these
    // listeners don't become effect dependencies; the 📎 button shares it.)
    // Any file type is taken, not just images — `dragover` already advertised
    // that by accepting any file kind, and now `drop` actually honours it.
    const onPaste = (e: ClipboardEvent) => {
      if (!live || !e.clipboardData) return;
      for (const item of Array.from(e.clipboardData.items)) {
        if (item.kind === "file") {
          const file = item.getAsFile();
          if (file) {
            // Swallow it so xterm doesn't also paste garbage; a plain-text
            // paste (whose items are all `kind: "string"`) falls through to
            // xterm untouched.
            e.preventDefault();
            e.stopPropagation();
            // A clipboard image has no meaningful name (Chrome calls it
            // "image.png"); a file copied from a file manager does.
            void uploadRef.current(file, file.name || undefined);
            return;
          }
        }
      }
    };
    const onDragOver = (e: DragEvent) => {
      if (live && e.dataTransfer && Array.from(e.dataTransfer.items).some((i) => i.kind === "file")) {
        e.preventDefault();
      }
    };
    const onDrop = (e: DragEvent) => {
      if (!live) return;
      const file = e.dataTransfer?.files?.[0];
      if (file) {
        e.preventDefault();
        void uploadRef.current(file, file.name || undefined);
      }
    };
    // --- Touch: drag scrolls, long-press selects, drag-after-press extends ---
    //
    // Scroll: xterm's built-in touch handler only nudges its own scrollback
    // viewport, so on a TUI (alternate screen, or mouse reporting on) a swipe did
    // nothing — no scrollback to move, and the gesture never reached the app.
    // Desktop escapes this because the *wheel* path forwards to the app (wheel
    // reports, or ↑/↓ for a no-scrollback screen), so translate a vertical drag
    // into wheel events aimed at xterm's element (at the grid's middle — see
    // wheelAim) and the identical wheel logic runs. xterm's own touch scroll is
    // suppressed (capture-phase stopPropagation) so it can't double-scroll.
    //
    // Selection: xterm has NO touch selection — its selection service is
    // mouse-only and `.xterm` carries `user-select: none`, so neither xterm nor
    // the browser would ever select a cell from a fingertip. Synthesize the
    // gesture and push it through xterm's own selection model via term.select(),
    // which is what makes the existing copy paths (the key bar's Copy,
    // getSelection(), the Ctrl-Shift-C/right-click handlers) work unchanged.
    //
    // Both ride on POINTER events, not touch events, because the DOM renderer
    // REPLACES a row's <span>s whenever that row repaints. A touch that started
    // on one of those spans is retargeted to a node that is no longer in the
    // tree, so its touchmoves silently stop propagating to any listener — no
    // touchcancel, just nothing. Scrolling repaints rows, so a drag beginning on
    // TEXT scrolled exactly one row and then died, while a drag beginning on
    // blank space (whose target is the row <div> — recycled, not replaced)
    // scrolled normally. setPointerCapture pins the gesture to the container, so
    // what happens to the element under the finger stops mattering.
    const LONG_PRESS_MS = 450;
    const TOUCH_SLOP = 8; // px of travel before a drag is a scroll, not a press
    const EDGE = 24; // px from an edge where an extend-drag auto-scrolls
    /** Word chars stop at these — xterm's own `wordSeparator` default, so a
     *  long-press grabs the same word a desktop double-click would. */
    const WORD_SEPARATORS = " ()[]{}'\"`";

    type Gesture = "idle" | "scroll" | "select";
    let gesture: Gesture = "idle";
    let pointerId: number | null = null;
    let startX = 0;
    let startY = 0;
    let lastX = 0;
    let lastY = 0;
    let pressTimer: number | undefined;
    let autoScrollTimer: number | undefined;
    /** The long-pressed word, in absolute buffer cells; a drag extends off it in
     *  either direction. Half-open: [col,row) → [endCol,endRow). */
    let anchor: { col: number; row: number; endCol: number; endRow: number } | null = null;
    /** True while a just-made touch selection is settling, so the compatibility
     *  mouse events the browser fires after the finger lifts don't reach xterm's
     *  selection service — which clears the selection on any mousedown. */
    let holdSelection = false;
    let holdTimer: number | undefined;

    const clamp = (n: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, n));
    const screenEl = () => term.element?.querySelector(".xterm-screen") as HTMLElement | null;

    /** Where every wheel we synthesize is aimed: the middle of the grid. A bare
     *  WheelEvent reports from (0,0), which xterm clamps to cell (1,1), and a
     *  mouse-reporting TUI may hit-test the wheel and scroll only what is under
     *  it. Codex (0.170+, full-screen) does: row 1 is its pinned copy of the
     *  latest prompt and the bottom rows are its composer, and it drops a wheel
     *  over either. So a swipe reported from the corner scrolled nothing at all,
     *  in any conversation long enough to pin its prompt.
     *
     *  Not the finger's position either, for the same reason: on a phone the
     *  whole grid is the scroll surface, and a thumb often starts low, right over
     *  that composer. The middle is the app's main pane, wherever the swipe began. */
    const wheelAim = () => {
      const r = screenEl()?.getBoundingClientRect();
      return r ? { clientX: r.left + r.width / 2, clientY: r.top + r.height / 2 } : {};
    };

    /** Client px → absolute buffer cell (scrollback included), clamped to the screen. */
    const cellAt = (x: number, y: number) => {
      const el = screenEl();
      if (!el) return null;
      const r = el.getBoundingClientRect();
      if (r.width <= 0 || r.height <= 0) return null;
      const col = clamp(Math.floor(((x - r.left) / r.width) * term.cols), 0, term.cols - 1);
      const viewRow = clamp(Math.floor(((y - r.top) / r.height) * term.rows), 0, term.rows - 1);
      return { col, row: term.buffer.active.viewportY + viewRow };
    };

    /** The word spanning `col` on buffer line `row`, or that single cell if the
     *  press landed on whitespace//a separator. */
    const wordAt = (col: number, row: number) => {
      const line = term.buffer.active.getLine(row);
      if (!line) return null;
      const isWord = (i: number) => {
        const cell = line.getCell(i);
        if (!cell) return false;
        if (cell.getWidth() === 0) return true; // trailing half of a wide (CJK) char
        const ch = cell.getChars();
        return ch !== "" && !WORD_SEPARATORS.includes(ch);
      };
      if (!isWord(col)) return { col, row, endCol: col + 1, endRow: row };
      let s = col;
      let e = col;
      while (s > 0 && isWord(s - 1)) s--;
      while (e < term.cols - 1 && isWord(e + 1)) e++;
      return { col: s, row, endCol: e + 1, endRow: row };
    };

    // term.select(col, row, length) walks `length` cells rightward from the start,
    // wrapping by `cols` — so a selection is just a half-open run of absolute cell
    // offsets, and dragging backward past the anchor simply swaps the two ends.
    const offOf = (col: number, row: number) => row * term.cols + col;
    const selectTo = (cur: { col: number; row: number }) => {
      if (!anchor) return;
      const aStart = offOf(anchor.col, anchor.row);
      const aEnd = offOf(anchor.endCol, anchor.endRow); // exclusive
      const c = offOf(cur.col, cur.row);
      const [start, end] =
        c + 1 > aEnd ? [aStart, c + 1] // dragged forward, past the word
        : c < aStart ? [c, aEnd] // dragged backward, before the word
        : [aStart, aEnd]; // still inside the word
      term.select(start % term.cols, Math.floor(start / term.cols), end - start);
    };

    /** Pin the gesture to the container: from here the finger can wander over rows
     *  the renderer is busy replacing, and what becomes of the element under it
     *  stops mattering.
     *
     *  Best-effort, and deliberately NOT on the critical path. Capture is the part
     *  of this gesture an engine is most likely to refuse — it is only defined for
     *  an *active* pointer, and the long-press timer fires outside any pointer
     *  event handler. Blink allows a capture from there (which is all Chrome's
     *  device emulation can ever prove), other engines need not, and the throw used
     *  to escape beginSelect() BEFORE it selected anything: a "long press does
     *  nothing" of exactly the kind iOS reports. So select the word first, attempt
     *  the capture in a try/catch, and retry it from the next pointermove — a
     *  handler no engine objects to. */
    const grabPointer = () => {
      if (pointerId === null || container.hasPointerCapture(pointerId)) return;
      try {
        container.setPointerCapture(pointerId);
      } catch (e) {
        glog("capture-failed", (e as Error).name);
      }
    };

    const beginSelect = () => {
      const cell = cellAt(startX, startY);
      const word = cell && wordAt(cell.col, cell.row);
      if (!cell || !word) return;
      gesture = "select";
      anchor = word;
      selectTo(cell); // first: a refused capture must not cost us the word
      grabPointer();
      navigator.vibrate?.(8); // the only feedback that the press "took" (iOS has none)
      glog("select", `${word.col},${word.row} "${term.getSelection().slice(0, 24)}"`);
    };

    // Extending past the top/bottom edge scrolls, so a selection can run beyond
    // one screenful. Only armed while a selection drag is live.
    const autoScrollTick = () => {
      if (gesture !== "select") return;
      const el = screenEl();
      if (!el) return;
      const r = el.getBoundingClientRect();
      const dir = lastY < r.top + EDGE ? -1 : lastY > r.bottom - EDGE ? 1 : 0;
      if (dir === 0) return;
      term.scrollLines(dir);
      const cell = cellAt(lastX, lastY);
      if (cell) selectTo(cell);
    };

    const endGesture = () => {
      if (pointerId !== null && container.hasPointerCapture(pointerId)) {
        container.releasePointerCapture(pointerId);
      }
      window.clearTimeout(pressTimer);
      window.clearInterval(autoScrollTimer);
      autoScrollTimer = undefined;
      gesture = "idle";
      pointerId = null;
      anchor = null;
    };

    const onPointerDown = (e: PointerEvent) => {
      if (e.pointerType !== "touch") return; // mouse/pen keep xterm's own path
      if (pointerId !== null) {
        endGesture(); // a second finger (pinch/zoom): abandon, own nothing
        return;
      }
      pointerId = e.pointerId;
      gesture = "idle";
      startX = lastX = e.clientX;
      startY = lastY = e.clientY;
      pressTimer = window.setTimeout(beginSelect, LONG_PRESS_MS);
    };

    const onPointerMove = (e: PointerEvent) => {
      if (e.pointerId !== pointerId) return;
      const x = e.clientX;
      const y = e.clientY;

      if (gesture === "select") {
        grabPointer(); // if the timer's capture was refused, this handler's won't be
        lastX = x;
        lastY = y;
        const cell = cellAt(x, y);
        if (cell) selectTo(cell);
        autoScrollTimer ??= window.setInterval(autoScrollTick, 90);
        e.preventDefault();
        return;
      }

      if (gesture === "idle") {
        if (Math.abs(y - startY) < TOUCH_SLOP && Math.abs(x - startX) < TOUCH_SLOP) {
          return; // still inside the slop — the long press is still on the table
        }
        // It moved before the press landed, so this is a scroll, not a selection.
        window.clearTimeout(pressTimer);
        gesture = "scroll";
        grabPointer();
        lastX = x;
        lastY = y; // rebase, so the first step isn't a jump of the whole slop
        glog("scroll");
        e.preventDefault();
        return;
      }

      const deltaY = lastY - y; // finger down → deltaY<0 → toward older, like a wheel
      lastX = x;
      lastY = y;
      if (deltaY !== 0) {
        term.element?.dispatchEvent(
          new WheelEvent("wheel", {
            deltaY,
            deltaMode: WheelEvent.DOM_DELTA_PIXEL,
            ...wheelAim(),
            bubbles: true,
            cancelable: true,
          }),
        );
      }
      e.preventDefault();
    };

    const onPointerUp = (e: PointerEvent) => {
      if (e.pointerId !== pointerId) return;
      // A `pointercancel` landing here with gesture=idle is the engine claiming the
      // touch for a gesture of its own, before our long press could land.
      glog(e.type === "pointercancel" ? "cancel" : "up", `gesture=${gesture}`);
      if (gesture === "select") {
        // Keep the highlight — the key bar's Copy reads it. Swallow the mouse
        // events the browser synthesizes from the lift for ~a beat, or xterm's
        // selection service would clear what we just selected.
        holdSelection = true;
        window.clearTimeout(holdTimer);
        holdTimer = window.setTimeout(() => (holdSelection = false), 700);
        e.preventDefault();
      } else if (gesture === "idle" && term.hasSelection()) {
        term.clearSelection(); // a plain tap dismisses the selection
      }
      endGesture();
    };

    // Only the suppression lives on touch events; the gesture itself is on
    // pointer events (see above). Once the renderer detaches the touch's target
    // these stop firing — but xterm's own touch listener is starved by exactly
    // the same detachment, so nothing is left to double-scroll.
    const onTouchMove = (e: TouchEvent) => {
      e.stopPropagation(); // xterm's built-in touch scroll must never run
      if (gesture !== "idle") e.preventDefault(); // ...nor a page bounce/overscroll
    };
    const onTouchEnd = (e: TouchEvent) => {
      // Suppress the synthetic mousedown/click that would clear a fresh selection.
      // (Checked both ways because pointerup/touchend ordering isn't worth betting on.)
      if (gesture === "select" || holdSelection) e.preventDefault();
    };

    // --- Scrolled away from the live tail, and the way back ------------------
    //
    // Two scroll models share this terminal, and a jump-to-end has to serve both:
    //
    //   * TERMINAL-owned scrollback — a shell, codex before 0.170, and every
    //     replay of an ended session (all normal-buffer). The wheel moves xterm's
    //     own viewport, so `viewportY < baseY` IS the answer and scrollToBottom()
    //     is the way back. Exact.
    //
    //   * APP-owned scroll — claude, codex 0.170+ (now full-screen too), or any
    //     TUI holding mouse reporting. The wheel never touches the viewport: it
    //     leaves as a mouse report and the
    //     app redraws its window from its own transcript (docs/terminal-
    //     scrollback.md). xterm therefore cannot see that the app is scrolled up
    //     at all — nothing in its buffer moved. So count the wheel-UP reports the
    //     app was handed, and hand them back as wheel-DOWNs. The app clamps at its
    //     own bottom, so an overshoot costs nothing — which is what lets a merely
    //     approximate counter (a stale one, after the app auto-followed new
    //     output) stay safe.
    //
    // A TUI in the alternate screen that does NOT take the wheel (vim, less) is
    // deliberately left out: its wheel becomes ↑/↓ keys the app is free to
    // interpret however it likes, so neither model can say where "the end" is.
    // The counter stays 0 there and the affordance simply never appears, rather
    // than appearing and lying.
    const WHEEL_NOTCH_PX = 120; // one classic notch: always ≥ 1 row, so it always reports
    /** Net wheel-UP reports the running app is holding, ≥ 0. Live sessions only:
     *  a replay's input goes nowhere, and its history can well re-arm mouse mode. */
    let wheelUp = 0;
    let reportedAway = false;
    let checkRaf: number | undefined;

    const atLiveTail = () => {
      const buf = term.buffer.active;
      return wheelUp === 0 && buf.viewportY >= buf.baseY;
    };
    // Coalesced: a drag fires a scroll event per frame, and a wheeled app one
    // per report.
    const scheduleScrollCheck = () => {
      if (checkRaf !== undefined) return;
      checkRaf = requestAnimationFrame(() => {
        checkRaf = undefined;
        const away = !atLiveTail();
        if (away === reportedAway) return;
        reportedAway = away;
        onScrollStateRef.current?.(away); // the phone shell's jump pill
        setScrolledAway(away); // our own iPad jump pill (rendered below)
      });
    };

    const scrollToEnd = () => {
      term.scrollToBottom(); // terminal-owned scrollback; a no-op when already there
      let owed = wheelUp; // snapshot: each dispatch below decrements the counter
      if (owed > 0) {
        // Same aim as the swipe that ran the counter up, so the wheel-DOWNs
        // land on the same pane its wheel-UPs scrolled.
        const aim = wheelAim();
        batch = [];
        while (owed-- > 0) {
          term.element?.dispatchEvent(
            new WheelEvent("wheel", {
              deltaY: WHEEL_NOTCH_PX,
              deltaMode: WheelEvent.DOM_DELTA_PIXEL,
              ...aim,
              bubbles: true,
              cancelable: true,
            }),
          );
        }
        const burst = batch.join("");
        batch = null;
        if (burst) sendRaw(burst);
      }
      wheelUp = 0;
      scheduleScrollCheck();
    };

    // How far back the app is scrolled, from the daemon, which counts the
    // reports every client sent it. It follows the attach snapshot, and is
    // applied once that has been parsed (an empty write's callback runs after
    // it): the snapshot sets the mouse mode, and only with one does a wheel
    // reach the app at all. Without one the count is about some earlier app and
    // means nothing now.
    //
    // Opening the session takes the app back to its live tail, as a fresh
    // terminal-owned scrollback already opens at its bottom. Otherwise, after a
    // reconnect the user may be reading back, so their place is kept, and the
    // pill knows how far its jump has to go.
    const onControl = (socket: WebSocket, data: string, opening: boolean) => {
      let msg: { t?: string; up?: unknown };
      try {
        msg = JSON.parse(data);
      } catch {
        return;
      }
      if (msg.t !== "wheel" || typeof msg.up !== "number") return;
      const up = Math.max(0, Math.floor(msg.up));
      term.write("", () => {
        if (!mounted || ws !== socket) return;
        wheelUp = term.modes.mouseTrackingMode === "none" ? 0 : up;
        if (opening && wheelUp > 0) scrollToEnd();
        else scheduleScrollCheck();
      });
    };

    // The only place the app's scroll offset is observable: the reports leaving
    // for it. `sent` is false when the active protocol declined the event, so the
    // count follows what the app actually received.
    if (coreMouse?.triggerMouseEvent) {
      const trigger = coreMouse.triggerMouseEvent.bind(coreMouse);
      coreMouse.triggerMouseEvent = (ev) => {
        const sent = trigger(ev);
        // CoreMouseButton.WHEEL = 4; CoreMouseAction.UP = 0, DOWN = 1.
        if (sent && live && ev.button === 4) {
          wheelUp = Math.max(0, wheelUp + (ev.action === 0 ? 1 : -1));
          scheduleScrollCheck();
        }
        return sent;
      };
    }

    // onScroll covers output-driven scrolls; the viewport's own DOM scroll event
    // covers the user's (xterm suppresses onScroll for those — the viewport is
    // where they originate).
    const scrollSub = term.onScroll(scheduleScrollCheck);
    const bufferSub = term.buffer.onBufferChange(() => {
      wheelUp = 0; // a different app owns the screen now; its offset isn't ours
      scheduleScrollCheck();
      setAltScreen(term.buffer.active.type === "alternate");
    });
    const viewportEl = term.element?.querySelector(".xterm-viewport") as HTMLElement | null;
    viewportEl?.addEventListener("scroll", scheduleScrollCheck, { passive: true });

    container.addEventListener("mousedown", onMouseDownCapture, true);
    container.addEventListener("contextmenu", onContextMenu);
    container.addEventListener("paste", onPaste, true);
    container.addEventListener("dragover", onDragOver);
    container.addEventListener("drop", onDrop);
    container.addEventListener("pointerdown", onPointerDown, true);
    container.addEventListener("pointermove", onPointerMove, { capture: true, passive: false });
    container.addEventListener("pointerup", onPointerUp, true);
    container.addEventListener("pointercancel", onPointerUp, true);
    container.addEventListener("touchmove", onTouchMove, { capture: true, passive: false });
    container.addEventListener("touchend", onTouchEnd, { capture: true, passive: false });
    container.addEventListener("keydown", onKeyDownCapture, true);
    container.addEventListener("keyup", onKeyUpCapture, true);
    container.addEventListener("beforeinput", onBeforeInputCapture, true);
    container.addEventListener("input", onInputCapture, true);

    const ro = new ResizeObserver(() => {
      safeFit(fit);
      sendResize();
    });
    ro.observe(container);

    connect();

    // Hand a fresh input handle to the shell (the mobile key bar and Git commit
    // action read it) and keep it for our own touch overlay.
    const handle: TerminalHandle = {
      write: sendRaw,
      focus: () => term.focus(),
      getSelection: () => term.getSelection(),
      scrollToEnd,
    };
    handleRef.current = handle;
    onReadyRef.current?.(handle);

    return () => {
      mounted = false;
      handleRef.current = null;
      onReadyRef.current?.(null);
      setScrolledAway(false); // the rebuilt terminal opens at its live tail
      setPanelCtrl("off"); // don't carry a latch across a reconnect/relive

      if (reconnectTimer) window.clearTimeout(reconnectTimer);
      if (errorTimerRef.current) window.clearTimeout(errorTimerRef.current);
      container.removeEventListener("mousedown", onMouseDownCapture, true);
      container.removeEventListener("contextmenu", onContextMenu);
      container.removeEventListener("paste", onPaste, true);
      container.removeEventListener("dragover", onDragOver);
      container.removeEventListener("drop", onDrop);
      container.removeEventListener("pointerdown", onPointerDown, true);
      container.removeEventListener("pointermove", onPointerMove, { capture: true });
      container.removeEventListener("pointerup", onPointerUp, true);
      container.removeEventListener("pointercancel", onPointerUp, true);
      container.removeEventListener("touchmove", onTouchMove, { capture: true });
      container.removeEventListener("touchend", onTouchEnd, { capture: true });
      container.removeEventListener("keydown", onKeyDownCapture, true);
      container.removeEventListener("keyup", onKeyUpCapture, true);
      container.removeEventListener("beforeinput", onBeforeInputCapture, true);
      container.removeEventListener("input", onInputCapture, true);
      viewportEl?.removeEventListener("scroll", scheduleScrollCheck);
      termLinks.dispose();
      scrollSub.dispose();
      bufferSub.dispose();
      resizeSub.dispose();
      unsubPrefs();
      clearHistoryRef.current = () => {};
      setAltScreen(false);
      if (checkRaf !== undefined) cancelAnimationFrame(checkRaf);
      window.clearTimeout(pressTimer);
      window.clearTimeout(holdTimer);
      window.clearInterval(autoScrollTimer);
      ro.disconnect();
      dataSub.dispose();
      wsRef.current = null;
      if (ws) {
        const socket = ws;
        socket.onclose = null;
        socket.onmessage = null;
        socket.onerror = null;
        if (socket.readyState === WebSocket.CONNECTING) {
          // close() mid-handshake makes the browser log "WebSocket is closed
          // before the connection is established" (StrictMode's dev double-
          // mount and fast session switches both land here) — let the
          // handshake finish, then close.
          socket.onopen = () => socket.close();
        } else {
          try {
            socket.close();
          } catch {
            /* ignore */
          }
        }
      }
      term.dispose();
    };
  }, [sessionId, live, target.baseUrl, target.token]);

  // xterm owns `terminal-mount` imperatively; the overlay is a React-managed
  // sibling so the two never contend over the same DOM children.
  return (
    <div className="terminal-host">
      <div className="terminal-mount" ref={containerRef} />
      {streamState === "loading" && (
        <div className="terminal-loading" role="status" aria-live="polite">
          <span className="terminal-loading-spinner" aria-hidden="true" />
          <span className="terminal-loading-title">{i18n.t("terminal.loading")}</span>
          <span className="terminal-loading-hint">{i18n.t("terminal.loadingHint")}</span>
        </div>
      )}
      {streamState === "reconnecting" && (
        <div className="terminal-reconnecting" role="status" aria-live="polite">
          <span className="terminal-loading-spinner small" aria-hidden="true" />
          {i18n.t("terminal.reconnecting")}
        </div>
      )}
      {live && (
        <>
          {/* Attach as a standalone corner button for the phone key bar's users
              and mouse desktop. On iPad it folds into the control panel below
              (alongside Copy/Paste), so the terminal stays clean — the whole
              point of the tablet redesign. The 📎 glyph is CSS, so there's no
              bare string literal in JSX. */}
          {!(isTouch && !isPhone) && (
            <div className="term-actions">
              {/* Clear history — drops the scrollback this terminal holds (and
                  replays on attach), keeping the current screen. Dimmed while a
                  full-screen app owns the screen: it keeps its own history, and
                  a tap says so rather than doing nothing. */}
              <button
                type="button"
                className={"term-act term-clear" + (altScreen ? " is-inert" : "")}
                title={i18n.t(altScreen ? "terminal.clearHistoryAppOwned" : "terminal.clearHistoryTitle")}
                aria-label={i18n.t("terminal.clearHistory")}
                onClick={() => clearHistoryRef.current()}
              />
              <button
                type="button"
                className="term-attach"
                title={i18n.t("terminal.attachFile")}
                aria-label={i18n.t("terminal.attachFile")}
                onClick={() => fileInputRef.current?.click()}
              />
            </div>
          )}
          {/* iPad (touch on the DESKTOP shell): the collapsible TUI control panel
              — the tablet's stand-in for the phone's docked key bar and the mouse
              user's keyboard chords. Copy reads the selection; Paste and Attach
              reuse the same paths the standalone buttons did. */}
          {isTouch && !isPhone && (
            <TermControlPanel
              handleRef={handleRef}
              ctrl={panelCtrl}
              onCycleCtrl={cyclePanelCtrl}
              onCopy={() => copySelRef.current()}
              onPaste={onPasteTapped}
              onAttach={() => fileInputRef.current?.click()}
              onClear={() => clearHistoryRef.current()}
            />
          )}
          {/* No `accept` — any file type is a valid attachment (PDF, zip, CSV,
              …), bounded by size alone. Shared by both attach affordances above. */}
          <input ref={fileInputRef} type="file" hidden onChange={onPickFile} />
        </>
      )}
      {/* Jump back to the live tail — the iPad counterpart to the phone shell's
          pill (MobileShell renders its own). A tablet takes the desktop shell but
          has no wheel or scrollbar, so this is its only way home from a scroll.
          Outside the `live` gate above: a replay's scrollback scrolls away too. */}
      {isTouch && !isPhone && scrolledAway && (
        <button
          type="button"
          className="term-jump"
          onClick={() => handleRef.current?.scrollToEnd()}
          aria-label={i18n.t("mobile.jumpToEnd")}
          title={i18n.t("mobile.jumpToEnd")}
        />
      )}
      {pasteSheet && <PasteSheet onSubmit={submitPaste} onClose={closePasteSheet} />}
      {preview && PreviewModal && (
        <PreviewModal
          target={target}
          sessionId={sessionId}
          file={preview}
          onClose={() => setPreview(null)}
        />
      )}
      {(pasteStatus || Object.keys(uploads).length > 0) && (
        <div className={`paste-status paste-status--${pasteStatus?.kind ?? "busy"}`}>
          {pasteStatus && <div role="status">{pasteStatus.msg}</div>}
          {Object.entries(uploads).map(([id, progress]) => (
            <UploadProgress key={id} {...progress} />
          ))}
        </div>
      )}
    </div>
  );
}

function safeFit(fit: FitAddon) {
  try {
    fit.fit();
  } catch {
    /* container not measured yet */
  }
}
