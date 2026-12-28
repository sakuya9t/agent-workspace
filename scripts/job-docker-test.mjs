// End-to-end proof that the Docker containers a job starts are the job's
// (docs/job-queue.md → Containers): counted, named by `job who`, paused and
// stopped with it.
//
//   cargo build -p asm-daemon
//   node scripts/job-docker-test.mjs
//
// Needs Linux with a running user systemd manager, and Docker with the image
// below already there; it is skipped elsewhere. Its containers hold 200 MB at
// most and are named after this process, and only those are ever removed.

import fs from "node:fs";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { createSandbox, checker, sleep, DAEMON_BIN } from "./lib/testenv.mjs";
import { needSystemd, queueOf, standInAgents, until } from "./lib/jobs.mjs";

const IMAGE = "alpine:latest";
const MINE = `asm-dt-${process.pid}`;

needSystemd();
const docker = (...args) => spawnSync("docker", args, { encoding: "utf8", timeout: 20000 });
if (docker("image", "inspect", IMAGE).status !== 0) {
  console.log(`SKIP  no Docker here that this user may ask, or no image ${IMAGE}`);
  process.exit(0);
}

const { check, report } = checker();
const sb = await createSandbox("asm-docker");
const { env, tell } = standInAgents(sb.tmp);
const q = queueOf(sb);
const { job, run, show, isState } = q;

const inspect = (name, what) => docker("inspect", "--format", `{{${what}}}`, name).stdout.trim();
const there = (name) => inspect(name, ".State.Running") === "true";
const box = (name, ...more) => ["docker", "run", "--rm", "--network", "none", "--name", `${MINE}-${name}`, ...more];
const is = (name, state, ms) => until(async () => ((await q.named(name))?.state === state ? q.named(name) : null), ms);
const ended = (n, ms = 30000) => until(async () => ((await show(n)).ended_at ? show(n) : null), ms);
const session = async (agent, cwd) => {
  fs.mkdirSync(cwd, { recursive: true });
  return (await sb.api("/api/sessions", { method: "POST", body: JSON.stringify({ agent_plugin_id: agent, cwd }) })).session;
};
const who = async (name) => (await job(["who", inspect(`${MINE}-${name}`, ".State.Pid")]).done).out.trim();

/** What it holds is the job's, and it goes when the job is cancelled. */
async function counted() {
  const fill = "dd if=/dev/zero of=/dev/shm/x bs=1M count=200 2>/dev/null; trap exit TERM; while :; do sleep 1; done";
  run(["--name", "counted", "--ram", "600M"], box("counted", "--shm-size", "300m", IMAGE, "sh", "-c", fill));
  const { num } = await is("counted", "running");
  const held = await until(async () => ((await show(num)).held_ram > 190 << 20 ? show(num) : null));
  check("a container's memory is counted for the job", !!held && held.held_ram < 400 << 20, JSON.stringify([held?.held_ram, held?.peak_ram]));
  const text = (await job(["show", String(num)]).done).out;
  check("`show` names it", new RegExp(`in Docker: ${MINE}-counted \\(2\\d\\d(\\.\\d)? MB\\)`).test(text), text.match(/in Docker.*/)?.[0]);
  const whose = await who("counted");
  check("`who` finds the job behind a process in it", whose.includes(`is part of job ${num} counted`), whose);
  await job(["cancel", String(num)]).done;
  const j = await ended(num);
  check("a cancelled job takes it along", j?.state === "cancelled" && !there(`${MINE}-counted`), j?.state);
}

/** The `docker run` is killed, which leaves its container running. */
async function outlives() {
  const cmd = box("outlives", IMAGE, "sleep", "100").join(" ");
  const r = run(["--name", "outlives"], ["sh", "-c", `${cmd} & sleep 4; kill -9 $!; exit 3`]);
  await r.done;
  const { num } = await q.named("outlives");
  const asked = await until(async () => ((await show(num)).review ? show(num) : null), 20000);
  const text = asked?.review.text ?? "";
  check("one that outlives its command keeps the job, which is reviewed", asked?.state === "running" && text.includes(`in Docker: ${MINE}-outlives`), text);
  check("…and isn't stopped for it", there(`${MINE}-outlives`));
  await job(["cancel", String(num)]).done;
  const j = await ended(num);
  check("cancel stops it, also when it ignores the signal", j?.state === "failed" && !there(`${MINE}-outlives`), `${j?.state}: ${j?.reason}`);
}

