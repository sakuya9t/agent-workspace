// What the tests of the job queue share: a daemon with a queue of its own
// (ASM_JOBS_DIR), and `asm-daemon job` as a person would run it.

import fs from "node:fs";
import net from "node:net";
import { join } from "node:path";
import { spawn, spawnSync } from "node:child_process";
import { sleep, DAEMON_BIN } from "./testenv.mjs";

/** Leave quietly where the queue can't run: it needs a systemd user manager. */
export function needSystemd() {
  const systemd = spawnSync("systemd-run", ["--user", "--scope", "--quiet", "true"], { stdio: "ignore" });
  if (systemd.status !== 0) {
    console.log("SKIP  no user systemd manager here, and the job queue needs one");
    process.exit(0);
  }
}

export async function until(fn, ms = 15000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    const v = await fn();
    if (v) return v;
    await sleep(100);
  }
  return null;
}

/** The queue of one sandbox. */
export function queueOf(sb) {
  /** `asm-daemon job <args>` from outside every session: the user's shell. */
  function job(args, { input, cwd = sb.cwd, env = {}, base = sb.base, bin = DAEMON_BIN } = {}) {
    const child = spawn(bin, ["job", ...args], {
      cwd,
      env: { ...sb.env({ XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR, ASM_BIND: base }), ...env },
    });
    const r = { child, out: "", err: "", code: null };
    child.stdout.on("data", (d) => (r.out += d));
    child.stderr.on("data", (d) => (r.err += d));
    child.stdin.end(input ?? "");
    r.done = new Promise((res) =>
      child.on("close", (code) => {
        r.code = code;
        res(r);
      }),
    );
    return r;
  }
  const show = async (n) => (await sb.api(`/api/jobs/${n}`)).job;
  const jobs = async () => (await sb.api("/api/jobs")).jobs;
  const named = async (name) => (await jobs()).find((j) => j.name === name);
  return {
    job,
    run: (flags, command, opts) => job(["run", "--ram", "100M", ...flags, "--", ...command], opts),
    num: (r) => Number(r.err.match(/^job (\d+):/m)?.[1]),
    show,
    jobs,
    named,
    isState: (name, state) => until(async () => ((await named(name))?.state === state ? named(name) : null)),
    /** The scopes that this queue's jobs left. Others' queues may have some too. */
    async scopes() {
      const units = [];
      for (let n = 1, j; (j = await show(n).catch(() => null)); n++) units.push(`asm-job-${j.id}*.scope`);
      if (!units.length) return "";
      const args = ["--user", "list-units", "--all", "--no-legend", "--plain", ...units];
      return spawnSync("systemctl", args, { encoding: "utf8" }).stdout.trim();
    },
    /** Last of all. Only what is this queue's: scopes would outlive the sandbox. */
    async clear() {
      for (const j of await jobs().catch(() => [])) await job(["cancel", String(j.num), "--now"]).done;
      // Its sessions' cgroups, with what detached from them.
      const logs = fs.readdirSync(sb.tmp).filter((f) => f.endsWith(".log")).map((f) => fs.readFileSync(join(sb.tmp, f), "utf8"));
      const slices = new Set(logs.join("\n").match(/asm-sessions-[0-9a-f]{16}\.slice/g));
      // An idle shell ignores SIGTERM, and `stop` alone would wait for it.
      for (const how of [["kill", "--signal=SIGKILL"], ["stop"]]) {
        if (slices.size) spawnSync("systemctl", ["--user", ...how, ...slices], { stdio: "ignore" });
      }
      await sleep(300);
    },
    tail(log = "daemon", lines = 40) {
      const path = sb.logPath(log);
      if (fs.existsSync(path)) console.log(`--- ${log}\n${fs.readFileSync(path, "utf8").split("\n").slice(-lines).join("\n")}`);
    },
    dir: join(sb.tmp, "jobs"),
  };
}

