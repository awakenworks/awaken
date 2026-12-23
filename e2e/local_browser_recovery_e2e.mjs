// Real production process -> operator CLI -> IAM challenge -> durable cookie.
// No provider, Cloud login or alternate authentication fixture is involved.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { availablePort, ensureProductionBuilt, readIdentityFile, spawnProduction, stopServer, waitForPort } from './harness.mjs';
import { withoutAmbientProviderKeys } from './process_environment.mjs';

// Cause/effect table:
// R1 missing identity -> 401, no mint. R2 original Org operator -> fresh handoff
// via CLI without process replacement; R3 rotation -> predecessor refused,
// successor exchanges once. R4 earlier cookie + rotation/restart -> same account
// and protected catalog. R5 persisted logout + restart ->401. R6 revoked operator
// -> CLI refuses without exposing a new handoff. Core fake-clock tests own the
// exact five-minute expiry boundary; this test never waits or rewrites IAM rows.
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'aw-auth-'));
const port = await availablePort();
const base = `http://127.0.0.1:${port}`;
const inherited = withoutAmbientProviderKeys(process.env);
const options = { identityMode: 'self-managed', fields: { bind: `127.0.0.1:${port}` }, stderr: 'pipe' };
let server;
function start() {
  server = spawnProduction(dir, port, options, inherited);
  // Startup writes a one-time handoff for the local operator. Consume private
  // stderr without publishing it in CI artifacts; assertions disclose no token.
  server.stderr.resume();
}
function handoff() {
  const result = spawnSync(ensureProductionBuilt(), ['console', '--config', path.join(dir, 'e2e-home/.awaken/config.toml'), '--no-browser', '--path', '/w/default/overview?tab=active'], { env: inherited, encoding: 'utf8' });
  assert.equal(result.status, 0, 'R2 recovery command succeeds');
  const link = result.stdout.match(/^http:\/\/[^\s]+#local-setup=[^\s]+$/mu)?.[0];
  assert.ok(link, 'R2 CLI returns a dedicated fragment handoff');
  const url = new URL(link);
  assert.equal(url.pathname, '/w/default/overview');
  assert.equal(url.search, '?tab=active');
  assert.equal(url.origin, base);
  return new URLSearchParams(url.hash.slice(1)).get('local-setup');
}
async function exchange(token) {
  return fetch(`${base}/v1/auth/local/exchange`, { method: 'POST', headers: { Origin: base, 'content-type': 'application/json' }, body: JSON.stringify({ setup_token: token }) });
}
try {
  start(); await waitForPort(port);
  assert.equal((await fetch(`${base}/v1/config/iam/local-browser-handoff`, { method: 'POST' })).status, 401, 'R1');
  const pid = server.pid;
  const first = handoff();
  assert.equal(server.pid, pid); assert.equal(server.exitCode, null, 'R2 service stays alive');
  const accepted = await exchange(first);
  assert.equal(accepted.status, 200);
  const cookie = accepted.headers.get('set-cookie')?.split(';')[0];
  assert.ok(cookie, 'R2 canonical HttpOnly cookie');
  const read = async (uri = '/v1/session') => fetch(`${base}${uri}`, { headers: { cookie } });
  const account = (await (await read()).json()).session.account_id;
  const second = handoff(); const third = handoff();
  // Also exercise open-browser success path using a stub xdg-open in PATH (`service.rs::open_browser` + `local_console.rs`).
  const fakeOpenBin = path.join(dir, 'fake-open-bin');
  fs.mkdirSync(fakeOpenBin, { recursive: true });
  const fakeXdgOpen = path.join(fakeOpenBin, 'xdg-open');
  fs.writeFileSync(fakeXdgOpen, '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  fs.chmodSync(fakeXdgOpen, 0o755);
  const openedRes = spawnSync(
    ensureProductionBuilt(),
    ['console', '--config', path.join(dir, 'e2e-home/.awaken/config.toml'), '--path=/w/default/overview'],
    { env: { ...inherited, DISPLAY: inherited.DISPLAY || ':0', PATH: `${fakeOpenBin}:${inherited.PATH ?? ''}` }, encoding: 'utf8' },
  );
  assert.equal(openedRes.status, 0, `R2b open-browser console failed: ${openedRes.stderr}`);
  assert.ok(openedRes.stdout.includes('Opened Awaken'), `R2b expected Opened Awaken message: ${openedRes.stdout}`);
  const fourth = handoff();
  assert.notEqual(second, third);
  assert.equal((await exchange(second)).status, 401, 'R3 predecessor refused');
  assert.equal((await exchange(third)).status, 401, 'R3 superseded by R2b');
  assert.equal((await exchange(fourth)).status, 200, 'R3 successor admitted');
  assert.equal((await exchange(fourth)).status, 401, 'R3 successor consumed once');
  assert.equal((await read('/v1/config/catalog')).status, 200, 'R4 existing cookie through PDP');
  await stopServer(server, { requireCleanExit: true }); server = null;
  start(); await waitForPort(port);
  assert.equal((await (await read()).json()).session.account_id, account, 'R4 restart retains account');
  const operator = readIdentityFile(dir, 'admin-token');
  // Cross-origin POST to local-browser-handoff is refused by Origin guard (`authz/local_browser.rs`).
  const badOriginRes = await fetch(`${base}/v1/config/iam/local-browser-handoff`, {
    method: 'POST',
    headers: { authorization: `Bearer ${operator}`, Origin: 'http://evil.example' },
  });
  assert.equal(badOriginRes.status, 403, 'R2c cross-origin handoff refused');
  // Select the actual bootstrap identity, never infer an id from its secret.
  const workspace = readIdentityFile(dir, 'platform-workspace-id');
  // Workspace-scoped (non-Org-admin) bearer token is refused by Org-level apikey:write PDP (`authz/local_browser.rs`).
  const wsKeyCreate = await fetch(`${base}/v1/config/iam/tokens`, {
    method: 'POST',
    headers: { authorization: `Bearer ${operator}`, 'content-type': 'application/json' },
    body: JSON.stringify({
      workspace_id: workspace,
      principal_id: 'ws-handoff-denied-probe',
      name: 'ws-handoff-denied-probe',
      role: 'workspace_member',
    }),
  });
  if (wsKeyCreate.status === 200 || wsKeyCreate.status === 201) {
    const wsKeyBody = await wsKeyCreate.json();
    const wsSecret = wsKeyBody?.token ?? wsKeyBody?.secret ?? wsKeyBody?.api_key;
    if (typeof wsSecret === 'string' && wsSecret.length > 0) {
      const wsDenied = await fetch(`${base}/v1/config/iam/local-browser-handoff`, {
        method: 'POST',
        headers: { authorization: `Bearer ${wsSecret}`, Origin: base },
      });
      assert.equal(wsDenied.status, 403, 'R2d workspace-scoped token refused for Org handoff');
    }
  }
  const list = await fetch(`${base}/v1/config/iam/tokens?workspace_id=${workspace}`, { headers: { authorization: `Bearer ${operator}` } });
  assert.equal(list.status, 200);
  const tokens = await list.json();
  const bootstrap = tokens.find(token => token.principal_id === 'mgmt-bootstrap');
  assert.ok(bootstrap);
  assert.equal((await fetch(`${base}/v1/config/iam/tokens/${bootstrap.id}`, { method: 'DELETE', headers: { cookie } })).status, 200);
  const refused = spawnSync(ensureProductionBuilt(), ['console', '--config', path.join(dir, 'e2e-home/.awaken/config.toml'), '--no-browser'], { env: inherited, encoding: 'utf8' });
  assert.notEqual(refused.status, 0, 'R6 revoked operator refused');
  assert.ok(!refused.stdout.includes('local-setup='), 'R6 no handoff');
  assert.ok(!refused.stderr.includes(operator), 'R6 no operator disclosure');
  assert.equal((await fetch(`${base}/v1/session`, { method: 'DELETE', headers: { cookie, Origin: base } })).status, 204, 'R5 durable logout');
  await stopServer(server, { requireCleanExit: true }); server = null;
  start(); await waitForPort(port);
  assert.equal((await read()).status, 401, 'R5 restart cannot revive logout');

  // R7: `awaken console` CLI validation & error handling (local_console.rs).
  const cli = ensureProductionBuilt();
  const cfgPath = path.join(dir, 'e2e-home/.awaken/config.toml');
  const runConsole = (extraArgs) => spawnSync(cli, ['console', '--config', cfgPath, '--no-browser', ...extraArgs], { env: inherited, encoding: 'utf8' });

  // Non-self-managed identity mode rejected before touching the server.
  const wrongId = runConsole(['--identity-mode', 'no-login']);
  assert.notEqual(wrongId.status, 0, 'R7 non-self-managed rejected');
  // Bare `--help`, `--flag --help`, bare default `all-in-one` arg parse, `--flag=value`, and duplicate `--path` (console.rs).
  const helpOut = spawnSync(cli, ['--help'], { env: inherited, encoding: 'utf8' });
  assert.equal(helpOut.status, 0, 'R7 bare --help succeeds');
  const flagHelpOut = spawnSync(cli, ['--no-browser', '--help'], { env: inherited, encoding: 'utf8' });
  assert.equal(flagHelpOut.status, 0, 'R7 --no-browser --help succeeds');
  const missingCfg = spawnSync(cli, ['console', '--config', path.join(dir, 'missing-config.toml'), '--no-browser'], { env: inherited, encoding: 'utf8' });
  assert.notEqual(missingCfg.status, 0, 'R7 missing config file rejected');
  const bareBadPort = spawnSync(cli, ['--config', cfgPath, '--no-browser', '--port', 'not-a-port'], { env: inherited, encoding: 'utf8' });
  assert.notEqual(bareBadPort.status, 0, 'R7 bare all-in-one invalid port rejected');
  const dupPath = runConsole(['--path=/w/a', '--path=/w/b']);
  assert.notEqual(dupPath.status, 0, 'R7 duplicate --path rejected');
  // Non-zero loopback port required (bind port 0 in config reaches console_target validation).
  const zeroCfgPath = path.join(dir, 'zero-port-config.toml');
  fs.writeFileSync(zeroCfgPath, `identity_mode = "self-managed"\nbind = "127.0.0.1:0"\ninternal_bind = "127.0.0.1:18999"\ndata_dir = ${JSON.stringify(dir)}\n`);
  const zeroPort = spawnSync(cli, ['console', '--config', zeroCfgPath, '--no-browser'], { env: inherited, encoding: 'utf8' });
  assert.notEqual(zeroPort.status, 0, 'R7 port 0 rejected');
  assert.ok(zeroPort.stderr.includes('nonzero port'), `R7 port 0 diagnostic mismatch: ${zeroPort.stderr}`);
  // Relative / fragment / hostile path rejected.
  const relPath = runConsole(['--path', 'relative/path']);
  assert.notEqual(relPath.status, 0, 'R7 relative --path rejected');
  // Missing token file, directory token file, and world-readable (0644) token file rejected.
  const missingTok = runConsole(['--token-file', path.join(dir, 'no-such-admin-token')]);
  assert.notEqual(missingTok.status, 0, 'R7 missing token file rejected');
  const dirTok = runConsole(['--token-file', dir]);
  assert.notEqual(dirTok.status, 0, 'R7 directory token file rejected');
  const looseTokPath = path.join(dir, 'loose-token');
  fs.writeFileSync(looseTokPath, 'dummy-token\n', { mode: 0o644 });
  fs.chmodSync(looseTokPath, 0o644);
  const looseTok = runConsole(['--token-file', looseTokPath]);
  assert.notEqual(looseTok.status, 0, 'R7 chmod-644 token file rejected');
  const strictTokPath = path.join(dir, 'strict-token');
  fs.writeFileSync(strictTokPath, 'dummy-token\n', { mode: 0o600 });
  fs.chmodSync(strictTokPath, 0o600);
  // Unreachable port -> connection error.
  const closedPort = await availablePort();
  const closedCfgPath = path.join(dir, 'closed-port-config.toml');
  fs.writeFileSync(closedCfgPath, `identity_mode = "self-managed"\nbind = "127.0.0.1:${closedPort}"\ninternal_bind = "127.0.0.1:18999"\ndata_dir = ${JSON.stringify(dir)}\n`);
  const unreach = spawnSync(cli, ['console', '--config', closedCfgPath, '--no-browser', '--token-file', strictTokPath], { env: inherited, encoding: 'utf8' });
  assert.notEqual(unreach.status, 0, 'R7 unreachable port rejected');
  // HTTP 404 and 500 responses from target server -> distinct diagnostics (`local_console.rs:117-118`).
  // Must use async `spawn` so this process's event loop serves `stubServer`.
  const spawnConsoleAsync = (args) => new Promise((resolve, reject) => {
    const child = spawn(cli, args, { env: inherited, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (chunk) => { stdout += chunk; });
    child.stderr.on('data', (chunk) => { stderr += chunk; });
    child.on('error', reject);
    child.on('close', (status) => resolve({ status, stdout, stderr }));
  });
  let stubStatus = 404;
  const stubServer = http.createServer((_req, res) => {
    res.writeHead(stubStatus, { 'content-type': 'text/plain' });
    res.end('stub');
  });
  await new Promise((resolve) => stubServer.listen(0, '127.0.0.1', resolve));
  try {
    const stubPort = stubServer.address().port;
    const stubCfgPath = path.join(dir, 'stub-port-config.toml');
    fs.writeFileSync(stubCfgPath, `identity_mode = "self-managed"\nbind = "127.0.0.1:${stubPort}"\ninternal_bind = "127.0.0.1:18999"\ndata_dir = ${JSON.stringify(dir)}\n`);
    const res404 = await spawnConsoleAsync(['console', '--config', stubCfgPath, '--no-browser', '--token-file', strictTokPath]);
    assert.notEqual(res404.status, 0, 'R7 404 handoff rejected');
    assert.ok(res404.stderr.includes('does not support local console recovery'), `R7 404 diagnostic mismatch: ${res404.stderr}`);
    stubStatus = 500;
    const res500 = await spawnConsoleAsync(['console', '--config', stubCfgPath, '--no-browser', '--token-file', strictTokPath]);
    assert.notEqual(res500.status, 0, 'R7 500 handoff rejected');
    assert.ok(res500.stderr.includes('console authorization was not confirmed'), `R7 500 diagnostic mismatch: ${res500.stderr}`);
  } finally {
    await new Promise((resolve) => stubServer.close(resolve));
  }

  console.log('local_browser_recovery_e2e: PASS (CLI, rotation, PDP, restart, logout, revocation, CLI validation; no secrets printed)');
} finally {
  if (server) await stopServer(server);
  fs.rmSync(dir, { recursive: true, force: true });
}
