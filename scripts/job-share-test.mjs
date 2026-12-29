// End-to-end proof that the daemon counts how much of what sessions use goes
// through the job queue (docs/job-queue.md → The share of the queue): a job and
// the same work beside it make half each, the agent itself doesn't count, and
// the count is on the page, on the command line and there after a restart.
//
//   cargo build && (cd client && npm run build)
//   node scripts/job-share-test.mjs [folder for screenshots]
//
// Needs Linux with a running user systemd manager that is protected as in
// docs/setup.md; it is skipped elsewhere. Two processes hold 400 MB and one CPU
// each for some 40 s. Two minutes: what a session starts in its first 30 s counts
// as a part of its agent, and the use outside the queue is measured every 30 s.

import fs from "node:fs";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { createSandbox, checker, sleep } from "./lib/testenv.mjs";
import { jobsView, needSystemd, queueOf, until } from "./lib/jobs.mjs";

needSystemd();
const manager = spawnSync("systemctl", ["show", `user@${process.getuid()}.service`, "-p", "OOMScoreAdjust", "--value"], { encoding: "utf8" });
if (!(Number(manager.stdout) < 0)) {
  console.log("SKIP  the user's systemd manager isn't protected, so sessions have no cgroups to measure");
  process.exit(0);
}

const { check, report } = checker();
const shots = process.argv[2];
const sb = await createSandbox("asm-share");
const q = queueOf(sb);

// Holds memory and keeps one CPU busy, for so many seconds.
const BUSY = join(sb.tmp, "busy.py");
fs.writeFileSync(
  BUSY,
  `import sys, time
kept = b'x' * (400 << 20)
end = time.time() + float(sys.argv[1])
while time.time() < end: pass
`,
);

const daemon = (name) =>
  sb.startAppDaemon(name, {
    ASM_BACKEND: "sidecar",
    ASM_ASMUX_AUTOSPAWN: "0",
    XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
    ASM_JOBS_DIR: q.dir,
    ASM_JOBS_RESERVE_RAM: "512M",
    ASM_JOBS_UNQUEUED_RAM: "0",
  });
const share = () => sb.api("/api/jobs/share?days=7");
const part = (b, what) => b.queued[what] / (b.queued[what] + b.outside[what]);

