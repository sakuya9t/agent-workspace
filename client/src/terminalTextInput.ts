import type { Terminal } from "@xterm/xterm";
import { glog } from "./gestureLog";

/**
 * Text a soft keyboard or input method puts into xterm's hidden textarea.
 *
 * Hardware keys, compositions and plain appended text are xterm's own. Two
 * things it gets wrong, and this sends them instead, as what changed in the
 * textarea: one DEL per character that went, then the new tail.
 *
 * 1. **Keys an input method handles** (keyCode 229). A Chinese keyboard types
 *    its punctuation, digits and spaces without a composition. iOS sends
 *
 *        keydown 229 → (about 10 ms) → beforeinput, input insertText "，" → keyup
 *
 *    xterm compares the textarea once, in a timeout of 0 ms set at the keydown,
 *    which is before the text is there. When it arrives, xterm ignores it: a key
 *    is down, so it takes the text for that key's. Nobody sent it
 *    (xtermjs/xterm.js#5835; Android loses text the same way, #6259). Just
 *    accepting the text while a key is down would send it twice whenever it does
 *    beat the timeout (#6045), so xterm doesn't get to see these keydowns.
 *
 * 2. **Text replaced in place** (iOS dictation). It streams its running guess,
 *    and WebKit swaps each new guess in for the previous one: it selects the old
 *    text and inserts over it (WebPage::replaceDictatedText), with no composition
 *    events. xterm sends each `insertText` in full, as if it were appended:
 *    dictating "test test 123" reached the pty as
 *    "tetesttest testtest test 12test test 123test test 123".
 */
export interface TerminalTextInput {
  /** For xterm's custom key handler: true if xterm must not see this key. */
  claims: (e: KeyboardEvent) => boolean;
  dispose: () => void;
}

/** Changes made by typing. Not pastes and cuts, which have their own events. */
const TYPED = /^(?:insertText|insertReplacementText|insertLineBreak|delete(?!By).*)$/;

/** The keystrokes that turn `before` into `after`, at the end of a line. */
function keystrokes(before: string, after: string): string {
  let p = 0;
  while (p < before.length && p < after.length && before[p] === after[p]) p++;
  // Never split a surrogate pair: back up to the start of the character.
  if (p > 0 && /[\uD800-\uDBFF]/.test(before[p - 1])) p--;
  return "\x7f".repeat(Array.from(before.slice(p)).length) + after.slice(p);
}

export function attachTerminalTextInput(term: Terminal, container: HTMLElement): TerminalTextInput {
  const composition = (
    term as unknown as {
      _core?: { _compositionHelper?: { isComposing?: boolean; _isSendingComposition?: boolean } };
    }
  )._core?._compositionHelper;
  /** xterm is composing, or about to send what was composed and all after it. */
  const composing = () => !!(composition?.isComposing || composition?._isSendingComposition);

  let keyHeld = false;
  let imeKey = false; // …and an input method is handling it
  let keySent = false; // …and xterm has sent it
  let before: string | null = null; // the textarea, just before a change
  let sent = ""; // the textarea, as far as an input method's key has been sent
  let settle: number | undefined;

  const send = (from: string, to: string) => {
    sent = to;
    const out = keystrokes(from, to);
    glog("text", `${JSON.stringify(from.slice(-12))}→${JSON.stringify(to.slice(-12))}`);
    if (out) term.input(out, true);
  };

  const onKeyDown = (e: KeyboardEvent) => {
    keyHeld = true;
    keySent = false;
    imeKey = e.keyCode === 229;
    window.clearTimeout(settle);
    glog("keydown", `${e.key} ${e.keyCode}`);
  };
  const onKeyUp = () => {
    keyHeld = false;
  };

  const claims = (e: KeyboardEvent) => {
    const ta = term.textarea;
    if (e.type !== "keydown" || e.keyCode !== 229 || !ta) return false;
    if (e.isComposing || composing()) return false;
    sent = ta.value;
    // Android can delete without an input event of its own to go by. A textarea
    // that is suddenly empty was cleared by xterm, not by the user.
    settle = window.setTimeout(() => {
      const now = ta.value;
      if (!composing() && now.length < sent.length && (now || sent.length === 1)) send(sent, now);
    }, 0);
    // What xterm does for a key it leaves to the input method.
    term.scrollToBottom();
    return true;
  };

  const onBeforeInput = (e: InputEvent) => {
    const ta = term.textarea;
    before = ta && e.target === ta && !e.isComposing ? ta.value : null;
  };
  const onInput = (e: InputEvent) => {
    const ta = term.textarea;
    const was = before ?? (keyHeld && imeKey ? sent : null);
    before = null;
    if (was === null || !ta || e.target !== ta || e.isComposing) return;
    const now = ta.value;
    if (!keyHeld) {
      // xterm sends an insertText's data, which is right if it was appended.
      if (e.inputType !== "insertText" || !e.data || now === was + e.data) return;
    } else {
      if (keySent || composing()) return;
      if (imeKey ? !TYPED.test(e.inputType) : e.inputType !== "insertText") return;
    }
    // Capture phase on an ancestor, so xterm's listener on the textarea never
    // runs. It would send the text again.
    e.stopPropagation();
    send(was, now);
  };

  const keySub = term.onKey(() => {
    keySent = true;
  });
  container.addEventListener("keydown", onKeyDown, true);
  container.addEventListener("keyup", onKeyUp, true);
  container.addEventListener("beforeinput", onBeforeInput, true);
  container.addEventListener("input", onInput as EventListener, true);
  return {
    claims,
    dispose: () => {
      window.clearTimeout(settle);
      keySub.dispose();
      container.removeEventListener("keydown", onKeyDown, true);
      container.removeEventListener("keyup", onKeyUp, true);
      container.removeEventListener("beforeinput", onBeforeInput, true);
      container.removeEventListener("input", onInput as EventListener, true);
    },
  };
}
