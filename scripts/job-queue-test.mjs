// End-to-end proof of the job queue (docs/job-queue.md, JOBS-1): jobs run in
// real systemd scopes, started by the real `asm-daemon job run`, and a sandboxed
// daemon keeps a queue of its own (ASM_JOBS_DIR), apart from the host's.
//
//   cargo build -p asm-daemon
//   node scripts/job-queue-test.mjs
//
// Needs Linux with a running user systemd manager; it is skipped elsewhere.
// Scenarios that don't depend on each other run at once. The largest job may
// use 612 MB of RAM. What makes a job wait here is CPUs, of which this queue
// hands out 8, because the host's free memory isn't the test's to decide.
//
// A second daemon, on a data directory of its own like a dev stack's, passes
// its sessions' jobs on to the first.

import fs from "node:fs";
import os from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { DatabaseSync } from "node:sqlite";
import { createSandbox, checker, sleep, DAEMON_BIN } from "./lib/testenv.mjs";
import { needSystemd, queueOf, standInAgents, until } from "./lib/jobs.mjs";

needSystemd();

const { check, report } = checker();
const sb = await createSandbox("asm-jobs");
const dev = await createSandbox("asm-jobs-dev");
const agents = standInAgents(sb.tmp);
const { agentFile, tell, ran, typed } = agents;

const DAEMON_ENV = {
  // The user's real manager runs the scopes. Everything else of the daemon's
  // is named explicitly by the sandbox.
  XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
  ASM_JOBS_DIR: join(sb.tmp, "jobs"),
  ASM_JOBS_RESERVE_RAM: "512M",
  ASM_JOBS_RESERVE_CPUS: String(Math.max(0, os.cpus().length - 8)),
  ASM_JOBS_TTL_MIN: "1s",
  ASM_JOBS_STOP_GRACE: "3s",
  // Jobs wait for CPUs here, small as they are. Those that wouldn't: job-small-test.mjs.
  ASM_JOBS_SMALL_RAM: "0",
  ...agents.env,
};

const { job, run, num, show, jobs, named, isState, scopes, clear, tail } = queueOf(sb);

// ── a job is the command, in a cgroup of its own ─────────────────────────────

async function transparent() {
  const r = await run(["--name", "plain"], ["bash", "-c", 'cat; pwd; echo "$MARK"; cat /proc/self/cgroup; echo oops >&2; exit 7'], {
    input: "from stdin\n",
    env: { MARK: "from env" },
  }).done;
  const [stdin, cwd, mark, cgroup] = r.out.split("\n");
  check("the command's exit code comes through", r.code === 7, String(r.code));
  check("…its stdin, directory and environment too", stdin === "from stdin" && cwd === sb.cwd && mark === "from env", r.out);
  check("…and its stderr, with the queue's own lines marked", r.err.includes("oops\n") && /^job \d+: failed after /m.test(r.err), r.err);
  check("it ran in a scope of its own", /asm-jobs\.slice\/asm-job-[^/]+\.scope$/.test(cgroup), cgroup);
  const j = await show(num(r));
  check("the queue knows how it ended", j.state === "failed" && j.reason.includes("7"), j.reason);

  // Stopped by its owner, not by `job cancel`.
  const say = (more) => ["bash", "-c", `echo $$; ${more}`];
  const told = run(["--name", "told"], say("exec sleep 300"));
  const direct = run(["--name", "direct"], say("exec sleep 300"));
  const caught = run(["--name", "caught"], say("trap 'kill $!; exit 3' TERM; sleep 300 & wait"));
  const shot = run(["--name", "shot"], say("exec sleep 300"));
  const pid = async (x) => Number(await until(() => x.out.trim()));
  await Promise.all([told, direct, caught, shot].map(pid));
  await sleep(300); // for the trap
  told.child.kill("SIGTERM");
  caught.child.kill("SIGTERM");
  process.kill(await pid(direct), "SIGTERM");
  process.kill(await pid(shot), "SIGKILL");
  const codes = (await Promise.all([told, direct, caught, shot].map((x) => x.done))).map((x) => x.code);
  check("a signal still gives the command's own exit code", codes.join() === "143,143,3,137", codes.join());
  const ends = await Promise.all([told, direct, caught, shot].map((x) => show(num(x))));
  check("a job told to stop by a signal is cancelled", ends.slice(0, 3).every((e) => e.state === "cancelled" && e.reason.includes("told to stop by SIGTERM")), JSON.stringify(ends.map((e) => [e.state, e.reason])));
  check("…its last line says so", told.err.includes("cancelled after") && caught.err.includes("exited with 3"), told.err + caught.err);
  check("one that was killed outright has failed", ends[3].state === "failed" && ends[3].reason.includes("signal 9"), ends[3].reason);

  const max = await run([], ["bash", "-c", "cat /sys/fs/cgroup$(sed -n s/^0:://p /proc/self/cgroup)/memory.max; test -z $ASM_JOB_GRANT"]).done;
  check("it has a hard ceiling: 100M and the margin", Number(max.out) === 612 * 2 ** 20 && max.code === 0, max.out.trim());
}

