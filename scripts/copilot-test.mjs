// End-to-end proof of copilots: a session started with one gets a second agent
// in its own directory, which ASM asks to review each turn the main agent
// finishes; it does so through the real CLI (`asm-daemon forum pilot`, `forum
// reply`), and the user sees the pair in the session list and the Details
// panel, and the review in the forum.
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/copilot-test.mjs        # sandboxed: daemon + chrome
//   SHOTS=/some/dir node scripts/copilot-test.mjs   # also keep screenshots there
//
// The agents are stand-ins: scripts named `claude` and `codex`, first on the
// daemon's PATH, that print like a TUI and log their argv and every line they
// are sent. The `codex` one does what the copilot note asks when a review
// request arrives. What a real agent makes of the note is up to the agent; what
// this proves is the plumbing around it.

import fs from "node:fs";
import { join } from "node:path";
import { execFileSync } from "node:child_process";
import { createSandbox, checker, sleep } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-copilot");

const FAKE_AGENT = `#!/usr/bin/env node
// Stand-in agent TUI for copilot-test.mjs.
const fs = require("fs");
const path = require("path");
const { execSync } = require("child_process");
const id = process.env.ASM_SESSION_ID || "no-session";
const log = (kind, text) =>
  fs.appendFileSync(path.join(process.env.FAKE_AGENT_LOG, id + "." + kind), text + "\\n");
log("argv", JSON.stringify(process.argv.slice(2)));
process.stdout.write("fake agent ready\\r\\n> ");
let buf = "";
process.stdin.on("data", (d) => {
  buf += d.toString();
  let i;
  while ((i = buf.search(/[\\r\\n]/)) >= 0) {
    const line = buf.slice(0, i).trim();
    buf = buf.slice(i + 1);
    if (!line) continue;
    log("lines", line);
    process.stdout.write("\\r\\nworking on: " + line.slice(0, 60) + "\\r\\n");
    const write = line.match(/^write (\\S+)$/);
    if (write) fs.writeFileSync(write[1], "notes\\n");
    const cli = line.match(/\`([^\`]+) pilot\`/);
    const topic = line.match(/topic #(\\d+)/);
    if (line.startsWith("[ASM]") && cli && topic) {
      try {
        const pilot = execSync(cli[1] + " pilot", { encoding: "utf8" });
        log("pilot", pilot);
        execSync(cli[1] + " reply " + topic[1] + " --kind question --body -", {
          input: "Reviewed it. " + pilot.split("\\n")[0],
          encoding: "utf8",
        });
      } catch (e) {
        log("error", String(e));
      }
    }
    setTimeout(() => process.stdout.write("done\\r\\n> "), 300);
  }
});
`;

const agentLog = join(sb.tmp, "agents");
const fakeBin = join(sb.tmp, "bin");
fs.mkdirSync(agentLog, { recursive: true });
fs.mkdirSync(fakeBin, { recursive: true });
for (const name of ["claude", "codex"]) {
  fs.writeFileSync(join(fakeBin, name), FAKE_AGENT, { mode: 0o755 });
}
const logOf = (id, kind) => {
  const p = join(agentLog, `${id}.${kind}`);
  return fs.existsSync(p) ? fs.readFileSync(p, "utf8") : "";
};

/** Type a line into session `id`, as the user would from its terminal. */
async function typeInto(id, text) {
  const ws = new WebSocket(`ws://${sb.base}/api/sessions/${id}/stream`);
  await new Promise((r, j) => ((ws.onopen = r), (ws.onerror = j)));
  await sleep(300);
  ws.send(JSON.stringify({ t: "i", d: `${text}\r` }));
  await sleep(300);
  ws.close();
}

async function until(fn, ms = 30000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    const v = await fn();
    if (v) return v;
    await sleep(250);
  }
  return null;
}

const sessions = async () => (await sb.api("/api/sessions")).sessions;

