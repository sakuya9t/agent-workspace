// End-to-end proof that jobs share a service (docs/job-queue.md → Services):
// real systemd units and scopes, and a stand-in for ComfyUI in a unit of its own.
//
//   cargo build -p asm-daemon
//   node scripts/job-service-test.mjs
//
// The queue is a sandbox's, and so is its jobs.toml: neither the host's queue nor
// its ComfyUI is touched. The stand-in takes at most 700 MB.

import fs from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, sleep, DAEMON_BIN } from "./lib/testenv.mjs";
import { fakeComfy, needSystemd, queueOf, standInAgents, until } from "./lib/jobs.mjs";

needSystemd();
const { check, report } = checker();
const sb = await createSandbox("asm-service");
const q = queueOf(sb);
const comfy = await fakeComfy(q.dir);
const agents = standInAgents(sb.tmp);
const { url, unit: UNIT, systemctl, outside, start: startService } = comfy;

// client.mjs <prompt json>… [--no-id] [--no-send] [--quit] [--delete] [--late] [--fail]:
// send, and wait for each to end unless told to quit. `--delete` its history then,
// as Comfy Studio does. `--late`: not right after the job's start, which is looked at.
const CLIENT = join(sb.tmp, "client.mjs");
fs.writeFileSync(
  CLIENT,
  `import { execFileSync } from "node:child_process";
const args = process.argv.slice(2);
const on = (f) => args.includes(f);
const url = process.env.ASM_SERVICE_URL;
const ids = [];
if (on("--late")) await new Promise((r) => setTimeout(r, 1500));
for (const text of args.filter((a) => a.startsWith("{"))) {
  const body = { prompt: JSON.parse(text), client_id: process.env.ASM_SERVICE_CLIENT_ID };
  if (!on("--no-id")) body.prompt_id = execFileSync(${JSON.stringify(DAEMON_BIN)}, ["job", "prompt-id"], { encoding: "utf8" }).trim();
  if (on("--no-send")) continue;
  const r = await fetch(url + "/prompt", { method: "POST", body: JSON.stringify(body) });
  ids.push((await r.json()).prompt_id);
}
console.log("sent", ids.length);
while (!on("--quit") && ids.length) {
  await new Promise((r) => setTimeout(r, 10));
  const h = await (await fetch(url + "/history/" + ids[0])).json();
  if (!h[ids[0]]) continue;
  if (on("--delete")) await fetch(url + "/history", { method: "POST", body: JSON.stringify({ delete: [ids[0]] }) });
  ids.shift();
}
if (on("--fail")) process.exit(3);
`,
);
const render = (name, prompts, flags = [], more = []) =>
  q.job(["run", "--ram", "600M", "--as-declared", "--service", "comfyui", "--name", name, ...more, "--", process.execPath, CLIENT, ...prompts.map((p) => JSON.stringify(p)), ...flags]);
const service = async () => (await sb.api("/api/jobs/services")).services[0];

