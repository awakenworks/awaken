// Production composition E2E for a config-plane-selected ACP CLI in the Docker
// sandbox tier. Unlike managed_container_agent_e2e.mjs (the fixed newline-wire
// seam), this starts the aggregated `awaken` binary and proves that one resolved
// run projects its model access, ACP MCP delivery, and File binding into the same
// process-as-container launch.

import assert from 'node:assert/strict';
import { sqliteRows } from './sqlite.mjs';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import Anthropic, { toFile } from '@anthropic-ai/sdk';
import { waitForVerifiedAcpCapability } from './fixtures/acp_capability.mjs';
import { startCalcFixture } from './fixtures/mcp_calc_fixture.mjs';
import { ensureCanonicalSandboxImage } from './fixtures/sandbox_image.mjs';
import { closeHttpServer } from './http_server.mjs';
import { automatedAllInOneArgs } from './awaken_cli_args.mjs';
import { AWAKEN_BIN_ENV, cargoExecutable } from './cargo_binary.mjs';
import {
  dbFilePath,
  FILES_BETA,
  initializeE2EInstallation,
  listManagedSessionEvents,
  readIdentityFile,
  waitForSessionEventReceipt,
  waitForValue,
} from './harness.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const PORT = Number(process.env.E2E_PORT ?? 38513);
const TMP = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-acp-projected-container-'));
const STORAGE = path.join(TMP, 'storage');
const IMAGE = `awaken-acp-projected-e2e:${process.pid}`;
const BASE_IMAGE = process.env.AWAKEN_TEST_SESSION_IMAGE ?? 'awaken-sandbox:session-e2e';
const BETAS = ['managed-agents-2026-04-01', FILES_BETA];
const MCP_TOKEN = 'projected-container-mcp-token'; // awaken-allow(secret): (fixture)
let WORKSPACE;
const SEAL_KEY = '00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff';
const AGENT = 'projected-container-agent';

function dockerAvailable() {
  return spawnSync('docker', ['version'], { stdio: 'ignore' }).status === 0;
}

function fixtureContainerIds() {
  const result = spawnSync(
    'docker',
    ['ps', '--all', '--quiet', '--filter', `ancestor=${IMAGE}`],
    { encoding: 'utf8' },
  );
  assert.equal(result.status, 0, result.stderr);
  return result.stdout.trim().split(/\s+/u).filter(Boolean).sort();
}

function agentWithMcpServer(server) {
  return {
    id: AGENT,
    type: 'agent_with_overrides',
    mcp_servers: [server],
    tools: [{
      type: 'mcp_toolset',
      mcp_server_name: server.name,
      default_config: {
        enabled: true,
        permission_policy: { type: 'always_allow' },
      },
    }],
  };
}

function buildFixtureImage() {
  ensureCanonicalSandboxImage({
    engine: 'docker',
    image: BASE_IMAGE,
    repoRoot: ROOT,
    // The current-image check stages a release Hand through the host's shared
    // Cargo admission queue before build.sh can apply its build deadline.
    timeoutMs: 3_600_000,
  });
  const context = path.join(TMP, 'image');
  fs.mkdirSync(context, { recursive: true });
  fs.writeFileSync(path.join(context, 'Dockerfile'), `FROM ${BASE_IMAGE}
USER root
COPY gemini /usr/local/bin/gemini
RUN chmod 0555 /usr/local/bin/gemini
USER 10001
`);
  fs.writeFileSync(path.join(context, 'gemini'), `#!/bin/sh
set -eu
mcp=no
while IFS= read -r line; do
  id="$(printf '%s' "$line" | sed -n 's/.*"id":\\([0-9][0-9]*\\).*/\\1/p')"
  # MCP delivery is a negotiated ACP-wire fact; its exact request phase belongs
  # to the canonical protocol codec and may be initialize or session/new.
  case "$line" in *container-fixture*) mcp=yes ;; esac
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"promptCapabilities":{"embeddedContext":true},"mcpCapabilities":{"http":true}}}}\\n' "$id" ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"container-projected-session","modes":{"currentModeId":"code","availableModes":[{"id":"code","name":"Code"}]},"configOptions":[]}}\\n' "$id" ;;
    *'"method":"session/prompt"'*)
      mounted=no
      test "$(cat /mnt/session/uploads/workspace/container-input.txt 2>/dev/null || true)" = CONTAINER_INPUT_OK && mounted=yes
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"container-projected-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"CONTAINER_PROJECTED base=%s model=%s key=%s file=%s mcp=%s home=%s"}}}}\\n' \
        "$GOOGLE_GEMINI_BASE_URL" "$GEMINI_MODEL" "$(printf %s "$GEMINI_API_KEY" | cut -c1-6)" "$mounted" "$mcp" "$GEMINI_CLI_HOME"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\\n' "$id"
      exit 0 ;;
  esac
done
`);
  // The selected Buildx builder may use the docker-container driver, which
  // cannot resolve the daemon-local canonical base image. The default builder
  // shares that image store, and --load makes the fixture available to runtime.
  execFileSync('docker', [
    'buildx', 'build', '--builder', 'default', '--load', '--quiet',
    '--tag', IMAGE, context,
  ], {
    cwd: ROOT,
    stdio: ['ignore', 'ignore', 'inherit'],
  });
}

