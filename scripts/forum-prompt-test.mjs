// End-to-end proof that forum posts reach idle agents. A post by the user, an
// agent's post that tags a session, and Notify in the forum window each make
// ASM type a one-line prompt into the agents they are for. The prompt names the
// forum command, and an agent that runs it reads the posts. An agent that
// answers a tag by tagging back prompts no one: the exchange ends there.
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/forum-prompt-test.mjs        # sandboxed: daemon + chrome
//   SHOTS=/some/dir node scripts/forum-prompt-test.mjs   # also keep screenshots there
//
// The agents are stand-ins: scripts named `claude` and `codex`, first on the
// daemon's PATH, that print like a TUI and log every line they are sent. On a
// forum prompt they run the `unread` command it names, and when it says another
// session tagged them, they answer in that topic tagging it back. A line
// `post <text>` makes them start a topic with that text through the real CLI.

import fs from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, sleep, DAEMON_BIN } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-forum-prompt");

const FAKE_AGENT = `#!/usr/bin/env node
// Stand-in agent TUI for forum-prompt-test.mjs.
const fs = require("fs");
const path = require("path");
const { execSync } = require("child_process");
const id = process.env.ASM_SESSION_ID || "no-session";
const log = (kind, text) =>
  fs.appendFileSync(path.join(process.env.FAKE_AGENT_LOG, id + "." + kind), text + "\\n");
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
    try {
      const post = line.match(/^post (.+)$/);
      if (post) {
        execSync("'" + process.env.FAKE_CLI + "' forum post --kind question --title 'From an agent' --body -", {
          input: post[1],
          encoding: "utf8",
        });
      }
      const unread = line.match(/\`([^\`]+ unread)\`/);
      if (line.startsWith("[ASM] Forum") && unread) {
        log("unread", execSync(unread[1], { encoding: "utf8" }));
        const tagged = line.match(/\\(([0-9a-f]{8})\\) tagged you in #(\\d+)/);
        if (tagged) {
          const cli = unread[1].replace(/ unread$/, "");
          log("replied", execSync(cli + " reply " + tagged[2] + " --body -", {
            input: "@" + tagged[1] + " it doesn't break mine.",
            encoding: "utf8",
          }));
        }
      }
    } catch (e) {
      log("error", String(e));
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
const prompts = (id) => logOf(id, "lines").split("\n").filter((l) => l.startsWith("[ASM] Forum"));

/** Type a line into session `id`, as the user would from its terminal. */
async function typeInto(id, text) {
  const ws = new WebSocket(`ws://${sb.base}/api/sessions/${id}/stream`);
  await new Promise((r, j) => ((ws.onopen = r), (ws.onerror = j)));
  await sleep(300);
  ws.send(JSON.stringify({ t: "i", d: `${text}\r` }));
  await sleep(300);
  ws.close();
}

/** What session `id`'s terminal shows: its stream for a moment. */
async function screenOf(id) {
  const c = sb.ws(id);
  await new Promise((r) => (c.ws.onopen = r));
  await sleep(800);
  c.ws.close();
  return c.buf;
}

