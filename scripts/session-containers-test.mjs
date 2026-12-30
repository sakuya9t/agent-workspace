// End-to-end proof that the Docker containers a session starts outside the job
// queue are held to a limit and counted when its agent is told of heavy work
// (docs/job-queue.md → Unqueued work, JOBS-3), and that nobody else's are.
//
//   cargo build -p asm-daemon
//   node scripts/session-containers-test.mjs
//
// Needs Linux with a running user systemd manager that is protected as in
// docs/setup.md, and Docker with the image below already there; it is skipped
// elsewhere. The limit is 1 GB here and nothing takes more than 1.6 GB for a
// moment. Its containers are named after this process, and only those are ever
// removed.

import fs from "node:fs";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { createSandbox, checker, sleep, DAEMON_BIN } from "./lib/testenv.mjs";
import { needSystemd, queueOf, standInAgents, until } from "./lib/jobs.mjs";

const IMAGE = "alpine:latest";
const MINE = `asm-ct-${process.pid}`;
const GB = 2 ** 30;

needSystemd();
const manager = spawnSync("systemctl", ["show", `user@${process.getuid()}.service`, "-p", "OOMScoreAdjust", "--value"], { encoding: "utf8" });
if (!(Number(manager.stdout) < 0)) {
  console.log("SKIP  the user's systemd manager isn't protected, so sessions have no limits");
  process.exit(0);
}
const docker = (...args) => spawnSync("docker", args, { encoding: "utf8", timeout: 20000 });
if (docker("image", "inspect", IMAGE).status !== 0) {
  console.log(`SKIP  no Docker here that this user may ask, or no image ${IMAGE}`);
  process.exit(0);
}

const { check, report } = checker();
const sb = await createSandbox("asm-containers");
const { env, tell, typed, agentFile } = standInAgents(sb.tmp);
const q = queueOf(sb);

const box = (name, ...more) => `docker run --rm --init --network none --name ${MINE}-${name} ${more.join(" ")}`;
/** What Docker has as its limit, in bytes: 0 is none. */
const limit = (name) => Number(docker("inspect", "--format", "{{.HostConfig.Memory}}", `${MINE}-${name}`).stdout.trim() || NaN);
const there = (name) => docker("inspect", "--format", "{{.State.Running}}", `${MINE}-${name}`).stdout.trim() === "true";
const log = () => fs.readFileSync(sb.logPath("daemon"), "utf8").replace(/\x1b\[[0-9;]*m/g, "");
const killed = (s) => typed(s).filter((l) => l.includes("The kernel killed"));
const heavy = (s) => typed(s).filter((l) => l.includes("outside the job queue:") || l.includes("RAM outside the job queue"));
// A string that doubles until it can't.
const GROW = `awk "BEGIN { s = \\"x\\"; while (length(s) < 1000000000) s = s s }"`;

/** An agent whose session has its cgroup. */
async function agent() {
  const { session } = await sb.api("/api/sessions", { method: "POST", body: JSON.stringify({ agent_plugin_id: "claude", cwd: sb.cwd }) });
  await until(() => agentFile(session, "note"));
  const file = join(sb.tmp, `placed-${session.id}`);
  const placed = await until(async () => {
    tell(session, `grep -q asm-session-${session.id} /proc/self/cgroup && touch ${file}`);
    await sleep(500);
    return fs.existsSync(file);
  });
  check("(a session has its cgroup)", !!placed);
  return session;
}

/** Heavy, and within the limit: the agent is told of it. */
async function counted() {
  const s = await agent();
  tell(s, box("big", "--shm-size 600m", IMAGE, `sh -c 'dd if=/dev/zero of=/dev/shm/x bs=1M count=400 2>/dev/null; sleep 100'`));
  const max = await until(() => limit("big"), 8000);
  check("a container that a session starts gets the session's limit", max === GB, max);
  const text = await until(() => heavy(s)[0], 25000);
  check("its agent is told of what it holds", /hold 4\d\d(\.\d)? MB of RAM/.test(text ?? "") && text.includes(`container ${MINE}-big (pid `), text ?? typed(s).join("\n"));
  check("…and to have such work queue by itself", (text ?? "").includes(`put \`${DAEMON_BIN} job run\` into the script`), text);
  check("…and nothing was stopped for it", there("big") && killed(s).length === 0);
}

/** Two of one session. */
async function shared() {
  const s = await agent();
  tell(s, box("one", IMAGE, "sleep 100"));
  await until(() => limit("one") === GB, 8000);
  tell(s, box("two", IMAGE, "sleep 100"), box("small", "--memory 100m", IMAGE, "sleep 100"));
  const third = (n) => n > 0.3 * GB && n < 0.6 * GB;
  await until(() => third(limit("one")) && third(limit("two")), 10000);
  const has = ["one", "two", "small"].map(limit);
  check("those of one session share it", third(has[0]) && third(has[1]), has.join());
  check("…and one keeps a smaller limit of its own", has[2] === 100 << 20, has[2]);
}

/** Over the limit. `ends`: the container ends with what is killed in it. */
async function over(name, ends) {
  const s = await agent();
  tell(s, box(name, IMAGE, `sh -c 'sleep 5; ${GROW}; ${ends ? "exit 1" : "sleep 100"}'`));
  await until(() => limit(name) === GB, 5000);
  const text = await until(() => killed(s)[0], 30000);
  check(`its agent is told what was killed in a container that ${ends ? "ended" : "goes on"}`, /in a Docker container that this session started/.test(text ?? "") && text.includes("may hold 1 GB of RAM together"), text ?? log().split("\n").slice(-6).join("\n"));
  check("(so it is)", there(name) === !ends);
}

/** A job's, and one from outside every session. */
async function others() {
  const s = await agent();
  tell(s, `'${DAEMON_BIN}' job run --ram 600M --name boxed -- ${box("job", "--shm-size 600m", IMAGE, `sh -c 'dd if=/dev/zero of=/dev/shm/x bs=1M count=400 2>/dev/null; sleep 100'`)}`);
  docker("run", "-d", "--rm", "--init", "--network", "none", "--name", `${MINE}-nobody`, IMAGE, "sleep", "100");
  await until(() => there("job"));
  // A look for heavy work every 10 s.
  await sleep(22000);
  check("a job's container isn't touched", limit("job") === 0 && there("job"), limit("job"));
  check("…or counted", heavy(s).length === 0, heavy(s)[0]);
  check("neither is one that no session started", limit("nobody") === 0 && there("nobody") && !log().includes(`${MINE}-nobody`), limit("nobody"));
}

const t0 = Date.now();
let ok = false;
try {
  await sb.startDaemon("daemon", {
    XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
    ASM_JOBS_DIR: join(sb.tmp, "jobs"),
    ASM_JOBS_RESERVE_RAM: "512M",
    ASM_JOBS_UNQUEUED_RAM: "300M",
    ASM_JOBS_SESSION_RAM: "1G",
    ...env,
  });
  await Promise.all([counted(), shared(), over("goes-on", false), over("ends", true), others()]);
} catch (e) {
  check("the test ran through", false, e.stack);
} finally {
  await q.clear();
  const mine = docker("ps", "-aq", "--filter", `name=^${MINE}-`).stdout.split("\n").filter(Boolean);
  if (mine.length) docker("rm", "-f", ...mine);
  ok = report(`containers outside the queue, in ${Math.round((Date.now() - t0) / 1000)} s`);
  if (!ok) q.tail();
  sb.cleanup();
}
process.exit(ok ? 0 : 1);
