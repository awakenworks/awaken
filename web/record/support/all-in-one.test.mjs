import assert from "node:assert/strict";
import test from "node:test";
import { initializeRecordingInstallation, recordingServiceEnvironment, releaseBinary } from "./all-in-one.mjs";

test("service startup strips ambient provider secrets without mutating the recorder environment", () => {
  // Decision rules: API_KEY/ACCESS_TOKEN/Google credential causes -> removed;
  // ordinary runtime configuration -> retained; source environment -> unchanged.
  const source = {
    DEEPSEEK_API_KEY: "test-only", ANTHROPIC_API_KEY: "test-only", // awaken-allow(secret): synthetic fixture
    CLOUD_ACCESS_TOKEN: "test-only", GOOGLE_APPLICATION_CREDENTIALS: "/test-only", // awaken-allow(secret): synthetic fixture
    PATH: "/usr/bin", BACKEND_URL: "http://127.0.0.1:23083",
  };
  assert.deepEqual(recordingServiceEnvironment(source), {
    PATH: "/usr/bin", BACKEND_URL: "http://127.0.0.1:23083",
  });
  assert.equal(source.DEEPSEEK_API_KEY, "test-only");
});

test("release artifact resolution has one explicit precedence", () => {
  // Causes: explicit executable > shared target > default target. Effects:
  // exactly one optimized executable path; never silently fall back to debug.
  assert.equal(releaseBinary("/repo", {}), "/repo/target/release/awaken");
  assert.equal(releaseBinary("/repo", { CARGO_TARGET_DIR: "/build" }), "/build/release/awaken");
  assert.equal(releaseBinary("/repo", { AWAKEN_RECORD_RELEASE_BINARY: "/custom/awaken", CARGO_TARGET_DIR: "/build" }), "/custom/awaken");
});

test("fresh recording installation runs one bounded explicit migration", async () => {
  // Causes: launcher owns a fresh root, binary/config are exact. Effects:
  // migration precedes startup; immutable ambient environment is sanitized;
  // no runtime flags or legacy adoption are supplied. Restarts do not call it.
  const calls = [];
  await initializeRecordingInstallation({
    binary: "/bin/awaken", config: "/isolated/deployment.toml", root: "/isolated",
    environment: { DEEPSEEK_API_KEY: "test-only", PATH: "/usr/bin" }, // awaken-allow(secret): synthetic fixture
  }, async (...args) => { calls.push(args); });
  assert.equal(calls.length, 1);
  const [binary, args, options] = calls[0];
  assert.equal(binary, "/bin/awaken");
  assert.deepEqual(args, ["database", "migrate", "--config", "/isolated/deployment.toml", "--initialize-installation", "--initialization-reference", "isolated-recording-installation"]);
  assert.equal(options.cwd, "/isolated");
  assert.deepEqual(options.env, { PATH: "/usr/bin" });
  assert.equal(options.timeout, 30_000);
  assert.equal(options.killSignal, "SIGKILL");
});

test("installation failure propagates instead of becoming a successful startup", async () => {
  // Failure trigger: migration rejects or times out. Effect: caller sees the
  // original rejection and cannot progress to readiness or video publication.
  const failure = new Error("installation mismatch");
  await assert.rejects(initializeRecordingInstallation({
    binary: "/bin/awaken", config: "/isolated/deployment.toml", root: "/isolated", environment: {},
  }, async () => { throw failure; }), (error) => error === failure);
});
