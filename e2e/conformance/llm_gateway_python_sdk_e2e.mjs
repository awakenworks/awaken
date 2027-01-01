// Stateless LLM Gateway Python Official SDK E2E harness.
//
// Provisions an isolated cached Python venv containing the official `anthropic`
// and `openai` Python SDKs, starts a real AllInOne `awaken` process with embedded
// IAM (`self-managed`) and local loopback Anthropic + OpenAI mock upstreams, and
// executes `llm_gateway_python_sdk_e2e.py` to drive:
//   - `POST /v1/messages` & `POST /v1/messages/count_tokens` via Python `anthropic`
//   - `POST /openai/v1/chat/completions`, `POST /openai/v1/responses`,
//     `GET /openai/v1/models`, `GET /openai/v1/models/{id}` (plus `/v1/openai/*`)
//     via Python `openai`
// covering non-streaming, SSE streaming, tool calling, cross-dialect in both
// directions, async clients, and official SDK exception parsing (400/401/403/404/429).
//
// Run: (from e2e/)  node conformance/llm_gateway_python_sdk_e2e.mjs

import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import {
  availablePort,
  deploymentEnv,
  pass,
  spawnServer,
  stopServer,
  waitForPort,
} from '../harness.mjs';

const REPO = path.resolve(import.meta.dirname, '../..');
const LOCK = path.resolve(REPO, 'packages/managed-sdk-oracle/python/requirements.lock');
const DRIVER = path.resolve(import.meta.dirname, 'llm_gateway_python_sdk_e2e.py');
const PORT = await availablePort(Number(process.env.E2E_PORT));
const SEAL_KEY = '11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff';
const ANT_VAULT_SECRET = 'sk-ant-py-e2e-vault-secret'; // awaken-allow(secret): synthetic loopback test token
const OAI_VAULT_SECRET = 'sk-oai-py-e2e-vault-secret'; // awaken-allow(secret): synthetic loopback test token

const DEFAULT_OPENAI_PY_VERSION = '3.76.1';
const DEFAULT_ANTHROPIC_PY_VERSION = '2.25.0';

function commandSucceeds(command, args) {
  const result = spawnSync(command, args, { stdio: 'ignore' });
  return !result.error && result.status === 0;
}

function pinnedAnthropicVersion() {
  if (process.env.AWAKEN_PYTHON_ANTHROPIC_VERSION?.trim()) {
    return process.env.AWAKEN_PYTHON_ANTHROPIC_VERSION.trim();
  }
  if (fs.existsSync(LOCK)) {
    const match = fs.readFileSync(LOCK, 'utf8').match(/^anthropic==(\S+)$/mu);
    if (match?.[1]) return match[1];
  }
  return DEFAULT_ANTHROPIC_PY_VERSION;
}

function pinnedOpenAiVersion() {
  return process.env.AWAKEN_PYTHON_OPENAI_VERSION?.trim() || DEFAULT_OPENAI_PY_VERSION;
}

function pythonSdkCacheRoot(tag, inputs) {
  if (process.env.AWAKEN_PYTHON_SDK_CACHE === '0') return null;
  const base = process.env.AWAKEN_PYTHON_SDK_CACHE_DIR?.trim()
    ? path.resolve(process.env.AWAKEN_PYTHON_SDK_CACHE_DIR)
    : path.resolve(process.env.CARGO_TARGET_DIR?.trim() || path.resolve(REPO, 'target'), 'python-sdk-cache');
  const hash = createHash('sha256');
  hash.update(`v1\0${tag}\0${process.platform}\0`);
  for (const item of inputs) {
    hash.update(item);
    hash.update('\0');
  }
  return path.resolve(base, `${tag}-${hash.digest('hex').slice(0, 16)}`);
}

