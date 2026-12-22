// End-to-end verification that the New-session dialog brings pi's model list up
// to date from its providers, and that session usage names the provider it is for.
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/pi-models-refresh-test.mjs
//
// Hermetic: pi runs against a throwaway agent dir whose only provider comes from
// an extension written here, so there is no network, login or real ~/.pi in it.
// An extension provider is the case that matters: `pi --list-models` never asks
// it for anything, and `pi update --models` doesn't know it exists.
//
// Skipped (as a pass) on a host without pi.

import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, sleep } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-pi-models");

const agentDir = join(sb.tmp, "pi-agent");
const storePath = join(agentDir, "models-store.json");
const startedMark = join(sb.tmp, "session-started");
const REFRESH_MS = 1500;

/** A provider that takes a moment to answer, and then has a newer list. */
const EXTENSION = `
import { writeFileSync } from "node:fs";
const model = (id) => ({
  id, name: id, reasoning: false, input: ["text"],
  cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
  contextWindow: 1000, maxTokens: 100,
});
const identity = { provider: "asm-test", api: "openai-completions", baseUrl: "http://127.0.0.1:9/v1" };
export default function (pi) {
  pi.registerProvider("asm-test", {
    name: "ASM test", baseUrl: identity.baseUrl, apiKey: "unused",
    api: identity.api, models: [model("old")],
    async refreshModels(context) {
      if (!context.allowNetwork) return context.stored?.models ?? [model("old")];
      await new Promise((r) => setTimeout(r, ${REFRESH_MS}));
      const fresh = ["kept", "new"].map(model);
      await context.publish({
        persist: { models: fresh.map((m) => ({ ...m, ...identity })), checkedAt: Date.now() },
      });
      return fresh;
    },
  });
  // The refresh must not start a session on the user's behalf.
  pi.on("session_start", () => {
    writeFileSync(${JSON.stringify(startedMark)}, "");
  });
}
`;

function seedAgentDir() {
  mkdirSync(join(agentDir, "extensions"), { recursive: true });
  writeFileSync(join(agentDir, "extensions", "asm-test.ts"), EXTENSION);
  writeFileSync(
    join(agentDir, "settings.json"),
    JSON.stringify({ defaultProvider: "asm-test", defaultModel: "kept" }),
  );
  const stored = ["gone", "kept"].map((id) => ({
    id, name: id, reasoning: false, input: ["text"],
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow: 1000, maxTokens: 100,
    provider: "asm-test", api: "openai-completions", baseUrl: "http://127.0.0.1:9/v1",
  }));
  // Checked just now, so that only a forced refresh asks again.
  writeFileSync(storePath, JSON.stringify({ "asm-test": { models: stored, checkedAt: Date.now() } }));
}

const ids = (m) => m.models.map((x) => x.id).join(" ");
const storedIds = () =>
  JSON.parse(readFileSync(storePath, "utf8"))["asm-test"].models.map((m) => m.id).join(" ");

const HELPERS = `
  const selFor = (labelText) => {
    let el = [...document.querySelectorAll('.modal .form-label')].find(x => x.textContent === labelText);
    while (el && el.tagName !== 'SELECT') el = el.nextElementSibling;
    return el;
  };
  const setSel = (labelText, val) => {
    const el = selFor(labelText);
    Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(el, val);
    el.dispatchEvent(new Event('change', { bubbles: true }));
  };
  const refreshing = () => !!document.querySelector('.model-refreshing')?.textContent;
  const options = () => [...(selFor('Model')?.options ?? [])].map(o => o.value).filter(v => v.startsWith('asm-test/')).join(' ');
`;
const inPage = (body) => `(() => { ${HELPERS} ${body} })()`;

async function main() {
  seedAgentDir();
  await sb.startAppDaemon("daemon", { PI_CODING_AGENT_DIR: agentDir });

  const { plugins } = await sb.api("/api/plugins");
  if (!plugins.some((p) => p.id === "pi" && p.available)) {
    console.log("(pi not installed — skipping)");
    return;
  }

  // ---------- the dialog: stored list first, then the current one ----------

  const chrome = await sb.startChrome();
  const { evalJs, waitFor } = await chrome.openPage(`${sb.http}/`);
  const NEW_BTN =
    "[...document.querySelectorAll('button.btn.primary')].find(x => (x.textContent || '').includes('New'))";
  check("the app rendered its New-session button", await waitFor(`!!(${NEW_BTN})`));
  await evalJs(`(${NEW_BTN}).click()`);
  await waitFor("!!document.querySelector('.modal')");
  await evalJs(inPage("setSel('Agent', 'pi');"));

  check(
    "the stored list is offered at once, while the refresh runs",
    await waitFor(inPage(
      "return options() === 'asm-test/gone asm-test/kept' && refreshing();",
    )),
    await evalJs(inPage("return options();")),
  );
  await evalJs(inPage("setSel('Model', 'asm-test/gone');"));

  check(
    "the refreshed list replaces it without reopening the dialog",
    await waitFor(inPage(
      "return options().startsWith('asm-test/kept asm-test/new') && !refreshing();",
    )),
    await evalJs(inPage("return options();")),
  );
  check(
    "a model picked before the refresh dropped it stays selected and visible",
    (await evalJs(inPage("return selFor('Model').value;"))) === "asm-test/gone",
  );

  // ---------- the host: pi's own store was updated ----------

  check("pi's stored list was updated on the host", storedIds() === "kept new", storedIds());

  const listed = (await sb.api("/api/plugins/pi/models")).models;
  check("the plain list now answers from the updated store", ids(listed) === "asm-test/kept asm-test/new", ids(listed));
  check("pi's list is marked refreshable", listed.refreshable === true);
  check("pi's default model is still named", listed.default === "asm-test/kept", String(listed.default));

  const t0 = Date.now();
  const again = (await sb.api("/api/plugins/pi/models/refresh", { method: "POST" })).models;
  check(
    "a second refresh right after reuses the first",
    ids(again) === "asm-test/kept asm-test/new" && Date.now() - t0 < REFRESH_MS,
    `${Date.now() - t0}ms`,
  );

  check("refreshing started no pi session", !existsSync(startedMark));

  // ---------- other agents ----------

  const claude = (await sb.api("/api/plugins/claude/models")).models;
  check("an agent without a stored list isn't refreshable", claude.refreshable === false);
  const shell = (await sb.api("/api/plugins/shell/models/refresh", { method: "POST" })).models;
  check("refreshing an agent without models is harmless", shell.supported === false);

  // ---------- usage: a provider without a known endpoint ----------

  const cwd = join(sb.tmp, "work");
  mkdirSync(cwd);
  const { session } = await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({ agent_plugin_id: "pi", cwd }),
  });
  const { usage } = await sb.api(`/api/sessions/${session.id}/usage`);
  check(
    "usage says why a provider's remaining usage isn't shown",
    usage.available === false && /asm-test/.test(usage.note ?? ""),
    JSON.stringify(usage.note),
  );
  // The control for "refreshing started no pi session": a real one does leave it.
  for (let i = 0; i < 50 && !existsSync(startedMark); i++) await sleep(200);
  check("…while a real pi session runs the extension's session_start", existsSync(startedMark));
  await sb.api(`/api/sessions/${session.id}/stop?force=true`, { method: "POST" });
}

try {
  await main();
} catch (e) {
  check("test ran without throwing", false, String(e));
} finally {
  await sleep(200);
  sb.cleanup();
  report("pi model refresh");
}
