// Headless-Chrome proof that one Jobs button at the top of the page stands for
// the queues of all hosts, and that the view shows the one that is picked in it
// (docs/job-queue.md → The Jobs view, JOBS-UI).
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/jobs-hosts-view-test.mjs [folder for screenshots]
//
// Needs Linux with a running user systemd manager; it is skipped elsewhere.
// Three daemons in sandboxes: two with a queue of their own, one without. Jobs
// here only sleep.

import fs from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, sleep } from "./lib/testenv.mjs";
import { jobsView, needSystemd, queueOf, until } from "./lib/jobs.mjs";

needSystemd();
const shots = process.argv[2];
const { check, report } = checker();
const [here, box, bare] = [await createSandbox("asm-hosts-a"), await createSandbox("asm-hosts-b"), await createSandbox("asm-hosts-c")];
const [hereQ, boxQ] = [queueOf(here), queueOf(box)];
const daemonEnv = (sb) => ({
  XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
  ASM_JOBS_DIR: join(sb.tmp, "jobs"),
  ASM_JOBS_RESERVE_RAM: "512M",
  ASM_JOBS_TTL_MIN: "1s",
  ASM_JOBS_REVIEW_WAIT: "1s",
});

async function main() {
  await Promise.all([
    here.startAppDaemon("daemon", daemonEnv(here)),
    box.startDaemon("daemon", daemonEnv(box)),
    // A setting that can't be read turns the queue off.
    bare.startDaemon("daemon", { ...daemonEnv(bare), ASM_JOBS_RESERVE_RAM: "much" }),
  ]);
  const chrome = await here.startChrome();
  const page = await chrome.openPage(`${here.http}/`);
  const { S, evalJs, waitFor } = page;
  const size = (width, height, mobile) => S("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile });
  await size(1280, 800, false);
  const shot = async (name) => {
    if (!shots) return;
    fs.mkdirSync(shots, { recursive: true });
    const { data } = await S("Page.captureScreenshot", { format: "png" });
    fs.writeFileSync(join(shots, `${name}.png`), Buffer.from(data, "base64"));
  };
  const escape = () => S("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
  await evalJs(`localStorage.setItem("asm.daemons", JSON.stringify([
    { id: "local", baseUrl: "", token: null, label: "This machine", connected: true },
    { id: "bare", baseUrl: ${JSON.stringify(bare.http)}, token: null, label: "bare", connected: true },
    { id: "box", baseUrl: ${JSON.stringify(box.http)}, token: null, label: "box-b", connected: true },
  ])), 1`);
  await S("Page.reload", {});
  await sleep(300);
  await waitFor("document.readyState === 'complete' && document.querySelectorAll('.tree-node.lvl0').length === 3");
  const { MODAL, card } = await jobsView(page, check);
  const BUTTON = "document.querySelector('.jobs-btn')";
  const PICK = "document.querySelector('.jobs-host')";
  const options = () => evalJs(`[...${PICK}.options].map((o) => o.text)`);
  const pick = (id) => evalJs(`(() => { const s = ${PICK}; s.focus(); s.value = "${id}"; s.dispatchEvent(new Event("change", { bubbles: true })); })(), 1`);
  const shows = (id) => waitFor(`!!${MODAL} && ${PICK}.value === "${id}"`);

  // ---- where it is ----
  check("the Jobs button is at the top, by Deck and Manage", await waitFor(`!!${BUTTON} && ${BUTTON}.parentElement === document.querySelector('.topbar .deck-mode-link').parentElement && ${BUTTON}.parentElement.contains(document.querySelector('.topbar .manage-btn'))`));
  check("…once, and not on the hosts' rows", await evalJs("document.querySelectorAll('.jobs-btn').length === 1"));
  hereQ.run(["--name", "mine"], ["sleep", "120"]);
  boxQ.run(["--name", "far-1"], ["sleep", "120"]);
  boxQ.run(["--name", "far-2"], ["sleep", "120"]);
  check("it counts the jobs of all hosts", await waitFor(`${BUTTON}.innerText.trim() === '3'`));
  check("…and says so", await evalJs(`${BUTTON}.getAttribute("aria-label") === "Jobs: 3 running, 0 waiting"`), await evalJs(`${BUTTON}.getAttribute("aria-label")`));
  await shot("1-button");

  // ---- picking a host ----
  await evalJs(`${BUTTON}.click(), 1`);
  check("it opens on the first host", (await shows("local")) && (await waitFor(`!!${card("mine")}`)));
  const listed = await options();
  check("the picker has the hosts with a queue, and how much is in each", listed.join("|") === "This machine · 1 running, 0 waiting|box-b · 2 running, 0 waiting", listed.join("|"));
  await shot("2-first");
  await pick("box");
  check("another host's queue takes its place", (await waitFor(`!!${card("far-1")} && !!${card("far-2")}`)) && (await evalJs(`!${card("mine")}`)));
  check("…and the picker keeps the focus", await evalJs(`document.activeElement === ${PICK}`));
  await shot("3-other");
  await evalJs(`J.button(${MODAL}, "Hold all")?.click(), 1`);
  const held = async (sb) => (await sb.api("/api/jobs")).held_all;
  check("what is done there is done to that host's queue", !!(await until(() => held(box), 5000)) && !(await held(here)), await evalJs("J.text().slice(0, 300)"));
  await evalJs("document.getElementById('jobs-tab-metrics').click(), 1");
  await pick("local");
  check("the open tab stays open for the next host", (await shows("local")) && (await evalJs("document.getElementById('jobs-tab-metrics').ariaSelected === 'true'")));
  await pick("box");
  await shows("box");
  await escape();
  check("Escape closes it", await waitFor(`!${MODAL}`));
  await evalJs(`${BUTTON}.click(), 1`);
  check("it opens again on the host that was looked at last", await shows("box"));
  await escape();

  // ---- a host that needs the user ----
  hereQ.run(["--name", "forgotten", "--ttl", "1s"], ["sleep", "120"]);
  check("it is marked when one of the queues needs the user", await waitFor(`${BUTTON}.classList.contains('needs')`, 20000));
  await evalJs(`${BUTTON}.click(), 1`);
  check("…and then opens on that one", await shows("local"));
  check("…which the picker marks too", (await options())[0].endsWith("· 1 needs you"), (await options()).join("|"));
  await shot("4-needs");
  await escape();

  // ---- a phone ----
  await size(360, 740, true);
  // The notice lies over the header.
  await evalJs("document.querySelector('.job-notice .btn:not(.primary)')?.click(), 1");
  check("on a phone it is in the header of the list", await waitFor(`!!document.querySelector('.panel.sessions .panel-header .jobs-btn') && document.querySelectorAll('.jobs-btn').length === 1`));
  const inside = (of) => evalJs(`[...document.querySelectorAll(${JSON.stringify(of)})].every((e) => { const r = e.getBoundingClientRect(); return r.width > 0 && r.left >= 0 && r.right <= innerWidth; })`);
  check("…which still fits", await inside(".panel-header button, .panel-header span"));
  await shot("5-phone");
  await evalJs(`${BUTTON}.click(), 1`);
  await shows("local");
  check("…and so does the picker, beside the button that closes the view", await inside(".jobs-modal .modal-title > *"));
  await shot("6-phone-view");

  chrome.ws.close();
  return report("the job queues of several hosts");
}

main()
  .catch((e) => {
    console.error(e);
    return false;
  })
  .then(async (pass) => {
    // Jobs outlive the daemon that started them.
    await Promise.all([hereQ.clear(), boxQ.clear()]);
    for (const sb of [here, box, bare]) sb.cleanup();
    process.exit(pass ? 0 : 1);
  });
