// End-to-end proof of what happens to jobs that outgrow what they declared, or
// have to stop for another (docs/job-queue.md, JOBS-2), in real systemd scopes.
//
//   cargo build -p asm-daemon
//   node scripts/job-overrun-test.mjs
//
// Two queues. One has room. The other keeps back all but 2 GB of the machine's
// RAM, so there is never any, whatever else runs here; the user starts its jobs
// out of turn, into the reserve. The jobs together take at most 2 GB.

import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import { join } from "node:path";
import { createSandbox, checker, sleep } from "./lib/testenv.mjs";
import { hogs, needSystemd, queueOf, until } from "./lib/jobs.mjs";

needSystemd();
const { check, report } = checker();
const wide = await createSandbox("asm-overrun");
const tight = await createSandbox("asm-tight");
const w = queueOf(wide);
const t = queueOf(tight);
const env = (sb, more) => ({
  XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
  ASM_JOBS_DIR: join(sb.tmp, "jobs"),
  ASM_JOBS_TTL_MIN: "1s",
  ASM_JOBS_SMALL_RAM: "0", // these are small, and are to wait
  ...more,
});
const TIGHT = env(tight, {
  ASM_JOBS_RESERVE_RAM: `${Math.floor(os.totalmem() / 2 ** 20) - 2048}M`,
  ASM_JOBS_STUCK_WAIT: "4s",
  ASM_JOBS_FLOOR: "512M",
});

const { HOG, hog } = hogs(wide.tmp);

// ── room: the reservation grows, and the size is known next time ─────────────

async function grows() {
  // Killed at 612 MB if the queue were too slow to raise that.
  const r = await hog(w, "grows", [], [900], 6).done;
  check("a job that takes nine times what it declared gets it", r.code === 0 && r.log().includes("holds 900"), r.err);
  check("…and is told", /grew past 100 MB of RAM; its reservation is now/.test(r.err) && /Ask for 1 GB next time/.test(r.err), r.err);

  const again = await hog(w, "grows", [], [50], 0).done;
  check("the next run asks for as little, and gets what it is known to need", /you asked for 100 MB of RAM, and the last run \(job \d+\) took 9\d\d/.test(again.err), again.err);
  const none = await w.job(["run", "--name", "grows", "--", "true"]).done;
  check("a run can leave the size to the queue", none.code === 0 && /reserving 1 GB/.test(none.err), none.err);
  const said = await hog(w, "grows", ["--as-declared"], [50], 0).done;
  check("…or insist on it", said.code === 0 && !/reserving/.test(said.err), said.err);
  const h = await w.job(["history", "--name", "grows"]).done;
  check("history lists the runs and what to ask for", /peaked at 9\d\d/.test(h.out) && /Ask for --ram 1G$/m.test(h.out), h.out);
}

// ── asked to stop: by file, by signal, by a command ──────────────────────────

async function goesOnLater() {
  const r = hog(w, "later", ["--resumable", "--resume-with", `HOG_FOR=0 python3 ${HOG} 7`], [50], 60);
  const j = await w.isState("later", "running");
  await until(() => r.log().includes("tick"));
  const out = await w.job(["cancel", String(j.num), "--requeue"]).done;
  check("a job can be put back in line", out.code === 0 && out.out.includes("runs again"), out.out + out.err);
  await r.done;
  check("it saved, and the same `job run` ran it again from its checkpoint", r.code === 0 && /it saved, confirmed by the job/.test(r.err) && /start 2 7$/m.test(r.log()), r.err + r.log());
  const end = await w.show(j.num);
  check("…as one job", end.state === "done" && end.attempt === 2, JSON.stringify(end.state));

  const back = await w.job(["rerun", String(j.num)], { env: { HOG_LOG: "/dev/null", HOG_FOR: "0" }, cwd: "/" }).done;
  check("an ended job runs again as it was submitted, where it was", back.code === 0 && w.num(back) !== j.num && (await w.show(w.num(back))).cwd === wide.cwd, back.err);
}