async function main() {
  // A git workspace, so the copilot has changes to look at.
  const git = (...a) => execFileSync("git", ["-C", sb.cwd, ...a], { stdio: "ignore" });
  git("init", "-q");
  git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "init");

  await sb.startAppDaemon("daemon", {
    PATH: `${fakeBin}:${process.env.PATH}`,
    FAKE_AGENT_LOG: agentLog,
  });
  const { workspace } = await sb.api("/api/workspaces", {
    method: "POST",
    body: JSON.stringify({ name: "pair-ws", root_path: sb.cwd }),
  });

  // ── a session that starts with a copilot ───────────────────────────────────
  const { session: main } = await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({
      agent_plugin_id: "claude",
      workspace_id: workspace.id,
      copilot: { agent_plugin_id: "codex" },
    }),
  });
  const copilot = await until(async () => (await sessions()).find((s) => s.copilot_of === main.id));
  check("the session starts with a copilot", !!copilot && copilot.agent_plugin_id === "codex");
  if (!copilot) return;
  check("…in its own directory", copilot.working_directory === main.working_directory, copilot.working_directory);
  check("…named after it", copilot.title === `Copilot of claude (${main.id.slice(0, 8)})`, copilot.title);
  const topic = copilot.copilot_thread;

  const mainArgv = JSON.parse((await until(() => logOf(main.id, "argv"))) || "[]");
  const copilotArgv = JSON.parse((await until(() => logOf(copilot.id, "argv"))) || "[]");
  // Claude reads ASM's note from the file its launch line names.
  const noteAt = mainArgv.indexOf("--append-system-prompt-file");
  const mainNote = noteAt >= 0 ? fs.readFileSync(mainArgv[noteAt + 1], "utf8") : "";
  check(
    "the main agent is told about its copilot and the review topic",
    mainNote.includes(`\`codex copilot (${copilot.id.slice(0, 8)})\` is this session's copilot`) && mainNote.includes(`#${topic}`),
    noteAt >= 0 ? mainArgv[noteAt + 1] : "no --append-system-prompt-file in its argv",
  );
  check("the copilot runs read-only", copilotArgv[0] === "--sandbox" && copilotArgv[1] === "read-only", copilotArgv.slice(0, 2).join(" "));
  check(
    "…and is told its role",
    copilotArgv.some((a) => a.includes(`copilot of the session \`claude (${main.id.slice(0, 8)})\``)),
  );

  // ── the main agent works; the copilot is asked to review ───────────────────
  // Let both settle at their prompts first, as a user would find them.
  await sleep(5000);
  await typeInto(main.id, "write notes.txt");
  const asked = await until(() => logOf(copilot.id, "lines").includes("[ASM]"), 40000);
  check("when the main agent's turn ends, ASM asks the copilot to review", !!asked);
  const request = logOf(copilot.id, "lines").split("\n").find((l) => l.startsWith("[ASM]")) ?? "";
  check(
    "…naming the main session, the pilot command and the topic",
    request.includes(`claude (${main.id.slice(0, 8)}) finished a turn`) && request.includes(" pilot`") && request.includes(`#${topic}`),
    request,
  );
  check("nothing was typed into the main agent but the user's line", logOf(main.id, "lines").trim() === "write notes.txt");

  const pilot = await until(() => logOf(copilot.id, "pilot"));
  check("the copilot's `pilot` names its main session", (pilot ?? "").startsWith(`Main session: claude (${main.id.slice(0, 8)})`), (pilot ?? logOf(copilot.id, "error")).split("\n")[0]);
  check("…and shows what changed in the directory", (pilot ?? "").includes("?? notes.txt"));

  const review = await until(async () => {
    const { posts } = await sb.api(`/api/workspaces/${workspace.id}/forum/threads/${topic}`);
    return posts.find((p) => p.body.startsWith("Reviewed it."));
  });
  check(
    "its review lands in the topic, signed as the copilot",
    review?.author_label === `codex copilot (${copilot.id.slice(0, 8)})` && review?.kind === "question",
    review?.author_label,
  );

  // ── what the user sees ─────────────────────────────────────────────────────
  const chrome = await sb.startChrome();
  const page = await chrome.openPage("about:blank");
  const { S, evalJs, waitFor } = page;
  await S("Network.enable");
  await S("Network.setCacheDisabled", { cacheDisabled: true });
  await S("Emulation.setDeviceMetricsOverride", { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false });
  await S("Page.navigate", { url: `${sb.http}/` });
  check("session rows rendered", await waitFor("document.querySelectorAll('.session-row').length >= 2"));
  check(
    "the copilot is listed right under its session, marked as one",
    await evalJs(`(() => {
      const rows = [...document.querySelectorAll('.session-row')];
      const i = rows.findIndex((r) => r.classList.contains('copilot-row'));
      return i > 0 && !!rows[i].querySelector('.copilot-chip') && !rows[i - 1].classList.contains('copilot-row');
    })()`),
  );
  await evalJs("[...document.querySelectorAll('.session-row')].find((r) => !r.classList.contains('copilot-row')).click(), true");
  check(
    "the main session's Details show its copilot",
    await waitFor(`!!document.querySelector('.copilot-entry') && document.querySelector('.copilot-entry').textContent.includes('codex (${copilot.id.slice(0, 8)})')`),
  );
  await evalJs("document.querySelector('.copilot-entry').scrollIntoView({ block: 'center' }), true");
  await screenshot(S, "main-details.png");
  await evalJs(`[...document.querySelectorAll('.copilot-entry .copilot-link')].find((b) => b.textContent.includes('#${topic}')).click(), true`);
  check(
    "its Reviews link opens the forum at the copilot's topic",
    await waitFor("[...document.querySelectorAll('.forum-post')].some((p) => p.textContent.includes('Reviewed it.'))"),
  );
  await screenshot(S, "reviews.png");
  await evalJs("document.querySelector('.forum-modal .modal-close, .forum-modal [aria-label=Close]')?.click(); document.dispatchEvent(new KeyboardEvent('keydown', {key: 'Escape'})); true");
  await S("Page.reload", { ignoreCache: true });
  await waitFor("document.querySelectorAll('.session-row').length >= 2");
  await evalJs("document.querySelector('.session-row.copilot-row').click(), true");
  check(
    "the copilot's Details say whose copilot it is",
    await waitFor(`!!document.querySelector('.copilot-entry') && document.querySelector('.copilot-entry').textContent.includes('claude (${main.id.slice(0, 8)})')`),
  );

  // The new-session dialog offers a copilot to agents, not to a shell.
  await evalJs("document.querySelector('.tree-add[title=\"New session in this workspace\"]').click(), true");
  const agentSelect =
    "[...document.querySelectorAll('.modal select')].find((s) => [...s.options].some((o) => o.value === 'shell'))";
  check("the new-session dialog opens", await waitFor(`!!${agentSelect}`));
  const pickAgent = (id) =>
    evalJs(`(() => {
      const agent = ${agentSelect};
      const set = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set;
      set.call(agent, '${id}');
      agent.dispatchEvent(new Event('change', { bubbles: true }));
      return true;
    })()`);
  await pickAgent("shell");
  check("the new-session dialog offers no copilot for a shell", await waitFor("!document.querySelector('.modal .copilot-select')"));
  await pickAgent("claude");
  check("…but does for an agent", await waitFor("!!document.querySelector('.modal .copilot-select')"));
  check("…with no copilot toggles until one is picked", await evalJs("!document.querySelector('.modal .copilot-options')"));
  await pickSelect(evalJs, ".modal .copilot-select", "codex");
  const bypass = (scope) =>
    `[...document.querySelectorAll('${scope} .copilot-options .checkbox')].find((l) => l.textContent.includes('Bypass approvals'))`;
  check("picking Codex offers its permission override for the copilot", await waitFor(`!!${bypass(".modal")}`));
  await evalJs(`${bypass(".modal")}.querySelector('input').click(), true`);
  check(
    "…and says turning it on lifts the read-only sandbox",
    await waitFor("document.querySelector('.modal .copilot-options').textContent.includes(\"read-only sandbox\")"),
  );
  await screenshot(S, "dialog-copilot-bypass.png");
  await evalJs("[...document.querySelectorAll('.modal .modal-actions .btn.primary')].pop().click(), true");
  const before = new Set([main.id, copilot.id]);
  const started = await until(async () =>
    (await sessions()).find((s) => s.copilot_of && !before.has(s.id) && s.copilot_of !== main.id),
  );
  check("the dialog starts a session with that copilot", !!started && started.agent_plugin_id === "codex");
  const startedArgv = JSON.parse((started && (await until(() => logOf(started.id, "argv")))) || "[]");
  check(
    "…launched with the bypass and no read-only sandbox flag",
    startedArgv.includes("--dangerously-bypass-approvals-and-sandbox") && !startedArgv.includes("--sandbox"),
    startedArgv.filter((a) => a.startsWith("--")).join(" "),
  );
  const startedMain = started && (await sessions()).find((s) => s.id === started.copilot_of);
  check(
    "…while the toggle stays the copilot's: it is badged risky, its session isn't",
    started?.risky === true && startedMain?.risky === false,
  );
  if (startedMain) await sb.api(`/api/sessions/${startedMain.id}/stop?force=true`, { method: "POST" });

  // ── a running session can be given one later ──────────────────────────────
  const { session: solo } = await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({ agent_plugin_id: "claude", workspace_id: workspace.id }),
  });
  await S("Page.reload", { ignoreCache: true });
  await waitFor("document.querySelectorAll('.session-row').length >= 3");
  await evalJs(`(() => {
    const rows = [...document.querySelectorAll('.session-row')];
    rows.find((r) => !r.classList.contains('copilot-row') && !r.nextElementSibling?.classList.contains('copilot-row')).click();
    return true;
  })()`);
  check("a session without one offers to start a copilot", await waitFor("!!document.querySelector('.copilot-entry .btn')"));
  await evalJs("document.querySelector('.copilot-entry .btn').click(), true");
  check("…in a dialog of its own", await waitFor("!!document.querySelector('.copilot-dialog .copilot-select')"));
  await pickSelect(evalJs, ".copilot-dialog .copilot-select", "codex");
  // Codex lists its models through its app-server, which the stand-in isn't:
  // the list comes back empty once that gives up, and the dropdown still offers
  // the default and Custom….
  const dialogModel =
    "[...document.querySelectorAll('.copilot-dialog select')].find((s) => [...s.options].some((o) => o.value === '__custom__'))";
  check("…with the agent's Model dropdown", await waitFor(`!!${dialogModel}`, 25000));
  check(
    "…and nothing else to set up: no workspace, branch or directory",
    await evalJs(`(() => {
      const d = document.querySelector('.copilot-dialog');
      const labels = [...d.querySelectorAll('.form-label')].map((l) => l.textContent.trim());
      return d.querySelectorAll('select').length === 2 && labels.join() === 'Agent,Model'
        && !d.querySelector('.seg, input[type=text], input:not([type])');
    })()`),
  );
  await evalJs(`(() => {
    const sel = ${dialogModel};
    Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(sel, '__custom__');
    sel.dispatchEvent(new Event('change', { bubbles: true }));
    return true;
  })()`);
  const startBtn = "document.querySelector('.copilot-dialog .modal-actions .btn.primary')";
  check(
    "Custom… asks for a model id, and Start waits for one",
    (await waitFor("!!document.querySelector('.copilot-dialog input.input.mono')")) && (await evalJs(`${startBtn}.disabled`)),
  );
  await evalJs(`(() => {
    const input = document.querySelector('.copilot-dialog input.input.mono');
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, 'gpt-test');
    input.dispatchEvent(new Event('input', { bubbles: true }));
    return true;
  })()`);
  check("…then lets it start", await waitFor(`!${startBtn}.disabled`));
  check("…with the copilot's permission override", await waitFor(`!!${bypass(".copilot-dialog")}`));
  await evalJs(`${bypass(".copilot-dialog")}.querySelector('input').click(), true`);
  check(
    "…and the same warning as the new-session dialog",
    await waitFor("document.querySelector('.copilot-dialog .copilot-options').textContent.includes(\"read-only sandbox\")"),
  );
  await screenshot(S, "start-copilot-dialog.png");
  await evalJs("document.querySelector('.copilot-dialog .modal-actions .btn.primary').click(), true");
  check("starting it closes the dialog", await waitFor("!document.querySelector('.copilot-dialog')"));
  const late = await until(async () => (await sessions()).find((s) => s.copilot_of === solo.id));
  check("…which starts one", !!late && late.agent_plugin_id === "codex");
  const lateArgv = JSON.parse((late && (await until(() => logOf(late.id, "argv")))) || "[]");
  check(
    "…skipping its approvals, as the toggle asked",
    lateArgv.includes("--dangerously-bypass-approvals-and-sandbox") && late?.risky === true,
    lateArgv.filter((a) => a.startsWith("--")).join(" "),
  );
  check(
    "…on the model picked in the dialog",
    lateArgv.some((a, i) => a === "-m" && lateArgv[i + 1] === "gpt-test"),
    lateArgv.filter((a) => !a.includes(" ")).join(" "),
  );
  check(
    "…and the panel then shows it",
    await waitFor(`!!document.querySelector('.copilot-entry') && document.querySelector('.copilot-entry').textContent.includes('codex (${(late?.id ?? "").slice(0, 8)})')`),
  );

  // ── it ends with its session ──────────────────────────────────────────────
  await sb.api(`/api/sessions/${main.id}/stop?force=true`, { method: "POST" });
  const ended = await until(async () => {
    const c = (await sessions()).find((s) => s.id === copilot.id);
    return c && c.status === "stopped" ? c : null;
  }, 15000);
  check("stopping the session stops its copilot", !!ended);
  await sb.api(`/api/sessions/${main.id}/archive?force=true`, { method: "POST" });
  const archived = (await sessions()).find((s) => s.id === copilot.id);
  check("archiving the session archives its copilot", archived?.status === "archived", archived?.status);
}

/** Pick `value` in the `<select>` at `selector`, the way React sees a user do it. */
function pickSelect(evalJs, selector, value) {
  return evalJs(`(() => {
    const sel = document.querySelector(${JSON.stringify(selector)});
    const set = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set;
    set.call(sel, ${JSON.stringify(value)});
    sel.dispatchEvent(new Event('change', { bubbles: true }));
    return true;
  })()`);
}

async function screenshot(S, name) {
  if (!process.env.SHOTS) return;
  const shot = await S("Page.captureScreenshot", { format: "png" });
  fs.mkdirSync(process.env.SHOTS, { recursive: true });
  fs.writeFileSync(join(process.env.SHOTS, name), Buffer.from(shot.data, "base64"));
}

let pass = false;
try {
  await main();
  pass = report("a copilot follows its session's turns, reviews them in the forum, and ends with it");
} catch (e) {
  console.error(e);
} finally {
  sb.cleanup();
}
process.exit(pass ? 0 : 1);
