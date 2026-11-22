// Session rebase/merge with uncommitted changes, end to end: real Git, real
// daemon, the real client bundle in headless Chrome. A sandbox-only codex input
// sink (`codex` = /bin/cat) stands in for the agent, so no model is involved;
// input frames are intercepted to see exactly what the agent would be sent.
//
// Needs `cargo build` and `cd client && npm run build` first.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import { join } from "node:path";
import { createSandbox } from "./lib/testenv.mjs";

const sb = await createSandbox("asm-dirty-scm");
const git = (...args) => execFileSync("git", args, { cwd: sb.cwd, encoding: "utf8" }).trim();
const read = (name) => fs.readFileSync(join(sb.cwd, name), "utf8");
const write = (name, text) => fs.writeFileSync(join(sb.cwd, name), text);

const NOTES = "1\n2\n3\n4\n5\n";
// Edits main doesn't touch on `notes-moved` (line 5), and one it does (line 2).
const NOTES_CLEAN_EDIT = "1\n2\n3\n4\nFIVE (local)\n";
const NOTES_CONFLICT_EDIT = "1\nTWO (local)\n3\n4\n5\n";

async function main() {
  const bin = join(sb.tmp, "bin");
  fs.mkdirSync(bin);
  fs.writeFileSync(join(bin, "codex"), "#!/bin/sh\nexec /bin/cat\n", { mode: 0o755 });
  await sb.startAppDaemon("daemon", { PATH: bin + ":" + process.env.PATH });

  // base ─┬─ feature       conflict.txt = feature
  //       ├─ main          conflict.txt = main      (conflicts with feature)
  //       ├─ notes-moved   notes.txt line 2 changed (feature rebases cleanly)
  //       └─ merge-target  other.txt added          (feature merges cleanly)
  git("init", "-q", "-b", "main");
  git("config", "user.email", "test@example.com");
  git("config", "user.name", "test");
  const commit = (files, message) => {
    for (const [name, text] of Object.entries(files)) write(name, text);
    git("add", "-A");
    git("commit", "-qm", message);
  };
  commit({ "conflict.txt": "base\n", "notes.txt": NOTES }, "base");
  git("branch", "notes-moved");
  git("branch", "merge-target");
  git("checkout", "-qb", "feature");
  commit({ "conflict.txt": "feature\n" }, "feature");
  const featureTip = git("rev-parse", "HEAD");
  git("checkout", "-q", "main");
  commit({ "conflict.txt": "main\n" }, "main");
  git("checkout", "-q", "notes-moved");
  commit({ "notes.txt": "1\nTWO (target)\n3\n4\n5\n" }, "notes moved");
  git("checkout", "-q", "merge-target");
  commit({ "other.txt": "other\n" }, "other");
  const mergeTargetTip = git("rev-parse", "HEAD");
  git("checkout", "-q", "feature");

  const agent = (await sb.api("/api/sessions", {
    method: "POST", body: JSON.stringify({ agent_plugin_id: "codex", cwd: sb.cwd }),
  })).session;

  const chrome = await sb.startChrome();
  const page = await chrome.openPage(sb.http + "/");
  const { evalJs, waitFor } = page;
  await evalJs("(" + (() => {
    window.__frames = [];
    window.__sockets = [];
    window.__responses = [];
    window.confirm = () => true;
    const OriginalSocket = window.WebSocket;
    window.WebSocket = class extends OriginalSocket {
      constructor(...args) { super(...args); window.__sockets.push(this); }
    };
    const send = OriginalSocket.prototype.send;
    OriginalSocket.prototype.send = function (data) {
      const message = JSON.parse(data);
      if (message.t === "i") {
        window.__frames.push({ data: message.d, url: this.url });
        return;
      }
      return send.call(this, data);
    };
    const originalFetch = window.fetch;
    window.fetch = async (...args) => {
      const response = await originalFetch(...args);
      const url = String(args[0]);
      if (/\/scm\/(merge|rebase)$/.test(url)) {
        const body = await response.clone().json();
        window.__responses.push({ url, status: response.status, body });
      }
      return response;
    };
  }).toString() + ")()");

  const wait = async (expr) => assert.ok(await waitFor(expr, 15000), expr);
  const notice = (text) =>
    "document.querySelector('.details')?.textContent.includes(" + JSON.stringify(text) + ")";
  const changedFile = (name) =>
    "[...document.querySelectorAll('.changed-file')].some(r => r.textContent.includes(" +
    JSON.stringify(name) + "))";

  await wait("[...document.querySelectorAll('.session-row')].length === 1");
  await evalJs("document.querySelector('.session-row').click()");
  await wait("window.__sockets.some(s => s.url.includes(" + JSON.stringify(agent.id) + ") && s.readyState === 1)");
  await wait("!!document.querySelector('.action-icon-git-merge')");

  /** Put `feature` back at its tip with exactly `notes` as the uncommitted edit. */
  const reset = async (notes) => {
    git("reset", "-q", "--hard", featureTip);
    git("branch", "-f", "merge-target", mergeTargetTip);
    for (const ref of git("for-each-ref", "--format=%(refname)", "refs/asm/autostash").split("\n")) {
      if (ref) git("update-ref", "-d", ref);
    }
    write("notes.txt", notes);
    // The prompt's wording follows what the panel last saw, so let it see this.
    await wait(changedFile("notes.txt"));
  };

  const run = async (op, target, status) => {
    await evalJs("window.__frames = []; window.__responses = [];");
    const button = "document.querySelector('.action-icon-git-" + op + "').closest('button')";
    if (await evalJs(button + ".classList.contains('active')")) await evalJs(button + ".click()");
    await evalJs(button + ".click()");
    await wait("!!document.querySelector('.rebase-picker select option[value=\"" + target + "\"]')");
    await evalJs("(() => { const select = document.querySelector('.rebase-picker select'); " +
      "Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(select, " + JSON.stringify(target) + "); " +
      "select.dispatchEvent(new Event('change', { bubbles: true })); })()");
    await wait("!document.querySelector('.rebase-picker .btn').disabled");
    await evalJs("document.querySelector('.rebase-picker .btn').click()");
    await wait("window.__responses.length === 1");
    const response = await evalJs("window.__responses[0]");
    assert.equal(response.status, status, JSON.stringify(response.body));
    return response.body;
  };
  const frames = () => evalJs("window.__frames");
  const isAncestor = (a, b) => {
    try { git("merge-base", "--is-ancestor", a, b); return true; } catch { return false; }
  };

  // A. Rebase with an edit the new base doesn't touch: set aside, rebased,
  //    re-applied. Nothing is sent to the agent.
  await reset(NOTES_CLEAN_EDIT);
  let body = await run("rebase", "notes-moved", 200);
  assert.deepEqual(body.uncommitted, { state: "restored" });
  await wait(notice("Your uncommitted changes were set aside and re-applied."));
  assert.ok(isAncestor("notes-moved", "HEAD"), "feature now sits on notes-moved");
  assert.equal(read("notes.txt"), "1\nTWO (target)\n3\n4\nFIVE (local)\n");
  assert.equal(git("status", "--porcelain"), "M notes.txt");
  assert.equal(git("for-each-ref", "refs/asm/autostash"), "");
  assert.deepEqual(await frames(), []);
  console.log("PASS rebase: uncommitted changes set aside and re-applied, agent not involved");

  // B. Rebase with an edit the new base also changed: the rebase lands, the
  //    re-apply conflicts, and *that* goes to the session agent.
  await reset(NOTES_CONFLICT_EDIT);
  body = await run("rebase", "notes-moved", 200);
  assert.equal(body.uncommitted.state, "conflicted");
  assert.deepEqual(body.uncommitted.files, ["notes.txt"]);
  await wait(notice("That was handed to the current session agent"));
  assert.ok(isAncestor("notes-moved", "HEAD"));
  assert.match(read("notes.txt"), /<<<<<<<[\s\S]*TWO \(target\)[\s\S]*TWO \(local\)/);
  assert.equal(git("rev-parse", body.uncommitted.stash_ref), body.uncommitted.stash);
  assert.equal(git("stash", "list"), "", "the shared stash list is never used");
  let sent = await frames();
  assert.equal(sent.length, 2);
  assert.ok(sent.every((f) => f.url.includes(agent.id)));
  assert.ok(sent[0].data.startsWith(
    "resolve the conflicts left by re-applying this worktree's uncommitted changes after the rebase onto notes-moved, in: notes.txt."),
    sent[0].data);
  assert.ok(sent[0].data.includes(body.uncommitted.stash));
  assert.match(sent[0].data, /Do not commit\./);
  assert.match(sent[0].data, /leave it for a human/);
  assert.equal(sent[1].data, "\r");
  console.log("PASS rebase: a conflicting re-apply is handed to the session agent, markers on disk, originals kept");

  // C. Rebase that itself conflicts: aborted, the uncommitted edit is put back
  //    exactly, and the retry prompt tells the agent to keep it.
  await reset(NOTES_CLEAN_EDIT);
  await run("rebase", "main", 409);
  await wait(notice("The rebase was handed to the current session agent"));
  assert.equal(git("rev-parse", "HEAD"), featureTip);
  assert.equal(read("notes.txt"), NOTES_CLEAN_EDIT);
  assert.equal(git("status", "--porcelain"), "M notes.txt");
  assert.equal(git("for-each-ref", "refs/asm/autostash"), "");
  sent = await frames();
  assert.equal(sent.length, 2);
  assert.ok(sent[0].data.startsWith("rebase current branch onto target branch main, resolving conflicts."));
  assert.match(sent[0].data, /uncommitted changes: set them aside before rebasing/);
  console.log("PASS rebase conflict: aborted with the uncommitted edit intact; the agent is told to keep it");

  // D. Merge: runs in the target's worktree, so the session's uncommitted edit
  //    is neither included nor touched.
  await reset(NOTES_CLEAN_EDIT);
  body = await run("merge", "merge-target", 200);
  assert.deepEqual(body.uncommitted, { state: "left_in_place" });
  await wait(notice("were not part of the merge and were left as they are"));
  assert.equal(git("show", "merge-target:conflict.txt"), "feature");
  assert.equal(git("show", "merge-target:notes.txt"), NOTES.trim());
  assert.equal(read("notes.txt"), NOTES_CLEAN_EDIT);
  assert.equal(git("status", "--porcelain"), "M notes.txt");
  assert.deepEqual(await frames(), []);
  console.log("PASS merge: no longer refused for uncommitted changes, which stay in place");

  // E. Merge that conflicts: handed off, and the agent is told the edit is not
  //    part of the merge.
  await reset(NOTES_CLEAN_EDIT);
  await run("merge", "main", 409);
  await wait(notice("The merge was handed to the current session agent"));
  assert.equal(read("notes.txt"), NOTES_CLEAN_EDIT);
  sent = await frames();
  assert.equal(sent.length, 2);
  assert.ok(sent[0].data.startsWith("merge current branch to target branch main, resolving conflicts."));
  assert.match(sent[0].data, /They are not part of the merge, so leave them as they are\./);
  console.log("PASS merge conflict: handed off with the uncommitted edit called out");

  await chrome.send("Target.closeTarget", { targetId: page.targetId });
  chrome.ws.close();
}

try { await main(); } finally { await sb.cleanup(); }