async function byCommand() {
  const flag = join(wide.tmp, "told");
  const r = w.run(["--name", "told", "--on-stop", `touch $ASM_JOB_SAVED_FILE; echo now >> ${flag}`], ["bash", "-c", `until [ -e ${flag} ]; do sleep .1; done`]);
  const j = await w.isState("told", "running");
  const helper = () => w.scopes().then((s) => s.split("\n").some((l) => l.includes("-stop.scope")));
  check("a helper waits beside it, in a scope of its own", await until(helper), await w.scopes());
  await w.job(["cancel", String(j.num)]).done;
  await r.done;
  check("its command is run once when it is asked to stop", fs.readFileSync(flag, "utf8") === "now\n");
  check("…and the job is seen to have saved", /it saved, confirmed/.test((await until(async () => ((await w.show(j.num)).ended_at ? w.show(j.num) : null)))?.reason ?? ""), r.err);

  const quiet = await w.run(["--on-stop", `echo wrong >> ${flag}`], ["true"]).done;
  await sleep(1500);
  check("a job that ends by itself runs no such command, and its helper goes", quiet.code === 0 && !fs.readFileSync(flag, "utf8").includes("wrong") && !(await helper()), await w.scopes());
}

// ── no room ──────────────────────────────────────────────────────────────────

const stands = async (r) => {
  const n = r.lines().length;
  await sleep(700);
  return r.lines().length === n;
};
const start = async (name) => {
  const j = await t.isState(name, "queued");
  await t.job(["start", String(j.num)]).done;
  return t.isState(name, "running");
};

async function noRoom() {
  // It takes 60 MB, ticks, and then more than its 100.
  const r = hog(t, "squeezed", [], [60, 300], 3);
  const j = await start("squeezed");
  check("without room a job that outgrows its size is paused", (await until(async () => (await t.show(j.num)).paused))?.by === "room", JSON.stringify(await t.show(j.num)));
  const held = (await t.show(j.num)).held_ram;
  check("…and stands still, far from where it would be killed", (await stands(r)) && held < 450 * 2 ** 20 && !r.log().includes("holds 360"), `${held >> 20} MB\n${r.log()}`);
  const list = await t.job(["list"]).done;
  check("the list says so", /paused, waits for room/.test(list.out), list.out);

  tight.stop("daemon");
  await tight.waitExit("daemon");
  await tight.startDaemon("daemon2", TIGHT);
  await sleep(500);
  check("it is still paused after a restart of the daemon", (await t.show(j.num)).paused?.by === "room" && (await stands(r)));

  const more = await t.job(["extend", String(j.num), "--ram", "400M"]).done;
  check("the user can give it room out of the reserve", more.code === 0 && /of what is kept back/.test(more.out), more.out + more.err);
  await r.done;
  check("…and it goes on to its end", r.code === 0 && r.log().includes("holds 360"), r.err);
}