function provisionPython(directory) {
  const anthropicVer = pinnedAnthropicVersion();
  const openaiVer = pinnedOpenAiVersion();
  const requirements = `anthropic==${anthropicVer}\nopenai==${openaiVer}\n`;
  const explicit = process.env.AWAKEN_PYTHON_SDK_PYTHON;
  const candidates = explicit
    ? [explicit]
    : ['python3', 'python3.14', 'python3.13', 'python3.12', 'python3.11', 'python3.10'];

  for (const candidate of candidates) {
    const probe = spawnSync(
      candidate,
      ['-c', 'import sys; raise SystemExit(sys.version_info < (3, 10))'],
      { encoding: 'utf8' },
    );
    if (probe.error || probe.status !== 0) continue;

    const verProbe = spawnSync(
      candidate,
      ['-c', 'import sys; print(sys.executable, sys.version_info[:3])'],
      { encoding: 'utf8' },
    );
    const cacheDir = pythonSdkCacheRoot('llm-gateway-venv', [requirements, verProbe.stdout.trim()]);
    const pyRel = process.platform === 'win32' ? 'Scripts/python.exe' : 'bin/python';
    if (cacheDir) {
      const ready = path.resolve(cacheDir, '.ready');
      const cachedVenv = path.resolve(cacheDir, 'venv');
      const cachedPython = path.resolve(cachedVenv, pyRel);
      if (fs.existsSync(ready) && fs.existsSync(cachedPython)) {
        return { python: cachedPython, anthropicVer, openaiVer };
      }
      fs.mkdirSync(path.resolve(cacheDir, '..'), { recursive: true });
      const staging = fs.mkdtempSync(path.resolve(cacheDir, '..', '.gw-venv-stage-'));
      try {
        const stagedVenv = path.resolve(staging, 'venv');
        if (!commandSucceeds(candidate, ['-m', 'venv', stagedVenv])) {
          fs.rmSync(staging, { recursive: true, force: true });
          continue;
        }
        const stagedPython = path.resolve(stagedVenv, pyRel);
        const install = spawnSync(
          stagedPython,
          [
            '-m',
            'pip',
            'install',
            '--disable-pip-version-check',
            '--no-input',
            `anthropic==${anthropicVer}`,
            `openai==${openaiVer}`,
          ],
          { stdio: 'inherit' },
        );
        if (install.status !== 0) {
          throw new Error(`failed to install Python gateway SDKs with ${candidate}`);
        }
        fs.writeFileSync(path.resolve(staging, '.ready'), 'ok\n');
        try {
          fs.rmSync(cacheDir, { recursive: true, force: true });
          fs.renameSync(staging, cacheDir);
        } catch {
          if (!fs.existsSync(ready)) {
            throw new Error(`failed to publish cached Python gateway venv at ${cacheDir}`);
          }
          fs.rmSync(staging, { recursive: true, force: true });
        }
        return { python: cachedPython, anthropicVer, openaiVer };
      } catch (error) {
        fs.rmSync(staging, { recursive: true, force: true });
        throw error;
      }
    }

    const envDir = path.resolve(directory, 'venv');
    fs.rmSync(envDir, { recursive: true, force: true });
    if (!commandSucceeds(candidate, ['-m', 'venv', envDir])) continue;
    const python = path.resolve(envDir, pyRel);
    const install = spawnSync(
      python,
      [
        '-m',
        'pip',
        'install',
        '--disable-pip-version-check',
        '--no-input',
        `anthropic==${anthropicVer}`,
        `openai==${openaiVer}`,
      ],
      { stdio: 'inherit' },
    );
    if (install.status !== 0) {
      throw new Error(`failed to install Python gateway SDKs with ${candidate}`);
    }
    return { python, anthropicVer, openaiVer };
  }
  throw new Error('Python LLM Gateway SDK E2E requires Python >=3.10 with the venv module');
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    req.on('data', (chunk) => chunks.push(chunk));
    req.on('end', () => resolve(Buffer.concat(chunks).toString('utf8')));
    req.on('error', reject);
  });
}

function hasAnthropicToolResult(messages) {
  return (messages ?? []).some((m) =>
    Array.isArray(m.content) && m.content.some((b) => b?.type === 'tool_result'),
  );
}

