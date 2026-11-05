// The recording launchers own fresh, isolated installation roots. Initialization
// is an explicit one-time operator step; ordinary startup and restart stay exact-only.
import { execFile } from "node:child_process";
import { resolve } from "node:path";
import { promisify } from "node:util";

const execute = promisify(execFile);

export function releaseBinary(repository, environment = process.env) {
  return environment.AWAKEN_RECORD_RELEASE_BINARY?.trim()
    ? resolve(environment.AWAKEN_RECORD_RELEASE_BINARY)
    : resolve(repository, environment.CARGO_TARGET_DIR?.trim() || "target", "release", "awaken");
}

export function recordingServiceEnvironment(environment = process.env) {
  const serviceEnvironment = { ...environment };
  for (const name of Object.keys(serviceEnvironment)) {
    if (/(?:^|_)(?:API_KEY|ACCESS_TOKEN)$/i.test(name)
      || /^(?:GOOGLE_APPLICATION_CREDENTIALS|AZURE_OPENAI_API_KEY)$/i.test(name)) {
      delete serviceEnvironment[name];
    }
  }
  return serviceEnvironment;
}

export async function initializeRecordingInstallation({ binary, config, root, environment }, run = execute) {
  await run(binary, [
    "database", "migrate", "--config", config,
    "--initialize-installation", "--initialization-reference", "isolated-recording-installation",
  ], {
    cwd: root,
    env: recordingServiceEnvironment(environment),
    timeout: 30_000,
    killSignal: "SIGKILL",
    maxBuffer: 200_000,
  });
}