/** A stand-in for ComfyUI in a systemd unit of its own, as jobs.toml in `dir` has it. */
export async function fakeComfy(dir) {
  const port = await new Promise((res) => {
    const s = net.createServer().listen(0, "127.0.0.1", () => {
      const { port } = s.address();
      s.close(() => res(port));
    });
  });
  const url = `http://127.0.0.1:${port}`;
  const unit = `asm-fake-comfy-${process.pid}.service`;
  const systemctl = (...args) => spawnSync("systemctl", ["--user", ...args], { encoding: "utf8" }).stdout.trim();
  fs.mkdirSync(dir, { recursive: true });
  // As ComfyUI is started on the development host: a transient unit.
  const start = ["systemd-run", "--user", "--collect", "--quiet", `--unit=${unit}`, "-p", "MemoryMax=900M", process.execPath, "--expose-gc", join(import.meta.dirname, "fake-comfy.mjs"), String(port)];
  fs.writeFileSync(
    join(dir, "jobs.toml"),
    `[service.comfyui]\nkind = "comfyui"\nunit = "${unit}"\nurl = "${url}"\nstart = "${start.map((w) => `'${w}'`).join(" ")}"\n`,
  );
  return {
    url,
    unit,
    systemctl,
    start: () => spawnSync(start[0], start.slice(1)),
    stop: () => systemctl("stop", unit),
    /** Tells one start of it from another. */
    run: () => systemctl("show", unit, "-p", "InvocationID", "--value"),
    /** A prompt that no job sent. */
    outside: (prompt) => fetch(`${url}/prompt`, { method: "POST", body: JSON.stringify({ prompt, client_id: "a-browser" }) }),
    queue: async () => (await fetch(`${url}/queue`)).json(),
  };
}

/** Jobs that take memory as they are told, with their files in `dir`. */
export function hogs(dir) {
  const HOG = join(dir, "hog.py");
  // hog.py <MB> [<then MB>]: take memory, note progress, and wait. When asked to
  // stop it writes its checkpoint, says so and exits. `HOG_LOG` hears of it all.
  fs.writeFileSync(
    HOG,
    `import mmap, os, sys, time
log = open(os.environ["HOG_LOG"], "a", buffering=1)
stop, saved = os.environ["ASM_JOB_STOP_FILE"], os.environ["ASM_JOB_SAVED_FILE"]
print("start", os.environ["ASM_JOB_ATTEMPT"], *sys.argv[1:], file=log)
kept = []
for mb in map(int, sys.argv[1:]):
    m = mmap.mmap(-1, mb << 20)
    for off in range(0, len(m), 4096): m[off] = 1
    kept.append(m)
    print("holds", sum(len(k) for k in kept) >> 20, file=log)
end = time.time() + float(os.environ.get("HOG_FOR", "0"))
while time.time() < end:
    print("tick", time.time(), file=log)
    if os.path.exists(stop):
        kept.append(mmap.mmap(-1, 1 << 20))
        open(saved, "w").close()
        print("saved", file=log)
        sys.exit(0)
    time.sleep(0.1)
print("end", file=log)
`,
  );
  let logs = 0;
  const hog = (q, name, flags, mb, seconds, opts = {}) => {
    const log = join(dir, `hog-${logs++}.log`);
    const r = q.run(["--name", name, ...flags], ["python3", HOG, ...mb.map(String)], {
      ...opts,
      env: { HOG_LOG: log, HOG_FOR: String(seconds) },
    });
    r.log = () => (fs.existsSync(log) ? fs.readFileSync(log, "utf8") : "");
    r.lines = () => r.log().trim().split("\n");
    return r;
  };
  return { HOG, hog };
}

