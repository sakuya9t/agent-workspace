// Headless-Chrome proof of the Jobs view (docs/job-queue.md, JOBS-UI): the page
// shows a real queue with real jobs, and each of the user's actions reaches it.
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/jobs-view-test.mjs [folder for screenshots]
//
// Needs Linux with a running user systemd manager; it is skipped elsewhere. The
// queue is the sandbox's own (ASM_JOBS_DIR), and what makes a job wait is CPUs,
// because the host's free memory isn't the test's to decide: the first job asks
// for all but the one kept back. Jobs here only sleep.

import fs from "node:fs";
import os from "node:os";
import { join } from "node:path";
import { spawn, spawnSync } from "node:child_process";
import { createSandbox, checker, sleep, DAEMON_BIN } from "./lib/testenv.mjs";
import { jobsView, needSystemd, queueOf, until } from "./lib/jobs.mjs";

needSystemd();
const shots = process.argv[2];
const CPUS = os.cpus().length - 1;

const { check, report } = checker();
const sb = await createSandbox("asm-jobs-view");
const RUNTIME = { XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR };

/** `asm-daemon job run` from the user's shell. */
function run(name, flags, command) {
  const args = ["job", "run", "--ram", "100M", "--name", name, ...flags, "--", ...command];
  const child = spawn(DAEMON_BIN, args, {
    cwd: sb.cwd,
    env: sb.env({ ...RUNTIME, ASM_BIND: sb.base }),
    stdio: ["ignore", "ignore", "pipe"],
  });
  const r = { err: "" };
  child.stderr.on("data", (d) => (r.err += d));
  r.done = new Promise((res) => child.on("close", (code) => res((r.code = code))));
  return r;
}

const queue = () => sb.api("/api/jobs");
const jobNamed = async (name) => {
  const q = await queue();
  return [...q.jobs, ...q.ended].find((j) => j.name === name);
};
const is = (name, state) => until(async () => (await jobNamed(name))?.state === state);

