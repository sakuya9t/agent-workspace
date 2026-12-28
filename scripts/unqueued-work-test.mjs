// End-to-end proof that an agent is told when its session runs heavy work
// outside the job queue (docs/job-queue.md → Unqueued work, JOBS-3), and that
// nobody else is.
//
//   cargo build -p asm-daemon
//   node scripts/unqueued-work-test.mjs
//
// Needs Linux with a running user systemd manager; it is skipped elsewhere. The
// limit is 300 MB here, and each session's work holds 400 MB, 2 GB in all at most.
// It takes a minute and a half: the daemon looks every 10 s, and has to look again after it
// told someone.

import fs from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, sleep, DAEMON_BIN } from "./lib/testenv.mjs";
import { needSystemd, queueOf, standInAgents, until } from "./lib/jobs.mjs";

/** Type a line into a session, as the user would from its terminal. */
async function typeInto(s, text) {
  const ws = new WebSocket(`ws://${sb.base}/api/sessions/${s.id}/stream`);
  await new Promise((r, j) => ((ws.onopen = r), (ws.onerror = j)));
  ws.send(JSON.stringify({ t: "i", d: `${text}\r` }));
  await sleep(300);
  ws.close();
}

needSystemd();

const { check, report } = checker();
const sb = await createSandbox("asm-unqueued");
const { env, tell, typed } = standInAgents(sb.tmp);
const q = queueOf(sb);

const HOLD = join(sb.tmp, "hold.py");
fs.writeFileSync(HOLD, "import os, sys, time\nb = bytearray(int(sys.argv[1]) << 20)\nopen(sys.argv[2], 'w').write(str(os.getpid()))\ntime.sleep(float(sys.argv[3]))\n");
let holds = 0;
/** A shell command that holds memory, and the pid it gets. */
function hold(mb, seconds) {
  const file = join(sb.tmp, `held-${holds++}`);
  return {
    cmd: `python3 ${HOLD} ${mb} ${file} ${seconds}`,
    pid: () => until(() => (fs.existsSync(file) ? Number(fs.readFileSync(file, "utf8")) || null : null)),
  };
}

const session = async (agent, extra = {}) =>
  (await sb.api("/api/sessions", { method: "POST", body: JSON.stringify({ agent_plugin_id: agent, cwd: sb.cwd, ...extra }) })).session;
const about = (s) => typed(s).filter((l) => l.includes("outside the job queue"));
const log = () => fs.readFileSync(sb.logPath("daemon"), "utf8").replace(/\x1b\[[0-9;]*m/g, "");

async function main() {
  await sb.startAppDaemon("daemon", {
    XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
    ASM_JOBS_DIR: join(sb.tmp, "jobs"),
    ASM_JOBS_RESERVE_RAM: "512M",
    ASM_JOBS_UNQUEUED_RAM: "300M",
    ...env,
  });
  // The shell's work runs from the start.
  const shells = hold(400, 90);
  const [heavy, brief, good] = await Promise.all([session("claude"), session("claude"), session("claude")]);
  const shell = await session("custom_command", { command: "/bin/bash", args: ["-c", `${shells.cmd}; sleep 600`], approve_custom: true });
  await sleep(1500);

  // One process below the agent, and one whose parents are gone.
  const [child, detached] = [hold(200, 90), hold(200, 90)];
  tell(heavy, child.cmd, `(setsid ${detached.cmd} >/dev/null 2>&1 &)`);
  const over = hold(400, 25);
  tell(brief, over.cmd);
  tell(good, `'${DAEMON_BIN}' job run --ram 450M --name good -- ${hold(400, 90).cmd}`);
  const pids = await Promise.all([child.pid(), detached.pid(), over.pid(), shells.pid()]);
  check("(all of it runs, one as a job)", pids.every(Boolean) && !!(await q.isState("good", "running")), pids.join());

  const text = await until(() => about(heavy)[0], 40000);
  check("an agent is told of heavy work outside the queue", !!text, log().split("\n").slice(-5).join("\n"));
  check("…how much, and which processes", /hold 4\d\d(\.\d)? MB of RAM/.test(text) && text.includes(`python3 (pid ${pids[0]}) 2`) && text.includes(`python3 (pid ${pids[1]}) 2`), text);
  check("…and what to do instead, with a command that is there", text.includes(`${DAEMON_BIN} job run --ram <peak>`), text);
  check("the log says so too", log().includes("outside the job queue: python3"));
  check("work that ended meanwhile, or soon will, is reported as well", !!(await until(() => about(brief)[0], 15000)), typed(brief).join("\n"));

  // The user goes on in that one, and other work follows the first at once.
  const overPid = pids[2];
  await until(() => !fs.existsSync(`/proc/${overPid}`));
  await typeInto(brief, "go on");
  tell(brief, hold(400, 70).cmd);
  check("(the agent got the user's line)", !!(await until(() => typed(brief).includes("go on"), 3000)));

  // Two more looks.
  await sleep(24000);
  check("nobody is told twice of the same", about(heavy).length === 1 && about(brief).length === 1, `${about(heavy).length} ${about(brief).length}`);
  check("work in a job isn't reported", about(good).length === 0 && !!(await q.isState("good", "running")), typed(good).join("\n"));
  check("a shell has nobody to tell", !log().split("\n").some((l) => l.includes(shell.id) && l.includes("outside the job queue")));

  // Twice as much is news.
  tell(heavy, hold(500, 60).cmd);
  const [more, next] = await Promise.all([until(() => about(heavy)[1], 40000), until(() => about(brief)[1], 40000)]);
  check("more than twice as much is reported again", /hold 9\d\d(\.\d)? MB/.test(more ?? ""), more);
  check("…and other work, once the user was there in between", /hold 4\d\d(\.\d)? MB/.test(next ?? ""), typed(brief).join("\n"));
  return report("heavy work outside the queue");
}

main()
  .catch((e) => {
    console.error(e);
    return false;
  })
  .then(async (pass) => {
    await q.clear();
    sb.cleanup();
    process.exit(pass ? 0 : 1);
  });