let ok = false;
try {
  await sb.startDaemon("daemon", {
    XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
    ASM_JOBS_DIR: q.dir,
    ASM_JOBS_RESERVE_RAM: "512M",
    ASM_JOBS_TTL_MIN: "1s",
    ...agents.env,
  });
  const t0 = Date.now();

  // ── agents learn of it: at launch, or once when it is set up later ────────
  const agent = async () => {
    const body = JSON.stringify({ agent_plugin_id: "claude", cwd: sb.cwd });
    const { session } = await sb.api("/api/sessions", { method: "POST", body });
    await until(() => agents.agentFile(session, "note"));
    return session;
  };
  const toml = join(q.dir, "jobs.toml");
  const setUp = fs.readFileSync(toml);
  fs.unlinkSync(toml);
  const before = await agent();
  check("without a service, no agent is told to name one", !agents.agentFile(before, "note").includes("--service"));
  fs.writeFileSync(toml, setUp);
  const newer = await agent();
  check("with one, an agent is told at launch", agents.agentFile(newer, "note").includes("job run --service comfyui"));
  // ── a job waits for the service, and has it alone ─────────────────────────
  const early = render("early", [{ ms: 300 }, { ms: 300 }]);
  check("a job waits while its service is down", /isn't running/.test((await q.isState("early", "queued"))?.waits?.text ?? (await until(async () => (await q.named("early"))?.waits?.text)) ?? ""));
  startService();
  await early.done;
  check("…and runs once it is up", early.code === 0 && early.out.includes("sent 2"), early.err);
  const e = await q.show(q.num(early));
  check("both its prompts are known to have got done", e.state === "done" && e.prompts.done === 2, JSON.stringify(e.prompts));

  // ── a program that sessions share takes a turn for one of them ────────────
  const forIt = render("for-it", [{ ms: 50 }], [], ["--for", newer.id]);
  await forIt.done;
  const its = await q.show(q.num(forIt));
  check("the user's program may take a turn for a session, and the job is that session's", forIt.code === 0 && its.session === newer.id, `${forIt.code} ${its.session} ${forIt.err}`);
  const nobody = render("for-nobody", [{ ms: 50 }], [], ["--for", "00000000-0000-0000-0000-000000000000"]);
  await nobody.done;
  check("…not for one that isn't there", nobody.code === 1 && /isn't running here/.test(nobody.err), `${nobody.code} ${nobody.err}`);

  // ── the client may go: the job is over when its prompts are ───────────────
  const grows = render("grows", [{ ms: 3500, mb: 400 }], ["--quit"]);
  const g = await q.isState("grows", "running");
  await sleep(300);
  const second = render("second", [{ ms: 50, fail: true }]);
  const w = await q.isState("second", "queued");
  check("a second job for it waits its turn", (await until(async () => (await q.named("second"))?.waits?.text.includes(`job ${g.num}`))) === true, JSON.stringify(w?.waits));
  const max = fs.readFileSync(`/sys/fs/cgroup${systemctl("show", UNIT, "-p", "ControlGroup", "--value")}/memory.max`, "utf8").trim();
  check("the service keeps the limit it had", max === String(900 * 2 ** 20), max);
  await grows.done;
  const ge = await q.show(g.num);
  check("a job whose client has left ends with its render", grows.code === 0 && ge.ran_ms > 3000 && ge.state === "done", `${ge.state} ${ge.ran_ms} ${grows.err}`);
  check("…and its size is the service's", ge.peak_ram > 400 * 2 ** 20 && ge.peak_ram < 700 * 2 ** 20, String(ge.peak_ram >> 20));
  await second.done;
  check("a prompt that fails fails the job, though its client said nothing", second.code === 1 && /1 failed/.test(second.err), `${second.code} ${second.err}`);

  // Long enough to be seen in the queue, and over between two looks.
  const deletes = render("deletes", [{ ms: 6200 }], ["--delete"]);
  await deletes.done;
  const kept = await q.show(q.num(deletes));
  check("a client that deletes the history of its render when it has the result is done", kept.state === "done" && kept.prompts.done === 1, JSON.stringify([kept.state, kept.reason, kept.prompts]));

  // Over before anyone looks, unless a look happens to fall into its 20 ms.
  const quick = render("quick", [{ ms: 20 }], ["--delete", "--late"]);
  await Promise.race([quick.done, sleep(14000)]);
  const fast = await q.show(q.num(quick));
  check("…also when no look ever saw its render", fast.state === "done" && fast.prompts.done === 1 && quick.code === 0, JSON.stringify([fast.state, fast.reason, fast.prompts, fast.ran_ms]));
  if (fast.state === "running") await q.job(["cancel", String(fast.num), "--now"]).done;

  // ── work from outside, and only the job's own prompts ─────────────────────
  await outside({ ms: 2500 });
  const polite = render("polite", [{ ms: 60000 }, { ms: 60000 }]);
  check("a job doesn't start into someone else's render", await until(async () => /from outside the queue: 1 running/.test((await q.named("polite"))?.waits?.text ?? "")), JSON.stringify((await q.named("polite"))?.waits));
  const p = await q.isState("polite", "running");
  await until(async () => (await q.named("polite")).prompts?.there === 2);
  await outside({ ms: 400 });
  await q.job(["cancel", String(p.num)]).done;
  await polite.done;
  await until(async () => (await q.show(p.num)).state === "cancelled");
  const after = await comfy.queue();
  const theirs = [...after.queue_running, ...after.queue_pending].filter((x) => x[3].client_id !== "a-browser");
  check("cancelling it takes out its prompts and nobody else's", theirs.length === 0 && (await q.show(p.num)).state === "cancelled", JSON.stringify(after).slice(0, 300));
  await until(async () => (await service()).running === 0);

  // ── a client that dies before its prompt is seen ──────────────────────────
  const lost = render("lost", [{ ms: 10 }], ["--no-send", "--quit", "--fail"]);
  const l = await q.isState("lost", "running");
  await until(async () => (await q.named("lost"))?.prompts?.unseen === 1);
  await sleep(8000);
  check("a prompt nobody has seen keeps a job that failed", (await q.named("lost"))?.state === "running");
  await q.job(["cancel", String(l.num)]).done;
  await lost.done;
  check("…until it is cancelled", (await q.show(l.num)).state === "cancelled", lost.err);

  // ── models that are kept, and a job that needs the room ───────────────────
  const held = (await service()).held_ram;
  check("the service still keeps what the render loaded", held > 400 * 2 ** 20, String(held >> 20));

  // ── a restart ─────────────────────────────────────────────────────────────
  const id = comfy.run;
  const was = id();
  await outside({ ms: 1500 });
  const restart = q.job(["service", "restart", "comfyui"]);
  await until(async () => (await q.named("restart-comfyui"))?.waits);
  await sleep(500);
  check("a restart waits for whoever uses it", id() === was && (await q.named("restart-comfyui"))?.state === "queued");
  await restart.done;
  check("…and then restarts it", restart.code === 0 && id() !== was && id() !== "", restart.err);
  check("it answers when the job is over", (await fetch(`${url}/queue`)).ok);
  const line = await q.job(["service"]).done;
  check("`job service` tells what it does", /^Service comfyui: free, holds [\d.]+ MB of RAM\.$/m.test(line.out), line.out + line.err);

  // ── a service that goes down under a job ──────────────────────────────────
  const doomed = render("doomed", [{ ms: 60000 }], ["--quit"]);
  await until(async () => (await q.named("doomed"))?.prompts?.there === 1);
  comfy.stop();
  await doomed.done;
  check("what a service that died had is lost, and so is the job", doomed.code === 1 && /restarted or died/.test(doomed.err), doomed.err);

  // Its transient unit is gone with it, so systemd can't bring it back by name.
  const waits = render("waits", [{ ms: 100 }]);
  await until(async () => /starts it/.test((await q.named("waits"))?.waits?.text ?? ""));
  check("systemd no longer knows the service that died", id() === "" && comfy.systemctl("show", comfy.unit, "-p", "LoadState", "--value") === "not-found");
  const both = [q.job(["service", "restart", "comfyui"]), q.job(["service", "restart", "comfyui"])];
  await both[0].done;
  const since = id();
  await Promise.all([both[1].done, waits.done]);
  check("a restart starts one that is down", both[0].code === 0 && since !== "" && since !== was, both[0].err);
  check("…and a second one asked for meanwhile leaves it alone", both[1].code === 0 && id() === since, both[1].err);
  check("…so the job that waited for it runs", waits.code === 0, waits.err);

  const told = await until(() => agents.typed(before)[0], 40000);
  check("the one that ran before is told of the service, and not of all the rest again", /takes work for shared services too/.test(told ?? "") && !told.includes("4 GB"), told);
  check("…once, and the other one not at all", agents.typed(before).length === 1 && agents.typed(newer).length === 0);

  const left = await q.scopes();
  check("no scope is left behind", left === "", left);
  ok = report(`jobs that share a service, in ${Math.round((Date.now() - t0) / 1000)} s`);
} catch (e) {
  console.error(e);
} finally {
  await q.clear();
  comfy.stop();
  if (!ok) q.tail();
  sb.cleanup();
  process.exit(ok ? 0 : 1);
}
