// Helper scenarios for v1_release_candidate_coverage_e2e.mjs:
//   - `awaken doctor acp --json` descriptor & OAuth artifact schema projection
//   - Relative data_dir resolution & conflicting worker_kubernetes startup refusal
//   - Native `acp:agy` (_meta.antigravity.systemPrompt) + `acp:opencode` managed
//     provider config on fenced Namespace and Local Workdir sandboxes
//   - Docker container Worker isolated ACP probe cache + retry generation advance

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import Anthropic from '@anthropic-ai/sdk';
import { automatedAllInOneArgs } from '../awaken_cli_args.mjs';
import { cargoExecutable } from '../cargo_binary.mjs';
import { waitForVerifiedAcpCapability } from './acp_capability.mjs';
import { ensureCanonicalSandboxImage } from './sandbox_image.mjs';
import {
  availablePort,
  ensureProductionBuilt,
  initializeE2EInstallation,
  pass,
  readIdentityFile,
  spawnProduction,
  stopServer,
  waitForPort,
  waitForValue,
} from '../harness.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const BETAS = ['managed-agents-2026-04-01'];

function writeExecutable(dir, name, content) {
  const file = path.join(dir, name);
  fs.writeFileSync(file, content, { mode: 0o755 });
  return file;
}

function seedFakeAcpBinaries(binDir) {
  fs.mkdirSync(binDir, { recursive: true });
  writeExecutable(binDir, 'agy', `#!/bin/sh
case "$1" in
  --version) echo "agy 1.9.0"; exit 0 ;;
  models) echo "gemini-2.5-pro"; exit 0 ;;
esac
meta_seen=""
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\\([0-9][0-9]*\\).*/\\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false,"mcpCapabilities":{"http":true}}}}\\n' "$id" ;;
    *'"method":"session/new"'*)
      case "$line" in
        *'"antigravity"'*'"systemPrompt"'*) meta_seen="ANTIGRAVITY_META_OK" ;;
      esac
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-e2e-session","configOptions":[{"id":"model","name":"Model","type":"select","currentValue":"agy-default","options":[{"value":"agy-default","name":"Default"}]}]}}\\n' "$id" ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-e2e-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"AGY_ACP_OK %s"}}}}\\n' "$meta_seen"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\\n' "$id"
      exit 0 ;;
  esac
done
`);
  writeExecutable(binDir, 'opencode', `#!/bin/sh
case "$1 $2" in
  "--version ") echo "opencode 1.18.12"; exit 0 ;;
  "auth list") echo "1 credential"; exit 0 ;;
esac
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\\([0-9][0-9]*\\).*/\\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\\n' "$id" ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"opencode-e2e-session"}}\\n' "$id" ;;
    *'"method":"session/prompt"'*)
      has_cfg="no"
      case "\${OPENCODE_CONFIG_CONTENT:-}" in *awaken-managed*) has_cfg="yes" ;; esac
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"opencode-e2e-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"OPENCODE_ACP_OK cfg=%s"}}}}\\n' "$has_cfg"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\\n' "$id"
      exit 0 ;;
  esac
done
`);
}