/** Left in the background on purpose, with the job's label. */
async function background() {
  const cmd = ["docker", "run", "-d", "--rm", "--network", "none", "--name", `${MINE}-background`, "--label"].join(" ");
  const r = run(["--name", "background", "--detach"], ["sh", "-c", `${cmd} $ASM_JOB_LABEL ${IMAGE} sleep 12`]);
  const { num } = await is("background", "running");
  await until(async () => (await show(num)).main_exited_at);
  await sleep(6000);
  const j = await show(num);
  check("a labelled one in the background keeps a --detach job running", j.state === "running" && j.containers?.length === 1 && !j.review, JSON.stringify([j.state, j.containers, j.reason]));
  const over = await ended(num, 20000);
  check("…until it ends", over?.state === "done" && !there(`${MINE}-background`), over?.state);
  await r.done;
}

async function paused() {
  run(["--name", "paused"], box("paused", "--init", IMAGE, "sleep", "100"));
  const { num } = await is("paused", "running");
  await until(async () => (await show(num)).containers?.length);
  const state = (want) => until(() => inspect(`${MINE}-paused`, ".State.Paused") === want);
  const act = (what) => sb.api(`/api/jobs/${num}/${what}`, { method: "POST", body: "{}" });
  await act("pause");
  check("it is paused with its job", await state("true"));
  await act("resume");
  check("…and goes on with it", await state("false"));
  await act("pause");
  await state("true");
  await job(["cancel", String(num)]).done;
  const j = await ended(num);
  check("a paused job can be cancelled, its container with it", j?.state === "cancelled" && !there(`${MINE}-paused`), j?.state);
}

/** Without a name it is only likely the job's. */
async function nameless() {
  run(["--name", "nameless"], ["docker", "run", "--rm", "--init", "--network", "none", IMAGE, "sleep", String(100000 + process.pid)]);
  const { num } = await is("nameless", "running");
  const j = await until(async () => ((await show(num)).containers?.length ? show(num) : null));
  check("one without a name is counted too", j?.containers[0].held > 0 && j.containers[0].stopped_with_it === false, JSON.stringify(j?.containers));
  await job(["cancel", String(num)]).done;
  const over = await ended(num);
  const left = docker("ps", "-q", "--filter", `name=^${j?.containers[0].name}$`).stdout.trim();
  check("…and ends by the signal that `docker run` passes on", over?.state === "cancelled" && !left, `${over?.state} ${left}`);
}

/** Outside the queue: whose they are is all there is to say. */
async function strays() {
  const [a, b] = [await session("claude", join(sb.cwd, "a")), await session("shell", join(sb.cwd, "b"))];
  tell(a, box("asked", "--init", IMAGE, "sleep", "60").join(" "));
  docker("run", "-d", "--rm", "--init", "--network", "none", "--name", `${MINE}-folder`, "-v", `${sb.cwd}/b:/work`, IMAGE, "sleep", "60");
  docker("run", "-d", "--rm", "--init", "--network", "none", "--name", `${MINE}-nobody`, IMAGE, "sleep", "60");
  await until(() => there(`${MINE}-asked`));
  const [asked, folder, nobody] = await Promise.all([who("asked"), who("folder"), who("nobody")]);
  check("`who` names the session whose `docker run` started one", asked.includes(`${MINE}-asked, which claude (${a.id.slice(0, 8)}) started`), asked);
  check("…or the one whose folder is in it", folder.includes(`probably of shell (${b.id.slice(0, 8)})`), folder);
  check("…or that nobody is known", nobody.includes("owner unknown"), nobody);
}

const t0 = Date.now();
let ok = false;
try {
  await sb.startAppDaemon("daemon", {
    XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
    ASM_JOBS_DIR: join(sb.tmp, "jobs"),
    ASM_JOBS_RESERVE_RAM: "512M",
    FAKE_CLI: DAEMON_BIN,
    ...env,
  });
  await Promise.all([counted(), outlives(), background(), paused(), nameless(), strays()]);
} catch (e) {
  check("the test ran through", false, e.stack);
} finally {
  await q.clear();
  const mine = docker("ps", "-aq", "--filter", `name=^${MINE}-`).stdout.split("\n").filter(Boolean);
  if (mine.length) docker("rm", "-f", ...mine);
  ok = report(`containers of jobs, in ${Math.round((Date.now() - t0) / 1000)} s`);
  if (!ok) q.tail();
  sb.cleanup();
}
process.exit(ok ? 0 : 1);
