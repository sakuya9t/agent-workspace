// Headless-Chrome proof of what the Jobs view does about jobs in trouble
// (docs/job-queue.md, JOBS-2): the stuck queue, a pause, more room, a job that
// is stopped to run later, and the shared services.
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/jobs-trouble-view-test.mjs [folder for screenshots]
//
// The queue keeps back all but 2 GB of the machine's RAM, so no job ever fits by
// itself, whatever else runs here: the user starts each, into the reserve. The
// service is a stand-in for ComfyUI. All of it takes less than 1.5 GB.

import fs from "node:fs";
import os from "node:os";
import { join } from "node:path";
import { createSandbox, checker, sleep, DAEMON_BIN } from "./lib/testenv.mjs";
import { fakeComfy, hogs, jobsView, needSystemd, queueOf, until } from "./lib/jobs.mjs";

needSystemd();
const shots = process.argv[2];
const { check, report } = checker();
const sb = await createSandbox("asm-trouble");
const q = queueOf(sb);
const { hog } = hogs(sb.tmp);
const comfy = await fakeComfy(q.dir);

async function main() {
  comfy.start();
  await sb.startAppDaemon("daemon", {
    XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
    ASM_JOBS_DIR: q.dir,
    ASM_JOBS_RESERVE_RAM: `${Math.floor(os.totalmem() / 2 ** 20) - 2048}M`,
    ASM_JOBS_FLOOR: "512M",
    ASM_JOBS_SMALL_RAM: "0", // these are small, and are to wait
    ASM_JOBS_STUCK_WAIT: "20m",
  });
  const chrome = await sb.startChrome();
  const page = await chrome.openPage(`${sb.http}/`);
  const { S, evalJs, waitFor } = page;
  const size = (width, height, mobile) => S("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile });
  await size(1280, 1000, false);
  const shot = async (name) => {
    if (!shots) return;
    const { data } = await S("Page.captureScreenshot", { format: "png" });
    fs.mkdirSync(shots, { recursive: true });
    fs.writeFileSync(join(shots, `${name}.png`), Buffer.from(data, "base64"));
  };
  const { MODAL, card, panel, says, click } = await jobsView(page, check);
  const text = (re, ms) => waitFor(`${re}.test(J.text())`, ms);
  const service = "document.querySelector('[data-service=comfyui]')";
  const inService = (re) => waitFor(`${re}.test(${service}?.innerText)`);
  const way = (n) => `document.querySelector('[data-way="${n}"]')`;
  /** Start it out of turn, as the user does here. */
  const go = async (name) => {
    await q.isState(name, "queued");
    await click(card(name), "Start now");
    await click(panel(name), "Start now");
    return q.isState(name, "running");
  };
  await waitFor("!!document.querySelector('.jobs-btn')");
  await evalJs("document.querySelector('.jobs-btn').click(), 1");

  // ---- shared services ----
  check("a shared service is listed", await inService("/free[^]*holds [\\d.]+ MB RAM/"), await evalJs(`${service}?.innerText`));
  await comfy.outside({ ms: 60000 });
  check("…with work that no job sent", await inService("/in use from outside the queue \\(1 running, 0 waiting in it\\)/"));
  await click(service, "Restart");
  check("a restart says what it would lose", await inService("/It is at work: 1 running/"));
  await shot("1-service");
  const before = comfy.run();
  await click(service, "Restart anyway");
  check("…and is done when the user insists", (await until(() => comfy.run() !== before && comfy.run() !== "")) && (await inService("/\\bfree\\b/")));
  comfy.stop();
  check("one that is down can be started, not restarted", (await inService("/not running/")) && (await waitFor(`!!J.button(${service}, 'Start') && !J.button(${service}, 'Restart')`)));
  await shot("1-service-down");
  await click(service, "Start");
  check("…and then is there again", (await inService("/\\bfree\\b/")) && comfy.run() !== "" && (await comfy.queue()).queue_running.length === 0);
  const render = q.job(["run", "--ram", "100M", "--service", "comfyui", "--name", "render", "--", "sh", "-c",
    `id=$(${JSON.stringify(DAEMON_BIN)} job prompt-id) && curl -s -o /dev/null -d "{\\"prompt\\":{\\"ms\\":60000},\\"prompt_id\\":\\"$id\\",\\"client_id\\":\\"$ASM_SERVICE_CLIENT_ID\\"}" $ASM_SERVICE_URL/prompt`]);
  check("a waiting job says which service it needs", await says("render", "in comfyui"));
  await go("render");
  check("a job shows how its prompts are doing", await says("render", "in comfyui: 0 done, 1 there"), await evalJs(`${card("render")}?.innerText`));
  check("…and the service who has it", await inService("/used by job \\d+ render/"));
  check("…and offers no pause: that would stop nothing", await evalJs(`!J.button(${card("render")}, 'Pause') && !!J.button(${card("render")}, 'Stop')`));
  await click(card("render"), "Stop");
  await click(panel("render"), "Stop");
  await render.done;
  check("Stop takes its prompt out of the service", (await until(async () => (await comfy.queue()).queue_running.length === 0)) && (await q.show(q.num(render))).state === "cancelled");

  // ---- pause, room, and later ----
  const held = hog(q, "held", ["--resumable"], [20], 60);
  const h = await go("held");
  await click(card("held"), "Pause");
  check("Pause freezes a job", (await says("held", "Paused by you")) && (await q.show(h.num)).paused?.by === "user");
  await click(card("held"), "Resume");
  check("a first start isn't counted", !(await evalJs(`${card("held")}.innerText.includes('start number')`)));
  check("Resume lets it go on", await waitFor(`!!J.button(${card("held")}, 'Pause')`));
  await click(card("held"), "Give room");
  const input = `${panel("held")}?.querySelector('input')`;
  await waitFor(`!!${input}`);
  await evalJs(`${input}.select(), 1`);
  await S("Input.insertText", { text: "0.25" });
  await click(panel("held"), "Give it");
  check("Give room raises what it has reserved", await until(async () => (await q.show(h.num)).ram === (100 + 256) * 2 ** 20), String((await q.show(h.num)).ram));
  await click(card("held"), "Stop");
  check("Stop says that it can go on later", await says("held", "it goes on later from what it saved"));
  await shot("2-stop-again");
  await click(panel("held"), "Stop and queue again");
  check("…and then it waits, with what it saved", (await q.isState("held", "queued")) && (await says("held", "start number 2 · saved 1 min ago")) && held.log().includes("saved"), await evalJs(`${card("held")}?.innerText`));
  await click(card("held"), "Cancel");
  await click(panel("held"), "Take it out");
  await held.done;

  // ---- everyone waits ----
  const one = hog(q, "one", [], [60, 200], 1);
  const j1 = await go("one");
  const two = hog(q, "two", ["--resumable"], [60, 100], 60);
  const j2 = await go("two");
  check("the view opens on the jobs that all wait for each other", await text("/Every running job waits for memory that another one holds[^]*The queue decides by itself in (20|19) min/"), await evalJs("J.text().slice(0, 500)"));
  check("…and the button is marked", await until(() => evalJs("document.querySelector('.jobs-btn').classList.contains('needs')")));
  await click(MODAL, "close");
  check("…and it pops up outside the view", await waitFor(`/The job queue needs you[^]*Every running job waits for memory/.test(document.querySelector('.job-notice')?.innerText)`));
  await click("document.querySelector('.job-notice')", "Show");
  check("it says which one the queue would stop", (await waitFor(`${way(j2.num)}?.innerText.includes('the one the queue would stop')`)) && !(await evalJs(`${way(j1.num)}.innerText.includes('would stop')`)));
  await click(way(j2.num), /^Stop this one: frees 1\d\d(\.\d)? MB…$/);
  check("a choice says what follows from it", await waitFor(`/It frees 1\\d\\d(\\.\\d)? MB, which alone is still too little for job \\d+ one\\. It saves first and goes on from there later\\./.test(${way(j2.num)}?.innerText)`), await evalJs(`${way(j2.num)}?.innerText`));
  await shot("3-stuck");
  await size(390, 844, true);
  await sleep(300);
  const wide = await evalJs(`[${MODAL}, ...${MODAL}.querySelectorAll('button, .jobs-job')].filter((e) => { const r = e.getBoundingClientRect(); return r.width && (r.left < -1 || r.right > innerWidth + 1); }).length`);
  check("on a phone it fits the width", wide === 0, `${wide} stick out`);
  await shot("4-phone");
  await size(1280, 1000, false);
  await click(way(j2.num), "Stop");
  check("the chosen one saves and goes back in line", (await q.isState("two", "queued")) && two.log().includes("saved"), two.log());
  check("…and the question is gone", await waitFor("!document.querySelector('.jobs-stuck')"));
  check("the other still waits for room, and says so", await says("one", "it needs more memory than there is"));

  const three = hog(q, "three", [], [60, 100], 60);
  await go("three");
  await waitFor(`!!${way(j1.num)}`);
  await click(way(j1.num), /^Give it [\d.]+ (MB|GB) of what is kept back$/);
  await one.done;
  check("one that is given the reserve goes on to its end", one.code === 0 && one.log().includes("end"), one.err);
  check("…and the question is gone again", await waitFor("!document.querySelector('.jobs-stuck')"));
  void three;
  chrome.ws.close();
  return report("the Jobs view, with jobs in trouble");
}

const t0 = Date.now();
main()
  .catch((e) => {
    console.error(e);
    return false;
  })
  .then(async (pass) => {
    await q.clear();
    comfy.stop();
    if (!pass) q.tail();
    console.log(`${Math.round((Date.now() - t0) / 1000)} s`);
    sb.cleanup();
    process.exit(pass ? 0 : 1);
  });