async function main() {
  await sb.startAsmux();
  await daemon("d1");
  const go = join(sb.tmp, "go");
  // Its first process is busy all the time, and so is what it starts at once.
  const agent = `python3 ${BUSY} 300 & while [ ! -e ${go} ]; do sleep .2; done; python3 ${BUSY} 38; sleep 600`;
  const started = Date.now();
  const { session } = await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({ agent_plugin_id: "custom_command", cwd: sb.cwd, command: "/bin/bash", args: ["-c", agent], approve_custom: true }),
  });
  const ready = await until(async () => (await share()).counting, 45000);
  check("it counts once the session has a cgroup of its own", ready);
  await sleep(Math.max(0, started + 32000 - Date.now()));
  const job = q.run(["--ram", "600M", "--name", "same"], ["python3", BUSY, "38"]);
  fs.writeFileSync(go, "");
  await job.done;
  await sleep(36000);
  const v = await share();
  const [cpu, ram] = [part(v.last_24h, "cpu"), part(v.last_24h, "ram")];
  check("the same work in a job and beside it is half each, of the CPU", cpu > 0.4 && cpu < 0.65, JSON.stringify(v.last_24h));
  // Outside, RAM is sampled every 30 s: 38 s of work are taken for 30 or for 60.
  check("…and of the RAM", ram > 0.3 && ram < 0.65, ram);
  const should = 38 / 3600;
  check("…and as much as it was, without the agent, that was busy itself all along", [v.last_24h.queued.cpu, v.last_24h.outside.cpu].every((n) => Math.abs(n / should - 1) < 0.2), `${should} core hours each`);
  check("the session is named", v.who.length === 1 && v.who[0].session === session.id, JSON.stringify(v.who));
  check("…and the user, who only ran a job, isn't", !v.who.some((w) => w.label === "user"));
  check("there is a sum for the day", v.days.length === 1 && v.days[0].queued.cpu === v.last_24h.queued.cpu, JSON.stringify(v.days));

  sb.stop("d1");
  await sb.waitExit("d1", 5000);
  await daemon("d2");
  const kept = await share();
  check("a restart of the daemon loses none of it", kept.last_24h.queued.cpu === v.last_24h.queued.cpu && kept.last_24h.outside.ram >= v.last_24h.outside.ram, JSON.stringify(kept.last_24h));

  // More than there was time to run: a week of it, for what people see.
  const db = join(q.dir, "jobs.sqlite3");
  const hour = Math.floor(Date.now() / 3.6e6);
  const rows = [...Array(7)].flatMap((_, d) => [
    [hour - d * 24, "x", 1, "claude (x)", 40 + d, 90, 12 + d],
    [hour - d * 24, session.id, 0, `custom_command (${session.id.slice(0, 8)})`, 10 + 6 * d, 12, d],
  ]);
  const sql = rows.map((r) => `INSERT OR REPLACE INTO shares VALUES (${r.map((x) => (typeof x === "string" ? `'${x}'` : x)).join(",")});`).join("");
  const wrote = spawnSync("python3", ["-c", "import sqlite3,sys; c=sqlite3.connect(sys.argv[1],timeout=10); c.executescript(sys.argv[2])", db, sql], { encoding: "utf8" });
  check("(the week is written)", wrote.status === 0, wrote.stderr);
  const told = await q.job(["share"]).done;
  console.log(told.out);
  check("`job share` tells it by day", /last 24 h\s+80% of 50\.\d h\s+88% of 102\.\d GB h\s+100% of 12\.0 GB h/.test(told.out) && (told.out.match(/^  20\d\d-/gm) ?? []).length === 7, told.out);
  check("…and who goes past the queue", told.out.includes(`custom_command (${session.id.slice(0, 8)}): 10.0 h of CPU`), told.out);

  const chrome = await sb.startChrome();
  const page = await chrome.openPage(`${sb.http}/`);
  const { S, evalJs, waitFor } = page;
  const size = (width, height, mobile) => S("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile });
  const shot = async (name) => {
    if (!shots) return;
    fs.mkdirSync(shots, { recursive: true });
    fs.writeFileSync(join(shots, `${name}.png`), Buffer.from((await S("Page.captureScreenshot", { format: "png" })).data, "base64"));
  };
  await size(1280, 900, false);
  const view = await jobsView(page, check);
  await waitFor("!!document.querySelector('.jobs-btn')");
  await evalJs("document.querySelector('.jobs-btn').click(), 1");
  const BODY = "document.querySelector('.jobs-body')";
  const tab = (name) => `[...document.querySelectorAll('.jobs-tabs [role=tab]')].find((b) => b.innerText.startsWith('${name}'))`;
  const top = () => evalJs(`Math.round(document.querySelector('.jobs-tabs').getBoundingClientRect().top)`);
  check("the Jobs view opens with the queue alone", await waitFor(`/Ended lately/.test(${BODY}?.innerText) && ${tab("Queue")}?.ariaSelected === 'true'`, 10000) && !(await evalJs(`/hrough the queue/.test(${BODY}.innerText)`)));
  await shot("0-queue");
  const at = await top();
  await evalJs(`${tab("Metrics")}.click(), 1`);
  check("the share is in a tab of its own", await waitFor(`/80%/.test(${BODY}.innerText) && /88%/.test(${BODY}.innerText)`, 10000), await evalJs(`${BODY}.innerText`));
  check("…without the queue", !(await evalJs(`/Ended lately|to hand out/.test(${BODY}.innerText)`)));
  check("…by day", (await evalJs(`${BODY}.querySelector('.jobs-share-table').querySelectorAll('tbody tr').length`)) === 7);
  check("…and the tabs stay where they were", (await top()) === at, `${await top()} ${at}`);
  await sleep(300);
  await shot("1-share");
  await size(390, 844, true);
  await sleep(400);
  await shot("2-share-phone");
  const wide = await evalJs(`(() => { const b = document.querySelector('.jobs-body'); const s = getComputedStyle(b);
    const right = b.getBoundingClientRect().right - parseFloat(s.paddingRight);
    return Math.max(...[...b.querySelectorAll('*')].map((e) => e.getBoundingClientRect().right)) - right; })()`);
  check("…on a phone too, within the width", wide <= 1, wide);
  await size(1280, 900, false);
  await evalJs(`${tab("Metrics")}.focus(), ${tab("Metrics")}.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true })), 1`);
  check("an arrow key goes back to the queue", await waitFor(`/Ended lately/.test(${BODY}.innerText)`));
  await evalJs(`${tab("Metrics")}.click(), 1`);
  await waitFor(`!!${BODY}.querySelector('.jobs-owner')`);
  await evalJs(`${BODY}.querySelector('.jobs-owner').click(), 1`);
  check("a click on who it was opens the session", await waitFor(`!${view.MODAL} && !!document.querySelector('.xterm')`, 8000));
}

try {
  await main();
} catch (e) {
  check("no exception", false, e.stack);
  q.tail("d1");
} finally {
  await q.clear();
  sb.cleanup();
}
process.exit(report("the share of the job queue") ? 0 : 1);