async function runDoctorAndConfigGuardChecks(tmp, envBase, sealKey) {
  const binary = ensureProductionBuilt();
  const relPort = await availablePort();

  // 1. `awaken doctor acp --json` projects all 7 catalog descriptors & OAuth artifact schemas.
  const doctor = spawnSync(binary, ['doctor', 'acp', '--json'], {
    env: envBase,
    encoding: 'utf8',
    timeout: 30_000,
  });
  assert.equal(doctor.status, 0, `doctor acp failed: ${doctor.stderr}`);
  const parsed = JSON.parse(doctor.stdout);
  const ids = parsed.acp.map((row) => row.id);
  for (const expected of ['claude', 'codex', 'gemini', 'opencode', 'hermes', 'agy', 'openclaw']) {
    assert.ok(ids.includes(expected), `doctor acp missing ${expected}: ${JSON.stringify(ids)}`);
  }
  for (const row of parsed.acp) {
    assert.ok(row.descriptor && Array.isArray(row.descriptor.auth_setup_guides) && row.descriptor.auth_setup_guides.length > 0,
      `doctor acp row ${row.id} missing descriptor.auth_setup_guides`);
  }
  const agyRow = parsed.acp.find((row) => row.id === 'agy');
  const codexRow = parsed.acp.find((row) => row.id === 'codex');
  assert.equal(agyRow.artifact_schemas.length, 1, 'agy exposes AgyOAuthJson artifact schema');
  assert.equal(agyRow.artifact_schemas[0].schema.additionalProperties, true);
  assert.equal(codexRow.artifact_schemas.length, 1, 'codex exposes CodexAuthJson artifact schema');
  assert.equal(codexRow.artifact_schemas[0].schema.additionalProperties, true);
  pass('doctor acp --json projects all 7 catalog descriptors, auth guides, and OAuth artifact schemas');

  // 2. Relative data_dir resolution in `awaken doctor --json --config`
  const relCfg = path.join(tmp, 'relative-data.toml');
  fs.writeFileSync(relCfg, [
    'data_dir = "./rel-awaken-data"',
    `bind = "127.0.0.1:${relPort}"`,
    'identity_mode = "no-login"',
    'sandbox_tier = "local"',
    `control_seal_key = ${JSON.stringify(sealKey)}`,
  ].join('\n'));
  const relDoc = spawnSync(binary, ['doctor', '--json', '--config', relCfg], {
    cwd: tmp,
    env: envBase,
    encoding: 'utf8',
    timeout: 30_000,
  });
  assert.equal(relDoc.status, 0, `relative data_dir doctor failed: ${relDoc.stderr}`);
  pass('relative data_dir resolves cleanly via stable sandbox base');

  // 3. Conflicting worker_kubernetes + explicit worker_bearer_token must fail closed.
  const badKubePort = await availablePort();
  const badKubeCfg = path.join(tmp, 'bad-kube-transport.toml');
  fs.writeFileSync(badKubeCfg, [
    `data_dir = ${JSON.stringify(path.join(tmp, 'bad-kube-data'))}`,
    `bind = "127.0.0.1:${badKubePort}"`,
    'identity_mode = "no-login"',
    'worker_kubernetes = true',
    'worker_token = "conflict-token"', // awaken-allow(secret): (deterministic config validation fixture)
    `control_seal_key = ${JSON.stringify(sealKey)}`,
  ].join('\n'));
  const badKube = spawnSync(binary, ['coordinator', '--config', badKubeCfg], {
    env: envBase,
    encoding: 'utf8',
    timeout: 15_000,
  });
  assert.notEqual(badKube.status, 0, 'conflicting worker_kubernetes + worker_token must fail closed');
  pass('conflicting worker_kubernetes transport override failed closed');
}

