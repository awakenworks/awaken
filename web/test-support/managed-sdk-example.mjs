// Test-only invocation of the ACTUAL displayed module and its canonical imports.
// No example template, Session builder or provider/model is implemented here.
import { createRequire } from "node:module";
import { readCommand, openManagedSession, managedConsolePath, observe } from "../../examples/application/support.mjs";

const Anthropic = createRequire(new URL("../../packages/managed-sdk-oracle/package.json", import.meta.url))("@anthropic-ai/sdk-current").default;
const AsyncFunction = Object.getPrototypeOf(async () => {}).constructor;
export { openManagedSession, managedConsolePath };

export function officialSdkWithFetch(fetch, onConstruct = () => undefined, Client = Anthropic) {
  return class extends Client {
    constructor(options) { onConstruct(); super({ ...options, fetch }); }
  };
}

export async function executeManagedSource(source, { env, fetch = globalThis.fetch, Client = Anthropic, positionals = [], timeoutMs } = {}) {
  // Only the two known canonical imports are supplied as real module bindings.
  // A missing/changed dependency is a syntax/import failure, never a fake SDK
  // or setup fallback. Callers supply rendered text, not a second template.
  const sdkImport = /^import Anthropic from ['"]@anthropic-ai\/sdk['"];\r?\n/m;
  const supportImport = /^import \{ readCommand, openManagedSession, managedConsolePath, observe \} from ['"]\.\/support\.mjs['"];\r?\n/m;
  if (!sdkImport.test(source) || !supportImport.test(source)) {
    throw new Error("The displayed module must include its actual SDK and support imports");
  }
  const body = source.replace(sdkImport, "").replace(supportImport, "");
  const run = new AsyncFunction("Anthropic", "readCommand", "openManagedSession", "managedConsolePath", "observe", "process", "console", body);
  const outputs = [], errors = [];
  let constructed = 0;
  const invocation = { env: { ...env } };
  const argv = process.argv, timeout = process.env.AWAKEN_TIMEOUT_MS, exitCode = process.exitCode;
  const log = console.log, error = console.error;
  try {
    // readCommand/observe deliberately use their real process/console owners.
    // Tests in each original owner are sequential. Restore ALL borrowed inputs
    // on success, unknown write, parser error and observation failure.
    process.argv = [process.execPath, "managed.mjs", ...positionals];
    process.exitCode = undefined;
    if (timeoutMs !== undefined) process.env.AWAKEN_TIMEOUT_MS = String(timeoutMs);
    console.log = (...values) => outputs.push(values);
    console.error = (...values) => errors.push(values);
    await run(officialSdkWithFetch(fetch, () => { constructed++; }, Client), readCommand, openManagedSession, managedConsolePath, observe, invocation, console);
    return { outputs, errors, constructed, exitCode: invocation.exitCode ?? process.exitCode };
  } finally {
    process.argv = argv;
    if (timeout === undefined) delete process.env.AWAKEN_TIMEOUT_MS;
    else process.env.AWAKEN_TIMEOUT_MS = timeout;
    process.exitCode = exitCode;
    console.log = log; console.error = error;
  }
}