function awakenBin() {
  // C1 an exact prebuilt artifact is supplied -> reuse its bytes; C2 absent
  // -> build this scenario's container-docker target. Both rules run the same
  // production container assertions, including credential refusal and MCP.
  return cargoExecutable({
    cwd: ROOT,
    packageName: 'awaken-cli',
    targetName: 'awaken',
    features: ['container-docker'],
    prebuiltEnvironmentName: AWAKEN_BIN_ENV,
    // Another E2E may rebuild target/debug/awaken without this feature before
    // spawn; launch an exact copy of the bytes this build produced.
    snapshotDestination: path.join(TMP, 'bin', 'awaken'),
  });
}

// Session delete disposes the Session's sandbox asynchronously, and the
// sandbox deliberately survives server shutdown for crash recovery. Stopping
// the server before disposal settles therefore strands a live container.
async function deleteSessionAndAwaitDisposal(client, sessionId, created, label) {
  await client.beta.sessions.delete(sessionId, { betas: BETAS });
  return waitForValue(() => {
    const live = new Set(fixtureContainerIds());
    return created.filter((id) => live.has(id));
  }, (remaining) => remaining.length === 0, `${label}: Session delete to dispose its container`,
  { timeoutMs: 60_000, pollMs: 250 });
}

async function ready(child) {
  const deadline = Date.now() + 60_000;
  while (Date.now() < deadline) {
    const connected = await new Promise((resolve) => {
      const socket = net.createConnection({ host: '127.0.0.1', port: PORT });
      socket.once('connect', () => { socket.destroy(); resolve(true); });
      socket.once('error', () => { socket.destroy(); resolve(false); });
    });
    if (connected) return;
    if (child.exitCode !== null) throw new Error(`awaken exited with ${child.exitCode}`);
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error('awaken did not become ready');
}

async function stop(child) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  const exited = new Promise((resolve) => child.once('exit', resolve));
  child.kill('SIGINT');
  await exited;
}

async function listEvents(client, sessionId) {
  const events = [];
  for await (const event of client.beta.sessions.events.list(sessionId, { betas: BETAS })) {
    events.push(event);
  }
  return events;
}

function projectedTexts(events) {
  return events
    .filter((event) => event.type === 'agent.message')
    .flatMap((event) => event.content ?? [])
    .map((content) => content.text ?? '');
}

