// End-to-end proof that the daemon counts how much of what agents' sessions use
// goes through the job queue (docs/job-queue.md → The share of the queue): a job
// and the same work beside it make half each. The agent itself doesn't count, nor
// does the same again in a shell session or in a job of the user. The count is on
// the page, on the command line and there after a restart. A bar that is clicked
// shows how it went over a day, 7, 14 or 30.
//
//   cargo build && (cd client && npm run build)
//   node scripts/job-share-test.mjs [folder for screenshots]
//
// Needs Linux with a running user systemd manager that is protected as in
// docs/setup.md; it is skipped elsewhere. Six processes hold 400 MB and one CPU
// each for some 40 s. Two minutes: what a session starts in its first 30 s counts
// as a part of its agent, and the use outside the queue is measured every 30 s.

import fs from "node:fs";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { createSandbox, checker, DAEMON_BIN, sleep } from "./lib/testenv.mjs";
import { jobsView, needSystemd, queueOf, standInAgents, until } from "./lib/jobs.mjs";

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
const { env, tell, agentFile } = standInAgents(sb.tmp);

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
    ...env,
  });
const share = () => sb.api("/api/jobs/share?days=7");
const part = (b, what) => b.queued[what] / (b.queued[what] + b.outside[what]);
/** Run SQL on the queue's journal; a query prints its rows as JSON. */
const sql = (text) =>
  spawnSync("python3", ["-c", "import json,sqlite3,sys; c=sqlite3.connect(sys.argv[1],timeout=10)\nif sys.argv[2].startswith('SELECT'): print(json.dumps(c.execute(sys.argv[2]).fetchall()))\nelse: c.executescript(sys.argv[2])", join(q.dir, "jobs.sqlite3"), text], { encoding: "utf8" });

/** Type a line into session `id`, as the user would from its terminal. */
async function typeInto(id, text) {
  const ws = new WebSocket(`ws://${sb.base}/api/sessions/${id}/stream`);
  await new Promise((r, j) => ((ws.onopen = r), (ws.onerror = j)));
  await sleep(300);
  ws.send(JSON.stringify({ t: "i", d: `${text}\r` }));
  await sleep(300);
  ws.close();
}