async function main() {
  await sb.startAppDaemon("daemon", {
    ...RUNTIME,
    ASM_JOBS_DIR: join(sb.tmp, "jobs"),
    ASM_JOBS_RESERVE_RAM: "512M",
    ASM_JOBS_RESERVE_CPUS: "1",
    ASM_JOBS_TTL_MIN: "1s",
    ASM_JOBS_STOP_GRACE: "3s",
    ASM_JOBS_SMALL_RAM: "0", // these are small, and are to wait
  });
  const chrome = await sb.startChrome();
  const page = await chrome.openPage(`${sb.http}/`);
  const { S, evalJs, waitFor } = page;
  await S("Emulation.setDeviceMetricsOverride", { width: 1280, height: 900, deviceScaleFactor: 1, mobile: false });
  const shot = async (name) => {
    if (!shots) return;
    const { data } = await S("Page.captureScreenshot", { format: "png" });
    fs.mkdirSync(shots, { recursive: true });
    fs.writeFileSync(join(shots, `${name}.png`), Buffer.from(data, "base64"));
  };
  const { MODAL, card, panel, says, order, click } = await jobsView(page, check);

  // ---- the button ----
  check("a host with a queue has a Jobs button", await waitFor("!!document.querySelector('.jobs-btn')"));
  check("…without a number while it is empty", (await evalJs("document.querySelector('.jobs-btn').innerText")) === "");
  const { session } = await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({
      agent_plugin_id: "custom_command",
      cwd: sb.cwd,
      command: "/bin/bash",
      args: ["-c", `'${DAEMON_BIN}' job run --ram 100M --cpus ${CPUS} --name holder --why 'keeps everyone waiting' -- sleep 600; echo over; sleep 600`],
      approve_custom: true,
    }),
  });
  check("(a session's job runs)", await is("holder", "running"));
  const sleepers = {};
  for (const [n, cpus] of [["a", "2"], ["b", "1"], ["c", "2"]]) {
    sleepers[n] = run(n, ["--cpus", cpus], ["sleep", "1"]);
    await is(n, "queued");
  }
  check("the button counts jobs as they come, by itself", await waitFor("document.querySelector('.jobs-btn').innerText === '4'", 4000));

  // ---- what it shows ----
  // ---- the badge on a session's row ----
  const start = (name, cpus) =>
    sb.api("/api/sessions", {
      method: "POST",
      body: JSON.stringify({
        agent_plugin_id: "custom_command",
        cwd: sb.cwd,
        command: "/bin/bash",
        args: ["-c", `'${DAEMON_BIN}' job run --ram 1.5G --cpus ${cpus} --name ${name} -- true; sleep 600`],
        approve_custom: true,
      }),
    });
  const chips = "[...document.querySelectorAll('.session-row .job-chip')]";
  const chip = (text) => waitFor(`${chips}.some((c) => c.innerText.trim() === '${text}')`);
  check("a session's row says that its job runs", await chip("running 100 MB"));
  const { session: waiter } = await start("waiter", CPUS);
  check("…or that it waits", await chip("queued 1.5 GB"));
  check("…and more on hover", await evalJs(`${chips}.some((c) => c.title === '1 job waits for 1.5 GB of RAM')`));
  const rows = await evalJs(`[...document.querySelectorAll('.session-row')].map((r) => { const b = r.getBoundingClientRect(); return [...r.querySelectorAll('.job-chip')].every((c) => { const k = c.getBoundingClientRect(); return k.right <= b.right && k.bottom <= b.bottom; }) && r.querySelector('.session-sub').offsetHeight < 24; })`);
  check("…on one line of its row", rows.length === 2 && rows.every(Boolean), rows.join());
  await shot("0-badges");
  const held = (await jobNamed("holder")).num;
  await sb.api(`/api/jobs/${held}/pause`, { method: "POST", body: "{}" });
  check("a paused job shows as paused", await chip("paused"));
  await shot("0-paused");
  await sb.api(`/api/jobs/${held}/resume`, { method: "POST", body: "{}" });
  check("…until it goes on", await chip("running 100 MB"));
  await evalJs(`${chips}.find((c) => c.innerText.includes('queued')).click(), 1`);
  check("a click on it opens the view, not the session", (await waitFor(`!!${MODAL}`)) && (await evalJs("!document.querySelector('.session-row.active')")));
  await S("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
  await sb.api(`/api/sessions/${waiter.id}/stop?force=true`, { method: "POST" });
  check("the badge goes with the job", await waitFor(`${chips}.length === 1`));

  await evalJs("document.querySelector('.jobs-btn').click(), 1");
  check("it opens the view", await waitFor(`!!${MODAL} && J.all().filter((e) => !e.classList.contains('ended')).length === 4`));
  check("the CPUs are all taken", await waitFor(`J.text().includes("${CPUS} asked for by jobs") && J.text().includes("of ${CPUS}")`));
  check("RAM is split into who has it", await evalJs("['used outside the queue','kept back','to hand out'].every((s) => J.text().includes(s))"));
  const bars = await evalJs(`[...document.querySelectorAll('.jobs-bar')].map((b) => [...b.children].reduce((n, e) => n + e.getBoundingClientRect().width, 0) / b.getBoundingClientRect().width)`);
  check("…and each bar is full", bars.length >= 2 && bars.every((f) => f > 0.95 && f <= 1.001), bars.map((f) => f.toFixed(3)).join());
  check("a running job says whose it is and why", (await says("holder", "keeps everyone waiting")) && (await says("holder", session.id.slice(0, 8))));
  check("a waiting one says what for", await says("a", "1 in line: short of 2 CPUs"));
  check("the line is in order", await order("a,b,c"));
  await shot("1-desktop");

  // ---- the order ----
  await click(card("c"), "Move up");
  check("↑ moves a job up", await order("a,c,b"));
  check("…and the queue agrees", (await jobNamed("c")).waits.place === 2);
  await evalJs(`(() => {
    const dt = new DataTransfer(), at = J.card('a').getBoundingClientRect();
    const send = (el, type, y) => el.dispatchEvent(new DragEvent(type, { bubbles: true, cancelable: true, dataTransfer: dt, clientY: y }));
    send(J.card('b').querySelector('.jobs-grip'), 'dragstart', 0);
    send(J.card('a'), 'dragover', at.top + 2);
    return new Promise((r) => setTimeout(() => { send(J.card('a'), 'drop', at.top + 2); r(1); }, 100));
  })()`);
  check("dragging puts a job where it is dropped", await order("b,a,c"));
  await click(card("c"), "Move to the front");
  check("⤒ moves it to the front", await order("c,b,a"));
  await click(MODAL, "Automatic order");
  check("Automatic order forgets all of that", await order("a,b,c"));
  await click(card("c"), "Raise the priority");
  check("a higher priority goes first", (await order("c,a,b")) && (await jobNamed("c")).priority === 1);

  // ---- hold ----
  await click(card("a"), "Hold");
  check("a held job says so, and can be released", (await says("a", "the user holds it back")) && (await waitFor(`!!J.button(${card("a")}, 'Release')`)));
  await click(MODAL, "Hold all");
  check("Hold all says so", await waitFor("/You hold the whole queue/.test(J.text())"));

  // ---- start now, and stop ----
  await click(card("a"), "Start now");
  check("Start now says what is short when it can't", await says("a", "not even into the reserve: it is short of 1 CPU"));
  check("…and offers no way to do it anyway", await evalJs(`!J.button(${panel("a")}, 'Start now')`));
  await click(panel("a"), "Back");
  await click(card("b"), "Start now");
  check("…and what it takes when it can", await says("b", "It takes 1 CPU of what is kept back"));
  await click(panel("b"), "Back");
  check("Back does nothing", (await waitFor(`!${panel("b")}`)) && (await jobNamed("b")).state === "queued");
  await click(card("holder"), "Stop");
  check("Stop asks first", await says("holder", "Its session is told"));
  await shot("2-panels");
  await click(panel("holder"), "Stop now");
  check("Stop now ends the job", await is("holder", "cancelled"));
  await sleep(1500);
  check("nothing starts while all is held", (await queue()).jobs.every((j) => j.state === "queued"));
  await click(card("b"), "Start now");
  await click(panel("b"), "Start now");
  check("…but what the user starts", (await is("b", "running")) || (await is("b", "done")));
  await click(MODAL, "Release all");
  check("Release all lets the line go on", await is("c", "done"));
  check("…but not a job held by itself", (await jobNamed("a")).state === "queued");
  check("ended jobs are listed", await waitFor(`${card("c")}?.classList.contains('ended') && /\\bdone\\b/.test(${card("c")}.innerText)`));
  await click(card("a"), "Cancel");
  await click(panel("a"), "Take it out");
  check("a waiting job can be taken out", (await is("a", "cancelled")) && (await sleepers.a.done) !== 0);

  // ---- the user's shell does the same ----
  const shell = (...args) => spawnSync(DAEMON_BIN, ["job", ...args], { env: sb.env({ ...RUNTIME, ASM_BIND: sb.base }), encoding: "utf8" });
  check("`job hold all` shows in the view", shell("hold", "all").status === 0 && (await waitFor("/You hold the whole queue/.test(J.text())")));
  check("…and in `job list`", /holds the whole queue/.test(shell("list").stdout));
  check("`job release all` too", shell("release", "all").status === 0 && (await waitFor("!/You hold the whole queue/.test(J.text())")));
  check("`job move auto` is understood", shell("move", "auto").status === 0);

  // ---- what needs the user is said outside the view too ----
  const notice = "document.querySelector('.job-notice')";
  const row = "[...document.querySelectorAll('.session-row')].find((r) => r.querySelector('.job-chip.needs'))";
  await click(MODAL, "close");
  check("nothing pops up while nothing needs the user", await waitFor(`!${MODAL}`) && !(await evalJs(`!!${notice}`)));
  const { session: asker } = await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({
      agent_plugin_id: "custom_command",
      cwd: sb.cwd,
      command: "/bin/bash",
      args: ["-c", `'${DAEMON_BIN}' job run --ram 100M --ttl 1s --name unsure -- sleep 600; sleep 600`],
      approve_custom: true,
    }),
  });
  check("it pops up when a job needs the user", await waitFor(`/The job queue needs you[^]*Nobody said whether job \\d+ \\(unsure\\) is still needed/.test(${notice}?.innerText)`, 12000), await evalJs(`${notice}?.innerText`));
  // It shows as working for a moment after its last output.
  check("…and the job's session is blocked", await waitFor(`${row}?.querySelector('.job-chip').innerText.trim() + '|' + ${row}?.querySelector('.attn-badge')?.innerText.toLowerCase() === 'needs you|blocked'`, 15000), await evalJs(`${row}?.innerText`));
  check("…and no other", (await evalJs("document.querySelectorAll('.job-chip.needs').length")) === 1);
  await shot("3-notice");
  const hide = (is) => evalJs(`Object.defineProperty(document, 'hidden', { configurable: true, get: () => ${is} }), document.dispatchEvent(new Event('visibilitychange')), 1`);
  await hide(true);
  check("the tab says so in the background", await waitFor("document.title === '🔴 1 thing needs you'"), await evalJs("document.title"));
  await hide(false);
  await S("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 1, mobile: true });
  await sleep(300);
  check("on a phone it is there too, within the width", await evalJs(`(() => { const r = ${notice}?.getBoundingClientRect(); return !!r && r.left >= 0 && r.right <= innerWidth && r.top >= 0; })()`));
  await shot("3-notice-phone");
  await S("Emulation.setDeviceMetricsOverride", { width: 1280, height: 900, deviceScaleFactor: 1, mobile: false });
  await click(notice, "Later");
  check("Later puts it off", await waitFor(`!${notice}`));
  await hide(true);
  await sleep(1200);
  check("…for the tab too", (await evalJs("document.title")) === "Agent Session Manager", await evalJs("document.title"));
  await hide(false);
  check("…and the session stays marked", await evalJs(`!!${row}`));
  const again = String((await jobNamed("unsure")).num);
  shell("keep", again, "--ttl", "2s");
  check("an answer unmarks it", await waitFor(`!${row}`));
  check("…and the next question pops up again", await waitFor(`/\\(unsure\\)/.test(${notice}?.innerText)`, 12000));
  await click(notice, "Later");
  const second = run("unsure-too", ["--ttl", "1s"], ["sleep", "600"]);
  check("something new pops up, without what was put off", (await waitFor(`/unsure-too/.test(${notice}?.innerText)`, 12000)) && !(await evalJs(`/\\(unsure\\)/.test(${notice}.innerText)`)), await evalJs(`${notice}?.innerText`));
  await click(notice, "Show");
  check("Show opens the Jobs view, and the popup makes room", await waitFor(`!!${MODAL} && /unsure-too is still needed/.test(J.text()) && !${notice}`));
  for (const name of ["unsure", "unsure-too"]) spawnSync(DAEMON_BIN, ["job", "cancel", String((await jobNamed(name)).num), "--now"], { env: sb.env({ ...RUNTIME, ASM_BIND: sb.base }) });
  await second.done;
  check("all of it is gone once it is settled", await waitFor(`!document.querySelector('.jobs-needs') && !document.querySelector('.jobs-btn.needs') && !document.querySelector('.job-chip.needs')`));
  await sb.api(`/api/sessions/${asker.id}/stop?force=true`, { method: "POST" });

  // ---- what needs the user ----
  const forgotten = run("forgotten", ["--ttl", "1s"], ["sleep", "600"]);
  check("the button is marked when a job needs the user", await waitFor("document.querySelector('.jobs-btn').classList.contains('needs')", 12000));
  check("…and the view says why", await waitFor("/Nobody said whether job \\d+ forgotten is still needed/.test(J.text())"));
  await shot("3-needs-you");
  // The other tab doesn't hide that something waits for the user.
  const TABS = "document.querySelector('.jobs-tabs')";
  await click(TABS, "Metrics");
  check("the Queue tab is marked while another is open", await waitFor(`${TABS}.firstChild.innerText.includes("Needs you") && !document.querySelector('.jobs-needs')`), await evalJs(`${TABS}.innerText`));
  await click(TABS, /^Queue/);
  check("…and not while it is open itself", await waitFor(`!!document.querySelector('.jobs-needs') && ${TABS}.firstChild.innerText === "Queue"`));
  await click("document.querySelector('.jobs-needs')", "Keep");
  check("…and asks right there for how long", await waitFor("!!document.querySelector('.jobs-needs .jobs-fields')"));
  await evalJs("document.querySelector('.jobs-needs .jobs-fields input').focus(), 1");
  await S("Input.insertText", { text: "0.05" });
  await evalJs("document.querySelector('.jobs-needs button[type=submit]').click(), 1");
  check("Keep answers it", await waitFor("!document.querySelector('.jobs-needs') && !document.querySelector('.jobs-btn').classList.contains('needs')"));
  const kept = await jobNamed("forgotten");
  check("…with the smaller reservation and the new TTL", kept.ram === Math.round(0.05 * 2 ** 30) && kept.ttl_left_ms > 7_100_000, `${kept.ram} ${kept.ttl_left_ms}`);

  // ---- a phone ----
  await S("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 1, mobile: true });
  const waits = run("long-name-that-has-to-wrap-somewhere", ["--cpus", String(CPUS), "--why", "a reason that goes on for longer than a phone is wide"], ["true"]);
  check("(a job waits)", await waitFor("J.all().some((e) => e.innerText.includes('long-name'))"));
  await sleep(400);
  const wide = await evalJs(`[${MODAL}, ...${MODAL}.querySelectorAll('button, .jobs-job')].filter((e) => { const r = e.getBoundingClientRect(); return r.width && (r.left < -1 || r.right > innerWidth + 1); }).length`);
  check("on a phone everything fits the width", wide === 0, `${wide} stick out`);
  await shot("4-phone");
  await S("Emulation.clearDeviceMetricsOverride");
  await S("Emulation.setDeviceMetricsOverride", { width: 1280, height: 900, deviceScaleFactor: 1, mobile: false });

  await click(card("forgotten"), "Stop");
  await click(panel("forgotten"), "Stop");
  check("Stop lets a job end by itself", (await is("forgotten", "cancelled")) && (await forgotten.done) !== 0);
  await waits.done;

  // ---- the owner ----
  await evalJs(`${card("holder")}.querySelector('.jobs-owner').click(), 1`);
  check("the owner's name opens its session", await waitFor(`!${MODAL} && !!document.querySelector('.session-row.active, .session-row.selected')`));
  check("…where the job says who stopped it", await waitFor("/the user/.test(document.querySelector('.terminal-host')?.innerText ?? '')"));
  await evalJs("document.querySelector('.jobs-btn').click(), 1");
  await waitFor(`!!${MODAL}`);
  await Promise.all(Array.from({ length: 12 }, (_, i) => run(`quick-${i}`, [], ["true"]).done));
  check("only the last 10 ended jobs are listed", await waitFor(`(() => { const e = document.querySelectorAll('.jobs-modal .jobs-job.ended'); return e.length === 10 && [...e].every((x) => x.innerText.includes('quick-')); })()`), await evalJs("document.querySelectorAll('.jobs-modal .jobs-job.ended').length"));
  await S("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
  check("Escape closes the view", await waitFor(`!${MODAL}`));

  chrome.ws.close();
  return report("the Jobs view");
}

main()
  .catch((e) => {
    console.error(e);
    return false;
  })
  .then(async (pass) => {
    // Jobs outlive the daemon that started them.
    for (const j of (await queue().catch(() => ({ jobs: [] }))).jobs)
      await sb.api(`/api/jobs/${j.num}/cancel`, { method: "POST", body: '{"now":true}' }).catch(() => {});
    await sleep(500);
    await queueOf(sb).clear();
    sb.cleanup();
    process.exit(pass ? 0 : 1);
  });
