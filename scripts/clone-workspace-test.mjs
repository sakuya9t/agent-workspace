// Verifies "Clone from remote" in the new-workspace dialog end-to-end:
//   API: POST /api/workspaces/clone clones a local bare repo into a new folder,
//        defaults folder + name from the URL, refuses an existing folder, and a
//        failed clone leaves no folder and no workspace behind.
//   UI:  new-workspace dialog → Clone from remote → URL → Browse to the parent
//        → folder name defaults from the URL (preview shows the final path)
//        → Clone → folder on disk, workspace in the tree, dialog closed. A bad
//        URL shows git's error and creates nothing.
// Needs `cargo build` and `cd client && npm run build` first.
import fs from "node:fs";
import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { createSandbox, checker } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-clone");

const git = (cwd, ...args) => execFileSync("git", args, { cwd, stdio: "pipe" }).toString();

async function main() {
  // A remote with one commit, as a bare repo on disk (git clone treats a path
  // like any other URL, so no network is needed).
  const seed = join(sb.cwd, "seed");
  fs.mkdirSync(seed);
  git(seed, "init", "-q", "-b", "main");
  fs.writeFileSync(join(seed, "README.md"), "from the remote\n");
  git(seed, "add", ".");
  git(seed, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "seed");
  git(sb.cwd, "clone", "-q", "--bare", "seed", "demo-repo.git");
  const remote = join(sb.cwd, "demo-repo.git");
  const parent = join(sb.cwd, "clones");
  fs.mkdirSync(parent);

  await sb.startAppDaemon();

  // --- API round ---
  const { workspace: ws } = await sb.api("/api/workspaces/clone", {
    method: "POST",
    body: JSON.stringify({ url: remote, parent }),
  });
  check("folder defaults from the URL", ws.root_path === join(parent, "demo-repo"), ws.root_path);
  check("name defaults to the folder", ws.name === "demo-repo", ws.name);
  check("registered as a git workspace", ws.is_git === true);
  check(
    "remote content checked out",
    fs.readFileSync(join(parent, "demo-repo", "README.md"), "utf8") === "from the remote\n",
  );
  check(
    "origin points at the remote",
    git(join(parent, "demo-repo"), "remote", "get-url", "origin").trim() === remote,
  );

  const rejects = async (body, needle) => {
    try {
      await sb.api("/api/workspaces/clone", { method: "POST", body: JSON.stringify(body) });
      return false;
    } catch (e) {
      return e.message.includes("400") && e.message.includes(needle);
    }
  };
  check("refuses an existing folder", await rejects({ url: remote, parent }, "already exists"));
  check(
    "refuses a separator in the folder",
    await rejects({ url: remote, parent, folder: "a/b" }, "invalid folder name"),
  );
  check(
    "a failed clone reports git's error",
    await rejects({ url: join(sb.cwd, "nope.git"), parent, folder: "nope" }, "git clone failed"),
  );
  check("a failed clone leaves no folder", !fs.existsSync(join(parent, "nope")));
  const { workspaces } = await sb.api("/api/workspaces");
  check("only the good clone is registered", workspaces.length === 1, workspaces.length);

  // --- UI round ---
  const chrome = await sb.startChrome();
  const page = await chrome.openPage(`${sb.http}/`);
  const { evalJs, waitFor } = page;

  check("daemon row rendered", await waitFor("!!document.querySelector('.tree-add')"));
  // Page-side helpers, defined once the app has loaded (not on about:blank).
  await evalJs(`
    window.__btn = (scope, text) =>
      [...document.querySelectorAll(scope + " button")].find(b => b.textContent.trim() === text);
    window.__set = (el, val) => {
      const s = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set;
      s.call(el, val); el.dispatchEvent(new Event("input", { bubbles: true }));
    };
    window.__input = (ph) => document.querySelector('.modal input[placeholder="' + ph + '"]');
    true`);
  await evalJs("document.querySelector('.tree-add').click()");
  check("new-workspace dialog opened", await waitFor("!!__btn('.modal', 'Clone from remote')"));
  check(
    "opens on Existing folder",
    await evalJs("__btn('.modal', 'Existing folder').classList.contains('on')"),
  );

  await evalJs("__btn('.modal', 'Clone from remote').click()");
  const urlPh = "https://github.com/owner/repo.git or git@host:owner/repo.git";
  check("clone fields shown", await waitFor(`!!__input(${JSON.stringify(urlPh)})`));
  check("Clone disabled without a URL", await evalJs("__btn('.modal', 'Clone').disabled === true"));

  // A bad URL first: git's error must surface and nothing may be created.
  const badUrl = join(sb.cwd, "missing-remote.git");
  await evalJs(`__set(__input(${JSON.stringify(urlPh)}), ${JSON.stringify(badUrl)})`);
  await evalJs(`__set(__input('home directory'), ${JSON.stringify(parent)})`);
  check(
    "folder placeholder derived from the URL",
    await waitFor("!!__input('missing-remote')"),
  );
  await evalJs("__btn('.modal', 'Clone').click()");
  check(
    "clone failure shown in the dialog",
    await waitFor("document.querySelector('.modal .error')?.textContent.includes('git clone failed')"),
    await evalJs("document.querySelector('.modal .error')?.textContent ?? ''"),
  );
  check("failed UI clone created no folder", !fs.existsSync(join(parent, "missing-remote")));

  // Now the real remote, choosing the parent through the directory picker.
  await evalJs(`__set(__input(${JSON.stringify(urlPh)}), ${JSON.stringify(remote)})`);
  await evalJs(`__set(__input('home directory'), '')`);
  await evalJs("document.querySelectorAll('.modal .path-row .btn')[0].click()");
  check("directory picker opened", await waitFor("!!document.querySelector('.picker-modal')"));
  check(
    "picker titled for the clone parent",
    await evalJs("document.querySelector('.picker-modal').textContent.includes('Select where to clone')"),
  );
  await evalJs(
    `__set(document.querySelector('.picker-modal .picker-path-row input'), ${JSON.stringify(parent)}); __btn('.picker-modal', 'Go').click()`,
  );
  check(
    "picker listed the parent",
    await waitFor(
      `[...document.querySelectorAll('.picker-modal .picker-entry')].some(e => e.textContent.includes('demo-repo'))`,
    ),
  );
  await evalJs("document.querySelector('.picker-modal .modal-actions .btn.primary').click()");
  check("picker closed on pick", await waitFor("!document.querySelector('.picker-modal')"));
  check(
    "parent field got the picked dir",
    (await evalJs("__input('home directory').value")) === parent,
  );

  // The first clone holds demo-repo, so type another folder and a name.
  await evalJs(`__set(__input('demo-repo'), 'ui-clone')`);
  await evalJs(`__set(__input('ui-clone'), 'UI Clone')`);
  check(
    "preview shows the final path",
    await waitFor(
      `document.querySelector('.modal .clone-preview')?.textContent.includes(${JSON.stringify(join(parent, "ui-clone"))})`,
    ),
    await evalJs("document.querySelector('.modal .clone-preview')?.textContent ?? ''"),
  );
  await evalJs("__btn('.modal', 'Clone').click()");
  check("dialog closed after the clone", await waitFor("!__btn('.modal', 'Clone from remote')", 15000));
  check(
    "cloned folder on disk",
    fs.existsSync(join(parent, "ui-clone", "README.md")),
  );
  check(
    "workspace appears in the tree",
    await waitFor(
      `[...document.querySelectorAll('.tree-label')].some(e => e.textContent.trim() === 'UI Clone')`,
      10000,
    ),
  );
  const after = (await sb.api("/api/workspaces")).workspaces;
  const uiWs = after.find((w) => w.name === "UI Clone");
  check("UI workspace registered at the clone", uiWs?.root_path === join(parent, "ui-clone"), uiWs);

  await chrome.send("Target.closeTarget", { targetId: page.targetId }).catch(() => {});
  chrome.ws.close();
  return report("Clone from remote creates the folder, clones, and registers the workspace");
}

main()
  .then((pass) => {
    sb.cleanup();
    process.exit(pass ? 0 : 1);
  })
  .catch((e) => {
    console.error(e);
    sb.cleanup();
    process.exit(1);
  });
