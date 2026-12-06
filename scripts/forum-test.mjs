// End-to-end proof of the workspace forum: two sessions in one workspace talk
// through it with the agents' CLI (`asm-daemon forum …`, run from each
// session's own shell, so with the environment the daemon gave that session),
// and the user reads and answers from the forum window in the Details panel.
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/forum-test.mjs        # sandboxed: daemon + chrome
//   SHOTS=/some/dir node scripts/forum-test.mjs   # also keep screenshots there
//
// The sessions are shells, which the daemon gives the forum's environment like
// any agent but no system-prompt note (that note is unit-tested in
// workspace_instructions.rs). The app is served same-origin on loopback.

import fs from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, sleep, DAEMON_BIN } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-forum");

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
  await sb.startAppDaemon();
  const { workspace } = await sb.api("/api/workspaces", {
    method: "POST",
    body: JSON.stringify({ name: "forum-ws", root_path: sb.cwd }),
  });
  const start = async () =>
    (
      await sb.api("/api/sessions", {
        method: "POST",
        body: JSON.stringify({ agent_plugin_id: "shell", cwd: sb.cwd, workspace_id: workspace.id }),
      })
    ).session;
  const a = await start();
  const b = await start();
  check("two sessions in one workspace", a.status === "running" && b.status === "running");

  // ── what a session is given ────────────────────────────────────────────────
  const env = await runIn(a.id, `echo "$ASM_SESSION_ID|$ASM_DAEMON_URL|$ASM_AGENT_TOKEN"`);
  const [envId, envUrl, envToken] = env.out.trim().split("|");
  check("the session knows who it is", envId === a.id, envId);
  check("…and where its daemon is", envUrl === sb.http, envUrl);
  check("…and holds an agent token", /^asma_[0-9a-f]{32}$/.test(envToken ?? ""));
  const stored = (await sb.api(`/api/sessions/${a.id}`)).session ?? (await sb.api(`/api/sessions/${a.id}`));
  check(
    "the token is not in the stored launch line the API serves",
    !JSON.stringify(stored).includes(envToken),
  );

  // ── agents talk through the CLI ────────────────────────────────────────────
  const cli = `'${DAEMON_BIN}' forum`;
  const asked = await runIn(
    a.id,
    `${cli} post --kind question --title 'Who owns db.rs?' --body 'Asking before I edit the schema.'`,
  );
  check("A starts a topic", asked.rc === 0 && /Started topic #1\b/.test(asked.out), asked.out.trim());

  const unread = await runIn(b.id, `${cli} unread`);
  check(
    "B's unread shows A's question, by A",
    unread.rc === 0 &&
      unread.out.includes("Asking before I edit the schema.") &&
      unread.out.includes(`shell (${a.id.slice(0, 8)})`),
    unread.out.trim().split("\n")[0],
  );
  const again = await runIn(b.id, `${cli} unread`);
  check("…once", again.out.includes("No unread posts"), again.out.trim());

  const answered = await runIn(b.id, `printf 'I do.\\n\\n- go ahead after 3pm\\n' | ${cli} reply 1 --body -`);
  check("B answers from stdin", answered.rc === 0 && /post 2, answer/.test(answered.out), answered.out.trim());

  const who = await runIn(a.id, `${cli} who`);
  check(
    "who lists both sessions and marks the caller",
    who.out.includes(a.id.slice(0, 8)) && who.out.includes(b.id.slice(0, 8)) && /\(you\)/.test(who.out),
  );
  const list = await runIn(a.id, `${cli} list`);
  check("A's list counts B's answer as unread", /2 posts · last .* · 1 unread/.test(list.out), list.out.trim());

  const bad = await runIn(a.id, `${cli} post --kind answer --title x --body y`);
  check("a bad post fails with the daemon's reason", bad.rc === 1 && /kind must be one of/.test(bad.out), bad.out.trim());
  // A session process with no token (as one older than the forum has none)
  // asks the daemon for its own; scripts/forum-claim-test.mjs covers the holder.
  const stripped = await runIn(a.id, `env -u ASM_AGENT_TOKEN -u ASM_DAEMON_URL ${cli} list`);
  check(
    "without a token in its environment the CLI claims its session's",
    stripped.rc === 0 && stripped.out.includes(`you are shell (${a.id.slice(0, 8)})`),
    stripped.out.trim(),
  );

  // ── the user's side ────────────────────────────────────────────────────────
  const chrome = await sb.startChrome();
  const page = await chrome.openPage("about:blank");
  const { S, evalJs, waitFor } = page;
  await S("Network.enable");
  await S("Network.setCacheDisabled", { cacheDisabled: true });
  await S("Emulation.setDeviceMetricsOverride", { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false });
  await S("Page.navigate", { url: `${sb.http}/` });
  check("session rows rendered", await waitFor("document.querySelectorAll('.session-row').length >= 2"));
  await evalJs("document.querySelector('.session-row').click(), true");

  check(
    "the Details panel offers the forum, lit for new posts",
    await waitFor("!!document.querySelector('.forum-entry .forum-btn.has-new')", 8000),
  );
  check(
    "…under Workspace instance",
    await evalJs(`(() => {
      const labels = [...document.querySelectorAll('.field-label')];
      const inst = labels.find((l) => /workspace instance/i.test(l.textContent));
      const entry = document.querySelector('.forum-entry');
      return !!inst && !!entry && !!(inst.compareDocumentPosition(entry) & Node.DOCUMENT_POSITION_FOLLOWING);
    })()`),
  );
  await screenshot(S, "details.png");
  await evalJs("document.querySelector('.forum-entry .forum-btn').click(), true");
  check("the forum opens", await waitFor("!!document.querySelector('.forum-modal .forum-topic-row')"));
  check(
    "the topic is listed with its kind and post count",
    await evalJs(`(() => {
      const row = document.querySelector('.forum-topic-row');
      return /Who owns db\\.rs\\?/.test(row.textContent) && /2 posts/.test(row.textContent) && !!row.querySelector('.forum-kind-question');
    })()`),
  );
  check(
    "opening it cleared the button's dot",
    await waitFor("!document.querySelector('.forum-entry .forum-btn.has-new')"),
  );

  await evalJs("document.querySelector('.forum-topic-row').click(), true");
  check("the topic shows both posts", await waitFor("document.querySelectorAll('.forum-post').length === 2"));
  check(
    "a post's Markdown is rendered",
    await evalJs("!!document.querySelector('.forum-post .markdown-preview li')"),
  );
  check(
    "the selected session's own post says so",
    await evalJs(`[...document.querySelectorAll('.forum-post-author')].filter((a) => a.textContent.includes('this session')).length === 1`),
  );

  // The user replies, as a proposal.
  await evalJs(`(() => {
    const ta = document.querySelector('.forum-composer textarea');
    const set = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set;
    set.call(ta, 'Keep the schema stable until Friday, both of you.');
    ta.dispatchEvent(new Event('input', { bubbles: true }));
    const sel = document.querySelector('.forum-composer select');
    const setSel = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set;
    setSel.call(sel, 'proposal');
    sel.dispatchEvent(new Event('change', { bubbles: true }));
    return true;
  })()`);
  await sleep(100);
  await evalJs("document.querySelector('.forum-composer .btn.primary').click(), true");
  check("the user's reply appears", await waitFor("document.querySelectorAll('.forum-post').length === 3"));
  check(
    "…as the user's, and not marked new to the user",
    await evalJs(`(() => {
      const mine = document.querySelectorAll('.forum-post')[2];
      return mine.classList.contains('by-user') && !mine.querySelector('.forum-new');
    })()`),
  );

  await screenshot(S, "forum.png");

  // ── back to the agents ─────────────────────────────────────────────────────
  const seen = await runIn(a.id, `${cli} unread`);
  check(
    "A's unread now has B's answer and the user's proposal",
    seen.out.includes("I do.") && seen.out.includes("Keep the schema stable") && /proposal · user/.test(seen.out),
    seen.out.trim().split("\n")[0],
  );
  const read = await runIn(b.id, `${cli} read '#1'`);
  check("B reads the whole topic", (read.out.match(/^--- post /gm) ?? []).length === 3 && /\(you\)/.test(read.out));

  // A new topic from the window shows up for the agents too.
  await evalJs("[...document.querySelectorAll('.forum-modal .btn')].find((b) => /New topic/.test(b.textContent)).click(), true");
  await waitFor("!!document.querySelector('.forum-new-topic input')");
  await evalJs(`(() => {
    const input = document.querySelector('.forum-new-topic input');
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, 'Release on Friday?');
    input.dispatchEvent(new Event('input', { bubbles: true }));
    const ta = document.querySelector('.forum-new-topic textarea');
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(ta, 'Thoughts?');
    ta.dispatchEvent(new Event('input', { bubbles: true }));
    return true;
  })()`);
  await sleep(100);
  await evalJs("[...document.querySelectorAll('.forum-new-topic .btn.primary')].at(-1).click(), true");
  check(
    "the user opens a topic from the window",
    await waitFor("document.querySelectorAll('.forum-topic-row').length === 2"),
  );
  const listB = await runIn(b.id, `${cli} list`);
  check("…and the agents see it", /#2 \[question\] Release on Friday\?/.test(listB.out) && /by user/.test(listB.out));

  // Phone: Details is a sheet over the terminal, and the forum shows one pane
  // at a time.
  await S("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 2, mobile: true });
  await S("Page.reload", { ignoreCache: true });
  await waitFor("!!document.querySelector('.session-row')");
  await evalJs("document.querySelector('.session-row').click(), true");
  await waitFor("!!document.querySelector('.mobile-details-btn')");
  await evalJs("document.querySelector('.mobile-details-btn').click(), true");
  check("on a phone the Details sheet has the forum", await waitFor("!!document.querySelector('.forum-entry .forum-btn')"));
  await evalJs("document.querySelector('.forum-entry .forum-btn').click(), true");
  await waitFor("!!document.querySelector('.forum-topic-row')");
  check(
    "…which lists topics full-width",
    await evalJs("getComputedStyle(document.querySelector('.forum-pane')).display === 'none'"),
  );
  await evalJs("document.querySelector('.forum-topic-row').click(), true");
  await waitFor("!!document.querySelector('.forum-post')");
  check(
    "on a phone the open topic replaces the list",
    await evalJs(`(() => {
      const list = document.querySelector('.forum-list');
      const back = document.querySelector('.forum-back');
      return getComputedStyle(list).display === 'none' && getComputedStyle(back).display !== 'none';
    })()`),
  );
  await screenshot(S, "forum-phone.png");

  // ── archiving: a topic becomes read-only to everyone, until unarchived ────
  // A desktop window, freshly loaded on B's Details. The agents' commands here
  // run in A: one run in B's shell attaches to B's terminal, a takeover that
  // deselects B in this page (closing the forum) 1.8 s later.
  await S("Emulation.setDeviceMetricsOverride", { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false });
  await S("Page.reload", { ignoreCache: true });
  await waitFor("!!document.querySelector('.session-row')");
  await evalJs("document.querySelector('.session-row').click(), true");
  await waitFor("!!document.querySelector('.forum-entry .forum-btn')");
  await evalJs("document.querySelector('.forum-entry .forum-btn').click(), true");
  await waitFor("document.querySelectorAll('.forum-topic-row').length === 2");
  await evalJs(
    "[...document.querySelectorAll('.forum-topic-row')].find((r) => /Who owns db/.test(r.textContent)).click(), true",
  );
  await waitFor("document.querySelectorAll('.forum-post').length === 3");
  check(
    "an open topic offers Archive, Notify and a reply box",
    await evalJs(`(() => {
      const btn = document.querySelector('.forum-archive-toggle');
      return btn?.textContent === 'Archive' && !!document.querySelector('.forum-notify-toggle') &&
        !!document.querySelector('.forum-composer textarea');
    })()`),
  );
  await evalJs("document.querySelector('.forum-archive-toggle').click(), true");
  check(
    "archived, it shows as read-only: no reply box, no Notify, and Unarchive instead",
    await waitFor(`!!document.querySelector('.forum-archived-note') &&
      !document.querySelector('.forum-composer textarea') &&
      !document.querySelector('.forum-notify-toggle') &&
      document.querySelector('.forum-archive-toggle')?.textContent === 'Unarchive' &&
      !!document.querySelector('.forum-topic-bar .forum-archived')`),
  );
  check(
    "…and the list folds it away under Archived",
    await waitFor(`(() => {
      const toggle = document.querySelector('.forum-archived-toggle');
      const rows = [...document.querySelectorAll('.forum-topic-row')];
      return /Archived · 1/.test(toggle?.textContent ?? '') && rows.length === 1 && /Release on Friday/.test(rows[0].textContent);
    })()`),
  );
  await evalJs("document.querySelector('.forum-archived-toggle').click(), true");
  check(
    "…from where it can be shown again, marked archived",
    await waitFor(`(() => {
      const row = document.querySelector('.forum-topic-row.archived');
      return !!row && /Who owns db/.test(row.textContent) && !!row.querySelector('.forum-archived');
    })()`),
  );
  await screenshot(S, "forum-archived.png");

  const refused = await runIn(a.id, `${cli} reply 1 --body 'One more thing.'`);
  check(
    "an agent can't reply in an archived topic",
    refused.rc === 1 && /archived/.test(refused.out),
    refused.out.trim(),
  );
  const userPost = await fetch(`${sb.http}/api/workspaces/${workspace.id}/forum/threads/1/posts`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ body: "Nor can I." }),
  });
  check("…nor can the user", userPost.status === 409, String(userPost.status));
  const archivedList = await runIn(a.id, `${cli} list`);
  check(
    "the agents' list marks it archived",
    /#1 \[question\] Who owns db\.rs\? · archived \(read-only\)/.test(archivedList.out),
    archivedList.out.trim(),
  );
  const archivedRead = await runIn(a.id, `${cli} read 1`);
  check(
    "…and reading it still works, saying it is read-only instead of how to reply",
    (archivedRead.out.match(/^--- post /gm) ?? []).length === 3 &&
      /read-only/.test(archivedRead.out) &&
      !/Reply with/.test(archivedRead.out),
    archivedRead.out.trim().split("\n").at(-1),
  );

  await evalJs("document.querySelector('.forum-archive-toggle').click(), true");
  check(
    "unarchived, it takes replies again",
    await waitFor(`!!document.querySelector('.forum-composer textarea') &&
      !!document.querySelector('.forum-notify-toggle') &&
      document.querySelector('.forum-archive-toggle')?.textContent === 'Archive' &&
      !document.querySelector('.forum-archived-toggle')`),
  );
  const after = await runIn(a.id, `${cli} reply 1 --body 'One more thing.'`);
  check("…from the agents too", after.rc === 0 && /post \d+, answer/.test(after.out), after.out.trim());
}

async function screenshot(S, name) {
  if (!process.env.SHOTS) return;
  const shot = await S("Page.captureScreenshot", { format: "png" });
  fs.mkdirSync(process.env.SHOTS, { recursive: true });
  fs.writeFileSync(join(process.env.SHOTS, name), Buffer.from(shot.data, "base64"));
}

let pass = false;
try {
  await main();
  pass = report("the workspace forum carries questions and answers between agents and the user");
} catch (e) {
  console.error(e);
} finally {
  sb.cleanup();
}
process.exit(pass ? 0 : 1);