async function request(base, method, route, body) {
  const response = await fetch(`${base}${route}`, {
    method,
    headers: body === undefined ? {} : { 'content-type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const value = await response.json().catch(() => ({}));
  assert.ok(
    response.ok,
    `${method} ${route}: ${response.status} ${JSON.stringify(value)}`,
  );
  return value;
}

async function publishAgent(base, directoryUrl) {
  await request(base, 'POST', '/v1/config/provider-connections', {
    idempotency_key: 'acp-projected-container-provider-connection',
    workspace_id: WORKSPACE,
    provider_id: 'gemini',
    display_name: 'Gemini',
    dialect: 'gemini',
    base_url: `${directoryUrl}/v1beta/`,
    timeout_secs: 30,
    secret: 'persisted-container-key', // awaken-allow(secret): (fixture)
  });
  await request(base, 'PUT', `/v1/config/agents/${AGENT}`, {
    name: AGENT,
    model: 'container-upstream;provider=gemini;api=gemini;executor=acp:gemini',
    system: 'Exercise publication-pinned container ACP provisioning.',
    tools: [],
  });
  await request(base, 'POST', `/v1/config/agents/${AGENT}/publish`);
}

async function startModelDirectory() {
  const server = http.createServer((_request, response) => {
    response.writeHead(200, { 'content-type': 'application/json' });
    response.end(JSON.stringify({ models: [{ name: 'models/container-upstream' }] }));
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  const address = server.address();
  assert.ok(address && typeof address === 'object');
  return {
    url: `http://127.0.0.1:${address.port}`,
    close: () => closeHttpServer(server),
  };
}

async function main() {
  // Test design (container projection arms). Causes: C1=Docker is reachable;
  // C2=the publication pins an ACP/model plus Environment resources; C3=MCP is
  // anonymous or credentialed without a proven no-bypass path; C4=the canonical
  // stage aggregate explicitly requires its container substrate. Effects:
  // E1=!C1&&!C4 skips without claiming compatibility; E2=C1+C2 realizes the
  // pinned container and preserves File/Memory/Repository/tool projections;
  // E3=C3 either runs the anonymous endpoint or fails closed before launch;
  // E4=!C1+C4 fails so the aggregate cannot count a skip as coverage.
  // Constraints/invariant: immutable publication/resource identity and the
  // container boundary remain authoritative across every arm.
  // Decision rules: D0a=!C1&&!C4=>E1; D0b=!C1+C4=>E4;
  // D1=C1+C2+anonymous=>E2; D2=C1+C2+unsafe credential path=>E3.
  if (!dockerAvailable()) {
    fs.rmSync(TMP, { recursive: true, force: true });
    if (process.env.AWAKEN_E2E_REQUIRE_CONTAINER === '1') {
      throw new Error('required Docker runtime is unavailable');
    }
    console.log('E2E SKIP: no reachable Docker daemon.');
    return;
  }
  buildFixtureImage();
  fs.mkdirSync(STORAGE, { recursive: true });
  const binary = awakenBin();
  const fixture = await startCalcFixture(MCP_TOKEN);
  const anonymousFixture = await startCalcFixture('unused-container-anonymous-token', {
    allowAnonymous: true,
  });
  const directory = await startModelDirectory();
  const environment = { ...process.env };
  for (const key of [
    'AWAKEN_ACP_ARGV',
    'AWAKEN_ACP_GATEWAY_URL',
    'AWAKEN_ACP_LEASE_TOKEN',
    'GEMINI_API_KEY',
  ]) delete environment[key];
  const configPath = path.join(TMP, 'config.toml');
  fs.writeFileSync(configPath, [
    `data_dir = ${JSON.stringify(STORAGE)}`,
    `bind = ${JSON.stringify(`127.0.0.1:${PORT}`)}`,
    `control_seal_key = ${JSON.stringify(SEAL_KEY)}`,
    // Rule A1 mirrors the local projection test: IAM is an orthogonal suite;
    // this one isolates container ACP capability and resource realization.
    'identity_mode = "no-login"',
    'sandbox_tier = "docker"',
    `container_image = ${JSON.stringify(IMAGE)}`,
    'acp_clis = ["gemini"]',
  ].join('\n'));
  const childEnvironment = {
    ...environment,
    // Non-secret ambient values are discovery hints only. Provider API keys
    // are deliberately absent because production rejects them at startup;
    // the published endpoint, model, and credential revision below must be
    // the realized runtime inputs.
    GOOGLE_GEMINI_BASE_URL: 'http://ambient-container.invalid/v1',
    GEMINI_MODEL: 'environment-fallback-must-not-win',
  };
  initializeE2EInstallation(childEnvironment, { binary, configPath });
  const server = spawn(binary, automatedAllInOneArgs('--config', configPath), {
    env: childEnvironment,
    stdio: ['ignore', 'ignore', 'inherit'],
  });
  let client;
  let session;
  let secureSession;
  let beforeProjected = [];

  try {
    await ready(server);
    WORKSPACE = readIdentityFile(STORAGE, 'platform-workspace-id');
    const base = `http://127.0.0.1:${PORT}`;
    // Publication readiness cause/effect table:
    // R1 port ready + no negotiated heartbeat -> publish rejects stale/absent proof;
    // R2 port ready + exact negotiated heartbeat -> publication may resolve.
    // The helper owns the common observation loop used by every ACP projection E2E.
    await waitForVerifiedAcpCapability(base, 'gemini');
    await publishAgent(base, directory.url);
    client = new Anthropic({
      apiKey: 'e2e-dummy',
      baseURL: base,
    });
    const environmentResource = await client.beta.environments.create({
      name: `projected-container-${process.pid}`,
      config: {
        type: 'cloud',
        networking: { type: 'unrestricted' },
        // Environment owns networking. The typed deployment independently selects
        // the Docker realization tier; the public Environment DTO does not duplicate
        // private sandbox-policy fields.
      },
      betas: BETAS,
    });
    const file = await client.beta.files.upload({
      file: await toFile(Buffer.from('CONTAINER_INPUT_OK'), 'container-input.txt'),
      betas: BETAS,
    });
    const vault = await client.beta.vaults.create({
      display_name: 'Projected container MCP vault',
      betas: BETAS,
    });
    await client.beta.vaults.credentials.create(vault.id, {
      type: 'mcp_oauth',
      mcp_server_url: fixture.url,
      access_token: MCP_TOKEN,
      betas: BETAS,
    });
    // Cause/effect graph / decision table for the built-in Docker provider:
    // C1=credential selected; C2=substitution; C3=no-bypass network enforcement;
    // C4=create retains the initial User Event and selects Run-driven realization;
    // C5=the failed realization records its exact claimed source Run.
    // C1 + !(C2 && C3) + C4 -> D1 durably admit the exact command, then mark it
    //                              processed at the failed Run's durable terminal
    //                              anchor while permanent Worker custody failure
    //                              settles/terminates before container launch;
    //                              C5 pins the sole public error to that Run.
    // !C1              -> D2 inject the anonymous MCP endpoint normally.
    //
    // | Rule | credential | substitution + no-bypass | input at create | result             |
    // | D1   | yes        | no                       | yes             | claimed Run; exact receipt; terminal-processed; one error + terminal; no launch |
    // | D2   | no         | n/a                      | later input     | launch + MCP config |
    // FMECA: rolling D1 back into an HTTP error erases the committed Session
    // command. The accepted receipt plus permanent terminal projection proves
    // no container was launched without adding another activation path.
    // Empty public creation can schedule Run-free preparation (ADR-0075).
    // Create with the input already retained to fix D1's Run-driven precondition.
    const secureInput = 'must fail before container launch';
    const beforeRejectedRealization = fixtureContainerIds();
    secureSession = await client.beta.sessions.create({
      agent: agentWithMcpServer({
        name: 'container-fixture-secure',
        type: 'url',
        url: fixture.url,
      }),
      environment_id: environmentResource.id,
      vault_ids: [vault.id],
      initial_events: [{ type: 'user.message', content: [{ type: 'text', text: secureInput }] }],
      betas: BETAS,
    });
    // History may first observe this receipt after processing. Use the same
    // receipt's committed Run failure and terminal suffix to prove settlement.
    const isSecureInitialEvent = (event) => event.type === 'user.message'
      && event.content?.some((block) => block.type === 'text' && block.text === secureInput);
    const acceptedSecure = await waitForValue(
      async () => (await listManagedSessionEvents(client, secureSession.id, BETAS)).find(isSecureInitialEvent),
      (event) => typeof event?.id === 'string',
      'D1 exact initial User Event in the Session history',
    );
    const secureObservation = await waitForSessionEventReceipt(
      client,
      secureSession.id,
      acceptedSecure.id,
      BETAS,
      ({ delta }) => ['session.error', 'session.thread_status_idle',
        'session.thread_status_terminated', 'session.status_terminated']
        .every((type) => delta.some((event) => event.type === type)),
      'the credential-custody failure to reach its complete durable terminal projection',
      { timeoutMs: 30_000 },
    );
    const secureEvents = secureObservation.events;
    const retainedSecure = secureObservation.receiptEvent;
    assert.equal(secureEvents.filter(isSecureInitialEvent).length, 1, 'D1 retains one initial User Event');
    assert.equal(
      typeof retainedSecure?.processed_at,
      'string',
      'D1 durable history anchors the exact command to its failed Run terminal',
    );
    const secureErrors = secureEvents.filter((event) => event.type === 'session.error');
    const rows = sqliteRows(dbFilePath(STORAGE, 'sessions.db'),
      'SELECT aggregate_json FROM managed_session WHERE session_id=?', secureSession.id);
    assert.equal(rows.length, 1, 'D1 has one durable Session aggregate');
    const aggregate = JSON.parse(rows[0].aggregate_json).aggregate;
    if (secureErrors.length !== 1) {
      console.error('D1 source audit', JSON.stringify({
        status: aggregate.status,
        realization_progress: {
          failure_source_run_id: aggregate.realization_progress?.failure_source_run_id,
          failed_at_unix_ms: aggregate.realization_progress?.failed_at_unix_ms,
        },
      }));
    }
    assert.ok(
      typeof aggregate.realization_progress?.failure_source_run_id === 'string'
        && aggregate.realization_progress.failure_source_run_id.length > 0,
      'D1 durable failure names the claimed source Run before projecting its error',
    );
    assert.equal(secureErrors.length, 1, `D1 permanent custody failure projects exactly one error: ${JSON.stringify(secureErrors)}`);
    assert.ok(
      typeof secureErrors[0].error?.message === 'string' && secureErrors[0].error.message.length > 0,
      'D1 error retains a nonempty failure cause',
    );
    assert.equal(
      secureEvents.filter((event) => event.type === 'session.thread_status_idle').length,
      1,
      'D1 settles the failed root Run before terminal Session policy applies',
    );
    assert.equal(
      secureEvents.filter((event) => event.type === 'session.thread_status_terminated').length,
      1,
      'D1 terminates the exact root Thread once',
    );
    assert.ok(
      secureEvents.findIndex((event) => event.type === 'session.thread_status_idle')
        < secureEvents.findIndex((event) => event.type === 'session.thread_status_terminated'),
      'D1 root Thread settles before it is terminated',
    );
    assert.equal(
      secureEvents.filter((event) => event.type === 'session.status_terminated').length,
      1,
      'D1 terminates the Session once',
    );
    // D1's failed Run still closes its ordinary idle/usage ledger. Those facts
    // settle the admitted command; an end_turn or nonzero model tokens would
    // instead claim successful inference before the blocked container launch.
    const failedIdle = secureEvents.filter((event) => event.type === 'session.status_idle');
    assert.equal(failedIdle.length, 1, 'D1 failed Run settles once');
    assert.notEqual(failedIdle[0].stop_reason?.type, 'end_turn', 'D1 has no successful turn');
    assert.ok(secureEvents.filter((event) => event.type === 'session.usage')
      .every((event) => Number(event.usage?.input_tokens ?? 0) === 0
        && Number(event.usage?.output_tokens ?? 0) === 0), 'D1 consumes no model tokens');
    assert.ok(
      !secureEvents.some((event) => [
        'agent.message',
        'agent.mcp_tool_use',
        'agent.mcp_tool_result',
        'agent.tool_use',
        'agent.tool_result',
        'span.model_request_start',
        'span.model_request_end',
      ].includes(event.type)),
      `D1 no model/tool/success effect is fabricated: ${secureEvents.map((event) => event.type)}`,
    );
    assert.equal(
      (await client.beta.sessions.retrieve(secureSession.id, { betas: BETAS })).status,
      'terminated',
      'D1 permanent realization failure is durable after the accepted receipt',
    );
    assert.deepEqual(
      fixtureContainerIds(),
      beforeRejectedRealization,
      'D1: failed realization never creates a Docker container or reaches inference',
    );
    assert.equal(
      fixture.calls.length,
      0,
      'D1: Docker performs no authenticated MCP I/O without substitution/no-bypass proof',
    );
    session = await client.beta.sessions.create({
      agent: agentWithMcpServer({
        name: 'container-fixture-anonymous',
        type: 'url',
        url: anonymousFixture.url,
      }),
      environment_id: environmentResource.id,
      resources: [{
        type: 'file',
        file_id: file.id,
        mount_path: '/workspace/container-input.txt',
      }],
      betas: BETAS,
    });
    beforeProjected = fixtureContainerIds();
    // D2 receipt rule: C6 exact anonymous projected command receipt; E2 the
    // processed delta contains CONTAINER_PROJECTED; K1 no prior Session history
    // can satisfy the container/resource oracle. Decision D2+C6=>launch+E2.
    const projectedReceipt = (await client.beta.sessions.events.send(session.id, {
      events: [{
        type: 'user.message',
        content: [{ type: 'text', text: 'exercise the projected container launch' }],
      }],
      betas: BETAS,
    })).data[0];
    const observed = await waitForSessionEventReceipt(
      client,
      session.id,
      projectedReceipt.id,
      BETAS,
      ({ delta }) => projectedTexts(delta).some((text) => text.includes('CONTAINER_PROJECTED')),
      'projected container ACP response',
      { timeoutMs: 60_000 },
    );
    const reply = projectedTexts(observed.delta).find((text) => text.includes('CONTAINER_PROJECTED'));
    assert.ok(
      reply,
      `the production projected container returned an ACP message: ${JSON.stringify(observed.events)}`,
    );
    assert.ok(
      reply.includes(`base=${directory.url}/v1beta/`),
      `the published provider endpoint beats ambient env: ${reply}`,
    );
    assert.match(reply, /model=container-upstream/u, 'the published upstream model beats ambient env');
    assert.ok(!reply.includes('ambient-container'));
    assert.ok(!reply.includes('environment-fallback-must-not-win'));
    assert.match(reply, /key=persis/u);
    assert.match(reply, /file=yes/u, 'the File binding was materialized in the container');
    assert.match(reply, /mcp=yes/u, 'the ACP session received the frozen MCP server list');
    assert.match(reply, /home=\/workspace\/\.acp-config/u);
    const created = fixtureContainerIds().filter((id) => !beforeProjected.includes(id));
    assert.ok(created.length > 0, 'D2 a new fixture container ran the projected launch');
    // D2 teardown: deleting the Session disposes its container before the
    // server stops, so a passing run leaves nothing behind.
    await deleteSessionAndAwaitDisposal(client, session.id, created, 'D2');
    session = undefined;

    console.log(
      'E2E PASS: production awaken projected publication-pinned model access, MCP, and File input into one Docker ACP run.',
    );
  } finally {
    await directory.close();
    // The production sandbox is Session-owned and deliberately survives server
    // shutdown for crash recovery. Dispose the Session while the server is live
    // so this E2E does not strand a container (and its writable layer) on either
    // success or an assertion failure.
    const serverLive = () => server.exitCode === null && server.signalCode === null;
    if (client && session && serverLive()) {
      const created = fixtureContainerIds().filter((id) => !beforeProjected.includes(id));
      await deleteSessionAndAwaitDisposal(client, session.id, created, 'failure teardown')
        .catch(() => {});
    }
    if (client && secureSession && serverLive()) {
      await client.beta.sessions.delete(secureSession.id, { betas: BETAS }).catch(() => {});
    }
    await stop(server).catch(() => {});
    await fixture.close();
    await anonymousFixture.close();
    // A failed run can leave containers of this fixture image behind (for
    // example an interrupted capability probe); remove exactly those.
    const leftovers = spawnSync('docker', ['ps', '--all', '--quiet', '--filter', `ancestor=${IMAGE}`],
      { encoding: 'utf8' }).stdout?.trim().split(/\s+/u).filter(Boolean) ?? [];
    if (leftovers.length > 0) spawnSync('docker', ['rm', '--force', ...leftovers], { stdio: 'ignore' });
    spawnSync('docker', ['image', 'rm', '--force', IMAGE], { stdio: 'ignore' });
    fs.rmSync(TMP, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error('E2E FAIL:', error);
  process.exitCode = 1;
});
