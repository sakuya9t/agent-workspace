// End-to-end proof that a session whose process was never given a forum token
// can still use the forum. A daemon older than the forum started such
// sessions, and the holder kept them alive across the upgrade. The forum CLI,
// finding no token, asks the daemon for its session's, and the daemon places
// the CLI by its process parents (SessionManager::claim_agent_access).
//
//   cargo build -p asm-daemon -p asmux
//   node scripts/forum-claim-test.mjs
//
// This runs the production path: asmux holds a shell session (shells get the
// forum's environment like any agent), and the CLI runs in it with that
// environment stripped. Then the daemon restarts and adopts the session, so
// the session's pid can only come from the holder's list, and the CLI runs
// again. asmux gets ASM_BIND the way the launcher exports it, so the session
// inherits it, as real sessions do.

import fs from "node:fs";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { createSandbox, checker, sleep, DAEMON_BIN, ASMUX_BIN } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-claim");
const SIDECAR = { ASM_BACKEND: "sidecar", ASM_ASMUX_AUTOSPAWN: "0" };

/** Run `cmd` in session `id`'s shell; its output and exit status come back via files. */
let runs = 0;
async function runIn(id, cmd) {
  const n = ++runs;
  const out = join(sb.cwd, `run-${n}.out`);
  const rc = join(sb.cwd, `run-${n}.rc`);
  const ws = new WebSocket(`ws://${sb.base}/api/sessions/${id}/stream`);
  await new Promise((r, j) => ((ws.onopen = r), (ws.onerror = j)));
  await sleep(300);
  ws.send(JSON.stringify({ t: "i", d: `${cmd} > ${out} 2>&1; echo $? > ${rc}\r` }));
  for (let i = 0; i < 100 && !fs.existsSync(rc); i++) await sleep(100);
  await sleep(100);
  ws.close();
  if (!fs.existsSync(rc)) return { out: "", rc: null };
  return { out: fs.readFileSync(out, "utf8"), rc: Number(fs.readFileSync(rc, "utf8").trim()) };
}

async function main() {
  sb.startProc("asmux", ASMUX_BIN, { ASM_BIND: sb.base }, { detached: true });
  for (let i = 0; i < 50 && !sb.holderUp(); i++) await sleep(100);
  check("holder (asmux) up", sb.holderUp(), sb.socket);
  const health = await sb.startDaemon("daemon1", SIDECAR);
  check("daemon on the sidecar backend", health.backend === "asmux-sidecar", health.backend);

  const { workspace } = await sb.api("/api/workspaces", {
    method: "POST",
    body: JSON.stringify({ name: "claim-ws", root_path: sb.cwd }),
  });
  const { session } = await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({ agent_plugin_id: "shell", cwd: sb.cwd, workspace_id: workspace.id }),
  });
  const id = session.id;
  const label = `shell (${id.slice(0, 8)})`;
  const posts = async () =>
    (await sb.api(`/api/workspaces/${workspace.id}/forum/threads/1`)).posts ?? [];

  // What a session started before the forum has: no token, no URL, no id.
  const bare = `env -u ASM_AGENT_TOKEN -u ASM_DAEMON_URL -u ASM_SESSION_ID '${DAEMON_BIN}' forum`;
  const posted = await runIn(
    id,
    `${bare} post --kind thought --title 'From an old session' --body 'No token in my environment.'`,
  );
  check(
    "a session process without a token posts",
    posted.rc === 0 && /Started topic #1\b/.test(posted.out),
    posted.out.trim(),
  );
  let p = await posts();
  check("…as its session", p[0]?.author_session_id === id && p[0]?.author_label === label, p[0]?.author_label);

  // The daemon restarts; the holder keeps the session, and the new daemon
  // adopts it. Its pid now comes from the holder.
  sb.stop("daemon1");
  await sb.waitExit("daemon1", 5000);
  await sb.startDaemon("daemon2", SIDECAR);
  const after = await sb.api(`/api/sessions/${id}`);
  check("the session was adopted", after.session.status === "running", after.session.status);
  const replied = await runIn(id, `${bare} reply 1 --body 'Still me after the restart.'`);
  check("after a restart it still posts", replied.rc === 0, replied.out.trim());
  p = await posts();
  check("…as the same session", p[1]?.author_session_id === id, p[1]?.author_label);
  const list = await runIn(id, `${bare} list`);
  check("…and reads as it", list.rc === 0 && list.out.includes(`you are ${label}`), list.out.trim());

  // A process on this host but outside every session gets nothing.
  const outside = spawnSync(DAEMON_BIN, ["forum", "list"], {
    env: sb.env({ ASM_BIND: sb.base }),
    encoding: "utf8",
  });
  check(
    "a process outside every session is refused, and told why",
    outside.status === 2 && /doesn't run in a session of this daemon/.test(outside.stderr),
    outside.stderr.trim(),
  );

  await sb.api(`/api/sessions/${id}/stop`, { method: "POST" }).catch(() => {});
  return report("a session without a forum token claims its own");
}

main()
  .then((pass) => {
    sb.cleanup();
    process.exit(pass ? 0 : 1);
  })
  .catch((e) => {
    console.error(e);
    sb.cleanup();
    process.exit(2);
  });