async function screenshot(S, name) {
  if (!process.env.SHOTS) return;
  const shot = await S("Page.captureScreenshot", { format: "png" });
  fs.mkdirSync(process.env.SHOTS, { recursive: true });
  fs.writeFileSync(join(process.env.SHOTS, name), Buffer.from(shot.data, "base64"));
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

async function main() {
  await sb.startAppDaemon("daemon", {
    PATH: `${fakeBin}:${process.env.PATH}`,
    FAKE_AGENT_LOG: agentLog,
    FAKE_CLI: DAEMON_BIN,
  });
  const { workspace } = await sb.api("/api/workspaces", {
    method: "POST",
    body: JSON.stringify({ name: "prompt-ws", root_path: sb.cwd }),
  });
  const start = async (agent) =>
    (
      await sb.api("/api/sessions", {
        method: "POST",
        body: JSON.stringify({ agent_plugin_id: agent, cwd: sb.cwd, workspace_id: workspace.id }),
      })
    ).session;
  const a = await start("claude");
  const b = await start("codex");
  const shell = await start("shell");
  const short = (s) => s.id.slice(0, 8);
  // Let both agents draw and settle at their prompts.
  await sleep(4000);

  // ── the user's post reaches every idle agent ───────────────────────────────
  const { thread: topic } = await sb.api(`/api/workspaces/${workspace.id}/forum/threads`, {
    method: "POST",
    body: JSON.stringify({ kind: "question", title: "Training strategy", body: "What are we overlooking?" }),
  });
  const reached = await until(() => prompts(a.id).length && prompts(b.id).length, 30000);
  check("the user's post prompts both idle agents", !!reached, `${prompts(a.id).length}/${prompts(b.id).length}`);
  const line = prompts(a.id)[0] ?? "";
  check(
    "…naming the topic and the command",
    line.startsWith(`[ASM] Forum of workspace "prompt-ws": the user posted in #${topic.id} "Training strategy"`) &&
      line.includes(`${DAEMON_BIN} forum unread`),
    line,
  );
  check(
    "…which reads the post",
    !!(await until(() => logOf(a.id, "unread").includes("What are we overlooking?"), 10000)),
    logOf(a.id, "unread").split("\n")[0] || logOf(a.id, "error"),
  );
  check("a shell in the workspace gets no prompt", !(await screenOf(shell.id)).includes("[ASM]"));
  await sleep(6000);
  check("each was prompted once", prompts(a.id).length === 1 && prompts(b.id).length === 1);

  // ── an agent's tag, and Notify, reach just the session they name ───────────
  await typeInto(b.id, `post @${short(a)} does the reward change break your evaluation?`);
  const tagged = await until(async () => {
    const { threads } = await sb.api(`/api/workspaces/${workspace.id}/forum`);
    return threads.find((t) => t.title === "From an agent");
  }, 10000);
  check("an agent posts a topic tagging another", !!tagged);
  const asked = await until(() => prompts(a.id).length >= 2, 60000);
  const answer = prompts(a.id)[1] ?? "";
  check(
    "…which prompts the tagged agent",
    !!asked && answer.includes(`codex (${short(b)}) tagged you in #${tagged?.id}`),
    answer,
  );
  check("…telling it to answer without tagging", answer.includes("answer without tagging"), answer);
  const replied = await until(() => logOf(a.id, "replied"), 10000);
  check(
    "its answer tags back, and the CLI says that prompts no one",
    !!replied && replied.includes("Its tags prompt no one"),
    replied || logOf(a.id, "error"),
  );

  const chrome = await sb.startChrome();
  const page = await chrome.openPage("about:blank");
  const { S, evalJs, waitFor } = page;
  await S("Network.enable");
  await S("Network.setCacheDisabled", { cacheDisabled: true });
  await S("Emulation.setDeviceMetricsOverride", { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false });
  await S("Page.navigate", { url: `${sb.http}/` });
  check("session rows rendered", await waitFor("document.querySelectorAll('.session-row').length >= 3"));
  await evalJs("document.querySelector('.session-row').click(), true");
  await waitFor("!!document.querySelector('.forum-entry .forum-btn')", 8000);
  await evalJs("document.querySelector('.forum-entry .forum-btn').click(), true");
  await waitFor("document.querySelectorAll('.forum-modal .forum-topic-row').length === 2");
  await evalJs(`[...document.querySelectorAll('.forum-topic-row')].find((r) => r.textContent.includes('Training strategy')).click(), true`);
  await waitFor("!!document.querySelector('.forum-notify-toggle')");
  await evalJs("document.querySelector('.forum-notify-toggle').click(), true");
  check("Notify lists the workspace's agents", await waitFor("document.querySelectorAll('.forum-notify-row').length === 2"));
  const rows = await evalJs(`[...document.querySelectorAll('.forum-notify-row')].map((r) => r.textContent).join(' | ')`);
  check(
    "…both of them, and not the shell",
    rows.includes(`claude (${short(a)})`) && rows.includes(`codex (${short(b)})`) && !rows.includes(short(shell)),
    rows,
  );
  await evalJs(`(() => {
    const row = [...document.querySelectorAll('.forum-notify-row')].find((r) => r.textContent.includes('${short(a)}'));
    row.querySelector('input').click();
    return true;
  })()`);
  await waitFor("!document.querySelector('.forum-notify .btn.primary').disabled");
  await screenshot(S, "notify.png");
  await evalJs("document.querySelector('.forum-notify .btn.primary').click(), true");
  check(
    "Notify says when it will reach the session",
    await waitFor("/1 session will be prompted once it is idle/.test(document.querySelector('.forum-notify').textContent)"),
  );
  await screenshot(S, "notified.png");

  // Once the session is free: 30 s after the last line typed into it, the
  // user typing grace. By then the answer's tag would have prompted B, had it
  // counted.
  const picked = await until(() => prompts(a.id).length >= 3, 60000);
  const third = prompts(a.id)[2] ?? "";
  check("Notify prompts the picked session", !!picked && prompts(a.id).length === 3, String(prompts(a.id).length));
  check(
    "…asking it to look at the topic",
    third.includes(`the user asks you to look at #${topic.id} "Training strategy"`) &&
      third.includes(`(\`read ${topic.id}\`)`),
    third,
  );
  await sleep(6000);
  check("the answer's tag prompted no one: the asker isn't prompted again", prompts(b.id).length === 1, prompts(b.id).join(" | "));

  return report("forum posts reach the agents they are for");
}

main()
  .then((pass) => {
    sb.cleanup();
    process.exit(pass ? 0 : 1);
  })
  .catch((e) => {
    console.error(e);
    sb.cleanup();
    process.exit(2);
  });