async function startMockProviders() {
  const hits = {
    anthropicMessages: 0,
    anthropicCountTokens: 0,
    openaiChat: 0,
    openaiResponses: 0,
  };

  const server = http.createServer(async (req, res) => {
    const url = new URL(req.url ?? '/', 'http://127.0.0.1');
    const pathname = url.pathname;

    if (req.method === 'GET' && pathname === '/anthropic/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({
        data: [{ id: 'claude-sonnet-4-5', type: 'model', display_name: 'Claude Sonnet 4.5' }],
      }));
      return;
    }
    if (req.method === 'GET' && pathname === '/openai-chat/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({
        object: 'list',
        data: [{ id: 'gpt-4.1', object: 'model', owned_by: 'openai' }],
      }));
      return;
    }
    if (req.method === 'GET' && pathname === '/openai-responses/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({
        object: 'list',
        data: [{ id: 'gpt-5', object: 'model', owned_by: 'openai' }],
      }));
      return;
    }

    if (req.method === 'POST' && pathname === '/anthropic/v1/messages') {
      hits.anthropicMessages += 1;
      assert.equal(req.headers['x-api-key'], ANT_VAULT_SECRET, 'Anthropic upstream requires Vault secret');
      assert.equal(req.headers.authorization, undefined, 'Caller Authorization must never leak');
      const body = JSON.parse(await readBody(req));

      if (JSON.stringify(body.messages ?? []).includes('__trigger_429__')) {
        res.writeHead(429, { 'content-type': 'application/json', 'retry-after': '1', 'x-should-retry': 'false' });
        res.end(JSON.stringify({
          type: 'error',
          error: { type: 'rate_limit_error', message: 'mock python anthropic rate limit' },
        }));
        return;
      }

      const hasToolRes = hasAnthropicToolResult(body.messages);
      const wantsToolCall = Array.isArray(body.tools) && body.tools.length > 0 && !hasToolRes;

      if (body.stream) {
        res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8' });
        const text = hasToolRes ? 'py-anthropic-tool-final:Tokyo=22C' : 'py-ant-stream-ok';
        res.write(
          'event: message_start\n'
          + `data: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_py_sse', type: 'message', role: 'assistant', content: [], model: body.model, usage: { input_tokens: 14, output_tokens: 0 } } })}\n\n`
          + 'event: content_block_start\n'
          + 'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
          + 'event: content_block_delta\n'
          + `data: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } })}\n\n`
          + 'event: content_block_stop\n'
          + 'data: {"type":"content_block_stop","index":0}\n\n'
          + 'event: message_delta\n'
          + 'data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":6}}\n\n'
          + 'event: message_stop\n'
          + 'data: {"type":"message_stop"}\n\n',
        );
        res.end();
        return;
      }

      res.writeHead(200, { 'content-type': 'application/json' });
      if (wantsToolCall) {
        res.end(JSON.stringify({
          id: 'msg_py_tool',
          type: 'message',
          role: 'assistant',
          model: body.model,
          content: [{ type: 'tool_use', id: 'toolu_py_1', name: 'get_weather', input: { city: 'Tokyo' } }],
          stop_reason: 'tool_use',
          stop_sequence: null,
          usage: { input_tokens: 15, output_tokens: 8 },
        }));
        return;
      }
      res.end(JSON.stringify({
        id: 'msg_py_ok',
        type: 'message',
        role: 'assistant',
        model: body.model,
        content: [{ type: 'text', text: hasToolRes ? 'py-anthropic-tool-final:Tokyo=22C' : 'py-anthropic-ok' }],
        stop_reason: 'end_turn',
        stop_sequence: null,
        usage: { input_tokens: 11, output_tokens: 5 },
      }));
      return;
    }

    if (req.method === 'POST' && pathname === '/anthropic/v1/messages/count_tokens') {
      hits.anthropicCountTokens += 1;
      assert.equal(req.headers['x-api-key'], ANT_VAULT_SECRET);
      assert.equal(req.headers.authorization, undefined);
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ input_tokens: 42 }));
      return;
    }

    if (req.method === 'POST' && pathname === '/openai-chat/v1/chat/completions') {
      hits.openaiChat += 1;
      assert.equal(req.headers.authorization, `Bearer ${OAI_VAULT_SECRET}`);
      assert.equal(req.headers['x-api-key'], undefined);
      const body = JSON.parse(await readBody(req));

      if (JSON.stringify(body.messages ?? []).includes('__trigger_429__')) {
        res.writeHead(429, { 'content-type': 'application/json', 'retry-after': '1', 'x-should-retry': 'false' });
        res.end(JSON.stringify({
          error: {
            message: 'mock python openai rate limit',
            type: 'rate_limit_error',
            param: null,
            code: 'rate_limit_exceeded',
          },
        }));
        return;
      }

      const hasToolRes = (body.messages ?? []).some((m) => m.role === 'tool');
      const wantsToolCall = Array.isArray(body.tools) && body.tools.length > 0 && !hasToolRes;

      if (body.stream) {
        res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8' });
        const content = hasToolRes ? 'py-openai-tool-final:Tokyo=22C' : 'py-oai-stream-ok';
        res.write(
          `data: ${JSON.stringify({ id: 'chatcmpl_py_sse', object: 'chat.completion.chunk', created: 1700000000, model: body.model, choices: [{ index: 0, delta: { role: 'assistant', content }, logprobs: null, finish_reason: null }] })}\n\n`
          + `data: ${JSON.stringify({ id: 'chatcmpl_py_sse', object: 'chat.completion.chunk', created: 1700000000, model: body.model, choices: [{ index: 0, delta: {}, logprobs: null, finish_reason: 'stop' }] })}\n\n`,
        );
        if (body.stream_options?.include_usage) {
          res.write(
            `data: ${JSON.stringify({ id: 'chatcmpl_py_sse', object: 'chat.completion.chunk', created: 1700000000, model: body.model, choices: [], usage: { prompt_tokens: 9, completion_tokens: 4, total_tokens: 13 } })}\n\n`,
          );
        }
        res.write('data: [DONE]\n\n');
        res.end();
        return;
      }

      res.writeHead(200, { 'content-type': 'application/json' });
      if (wantsToolCall) {
        res.end(JSON.stringify({
          id: 'chatcmpl_py_tool',
          object: 'chat.completion',
          created: 1700000000,
          model: body.model,
          choices: [{
            index: 0,
            message: {
              role: 'assistant',
              content: null,
              refusal: null,
              tool_calls: [{
                id: 'call_py_1',
                type: 'function',
                function: { name: 'get_weather', arguments: '{"city":"Tokyo"}' },
              }],
            },
            logprobs: null,
            finish_reason: 'tool_calls',
          }],
          usage: { prompt_tokens: 12, completion_tokens: 7, total_tokens: 19 },
        }));
        return;
      }
      res.end(JSON.stringify({
        id: 'chatcmpl_py_ok',
        object: 'chat.completion',
        created: 1700000000,
        model: body.model,
        choices: [{
          index: 0,
          message: { role: 'assistant', content: hasToolRes ? 'py-openai-tool-final:Tokyo=22C' : 'py-openai-chat-ok', refusal: null },
          logprobs: null,
          finish_reason: 'stop',
        }],
        usage: { prompt_tokens: 9, completion_tokens: 4, total_tokens: 13 },
      }));
      return;
    }

    if (req.method === 'POST' && pathname === '/openai-responses/v1/responses') {
      hits.openaiResponses += 1;
      assert.equal(req.headers.authorization, `Bearer ${OAI_VAULT_SECRET}`);
      assert.equal(req.headers['x-api-key'], undefined);
      const body = JSON.parse(await readBody(req));
      const hasFnOutput = Array.isArray(body.input) && body.input.some((i) => i?.type === 'function_call_output');
      const wantsToolCall = Array.isArray(body.tools) && body.tools.length > 0 && !hasFnOutput;

      const makeResp = (status, output, usage) => ({
        id: 'resp_py_ok',
        object: 'response',
        created_at: 1700000000,
        status,
        error: null,
        incomplete_details: null,
        instructions: body.instructions ?? null,
        model: body.model,
        output,
        parallel_tool_calls: true,
        temperature: null,
        tool_choice: 'auto',
        tools: [],
        top_p: null,
        metadata: {},
        ...(usage ? { usage } : {}),
      });

      if (body.stream) {
        const text = hasFnOutput ? 'py-responses-tool-final:Tokyo=22C' : 'py-responses-sse-ok';
        const msgCompleted = {
          id: 'msg_py_resp_sse_1',
          type: 'message',
          status: 'completed',
          role: 'assistant',
          content: [{ type: 'output_text', text, annotations: [], logprobs: [] }],
        };
        const usage = {
          input_tokens: 7,
          input_tokens_details: { cached_tokens: 0 },
          output_tokens: 3,
          output_tokens_details: { reasoning_tokens: 0 },
          total_tokens: 10,
        };
        res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8' });
        const events = [
          { type: 'response.created', response: makeResp('in_progress', []), sequence_number: 0 },
          { type: 'response.in_progress', response: makeResp('in_progress', []), sequence_number: 1 },
          { type: 'response.output_item.added', output_index: 0, item: { id: 'msg_py_resp_sse_1', type: 'message', status: 'in_progress', role: 'assistant', content: [] }, sequence_number: 2 },
          { type: 'response.content_part.added', item_id: 'msg_py_resp_sse_1', output_index: 0, content_index: 0, part: { type: 'output_text', text: '', annotations: [], logprobs: [] }, sequence_number: 3 },
          { type: 'response.output_text.delta', item_id: 'msg_py_resp_sse_1', output_index: 0, content_index: 0, delta: text, logprobs: [], sequence_number: 4 },
          { type: 'response.output_text.done', item_id: 'msg_py_resp_sse_1', output_index: 0, content_index: 0, text, logprobs: [], sequence_number: 5 },
          { type: 'response.content_part.done', item_id: 'msg_py_resp_sse_1', output_index: 0, content_index: 0, part: { type: 'output_text', text, annotations: [], logprobs: [] }, sequence_number: 6 },
          { type: 'response.output_item.done', output_index: 0, item: msgCompleted, sequence_number: 7 },
          { type: 'response.completed', response: makeResp('completed', [msgCompleted], usage), sequence_number: 8 },
        ];
        for (const evt of events) {
          res.write(`event: ${evt.type}\ndata: ${JSON.stringify(evt)}\n\n`);
        }
        res.end();
        return;
      }

      const output = wantsToolCall
        ? [{
            id: 'fc_py_1',
            type: 'function_call',
            status: 'completed',
            call_id: 'call_py_resp_1',
            name: 'get_weather',
            arguments: '{"city":"Tokyo"}',
          }]
        : [{
            id: 'msg_py_resp_1',
            type: 'message',
            status: 'completed',
            role: 'assistant',
            content: [{ type: 'output_text', text: hasFnOutput ? 'py-responses-tool-final:Tokyo=22C' : 'py-responses-ok', annotations: [], logprobs: [] }],
          }];
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify(makeResp('completed', output, {
        input_tokens: 7,
        input_tokens_details: { cached_tokens: 0 },
        output_tokens: 3,
        output_tokens_details: { reasoning_tokens: 0 },
        total_tokens: 10,
      })));
      return;
    }

    res.writeHead(404, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ error: `unexpected mock route ${req.method} ${pathname}` }));
  });

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  return {
    baseUrl: `http://127.0.0.1:${port}`,
    hits,
    close: () => new Promise((resolve) => server.close(resolve)),
  };
}

