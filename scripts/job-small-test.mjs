// Small jobs don't wait in line: `asm-daemon job run` against a real daemon that
// has no RAM to hand out beside its reserve, so that every other job waits.
//
// Usage: node scripts/job-small-test.mjs

import os from "node:os";
import { join } from "node:path";
import { checker, createSandbox } from "./lib/testenv.mjs";
import { needSystemd, queueOf, until } from "./lib/jobs.mjs";

needSystemd();

const { check, report } = checker();
const sb = await createSandbox("asm-small");
const q = queueOf(sb);
const MB = 2 ** 20;
await sb.startDaemon("daemon", {
  XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
  ASM_JOBS_DIR: join(sb.tmp, "jobs"),
  // What is left could hold a job, but is never free.
  ASM_JOBS_RESERVE_RAM: `${Math.floor(os.totalmem() / MB) - 1500}M`,
  ASM_JOBS_FLOOR: "64M",
  ASM_JOBS_SMALL_RAM: "200M",
  ASM_JOBS_SMALL_CPUS: "2",
  ASM_JOBS_SMALL_ALL_RAM: "300M",
});
const shell = async () =>
  (await sb.api("/api/sessions", { method: "POST", body: JSON.stringify({ agent_plugin_id: "shell", cwd: sb.cwd }) })).session;
const [one, two] = await Promise.all([shell(), shell()]);
const start = (name, who, ram, more = []) =>
  q.job(["run", "--name", name, "--ram", ram, ...(who ? ["--for", who.id] : []), ...more, "--", "sleep", "60"]);
const why = async (name) => (await q.named(name))?.waits?.text ?? "";

try {
  start("large", one, "300M");
  check("a job has no room beside the reserve", !!(await until(async () => /short of .* of RAM/.test(await why("large")))), await why("large"));
  const fit = await q.job(["fit", "--ram", "150M"]).done;
  check("a small one would start now", /would start now/.test(fit.out), fit.out + fit.err);

  start("first", one, "150M");
  check("…and does, past the one in line", !!(await q.isState("first", "running")), await why("first"));
  start("second", one, "100M");
  const said = await until(async () => (/one small job at a time/.test(await why("second")) ? why("second") : null));
  check("a second one of the same session waits, and is told what for", said?.includes(`job ${(await q.named("first")).num} is that`), await why("second"));
  start("busy", two, "100M", ["--cpus", "3"]);
  start("other", two, "150M");
  check("another session has one too", !!(await q.isState("other", "running")), await why("other"));
  check("one that keeps more CPUs busy isn't small", (await q.named("busy")).state === "queued");
  const users = start("users", null, "50M");
  check("all together have a limit", !!(await until(async () => /short of/.test(await why("users")))), await why("users"));

  await q.job(["cancel", String((await q.named("first")).num), "--now"]).done;
  check("the next one starts when the first is over", !!(await q.isState("second", "running")), await why("second"));
  check("…and one more has room then", !!(await q.isState("users", "running")), await why("users"));
  check("the large one still waits", (await q.named("large")).state === "queued");
  users.child.kill();
} catch (e) {
  check("no exception", false, e.stack);
  q.tail();
} finally {
  await q.clear();
  sb.cleanup();
}
process.exit(report("small jobs") ? 0 : 1);
