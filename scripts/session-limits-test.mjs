// End-to-end proof that what a session runs outside the job queue is held to a
// limit (docs/job-queue.md → Unqueued work, JOBS-3): sessions that already run
// are moved into cgroups of their own without being restarted, what is killed at
// a limit is the session's own, the agent is told why, and jobs aren't affected.
//
//   cargo build
//   node scripts/session-limits-test.mjs
//
// Needs Linux with a running user systemd manager that is protected as in
// docs/setup.md; it is skipped elsewhere. The limit is 400 MB here, and no
// process takes more than 1.5 GB. A minute and a half: nobody is told anything
// within 30 s of the user typing.

import fs from "node:fs";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { createSandbox, checker, sleep, DAEMON_BIN } from "./lib/testenv.mjs";
import { needSystemd, queueOf, standInAgents, until } from "./lib/jobs.mjs";

needSystemd();
const manager = spawnSync("systemctl", ["show", `user@${process.getuid()}.service`, "-p", "OOMScoreAdjust", "--value"], { encoding: "utf8" });
if (!(Number(manager.stdout) < 0)) {
  console.log("SKIP  the user's systemd manager isn't protected, so sessions are left where they are");
  process.exit(0);
}

const { check, report } = checker();
const sb = await createSandbox("asm-limits");
const { env, tell, typed, ran, agentFile } = standInAgents(sb.tmp);
const q = queueOf(sb);

// Takes memory step by step and holds it. It says its pid, and when it has all.
const HOLD = join(sb.tmp, "hold.py");
fs.writeFileSync(
  HOLD,
  `import os, sys, time
mb, file, seconds = int(sys.argv[1]), sys.argv[2], float(sys.argv[3])
open(file, 'w').write(str(os.getpid()))
kept = []
for _ in range(min(mb, 1500) // 20): kept.append(b'x' * (20 << 20))
open(file + '.full', 'w').close()
time.sleep(seconds)
`,
);
let holds = 0;
function hold(mb, seconds) {
  const file = join(sb.tmp, `held-${holds++}`);
  return {
    cmd: `python3 ${HOLD} ${mb} ${file} ${seconds}`,
    pid: () => until(() => (fs.existsSync(file) ? Number(fs.readFileSync(file, "utf8")) || null : null)),
    full: () => fs.existsSync(`${file}.full`),
  };
}

const session = async (agent, extra = {}) =>
  (await sb.api("/api/sessions", { method: "POST", body: JSON.stringify({ agent_plugin_id: agent, cwd: sb.cwd, ...extra }) })).session;