async function apiJson(base, method, uri, headers, body) {
  const res = await fetch(`${base}${uri}`, {
    method,
    headers: {
      ...(body !== undefined ? { 'content-type': 'application/json' } : {}),
      ...headers,
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  let json = null;
  try { json = JSON.parse(text); } catch { json = { raw: text }; }
  return { status: res.status, json, text };
}

function runPythonDriver(python, extraEnv) {
  return new Promise((resolveDriver, rejectDriver) => {
    const child = spawn(python, [DRIVER], {
      env: { ...process.env, ...extraEnv },
      stdio: 'inherit',
    });
    child.once('error', rejectDriver);
    child.once('close', (status, signal) => {
      if (signal) rejectDriver(new Error(`Python LLM Gateway SDK driver terminated by ${signal}`));
      else if (status !== 0) rejectDriver(new Error(`Python LLM Gateway SDK driver exited ${status}`));
      else resolveDriver();
    });
  });
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-llm-gateway-py-e2e-'));
  const env = deploymentEnv(dir, { identityMode: 'self-managed', controlSealKey: SEAL_KEY });
  const mock = await startMockProviders();
  let server;

  try {
    const { python, anthropicVer, openaiVer } = provisionPython(dir);
    ({ server } = spawnServer('management-providers', PORT, env));
    await waitForPort(PORT);
    const base = `http://127.0.0.1:${PORT}`;
    const adminToken = fs.readFileSync(path.join(dir, 'identity', 'admin-token'), 'utf8').trim();
    const workspace = fs.readFileSync(path.join(dir, 'identity', 'platform-workspace-id'), 'utf8').trim();
    const adminHeaders = { authorization: `Bearer ${adminToken}` };

    for (const conn of [
      {
        idempotency_key: 'gw-py-e2e-anthropic',
        workspace_id: workspace,
        provider_id: 'anthropic',
        display_name: 'Mock Anthropic',
        dialect: 'anthropic_messages',
        base_url: `${mock.baseUrl}/anthropic/v1/`,
        timeout_secs: 30,
        secret: ANT_VAULT_SECRET,
      },
      {
        idempotency_key: 'gw-py-e2e-openai-chat',
        workspace_id: workspace,
        provider_id: 'openai',
        display_name: 'Mock OpenAI Chat',
        dialect: 'open_ai_chat',
        base_url: `${mock.baseUrl}/openai-chat/v1/`,
        timeout_secs: 30,
        secret: OAI_VAULT_SECRET,
      },
      {
        idempotency_key: 'gw-py-e2e-openai-responses',
        workspace_id: workspace,
        provider_id: 'openai',
        display_name: 'Mock OpenAI Responses',
        dialect: 'open_ai_responses',
        base_url: `${mock.baseUrl}/openai-responses/v1/`,
        timeout_secs: 30,
        secret: OAI_VAULT_SECRET,
      },
    ]) {
      const r = await apiJson(base, 'POST', '/v1/config/provider-connections', adminHeaders, conn);
      assert.ok(r.status === 200 || r.status === 201, `provision ${conn.idempotency_key}: ${r.status} ${r.text}`);
      assert.ok(r.json.sync.discovered > 0, `discovered models for ${conn.idempotency_key}`);
    }

    const roMint = await apiJson(base, 'POST', '/v1/config/iam/tokens', adminHeaders, {
      workspace_id: workspace,
      role: 'workspace_restricted_developer',
    });
    assert.equal(roMint.status, 201, `mint ro token: ${roMint.text}`);

    const revokedMint = await apiJson(base, 'POST', '/v1/config/iam/tokens', adminHeaders, {
      workspace_id: workspace,
      role: 'workspace_admin',
    });
    assert.equal(revokedMint.status, 201);
    const revokeRes = await apiJson(
      base,
      'DELETE',
      `/v1/config/iam/tokens/${revokedMint.json.api_token.id}`,
      adminHeaders,
    );
    assert.equal(revokeRes.status, 200);

    await runPythonDriver(python, {
      AWAKEN_GATEWAY_BASE_URL: base,
      AWAKEN_GATEWAY_ADMIN_TOKEN: adminToken,
      AWAKEN_GATEWAY_RO_TOKEN: roMint.json.token,
      AWAKEN_GATEWAY_REVOKED_TOKEN: revokedMint.json.token,
    });

    assert.ok(mock.hits.anthropicMessages > 0, 'Anthropic messages upstream exercised');
    assert.ok(mock.hits.anthropicCountTokens > 0, 'Anthropic count_tokens upstream exercised');
    assert.ok(mock.hits.openaiChat > 0, 'OpenAI Chat upstream exercised');
    assert.ok(mock.hits.openaiResponses > 0, 'OpenAI Responses upstream exercised');
    pass(`Python official SDKs (anthropic==${anthropicVer}, openai==${openaiVer}) verified end-to-end`);
    console.log(
      `E2E PASS: stateless LLM Gateway official Python SDKs (anthropic==${anthropicVer}, openai==${openaiVer}).`,
    );
  } finally {
    if (server) await stopServer(server);
    await mock.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
  process.exitCode = 0;
}

main().catch((err) => {
  console.error('E2E FAIL:', err);
  process.exitCode = 1;
});