async function main() {
  await sb.startAsmux(env); // agents get their environment from it
  await daemon("d1");
  const started = Date.now();
  const start = async (agent) =>
    (await sb.api("/api/sessions", { method: "POST", body: JSON.stringify({ agent_plugin_id: agent, cwd: sb.cwd }) })).session;
  const [session, shell] = [await start("claude"), await start("shell")];
  check("(the agent runs)", await until(() => agentFile(session, "note")));
  // The agent is busy itself all the time: what it starts at once is part of it.
  tell(session, `python3 ${BUSY} 300`);
  const ready = await until(async () => (await share()).counting, 45000);
  check("it counts once the session has a cgroup of its own", ready);
  await sleep(Math.max(0, started + 32000 - Date.now()));
  // The same work in a job and beside it, by the agent and in the shell, and in
  // a job of the user.
  const work = `python3 ${BUSY} 38`;
  const asJob = (name) => `'${DAEMON_BIN}' job run --ram 600M --name ${name} -- ${work}`;
  tell(session, asJob("agents"), work);
  await typeInto(shell.id, `${asJob("shells")} >/dev/null 2>&1 & ${work}`);
  const users = q.run(["--ram", "600M", "--name", "users"], ["python3", BUSY, "38"]);
  const all = await until(async () => (await Promise.all(["agents", "shells", "users"].map((n) => q.named(n)))).every((j) => j?.state === "running"));
  check("(three jobs run)", all, JSON.stringify((await q.jobs()).map((j) => [j.name, j.owner, j.state])));
  await users.done;
  await sleep(36000);
  const v = await share();
  const [cpu, ram] = [part(v.last_24h, "cpu"), part(v.last_24h, "ram")];
  check("the same work in a job and beside it is half each, of the CPU", cpu > 0.4 && cpu < 0.65, JSON.stringify(v.last_24h));
  // Outside, RAM is sampled every 30 s: 38 s of work are taken for 30 or for 60.
  check("…and of the RAM", ram > 0.3 && ram < 0.65, ram);
  const should = 38 / 3600;
  check("…and as much as it was, without the agent, that was busy itself all along", [v.last_24h.queued.cpu, v.last_24h.outside.cpu].every((n) => Math.abs(n / should - 1) < 0.2), `${should} core hours each`);
  check("the session is named", v.who.length === 1 && v.who[0].session === session.id, JSON.stringify(v.who));
  const kinds = JSON.parse(sql("SELECT DISTINCT substr(label, 1, 5), queued FROM shares WHERE label NOT LIKE 'claude%' ORDER BY 1, 2").stdout);
  check("…and neither the shell nor the user, whose work was measured too", JSON.stringify(kinds) === '[["shell",0],["shell",1],["user",1]]', JSON.stringify(kinds));
  check("there is a sum for the day", v.days.length === 1 && v.days[0].queued.cpu === v.last_24h.queued.cpu, JSON.stringify(v.days));

  sb.stop("d1");
  await sb.waitExit("d1", 5000);
  await daemon("d2");
  const kept = await share();
  check("a restart of the daemon loses none of it", kept.last_24h.queued.cpu === v.last_24h.queued.cpu && kept.last_24h.outside.ram >= v.last_24h.outside.ram, JSON.stringify(kept.last_24h));

  // More than there was time to run: a week of it, for what people see.
  const hour = Math.floor(Date.now() / 3.6e6);
  const rows = [...Array(7)].flatMap((_, d) => [
    [hour - d * 24, "x", 1, "claude (x)", 40 + d, 90, 12 + d],
    [hour - d * 24, session.id, 0, `claude (${session.id.slice(0, 8)})`, 10 + 6 * d, 12, d],
    [hour - d * 24, "y", 0, "shell (y)", 500, 500, 500],
  ]);
  const week = rows.map((r) => `INSERT OR REPLACE INTO shares VALUES (${r.map((x) => (typeof x === "string" ? `'${x}'` : x)).join(",")});`).join("");
  const wrote = sql(week);
  check("(the week is written)", wrote.status === 0, wrote.stderr);
  const told = await q.job(["share"]).done;
  console.log(told.out);
  check("`job share` tells it by day", /last 24 h\s+80% of 50\.\d h\s+88% of 102\.\d GB h\s+100% of 12\.0 GB h/.test(told.out) && (told.out.match(/^  20\d\d-/gm) ?? []).length === 7, told.out);
  check("…and who goes past the queue", told.out.includes(`claude (${session.id.slice(0, 8)}): 10.0 h of CPU`) && !told.out.includes("shell ("), told.out);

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

  // ---- how it went over time ----
  // A month by the hour, busier by day, with two days and a half in which nothing was counted
  // and three hours of today in which hardly any memory was held.
  const quiet = (h) => h >= 5 && h < 8;
  const busy = (h) => 1 + Math.sin((h / 24) * 2 * Math.PI);
  const month = [...Array(31 * 24)].flatMap((_, h) => (h >= 200 && h < 260 ? [] : [
    [hour - h, "x", 1, "claude (x)", 3 + 5 * busy(h), quiet(h) ? 0 : 8 + 9 * busy(h / 2), h % 50 < 20 ? 6 : 0],
    [hour - h, session.id, 0, `claude (${session.id.slice(0, 8)})`, 1 + busy(h / 3), quiet(h) ? 0.27 : 1.5, 0],
  ]));
  const value = (v) => (typeof v === "string" ? `'${v}'` : v);
  // In parts: the SQL is an argument of a command.
  let failed = sql("DELETE FROM shares").stderr;
  for (let i = 0; i < month.length; i += 400) {
    failed += sql(`INSERT INTO shares VALUES ${month.slice(i, i + 400).map((r) => `(${r.map(value).join(",")})`).join(",")}`).stderr;
  }
  check("(a month is written)", !failed, failed);
  const gauge = (n) => `${BODY}.querySelectorAll('.jobs-share-now')[${n}]`;
  const head = (n) => `${gauge(n)}.querySelector('.jobs-gauge-head')`;
  const drawn = (n) => evalJs(`[...${gauge(n)}.querySelectorAll('polyline')].map((l) => l.getAttribute('points').split(' ').length)`);
  const reads = (n) => evalJs(`${gauge(n)}.querySelector('.jobs-share-read').innerText.replace(/\\s+/g, ' ')`);
  check("the bars are closed at first", !(await evalJs(`!!${BODY}.querySelector('.jobs-share-time') || ${head(0)}.ariaExpanded === 'true'`)));
  // As a daemon from before it answers.
  await evalJs("window.realFetch = window.fetch, window.fetch = (u, o) => (String(u.url ?? u).includes('/share/hours') ? Promise.resolve(new Response('', { status: 404 })) : window.realFetch(u, o)), 1");
  await evalJs(`${head(0)}.click(), 1`);
  check("an older daemon is said to be one", await waitFor(`/daemon is older/.test(${gauge(0)}.innerText)`, 5000), await evalJs(`${gauge(0)}.innerText`));
  await evalJs(`window.fetch = window.realFetch, ${head(0)}.click(), 1`);
  await waitFor(`!${BODY}.querySelector('.jobs-share-time')`);
  await evalJs(`${head(0)}.click(), 1`);
  check("a click on one shows its last day by the hour", (await waitFor(`${gauge(0)}.querySelectorAll('polyline').length === 3 && ${head(0)}.ariaExpanded === 'true'`, 8000)) && (await drawn(0)).every((n) => n === 24 || n === 23), (await drawn(0)).join());
  check("…and the others stay closed", await evalJs(`${BODY}.querySelectorAll('.jobs-share-time').length === 1`));
  await evalJs(`${gauge(1)}.querySelector('.jobs-bar').click(), 1`);
  check("a click on the bar itself does too, and hours with hardly any use have no share", await waitFor(`${gauge(1)}.querySelectorAll('polyline').length === 4`, 8000), (await drawn(1)).join());
  await evalJs(`${gauge(1)}.querySelector('.jobs-share-plots').focus(), 1`);
  for (const key of ["End", ...Array(6).fill("ArrowLeft")]) await S("Input.dispatchKeyEvent", { type: "keyDown", key });
  check("…which is what it says there", await waitFor(`/^hardly any use/.test(${gauge(1)}.querySelector('.jobs-share-read').innerText)`), await reads(1));
  await shot("3-over-time");
  const range = (days) => evalJs(`[...${gauge(0)}.querySelectorAll('.jobs-share-ranges button')].find((b) => b.innerText === '${days}d').click(), 1`);
  const said = [];
  for (const [days, points] of [[7, 28], [14, 28], [30, 30]]) {
    await range(days);
    await waitFor(`[0, 1].every((n) => { const g = ${BODY}.querySelectorAll('.jobs-share-now')[n]; return !g.querySelector('.old') && g.querySelector('.jobs-share-read').innerText.includes('the last ${days} days'); })`, 8000);
    said.push([days, await drawn(0), await drawn(1)]);
    // What wasn't counted is a gap, in two lines of each kind. It is 8 to 11 days back.
    const gap = days > 8;
    const ok = said.at(-1).slice(1).every((l) => l.length === (gap ? 6 : 3) && Math.abs(l.reduce((a, b) => a + b, 0) / 3 - points) <= (gap ? 6 : 1));
    check(`${days} days are ${points} points${gap ? ", with a gap where nothing was counted" : ""}, for both that are open`, ok, JSON.stringify(said.at(-1)));
    await shot(`4-${days}-days`);
  }
  const whole = await reads(0);
  check("above them stands how it was on the whole", /^\d\d% [\d.]+ CPUs through the queue [\d.]+ CPUs outside it the last 30 days$/.test(whole), whole);
  const plots = await evalJs(`(() => { const r = ${gauge(0)}.querySelector('.jobs-share-plots').getBoundingClientRect(); return [r.left, r.top, r.width]; })()`);
  await S("Input.dispatchMouseEvent", { type: "mouseMoved", x: plots[0] + plots[2] * 0.9, y: plots[1] + 60 });
  check("…and under the pointer, how it was then", await waitFor(`!${gauge(0)}.querySelector('.jobs-share-read').innerText.includes('the last') && ${gauge(0)}.querySelectorAll('.cross').length === 2`), await reads(0));
  await shot("5-pointer");
  await S("Input.dispatchMouseEvent", { type: "mouseMoved", x: 5, y: 5 });
  check("…until it leaves", (await waitFor(`!${gauge(0)}.querySelector('.cross')`)) && (await reads(0)) === whole);
  await evalJs(`${gauge(0)}.querySelector('.jobs-share-plots').focus(), 1`);
  for (const key of ["End", "ArrowLeft"]) await S("Input.dispatchKeyEvent", { type: "keyDown", key });
  const day = await evalJs("new Intl.DateTimeFormat('en', { month: 'short', day: 'numeric' }).format(Date.now() - 86400000)");
  check("the arrow keys do the same", await waitFor(`${gauge(0)}.querySelector('.jobs-share-read').innerText.includes('${day}')`), `${day}: ${await reads(0)}`);
  await size(390, 844, true);
  await sleep(400);
  await evalJs(`${gauge(0)}.scrollIntoView(), 1`);
  await shot("6-over-time-phone");
  const sticks = await evalJs(`(() => { const b = ${BODY}; const right = b.getBoundingClientRect().right - parseFloat(getComputedStyle(b).paddingRight);
    return [...b.querySelectorAll('.jobs-share-time, .jobs-share-time *')].filter((e) => e.getBoundingClientRect().right > right + 1).length; })()`);
  check("on a phone they fit the width", sticks === 0 && (await drawn(0)).length === 6, `${sticks} stick out`);
  await size(1280, 900, false);
  await evalJs(`${head(0)}.click(), ${head(1)}.click(), 1`);
  check("another click closes them", await waitFor(`!${BODY}.querySelector('.jobs-share-time')`));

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