const status = async (s) => (await sb.api(`/api/sessions/${s.id}`)).session.status;
const cgroupOf = (pid) => {
  try {
    return fs.readFileSync(`/proc/${pid}/cgroup`, "utf8").trim().slice(3);
  } catch {
    return "";
  }
};
const runs = (pid) => fs.existsSync(`/proc/${pid}`);
const inOwn = (pid, s) => cgroupOf(pid).endsWith(`/asm-session-${s.id}.scope`);
const max = (cgroup) => fs.readFileSync(`/sys/fs/cgroup${cgroup}/memory.max`, "utf8").trim();
const log = (name) => fs.readFileSync(sb.logPath(name), "utf8").replace(/\x1b\[[0-9;]*m/g, "");
const told = (s) => typed(s).filter((l) => l.includes("The kernel killed"));

async function typeInto(s, text) {
  const c = sb.ws(s.id);
  await new Promise((r) => (c.ws.onopen = r));
  c.ws.send(JSON.stringify({ t: "i", d: `${text}\r` }));
  await sleep(300);
  c.ws.close();
}

let running;
async function daemon(name, limits) {
  if (running) {
    sb.stop(running);
    await sb.waitExit(running, 5000);
  }
  running = name;
  await sb.startAppDaemon(name, {
    ASM_BACKEND: "sidecar",
    ASM_ASMUX_AUTOSPAWN: "0",
    XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
    ASM_JOBS_DIR: join(sb.tmp, "jobs"),
    ASM_JOBS_RESERVE_RAM: "512M",
    ASM_JOBS_UNQUEUED_RAM: "0",
    ...limits,
    ...env,
  });
}

async function main() {
  // It is what starts the agents.
  await sb.startAsmux(env);
  await daemon("before", { ASM_JOBS_SESSION_RAM: "0", ASM_JOBS_ALL_SESSIONS_RAM: "0" });
  const [agent, shell] = await Promise.all([
    session("claude"),
    session("custom_command", { command: "/bin/bash", args: ["-c", `echo $$ > ${sb.tmp}/shell; sleep 600`], approve_custom: true }),
  ]);
  const [child, detached] = [hold(60, 300), hold(60, 300)];
  await until(() => agentFile(agent, "note"));
  tell(agent, child.cmd, `(setsid ${detached.cmd} >/dev/null 2>&1 &)`);
  const [childPid, detachedPid] = await Promise.all([child.pid(), detached.pid()]);
  const shellPid = Number(await until(() => fs.existsSync(`${sb.tmp}/shell`) && fs.readFileSync(`${sb.tmp}/shell`, "utf8").trim()));
  const agentPid = spawnSync("pgrep", ["-f", `${sb.tmp}/bin/claude`], { encoding: "utf8" }).stdout.split("\n").map(Number)[0];
  await sleep(6000);
  const old = cgroupOf(childPid);
  check("with both limits off, nothing is moved", !!old && old === cgroupOf(process.pid) && cgroupOf(shellPid) === old, old);

  // The upgrade: sessions that run get their limit without being restarted.
  await daemon("limited", { ASM_JOBS_SESSION_RAM: "400M" });
  await until(() => [childPid, detachedPid].every((p) => inOwn(p, agent)) && inOwn(shellPid, shell), 20000);
  check("a running session is moved with what it runs", inOwn(childPid, agent), cgroupOf(childPid));
  check("…and with what detached from it", inOwn(detachedPid, agent), cgroupOf(detachedPid));
  check("…a shell too, into another", inOwn(shellPid, shell), cgroupOf(shellPid));
  check("…all without ending", runs(childPid) && runs(detachedPid) && runs(shellPid) && (await status(agent)) === "running");
  const own = cgroupOf(childPid);
  check("each has the limit", max(own) === String(400 << 20) && max(cgroupOf(shellPid)) === String(400 << 20), max(own));
  const slice = own.slice(0, own.lastIndexOf("/"));
  const all = await until(() => max(slice) !== "max" && Number(max(slice)), 8000);
  check("there is one over all of them", all > 1 << 30, all);

  const [late, neighbour, job] = [hold(20, 200), hold(300, 60), hold(600, 40)];
  const fresh = await session("claude");
  tell(agent, `(setsid ${late.cmd} >/dev/null 2>&1 &)`, `'${DAEMON_BIN}' job run --ram 700M --name big -- ${job.cmd}`);
  const [latePid, jobPid] = await Promise.all([late.pid(), job.pid()]);
  check("what it starts later is born there", inOwn(latePid, agent), cgroupOf(latePid));
  const who = await q.job(["who", String(latePid)]).done;
  check("`job who` is sure of it, though it detached", who.out.includes(agent.id.slice(0, 8)) && !/probably/.test(who.out), who.out);
  await until(() => job.full());
  check("a job of the session holds more than the session may", job.full() && runs(jobPid) && cgroupOf(jobPid).includes("/asm-job-"), cgroupOf(jobPid));
  await until(() => agentFile(fresh, "note"));
  tell(fresh, neighbour.cmd);
  const neighbourPid = await neighbour.pid();
  check("a new session gets its own as well", !!(await until(() => inOwn(neighbourPid, fresh), 12000)), cgroupOf(neighbourPid));

  // Over the limit. An agent shows how a command ended, like this one.
  const over = (s, h) => tell(s, `${h.cmd}; echo it ended > /dev/tty`);
  const hog = hold(600, 60);
  over(agent, hog);
  const hogPid = await hog.pid();
  check("heavy work outside the queue is killed at the limit", !!(await until(() => !runs(hogPid), 15000)) && !hog.full());
  check("…and nothing else is", [childPid, detachedPid, latePid, shellPid, jobPid, neighbourPid].every(runs));
  const text = await until(() => told(agent)[0], 20000);
  check("the agent is told why, and what to do", /limit of 400 MB of RAM/.test(text) && text.includes(`${DAEMON_BIN} job run --ram <peak>`), text);
  check("…nobody else is, and the log has it", told(fresh).length === 0 && log("limited").includes("it reached its limit"));

  // It does it again by itself, and the other one after the user was there.
  const [again, first] = [hold(600, 60), hold(600, 60)];
  over(agent, again);
  over(fresh, first);
  const againPid = await again.pid();
  await until(() => told(fresh)[0], 20000);
  await typeInto(fresh, "go on");
  over(fresh, hold(600, 60));
  check("another mistake after the user was there is news", !!(await until(() => told(fresh)[1], 50000)), typed(fresh).join("\n"));
  check("…and without them it isn't", !runs(againPid) && !again.full() && told(agent).length === 1, told(agent).length);

  // Halfway to the limit, by work started long after the agent.
  // What was moved doesn't count, and the rest is 20 MB.
  const work = hold(250, 60);
  over(agent, work);
  const workPid = await work.pid();
  const adj = (pid) => Number(fs.readFileSync(`/proc/${pid}/oom_score_adj`, "utf8"));
  check("near its limit, a session's work is marked to go before the agent", !!(await until(() => adj(workPid) === 500, 12000)) && adj(agentPid) === 0 && adj(shellPid) === 0, `${adj(workPid)} ${adj(agentPid)}`);
  tell(agent, `sh -c 'echo 500 > /proc/self/oom_score_adj; "${DAEMON_BIN}" job run --ram 60M --name plain -- cat /proc/self/oom_score_adj'`);
  check("…which a job doesn't take along", (await ran(agent, "--name plain"))?.out.trim() === "0", JSON.stringify(await ran(agent, "--name plain")));

  // Nothing to spare beyond what all sessions may always hold.
  await daemon("together", { ASM_JOBS_SESSION_RAM: "0", ASM_JOBS_ALL_SESSIONS_RAM: "500M", ASM_JOBS_FLOOR: "500G" });
  const small = await until(() => max(own) === "max" && Number(max(slice)) < 1.6 * 2 ** 30 && Number(max(slice)), 20000);
  check("(the limit is now over all of them)", !!small, `${max(own)} ${max(slice)}`);
  const last = hold(1500, 60);
  over(fresh, last);
  const lastPid = await last.pid();
  check("work past what all may hold together is killed", !!(await until(() => !runs(lastPid), 20000)) && !last.full());
  check("…nothing else is", [childPid, detachedPid, latePid, shellPid].every(runs));
  const why = await until(() => told(fresh)[2], 20000);
  check("…and its agent is told which limit it was", /all sessions run outside the job queue had together reached/.test(why), why);
  return report("limits for work outside the queue");
}

main()
  .catch((e) => {
    console.error(e);
    return false;
  })
  .then(async (pass) => {
    if (!pass && running) console.log(log(running).split("\n").slice(-25).join("\n"));
    await q.clear();
    // What detached outlives its session.
    for (const f of fs.readdirSync(sb.tmp, { withFileTypes: true }).filter((f) => /^held-\d+$/.test(f.name))) {
      const pid = Number(fs.readFileSync(join(sb.tmp, f.name), "utf8"));
      try {
        if (fs.readFileSync(`/proc/${pid}/cmdline`, "utf8").includes(HOLD)) process.kill(pid, "SIGKILL");
      } catch {}
    }
    sb.cleanup();
    process.exit(pass ? 0 : 1);
  });