/** The Jobs view on an open page: what it shows, and clicks on it. */
export async function jobsView({ evalJs, waitFor }, check) {
  await evalJs(`window.J = {
    all: () => [...document.querySelectorAll('.jobs-modal .jobs-job')],
    card: (n) => J.all().find((e) => !e.dataset.way && e.querySelector('.jobs-title').innerText.split(' ')[1] === n),
    line: () => [...document.querySelectorAll('.jobs-line .jobs-title')].map((e) => e.innerText.split(' ')[1]).join(),
    button: (at, label) => [...(at?.querySelectorAll('button') ?? [])].find((b) => {
      const says = b.getAttribute('aria-label') ?? b.innerText.trim();
      return !b.disabled && (label instanceof RegExp ? label.test(says) : says === label);
    }),
    text: () => document.querySelector('.jobs-modal')?.innerText ?? '',
  }, 1`);
  const card = (n) => `J.card(${JSON.stringify(n)})`;
  return {
    MODAL: "document.querySelector('.jobs-modal')",
    /** The job's box, by its name. */
    card,
    panel: (n) => `${card(n)}?.querySelector('.jobs-panel')`,
    says: (n, text) => waitFor(`${card(n)}?.innerText.includes(${JSON.stringify(text)})`),
    order: (want) => waitFor(`J.line() === ${JSON.stringify(want)}`),
    async click(at, label) {
      const b = `J.button(${at}, ${label instanceof RegExp ? label : JSON.stringify(label)})`;
      const there = await waitFor(`!!${b}`);
      if (there) await evalJs(`${b}.click(), 1`);
      else check(`there is a "${label}" to click`, false, await evalJs("J.text().slice(0, 600)"));
    },
  };
}

/**
 * An agent named `claude`, with its files in `dir`. It logs each line typed into
 * it, runs the commands it finds in its `.do` file, and answers a review by
 * running the `job cancel` it names. Commands come by file because ASM doesn't
 * type into a session within 30 s of the user's input.
 */
export function standInAgents(dir) {
  const agentDir = join(dir, "agents");
  const fakeBin = join(dir, "bin");
  fs.mkdirSync(agentDir, { recursive: true });
  fs.mkdirSync(fakeBin, { recursive: true });
  fs.writeFileSync(
    join(fakeBin, "claude"),
  `#!/usr/bin/env node
const fs = require("fs");
const path = require("path");
const { exec } = require("child_process");
const file = (kind) => path.join(process.env.FAKE_AGENT_DIR, process.env.ASM_SESSION_ID + "." + kind);
const at = process.argv.indexOf("--append-system-prompt-file");
fs.writeFileSync(file("note"), at < 0 ? "none" : fs.readFileSync(process.argv[at + 1], "utf8"));
process.stdout.write("fake agent ready\\r\\n> ");
const run = (cmd) => exec(cmd, (e, out, err) =>
  fs.appendFileSync(file("ran"), JSON.stringify({ cmd, code: e ? e.code : 0, out, err }) + "\\n"));
setInterval(() => {
  if (!fs.existsSync(file("do"))) return;
  const cmds = fs.readFileSync(file("do"), "utf8");
  fs.unlinkSync(file("do"));
  cmds.split("\\n").filter(Boolean).forEach(run);
}, 200);
let buf = "";
process.stdin.on("data", (d) => {
  buf += d;
  let i;
  while ((i = buf.search(/[\\r\\n]/)) >= 0) {
    const line = buf.slice(0, i).trim();
    buf = buf.slice(i + 1);
    if (!line) continue;
    fs.appendFileSync(file("lines"), line + "\\n");
    const n = line.match(/job cancel (\\d+)/);
    if (n) run("'" + process.env.FAKE_CLI + "' job cancel " + n[1]);
    process.stdout.write("\\r\\ndone\\r\\n> ");
  }
});
`,
    { mode: 0o755 },
  );
  const agentFile = (s, kind) => {
    const p = join(agentDir, `${s.id}.${kind}`);
    return fs.existsSync(p) ? fs.readFileSync(p, "utf8") : "";
  };
  const ran = (s, what) =>
    until(() => agentFile(s, "ran").split("\n").filter(Boolean).map((l) => JSON.parse(l)).find((r) => r.cmd.includes(what)), 40000);
  const tell = (s, ...cmds) => {
    const p = join(agentDir, `${s.id}.do`);
    fs.writeFileSync(p + ".new", cmds.join("\n"));
    fs.renameSync(p + ".new", p);
  };

  const typed = (s) => agentFile(s, "lines").split("\n").filter(Boolean);
  const env = { PATH: `${fakeBin}:${process.env.PATH}`, FAKE_AGENT_DIR: agentDir, FAKE_CLI: DAEMON_BIN };
  return { env, agentFile, tell, ran, typed };
}
