import { withoutAmbientProviderKeys } from '../../e2e/process_environment.mjs';
import { spawnProduction } from '../../e2e/harness.mjs';

// Browser startup decision rule: an owned empty root must be explicitly
// initialized before Serve; initialization failure must prevent readiness.
// Reuse the shared production fixture's I1-I5 rules and typed local/no-login
// deployment. Playwright readiness and the browser assertions exercise success;
// the installation harness tests own initialization failure and restart cases.
const dataDir = process.env.AWAKEN_E2E_OWNED_DATA_DIR;
if (!dataDir) throw new Error('browser backend requires its owned data directory');
if (process.env.AWAKEN_E2E_CARGO_TARGET_DIR) {
  process.env.CARGO_TARGET_DIR = process.env.AWAKEN_E2E_CARGO_TARGET_DIR;
}
// L1 live browser owns a provider key -> only config ingress may receive it;
// L2 production child -> canonical environment filter removes ambient keys.
// Live MCP browser acceptance proves setup+execution without bypassing this gate.
// Filesystem input scenarios choose the existing E2E substrate selector.
// The one deployment factory writes sandbox_tier; Local remains the default.
// Never relax read-only requirements to make a Workdir fixture eligible.
const fields = process.env.SESSION_ENVIRONMENT_TIER ? { sandbox_tier: process.env.SESSION_ENVIRONMENT_TIER } : {};
// D1 an explicit per-run log filter uses the existing harness stdout port;
// Playwright's own stdout/DEBUG option still controls reporter visibility.
// D2 ordinary runs stay quiet. No additional trace sink is installed.
const server = spawnProduction(dataDir, Number(process.env.AWAKEN_E2E_BACKEND_PORT), {
  fields,
  stdout: process.env.RUST_LOG ? 'inherit' : 'ignore',
}, withoutAmbientProviderKeys(process.env));
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => server.kill(signal));
}
server.on('error', (error) => { throw error; });
server.on('exit', (code) => { process.exitCode = code ?? 1; });
