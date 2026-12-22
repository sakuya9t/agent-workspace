// Refresh pi's stored model catalogs and print the models it can use now.
//
// The daemon loads this into a one-off pi (see `refresh_pi_models` in
// builtin.rs) as:
//
//   pi --no-extensions -e pi_models.js --list-models
//
// It is written as an extension only to reach pi's own SDK, whichever way pi
// was installed. pi's CLI has no command that does this: `--list-models` reads
// the stored catalogs without checking them, and `pi update --models` skips the
// providers that extensions add (Ollama Cloud, for one).
//
// The user's extensions are loaded here, so that their providers register, but
// no session is started: their `session_start` handlers never run.
import { writeSync } from "node:fs";
import {
  createAgentSessionServices,
  getAgentDir,
  SettingsManager,
} from "@earendil-works/pi-coding-agent";

// pi's own bound for a catalog refresh.
const REFRESH_TIMEOUT_MS = 15_000;

export default async function () {
  const cwd = process.cwd();
  const agentDir = getAgentDir();
  const { modelRuntime } = await createAgentSessionServices({
    cwd,
    agentDir,
    settingsManager: SettingsManager.create(cwd, agentDir, { projectTrusted: false }),
  });
  // `force` skips the hours-long freshness window providers keep, which would
  // hide a model released since. `allowNetwork` is left to pi, so PI_OFFLINE
  // still holds.
  const { errors } = await modelRuntime.refresh({
    force: true,
    signal: AbortSignal.timeout(REFRESH_TIMEOUT_MS),
  });
  // Ordered as `pi --list-models` prints them, which is what this list replaces.
  const models = [...(await modelRuntime.getAvailable())].sort(
    (a, b) => a.provider.localeCompare(b.provider) || a.id.localeCompare(b.id),
  );
  // A refresh can renew an OAuth login. Exiting before the new token is written
  // would leave only the spent one on disk.
  await modelRuntime.settled?.();
  const report = {
    asm_pi_models: models.map((m) => ({ provider: m.provider, id: m.id })),
    errors: [...errors].map(([provider, e]) => ({ provider, message: e.message })),
  };
  // Straight to the descriptor: `process.exit` would drop a buffered write.
  writeSync(1, `\n${JSON.stringify(report)}\n`);
  process.exit(0);
}