async function defaultWorkspaceAuthor(port, dataDir, upstreamUrl) {
  const base = `http://127.0.0.1:${port}`;
  const defaultWorkspace = readIdentityFile(dataDir, 'platform-workspace-id');
  const req = async (method, route, body) => {
    const res = await fetch(`${base}${route}`, {
      method,
      headers: body === undefined ? {} : { 'content-type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const parsed = await res.json().catch(() => ({}));
    return { status: res.status, body: parsed };
  };
  const oai = await req('POST', '/v1/config/provider-connections', {
    idempotency_key: `v1-rc-acp-oai-${port}`,
    workspace_id: defaultWorkspace,
    provider_id: 'openai',
    display_name: 'OpenAI Fixture',
    dialect: 'open_ai_chat',
    base_url: `${upstreamUrl}/oai/v1/`,
    timeout_secs: 30,
    secret: 'sk-v1-rc-acp-fake', // awaken-allow(secret): (deterministic fixture)
  });
  assert.equal(oai.status, 201, `POST default-workspace openai provider: ${JSON.stringify(oai.body)}`);
  return async (id, def) => {
    const put = await req('PUT', `/v1/config/agents/${id}`, def);
    assert.equal(put.status, 200, `PUT ${id}: ${JSON.stringify(put.body)}`);
    const pub = await req('POST', `/v1/config/agents/${id}/publish`);
    assert.equal(pub.status, 200, `POST publish ${id}: ${JSON.stringify(pub.body)}`);
    return { type: 'agent', id, version: pub.body.source_revision };
  };
}

async function runAgyAndOpencodeNamespaceAndWorkdir({
  tmp,
  envBase,
  workspace,
  sealKey,
  upstreamUrl,
  sendAndWaitIdle,
}) {
  const binDir = path.join(tmp, 'fake-acp-bin');
  seedFakeAcpBinaries(binDir);
  const acpEnv = {
    ...envBase,
    PATH: `${binDir}:${envBase.PATH ?? '/usr/bin:/bin'}`,
    HOME: path.join(tmp, 'fake-acp-home'),
  };
  fs.mkdirSync(acpEnv.HOME, { recursive: true });

  let serverNs = null;
  let serverWd = null;
  try {
    // Fenced Namespace server with agy + opencode
    const portNamespace = await availablePort();
    const dataNs = path.join(tmp, 'data-acp-ns');
    serverNs = spawnProduction(dataNs, portNamespace, {
      workspace,
      controlSealKey: sealKey,
      fields: {
        sandbox_tier: 'namespace',
        acp_clis: ['agy', 'opencode'],
        log_filter: 'warn',
      },
    }, acpEnv);
    await waitForPort(portNamespace, 60_000);
    await waitForVerifiedAcpCapability(`http://127.0.0.1:${portNamespace}`, 'agy');
    await waitForVerifiedAcpCapability(`http://127.0.0.1:${portNamespace}`, 'opencode');

    const publishDefault = await defaultWorkspaceAuthor(portNamespace, dataNs, upstreamUrl);
    const clientNs = new Anthropic({ apiKey: 'e2e-dummy', baseURL: `http://127.0.0.1:${portNamespace}` });
    const limitedEnv = await clientNs.beta.environments.create({
      name: 'acp-fenced-limited-env',
      config: { type: 'cloud', networking: { type: 'limited', allowed_hosts: [] } },
      betas: BETAS,
    });

    const agyAgent = await publishDefault('v1-rc-agy-agent', {
      name: 'AGY Coverage Agent',
      system: 'AGY_SYSTEM_PROMPT_MARKER',
      model: { mode: 'backend_default', backend_ref: 'acp:agy' },
      max_steps: 2,
      tools: [],
    });
    const agySession = await clientNs.beta.sessions.create({
      agent: agyAgent,
      environment_id: limitedEnv.id,
      betas: BETAS,
    });
    const agyDone = await sendAndWaitIdle(clientNs, agySession.id, 'PING_AGY', 'acp:agy namespace run');
    const agyText = JSON.stringify(agyDone.delta.filter((e) => e.type === 'agent.message'));
    assert.ok(agyText.includes('AGY_ACP_OK') && agyText.includes('ANTIGRAVITY_META_OK'),
      `expected agy namespaced systemPrompt meta reply, got: ${agyText}`);
    pass('acp:agy delivered _meta.antigravity.systemPrompt inside fenced Namespace sandbox');

    const opencodeAgent = await publishDefault('v1-rc-opencode-agent', {
      name: 'OpenCode Coverage Agent',
      system: 'Use managed provider config.',
      model: 'gpt-4o-mini;provider=openai;api=open_ai_chat;executor=acp:opencode',
      max_steps: 2,
      tools: [],
    });
    const ocSession = await clientNs.beta.sessions.create({
      agent: opencodeAgent,
      environment_id: 'env_default',
      betas: BETAS,
    });
    const ocDone = await sendAndWaitIdle(clientNs, ocSession.id, 'PING_OPENCODE', 'acp:opencode managed config run');
    const ocText = JSON.stringify(ocDone.delta.filter((e) => e.type === 'agent.message'));
    assert.ok(ocText.includes('OPENCODE_ACP_OK cfg=yes'),
      `expected OPENCODE_CONFIG_CONTENT projection, got: ${ocText}`);
    pass('acp:opencode received managed OpenCode provider configuration');

    await stopServer(serverNs);
    serverNs = null;

    // Local Workdir server with agy (exercises SessionAgentLauncher::Workdir execution_domain)
    const portWorkdir = await availablePort();
    const dataWd = path.join(tmp, 'data-acp-wd');
    serverWd = spawnProduction(dataWd, portWorkdir, {
      workspace,
      controlSealKey: sealKey,
      fields: {
        sandbox_tier: 'local',
        sandbox_trusted_host_enabled: true,
        acp_clis: ['agy'],
        log_filter: 'warn',
      },
    }, acpEnv);
    await waitForPort(portWorkdir, 60_000);
    await waitForVerifiedAcpCapability(`http://127.0.0.1:${portWorkdir}`, 'agy');

    const publishWd = await defaultWorkspaceAuthor(portWorkdir, dataWd, upstreamUrl);
    const clientWd = new Anthropic({ apiKey: 'e2e-dummy', baseURL: `http://127.0.0.1:${portWorkdir}` });
    const wdAgyAgent = await publishWd('v1-rc-agy-wd-agent', {
      name: 'AGY Workdir Agent',
      system: 'AGY_WORKDIR_MARKER',
      model: { mode: 'backend_default', backend_ref: 'acp:agy' },
      max_steps: 2,
      tools: [],
    });
    const wdSession = await clientWd.beta.sessions.create({
      agent: wdAgyAgent,
      environment_id: 'env_default',
      betas: BETAS,
    });
    const wdDone = await sendAndWaitIdle(clientWd, wdSession.id, 'PING_AGY_WD', 'acp:agy workdir run');
    assert.ok(JSON.stringify(wdDone.delta).includes('AGY_ACP_OK'),
      `expected workdir agy reply: ${JSON.stringify(wdDone.delta)}`);
    pass('acp:agy on Local Workdir exercised SessionAgentLauncher::Workdir domain projection');

    // Non-scoped TrustedHost Workdir native bash turn covers SessionAgentLauncher::Workdir Opaque domain projection.
    const wdBase = `http://127.0.0.1:${portWorkdir}`;
    const defaultWs = readIdentityFile(dataWd, 'platform-workspace-id');
    const anthRes = await fetch(`${wdBase}/v1/config/provider-connections`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        idempotency_key: `v1-rc-wd-anth-${portWorkdir}`,
        workspace_id: defaultWs,
        provider_id: 'anthropic',
        display_name: 'Anthropic Workdir Fixture',
        dialect: 'anthropic_messages',
        base_url: `${upstreamUrl}/v1/`,
        timeout_secs: 30,
        secret: 'sk-v1-rc-wd-fake', // awaken-allow(secret): (deterministic fixture)
      }),
    });
    assert.equal(anthRes.status, 201, `POST workdir anthropic provider: ${await anthRes.text()}`);
    const wdBashAgent = await publishWd('v1-rc-wd-opaque-bash', {
      name: 'Workdir Opaque Bash Agent',
      system: 'Run bash on non-scoped TrustedHost workdir.',
      model: { id: 'v1-rc-model' },
      max_steps: 3,
      tools: [{
        type: 'agent_toolset_20260401',
        configs: [{ name: 'bash', enabled: true, permission_policy: { type: 'always_allow' } }],
      }],
    });
    const thPolRes = await fetch(`${wdBase}/v1/awaken/sandbox-execution-policies`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        id: 'v1-rc-wd-opaque-th',
        config: { isolation: 'workdir', host_access: 'trusted_host' },
      }),
    });
    assert.equal(thPolRes.status, 201, `POST opaque trusted-host policy: ${await thPolRes.text()}`);
    const thEnvRes = await fetch(`${wdBase}/v1/awaken/environments`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        command_id: 'v1-rc-wd-opaque-env-create',
        name: 'TrustedHost Unscoped Workdir',
        config: { type: 'cloud' },
        sandbox_policy: { policy_id: 'v1-rc-wd-opaque-th', version: 1 },
      }),
    });
    assert.equal(thEnvRes.status, 201, `POST opaque trusted-host env: ${thEnvRes.status}`);
    const thEnvBody = await thEnvRes.json();
    const wdBashSession = await clientWd.beta.sessions.create({
      agent: wdBashAgent,
      environment_id: thEnvBody.id,
      betas: BETAS,
    });
    const wdBashDone = await sendAndWaitIdle(clientWd, wdBashSession.id, 'TRIGGER_LOCAL_WORKDIR_BASH', 'unscoped TrustedHost workdir bash');
    assert.ok(
      wdBashDone.delta.some((e) => e.type === 'agent.message' && JSON.stringify(e.content).includes('WORKDIR_BASH_OK')),
      `expected unscoped TrustedHost WORKDIR_BASH_OK: ${JSON.stringify(wdBashDone.delta)}`,
    );
    pass('unscoped TrustedHost Workdir bash exercised SessionAgentLauncher::Workdir Opaque domain projection');
  } finally {
    if (serverNs) await stopServer(serverNs).catch(() => {});
    if (serverWd) await stopServer(serverWd).catch(() => {});
  }
}