/** A way to the daemon that breaks for 1.5 s once a `job run` has said that its command is over. */
async function cutAfterExit(base) {
  const [host, port] = base.split(":");
  let was = false, down = false;
  const open = new Set();
  const server = net.createServer((s) => {
    if (down) return s.destroy();
    open.add(s);
    const d = net.connect(Number(port), host);
    let ended = false;
    s.on("data", (b) => ((ended ||= /^POST \S+\/exited /.test(b.toString("latin1"))), d.write(b)));
    d.on("data", (b) => {
      if (ended && !was) {
        was = down = true;
        setTimeout(() => (down = false), 1500);
        // Those that are kept for the next request too.
        s.end(b, () => open.forEach((x) => x.destroy()));
      } else if (!down) s.write(b);
    });
    for (const [a, b] of [[s, d], [d, s]]) a.on("close", () => b.destroy()).on("error", () => b.destroy());
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  server.unref();
  return { base: `127.0.0.1:${server.address().port}`, cut: () => was };
}

async function asksForMore() {
  // As above, but its owner doesn't wait: it gives back what it holds.
  const line = await cutAfterExit(tight.base);
  const r = hog(t, "asks", ["--resumable", "--resume-with", `HOG_FOR=0 python3 ${HOG} 360`], [60, 300], 60, { base: line.base });
  const j = await start("asks");
  await until(async () => (await t.show(j.num)).paused);
  const alone = await t.job(["cancel", String(j.num), "--ram", "500M"]).done;
  check("a size is only for a job that goes back in line", alone.code !== 0 && /add --requeue/.test(alone.err), alone.err);
  const less = await t.job(["cancel", String(j.num), "--requeue", "--ram", "50M"]).done;
  check("…and not for less than it has taken", less.code !== 0 && /has taken [\d.]+ MB of RAM already/.test(less.err), less.err);
  const out = await t.job(["cancel", String(j.num), "--requeue", "--ram", "500M"]).done;
  check("a paused job can go back in line for more", out.code === 0 && /back in line for 500 MB RAM/.test(out.out), out.out + out.err);
  const v = await until(async () => { const s = await t.show(j.num); return s.state === "queued" && s; });
  check("…gives back what it held, and waits for that much", v?.ram === 500 * 2 ** 20 && !(await t.scopes()).includes(j.id), JSON.stringify(v));
  await sleep(3000);
  check("…also when the daemon goes away just as its command ends", line.cut() && r.code === null && (await t.show(j.num)).state === "queued", `${r.code} ${(await t.show(j.num)).reason}`);
  await t.job(["start", String(j.num)]).done;
  await r.done;
  const end = await t.show(j.num);
  check("…and goes on from its checkpoint without being paused", r.code === 0 && end.attempt === 2 && /start 2 360$/m.test(r.log()) && r.log().includes("holds 360") && /back in the queue with 500 MB of RAM/.test(r.err), r.err + r.log());
}

async function byHand() {
  const r = hog(t, "held", [], [20], 4);
  const j = await start("held");
  await until(() => r.log().includes("tick"));
  await t.job(["pause", String(j.num)]).done;
  check("the user can freeze a job", (await stands(r)) && (await t.show(j.num)).paused?.by === "user");
  await t.job(["resume", String(j.num)]).done;
  check("…and let it go on", !(await stands(r)));
  await r.done;
  check("…to its end", r.code === 0, r.err);
}

async function everyoneWaits() {
  const one = hog(t, "one", [], [60, 200], 2);
  const j1 = await start("one");
  const two = hog(t, "two", ["--resumable"], [60, 100], 60);
  const j2 = await start("two");
  const stuck = await until(async () => (await tight.api("/api/jobs")).stuck);
  check("the queue sees that no job is left that could end", stuck?.ways.length === 2 && stuck.ways[1].picked, JSON.stringify(stuck));
  // Nobody decides, so after 4 s the queue does.
  const back = await until(() => two.err.includes("back in the queue"));
  check("one is let go to save, and stopped", back && two.log().includes("saved") && two.err.includes(`it made way for job ${j1.num}`), two.err + two.log());
  const v = await t.show(j2.num);
  check("…and is back in line behind the other, with more than it had", v.state === "queued" && v.waits?.key === `after${j1.num}` && v.ram > 200 * 2 ** 20, JSON.stringify(v));
  await t.job(["extend", String(j1.num), "--ram", "400M"]).done;
  await one.done;
  check("the other gets to its end", one.code === 0, one.err);
  await until(async () => (await t.show(j2.num)).waits?.key !== `after${j1.num}`);
  await t.job(["start", String(j2.num)]).done;
  check("…and then this one runs in the room it asked for", await until(() => two.log().split("start")[2]?.includes("tick")), two.log());
  await t.job(["cancel", String(j2.num)]).done;
  await two.done;
}

let ok = false;
try {
  await Promise.all([wide.startDaemon("daemon", env(wide, {})), tight.startDaemon("daemon", TIGHT)]);
  const t0 = Date.now();
  await Promise.all([grows(), goesOnLater(), byCommand(), byHand().then(noRoom).then(asksForMore).then(everyoneWaits)]);
  await sleep(1500);
  const left = [await w.scopes(), await t.scopes()].join("\n").trim();
  check("no scope is left behind", left === "", left);
  ok = report(`jobs that outgrow their size, in ${Math.round((Date.now() - t0) / 1000)} s`);
} catch (e) {
  console.error(e);
} finally {
  await Promise.all([w.clear(), t.clear()]);
  if (!ok) [w, t].forEach((q) => ["daemon", "daemon2"].forEach((d) => q.tail(d)));
  wide.cleanup();
  tight.cleanup();
  process.exit(ok ? 0 : 1);
}