async function missing() {
  const r = await run([], ["no-such-command-here"]).done;
  check("a command that doesn't exist is 127", r.code === 127, r.err);
  check("…and nobody is told that less memory is enough", !/enough/.test(r.err), r.err.trim().split("\n").pop());
}

async function busy() {
  const spin = "import time\nt=time.time()\nwhile time.time()-t<9: pass";
  const r = await run(["--name", "busy"], ["bash", "-c", `for i in 1 2 3; do python3 -c '${spin}' & done; wait`]).done;
  const j = await show(num(r));
  check("a job is told how many CPUs it used", j.cpus_used > 1.5 && j.cpus_used <= 3.1, String(j.cpus_used));
  check("…and what to ask for", /declared 1 CPU, used [\d.]+ on average\. Use `--cpus [23]` next time/.test(r.err), r.err.trim().split("\n").pop());
}

async function logged() {
  const secret = "hunter2-in-a-command";
  const r = await run(["--name", "logged"], ["bash", "-c", `: ${secret}; exit 4`]).done;
  const log = fs.readFileSync(sb.logPath("daemon"), "utf8").replace(/\x1b\[[0-9;]*m/g, "");
  const lines = log.split("\n").filter((l) => l.includes(`job ${num(r)} (logged) of user`));
  check(
    "the daemon's log has the job queued, started and ended",
    ["queued: 100 MB of RAM, 1 CPU", "started after waiting", "ended: failed after"].every((s) => lines.some((l) => l.includes(s))),
    lines.map((l) => l.split("job ").pop()).join(" | "),
  );
  check("…and not its command", !log.includes(secret));
}

async function outgrown() {
  // A job that only grows is given more or paused (job-overrun-test.mjs). The
  // kernel still kills one that gets past its ceiling, so that is brought down.
  const r = run(["--name", "big"], ["python3", "-c", "b=bytearray(80<<20)\nimport time; time.sleep(60)"]);
  const held = await until(async () => {
    const j = await named("big");
    return j?.held_ram > 80 * 2 ** 20 ? j : null;
  });
  const cgroup = fs.readFileSync(`/proc/${held.pids[0]}/cgroup`, "utf8").trim().slice(3);
  // Without swap, or it is swapped out instead where there is some to spare. And
  // not written from here: the kernel gives up on the kill when a signal reaches
  // the writer, and each `job run` that ends sends this process one.
  const at = `/sys/fs/cgroup${cgroup}`;
  spawnSync("sh", ["-c", `echo 0 > ${at}/memory.swap.max; echo ${20 * 2 ** 20} > ${at}/memory.max`]);
  await r.done;
  const j = await show(num(r));
  check("a job past its ceiling is killed, alone", r.code === 137 && j.state === "killed", `${r.code} ${j.state}`);
  const brief = await run(["--name", "brief"], ["python3", "-c", "b=bytearray(80<<20)"]).done;
  check("a job too short to measure isn't told a peak", brief.code === 0 && !/peaked|enough/.test(brief.err), brief.err.trim().split("\n").pop());
  // It grows faster than it is measured, and still isn't told too little.
  const mb = (re) => { const m = re.exec(r.err); return m ? Number(m[1]) * (m[2] === "GB" ? 1024 : 1) : NaN; };
  const [reached, ask] = [mb(/ceiling of ([\d.]+) (MB|GB)/), mb(/at least ([\d.]+) (MB|GB)/)];
  check("…and told to ask for more than that", ask > reached, r.err.trim().split("\n").pop());
}

async function refused() {
  const [never, unsaid] = await Promise.all([
    job(["run", "--ram", "9000G", "--", "true"]).done,
    job(["run", "--", "true"]).done,
  ]);
  check("what can't ever fit is refused at once (76)", never.code === 76 && /never run here/.test(never.err), never.err.trim());
  check("a job must say its peak (2)", unsaid.code === 2 && /--ram/.test(unsaid.err), unsaid.err.trim());
}

/** Before anything else runs: the other parts can have every CPU for a moment. */
async function fits() {
  const r = await job(["fit", "--ram", "100M"]).done;
  check("`fit` answers without running anything", r.code === 0 && /start now/.test(r.out) && (await jobs()).length === 0, r.out.trim());
}

async function nested() {
  const inner = (ram) => `'${DAEMON_BIN}' job run --ram ${ram} -- echo inside`;
  const [ok, over] = await Promise.all([
    run(["--name", "outer"], ["bash", "-c", inner("50M")]).done,
    run(["--name", "outer2"], ["bash", "-c", inner("200M")]).done,
  ]);
  check("a job inside a job uses its reservation", ok.code === 0 && ok.out === "inside\n", ok.err);
  check("…or is refused, and never waits for its own parent", over.code === 76 && /outer/.test(over.err), over.err);
}

async function leftovers() {
  const r = await run(["--name", "leaves"], ["bash", "-c", "sleep 300 >/dev/null 2>&1 & echo $!; exit 3"]).done;
  const n = num(r);
  const pid = Number(r.out);
  check("a command that leaves a process returns its code promptly", r.code === 3, String(r.code));
  check("…and says that the reservation stays", /still|left/.test(r.err) && r.err.includes(`job cancel ${n}`), r.err.trim());
  const who = await job(["who", String(pid)]).done;
  check("`who` finds the job behind the process", who.out.includes(`job ${n} leaves`), who.out.trim());
  await job(["cancel", String(n)]).done;
  const ended = await until(async () => ((await show(n)).state !== "running" ? show(n) : null));
  check("cancel clears it, and the reservation is free", !!ended && !fs.existsSync(`/proc/${pid}`), ended?.state);
}

/** `job run` is killed at every moment of its start: nothing may stay behind. */
async function interrupted() {
  const rs = await Promise.all(
    Array.from({ length: 24 }, async (_, i) => {
      await sleep(i * 40);
      const r = run(["--name", `int-${i}`, "--cpus", "1"], ["sleep", "300"]);
      await until(() => jobs().then((l) => l.some((j) => j.name === `int-${i}` && j.state !== "queued")), 20000);
      await sleep(i * 5);
      r.child.kill("SIGTERM");
      return r.done;
    }),
  );
  check("a `job run` killed while its job starts ends with it", rs.every((r) => r.code !== 0), rs.map((r) => r.code).join(" "));
  check("…and leaves no job", !!(await until(async () => !(await jobs()).some((j) => j.name?.startsWith("int-")))));
}

// ── waiting ──────────────────────────────────────────────────────────────────

async function waiting() {
  const holder = run(["--name", "holder", "--cpus", "6"], ["sleep", "300"]);
  const h = await isState("holder", "running");
  check("a job that fits starts", !!h);
  const next = run(["--name", "next", "--cpus", "5"], ["echo", "my turn"]);
  check("one that doesn't fit waits", !!(await isState("next", "queued")));
  check("…and is told for what", !!(await until(() => new RegExp(`running: job .*\\b${h.num}\\b`).test(next.err))), next.err.trim());

  const killed = run(["--name", "killed", "--cpus", "5"], ["echo", "never"]);
  await isState("killed", "queued");
  const late = run(["--max-wait", "1s", "--cpus", "5"], ["echo", "never"]);
  killed.child.kill("SIGTERM");
  await Promise.all([killed.done, late.done]);
  check("--max-wait gives up with 75", late.code === 75 && late.out === "", `${late.code} ${late.err.trim()}`);
  check("a `job run` that is killed takes its job out of the line", killed.code === 143 && (await show(num(killed))).state === "cancelled", String(killed.code));

  // With nothing else going on, the daemon holds what they ask it for 20 s.
  const [quiet, brief] = [run(["--name", "quiet", "--cpus", "5"], ["echo", "never"]), run(["--name", "brief", "--max-wait", "3s", "--cpus", "5"], ["echo", "never"])];
  const from = Date.now();
  await isState("quiet", "queued");
  await brief.done;
  check("--max-wait is kept to the second", brief.code === 75 && Date.now() - from < 5000, `${brief.code} after ${Date.now() - from} ms`);
  await sleep(1500);
  const told = Date.now();
  quiet.child.kill("SIGTERM");
  await quiet.done;
  const left = Date.now() - told;
  check("a waiting `job run` that is killed leaves the line at once", quiet.code === 143 && left < 2000 && (await show(num(quiet))).state === "cancelled", `${quiet.code} after ${left} ms`);

  check("nothing jumped the line", (await named("next"))?.state === "queued" && next.out === "");
  const t0 = Date.now();
  const cancelled = await job(["cancel", String(h.num)]).done;
  await Promise.all([holder.done, next.done]);
  check("cancelling the holder ends it", cancelled.code === 0 && holder.code === 143, `${holder.code}`);
  check("…and the next one starts by itself", next.code === 0 && next.out === "my turn\n", `${Date.now() - t0} ms`);
}

/** The user arranges the line. After `waiting`, which needs the same CPUs. */
async function arranged() {
  const holder = run(["--name", "holder2", "--cpus", "7"], ["sleep", "300"]);
  const h = await isState("holder2", "running");
  const order = [];
  const queue = (name) => {
    const r = run(["--name", name, "--cpus", "5"], ["echo", name]);
    r.done.then(() => order.push(name));
    return r;
  };
  const rs = {};
  const line = async () => (await jobs()).filter((j) => j.state === "queued" && j.name in rs).map((j) => j.name).join(" ");
  for (const name of ["one", "two", "three", "four"]) {
    rs[name] = queue(name);
    await isState(name, "queued");
  }
  const n = Object.fromEntries(Object.entries(rs).map(([k, r]) => [k, String(num(r))]));
  for (const k of Object.keys(rs)) n[k] = String((await named(k)).num);
  await job(["move", n.three, "1"]).done;
  await job(["hold", n.one]).done;
  await job(["priority", n.two, "-1"]).done;
  await sleep(300);
  check("the user sets the order", (await line()) === "three one four two", await line());
  const now = await job(["start", n.four]).done;
  await rs.four.done;
  check("`start` runs one out of turn, into the reserve", /what is kept back/.test(now.out) && rs.four.out === "four\n", now.out.trim() + now.err.trim());
  await job(["cancel", String(h.num)]).done;
  await Promise.all([holder.done, rs.three.done, rs.two.done]);
  check("…the rest go in that order, except the one held back", order.join(" ") === "four three two" && (await line()) === "one", order.join(" "));
  await job(["release", n.one]).done;
  await rs.one.done;
  check("…which goes when it is released", rs.one.code === 0);
  check("its own output says what the user did", /the user moved this job to place 1/.test(rs.three.err) && /the user holds/.test(rs.one.err), rs.three.err.trim());
}

// ── an agent: the review when a TTL runs out ─────────────────────────────────

// No workspace: the queue is for every session.
const startAgent = async (on) => {
  const body = JSON.stringify({ agent_plugin_id: "claude", cwd: on.cwd });
  const { session } = await on.api("/api/sessions", { method: "POST", body });
  await until(() => agentFile(session, "note"));
  return session;
};

async function reviewed() {
  const [a, b] = await Promise.all([startAgent(sb), startAgent(sb)]);
  const note = agentFile(a, "note");
  check("an agent is told of the queue, with the command", note.includes("Job queue:") && note.includes(`${DAEMON_BIN} job run --ram`));

  tell(a, `'${DAEMON_BIN}' job run --ram 100M --name forgotten --ttl 2s -- sleep 300`);
  const j = await isState("forgotten", "running");
  check("a session's job carries its name", j?.owner === `claude (${a.id.slice(0, 8)})`, j?.owner);
  tell(b, `'${DAEMON_BIN}' job cancel ${j.num}`, `'${DAEMON_BIN}' job list --mine`, `'${DAEMON_BIN}' job hold ${j.num}`);
  const denied = await ran(b, "job cancel");
  check("another session can't cancel it", denied?.code !== 0 && /another session/.test(denied?.err ?? ""), denied?.err.trim());
  check("…nor arrange the queue", /only the user/.test((await ran(b, "job hold"))?.err ?? ""));
  check("…nor sees it as its own", (await ran(b, "--mine"))?.out.includes("You have no jobs."));

  const asked = await until(() => agentFile(a, "lines"), 40000);
  check("when the TTL runs out its owner is asked", !!asked && asked.includes("ASM job queue:") && asked.includes(`job keep ${j.num}`), asked?.trim());
  const own = await ran(a, "job run");
  check("…and its answer releases the job", own?.code === 143 && (await show(j.num)).state === "cancelled", own?.err.trim().split("\n").pop());
  check("asked once, and nobody else was", typed(a).length === 1 && typed(b).length === 0);

  tell(a, "setsid sh -c 'sleep 299 >/dev/null 2>&1 & echo $!'");
  const orphan = Number((await ran(a, "sleep 299"))?.out);
  const whose = async () => (await job(["who", String(orphan)]).done).out;
  check("a process that left its session is still traced to it", (await until(async () => /was (probably )?started by/.test(await whose()))) && (await whose()).includes(`claude (${a.id.slice(0, 8)})`), await whose());
  process.kill(orphan);
}

// ── a second daemon passes its sessions' jobs on ─────────────────────────────

async function forwarded() {
  // Its owner file would be under its own XDG_RUNTIME_DIR, where nobody keeps
  // a queue until the first daemon's file is linked there.
  const { XDG_RUNTIME_DIR, ASM_JOBS_DIR, ...env } = DAEMON_ENV;
  await dev.startDaemon("dev", env);
  const c = await startAgent(dev);
  const off = await job(["list"], { base: dev.base }).done;
  check("without a queue on the host, the CLI says so (69)", off.code === 69 && /no ASM daemon keeps/.test(off.err), off.err.trim());
  check("…and no agent is told of one", !agentFile(c, "note").includes("Job queue:"));

  fs.mkdirSync(join(dev.tmp, "xdg", "asm"), { recursive: true });
  fs.symlinkSync(join(ASM_JOBS_DIR, "jobs.owner"), join(dev.tmp, "xdg", "asm", "jobs.owner"));
  const told = await until(() => typed(c)[0], 40000);
  check("when a queue appears, a running agent is told of it", told?.startsWith("[ASM] New on this machine") && told.includes("job run --ram"), told?.slice(0, 90));

  tell(c, `XDG_RUNTIME_DIR='${XDG_RUNTIME_DIR}' '${DAEMON_BIN}' job run --ram 100M --name far --ttl 2s -- sleep 300`);
  const j = await isState("far", "running");
  check("its job is in the host's one queue", j?.owner === `claude (${c.id.slice(0, 8)})`, j?.owner);
  const mine = await job(["who", String(process.pid)], { base: dev.base }).done;
  check("`who` answers through it too", mine.code === 0, mine.out.trim());
  const asked = await until(() => typed(c)[1], 40000);
  check("its own daemon asks it for the review", !!asked && asked.includes(`job keep ${j.num}`), asked?.slice(0, 90));
  const own = await ran(c, "job run");
  check("…and its answer reaches the queue", own?.code === 143 && (await show(j.num)).state === "cancelled", own?.err.trim().split("\n").pop());
  await sleep(6000);
  check("told once and asked once", typed(c).length === 2, String(typed(c).length));
}

// ── an agent that was told the rules as they were ────────────────────────────

async function upgraded() {
  const [used, idle] = await Promise.all([startAgent(sb), startAgent(sb)]);
  const db = new DatabaseSync(join(sb.dataDir, "asm.sqlite3"), { timeout: 5000 });
  const noted = (s) => db.prepare("SELECT jobs_note AS v FROM sessions WHERE id = ?").get(s.id).v;
  check("(the note an agent starts with is written down)", noted(used) === noted(idle) && noted(used) > 1, String(noted(used)));
  for (const s of [used, idle]) db.prepare("UPDATE sessions SET jobs_note = 1 WHERE id = ?").run(s.id);
  const line = sb.ws(used.id);
  await new Promise((r) => (line.ws.onopen = r));
  line.ws.send(JSON.stringify({ t: "i", d: "go on\r" }));
  const told = await until(() => typed(used)[1], 50000);
  line.ws.close();
  check("one that knows older rules is told the new ones", /has changed/.test(told ?? "") && told.includes("a loop as a whole") && !told.includes("wait in line") && !told.includes("job who"), told);
  await sleep(6000);
  check("…once, and only where the user is at work", typed(used).length === 2 && typed(idle).length === 0 && noted(idle) === 1, `${typed(used).length} ${typed(idle).length}`);
  db.close();
}

// ── the daemon restarts under a running job ──────────────────────────────────

async function restarted() {
  const go = join(sb.tmp, "go");
  const r = run(["--name", "survivor", "--cpus", "7"], ["bash", "-c", `until [ -e '${go}' ]; do sleep 0.1; done; exit 5`]);
  await isState("survivor", "running");
  // An update replaces the program while a job waits.
  const bin = join(sb.tmp, "asm-daemon-replaced");
  fs.copyFileSync(DAEMON_BIN, bin);
  const patient = run(["--name", "patient", "--cpus", "2"], ["echo", "ran after all"], { bin });
  await isState("patient", "queued");
  fs.unlinkSync(bin);
  sb.stop("daemon");
  await sb.waitExit("daemon");
  await sleep(500);
  await sb.startDaemon("daemon2", DAEMON_ENV);
  check("a new daemon finds the job still running", !!(await isState("survivor", "running")));
  const late = await run([], ["true"]).done;
  check("…and takes new ones", late.code === 0, late.err);
  fs.writeFileSync(go, "");
  await r.done;
  check("the job's exit code still comes through", r.code === 5 && (await show(num(r))).state === "failed", `${r.code} ${r.err.trim()}`);
  await patient.done;
  check("a job that waited through an update of asm-daemon still runs", patient.code === 0 && patient.out === "ran after all\n", patient.err.trim());
}

let ok = false;
try {
  await sb.startDaemon("daemon", DAEMON_ENV);
  const t0 = Date.now();
  await fits();
  await Promise.all([transparent(), missing(), outgrown(), refused().then(() => Promise.all([busy(), logged()])), nested(), leftovers(), waiting().then(arranged).then(interrupted), reviewed(), forwarded(), upgraded()]);
  await restarted();
  const left = await jobs();
  check("no job is left behind", left.length === 0, left.map((j) => j.name).join(" "));
  // Other queues of this user's may have scopes too: only this one's count.
  await sleep(7000); // abandoned scopes are cleared after 5 s
  const abandoned = await scopes();
  check("…nor a scope", abandoned === "", abandoned);
  ok = report(`the job queue, in ${Math.round((Date.now() - t0) / 1000)} s`);
} catch (e) {
  console.error(e);
} finally {
  await clear();
  if (!ok) ["daemon", "daemon2"].forEach((d) => tail(d));
  dev.cleanup();
  sb.cleanup();
  process.exit(ok ? 0 : 1);
}