async function runDockerWorkerAcpProbeCacheAndRetry({
  tmp,
  envBase,
  workspace,
  sealKey,
  upstreamUrl,
  allowedLocalRepoRoot,
  fakeRepoToken,
  sendAndWaitIdle,
}) {
  if (process.platform !== 'linux') return;
  if (spawnSync('docker', ['version'], { stdio: 'ignore' }).status !== 0) return;

  const baseImage = process.env.AWAKEN_TEST_SESSION_IMAGE ?? 'awaken-sandbox:session-e2e';
  ensureCanonicalSandboxImage({
    engine: 'docker',
    image: baseImage,
    repoRoot: ROOT,
    timeoutMs: 3_600_000,
  });

  const derivedImage = `awaken-v1-rc-probe-e2e:${process.pid}`;
  const imgCtx = path.join(tmp, 'docker-probe-image');
  fs.mkdirSync(imgCtx, { recursive: true });
  fs.writeFileSync(path.join(imgCtx, 'Dockerfile'), `FROM ${baseImage}
USER root
COPY gemini /usr/local/bin/gemini
RUN chmod 0555 /usr/local/bin/gemini
USER 10001
`);
  fs.writeFileSync(path.join(imgCtx, 'gemini'), `#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\\([0-9][0-9]*\\).*/\\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false}}}\\n' "$id" ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"probe-gemini"}}\\n' "$id" ;;
  esac
done
`);
  execFileSync('docker', ['build', '-q', '-t', derivedImage, imgCtx], { stdio: 'inherit' });

  const binary = cargoExecutable({
    cwd: ROOT,
    packageName: 'awaken-cli',
    targetName: 'awaken',
    features: ['container-docker'],
    snapshotDestination: path.join(tmp, 'bin', 'awaken-docker'),
  });
  const portDocker = await availablePort();
  const dataDir = path.join(tmp, 'data-docker-probe');
  fs.mkdirSync(dataDir, { recursive: true });
  const configPath = path.join(tmp, 'docker-probe.toml');
  fs.writeFileSync(configPath, [
    `data_dir = ${JSON.stringify(dataDir)}`,
    `bind = ${JSON.stringify(`127.0.0.1:${portDocker}`)}`,
    `control_seal_key = ${JSON.stringify(sealKey)}`,
    'identity_mode = "no-login"',
    'sandbox_tier = "docker"',
    `container_image = ${JSON.stringify(derivedImage)}`,
    ...(allowedLocalRepoRoot ? [`sandbox_allowed_local_repository_roots = ${JSON.stringify([allowedLocalRepoRoot])}`] : []),
    'acp_clis = ["gemini", "codex"]',
    'log_filter = "warn"',
  ].join('\n'));
  initializeE2EInstallation(envBase, { binary, configPath });

  let child = null;
  let logs = '';
  try {
    // Launch with ["gemini", "codex"]: gemini verifies and caches in OnceCell;
    // codex fails, disposes cleanly, and advances probe retry generation (r0 -> r1).
    child = spawn(binary, automatedAllInOneArgs('--config', configPath), {
      env: envBase,
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    child.stdout.on('data', (chunk) => { logs += chunk.toString('utf8'); });
    child.stderr.on('data', (chunk) => { logs += chunk.toString('utf8'); });

    await waitForPort(portDocker, 60_000).catch((err) => {
      throw new Error(`${err.message}\n${logs}`);
    });
    await waitForValue(
      () => (logs.match(/acp:codex capability probe failed/g) ?? []).length,
      (count) => count >= 2,
      'Docker worker ACP probe isolates cached gemini and retries failing codex across generation advance',
      { timeoutMs: 60_000, pollMs: 500 },
    );
    pass('Docker worker isolated ACP probe cache and advanced disposed retry generation');
  } finally {
    if (child && child.exitCode === null) {
      await stopServer(child).catch(() => {});
    }
    const leftover = spawnSync(
      'docker',
      ['ps', '--all', '--quiet', '--filter', `ancestor=${derivedImage}`],
      { encoding: 'utf8' },
    );
    const ids = (leftover.stdout ?? '').trim().split(/\s+/u).filter(Boolean);
    if (ids.length > 0) {
      spawnSync('docker', ['rm', '-f', ...ids], { stdio: 'ignore' });
    }
    spawnSync('docker', ['rmi', '-f', derivedImage], { stdio: 'ignore' });
  }
}

export async function runV1RcAcpAndProbeCoverage(options) {
  await runDoctorAndConfigGuardChecks(options.tmp, options.envBase, options.sealKey);
  await runAgyAndOpencodeNamespaceAndWorkdir(options);
  await runDockerWorkerAcpProbeCacheAndRetry(options);
}
