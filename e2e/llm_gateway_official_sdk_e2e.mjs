// Stateless LLM Gateway E2E driven through BOTH official Node SDKs:
// - `@anthropic-ai/sdk` (`/v1/messages`, `/v1/messages/count_tokens`)
// - `openai` (`/openai/v1/*` and `/v1/openai/*` for Chat Completions, Responses, and Models)
// against a real AllInOne `awaken` server with embedded IAM (`self-managed`) and
// local loopback Anthropic + OpenAI mock provider upstreams.
//
// Run: (from e2e/)  node llm_gateway_official_sdk_e2e.mjs
//
// Causal graph: C1=caller API key (valid admin / read-only / revoked / missing /
// malformed Authorization + valid x-api-key); C2=target model dialect (same-dialect
// passthrough / cross-dialect GenaiExecutor / non-LLM acp selector); C3=request mode
// (sync / SSE streaming / tool calling + multi-turn tool results / error envelopes).
// Effects: E1=official `@anthropic-ai/sdk` messages.create/stream/countTokens + tool
// calling + cross-dialect succeed with Vault secret injection & caller auth stripping;
// E2=official `openai` SDK models/chat.completions/responses succeed on both
// `/openai/v1` and `/v1/openai` (sync + streaming + stream_options.include_usage +
// tool calling + cross-dialect -> Anthropic); E3=error envelopes parse into official
// SDK error classes (400/401/403/404/429) with zero upstream hits on ACP refusal.
// Decision table:
// | rule | auth | target | effects |
// | G1 | bootstrap admin | provider connections | endpoints + offerings discovered |
// | G2 | workspace admin | `@anthropic-ai/sdk` same + cross | E1 + E3 |
// | G3 | workspace admin | `openai` SDK same + cross | E2 + E3 |
// | G4 | missing/malformed/revoked/ro | gateway routes + acp | E3 (401/403/400, 0 upstream) |

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import Anthropic from '@anthropic-ai/sdk';
import OpenAI from 'openai';
import {
  availablePort,
  deploymentEnv,
  pass,
  spawnServer,
  stopServer,
  waitForPort,
} from './harness.mjs';

const PORT = await availablePort(Number(process.env.E2E_PORT));
const SEAL_KEY = 'aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899';
const ANT_VAULT_SECRET = 'sk-ant-e2e-vault-secret'; // awaken-allow(secret): synthetic loopback test token
const OAI_VAULT_SECRET = 'sk-oai-e2e-vault-secret'; // awaken-allow(secret): synthetic loopback test token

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

function messageTextIncludes(body, needle) {
  const serialized = JSON.stringify(body ?? {});
  return serialized.includes(needle);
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

    // Provider discovery endpoints used by POST /v1/config/provider-connections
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
      assert.equal(req.headers['x-api-key'], ANT_VAULT_SECRET, 'Anthropic upstream must receive Vault secret');
      assert.equal(req.headers.authorization, undefined, 'Caller Authorization must never leak to Anthropic upstream');
      const body = JSON.parse(await readBody(req));

      if (messageTextIncludes(body.messages, '__trigger_429__')) {
        res.writeHead(429, {
          'content-type': 'application/json',
          'retry-after': '1',
          'x-should-retry': 'false',
        });
        res.end(JSON.stringify({
          type: 'error',
          error: { type: 'rate_limit_error', message: 'mock anthropic rate limit' },
        }));
        return;
      }

      const wantsToolCall = Array.isArray(body.tools) && body.tools.length > 0 && !hasAnthropicToolResult(body.messages);
      const hasToolRes = hasAnthropicToolResult(body.messages);

      if (body.stream) {
        res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8' });
        if (wantsToolCall) {
          res.write(
            'event: message_start\n'
            + `data: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_e2e_tool_sse', type: 'message', role: 'assistant', content: [], model: body.model, usage: { input_tokens: 16, output_tokens: 0 } } })}\n\n`
            + 'event: content_block_start\n'
            + 'data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_ant_sse_1","name":"get_weather","input":{}}}\n\n'
            + 'event: content_block_delta\n'
            + 'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\\"city\\":\\"Tokyo\\"}"}}\n\n'
            + 'event: content_block_stop\n'
            + 'data: {"type":"content_block_stop","index":0}\n\n'
            + 'event: message_delta\n'
            + 'data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":9}}\n\n'
            + 'event: message_stop\n'
            + 'data: {"type":"message_stop"}\n\n',
          );
        } else {
          const text = hasToolRes ? 'anthropic-tool-final:Tokyo=22C' : 'stream-hello-sdk';
          res.write(
            'event: message_start\n'
            + `data: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_e2e_sse', type: 'message', role: 'assistant', content: [], model: body.model, usage: { input_tokens: 14, output_tokens: 0 } } })}\n\n`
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
        }
        res.end();
        return;
      }

      res.writeHead(200, { 'content-type': 'application/json' });
      if (wantsToolCall) {
        res.end(JSON.stringify({
          id: 'msg_e2e_tool',
          type: 'message',
          role: 'assistant',
          model: body.model,
          content: [{
            type: 'tool_use',
            id: 'toolu_ant_1',
            name: 'get_weather',
            input: { city: 'Tokyo' },
          }],
          stop_reason: 'tool_use',
          stop_sequence: null,
          usage: { input_tokens: 15, output_tokens: 8 },
        }));
        return;
      }
      res.end(JSON.stringify({
        id: 'msg_e2e_ok',
        type: 'message',
        role: 'assistant',
        model: body.model,
        content: [{
          type: 'text',
          text: hasToolRes ? 'anthropic-tool-final:Tokyo=22C' : 'anthropic-mock-ok',
        }],
        stop_reason: 'end_turn',
        stop_sequence: null,
        usage: { input_tokens: 11, output_tokens: 5 },
      }));
      return;
    }

    if (req.method === 'POST' && pathname === '/anthropic/v1/messages/count_tokens') {
      hits.anthropicCountTokens += 1;
      assert.equal(req.headers['x-api-key'], ANT_VAULT_SECRET, 'count_tokens must receive Vault secret');
      assert.equal(req.headers.authorization, undefined, 'Caller Authorization must never leak to count_tokens');
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ input_tokens: 42 }));
      return;
    }

    if (req.method === 'POST' && pathname === '/openai-chat/v1/chat/completions') {
      hits.openaiChat += 1;
      assert.equal(
        req.headers.authorization,
        `Bearer ${OAI_VAULT_SECRET}`,
        'OpenAI Chat upstream must receive Vault Bearer secret',
      );
      assert.equal(req.headers['x-api-key'], undefined, 'Caller x-api-key must never leak to OpenAI upstream');
      const body = JSON.parse(await readBody(req));

      if (messageTextIncludes(body.messages, '__trigger_429__')) {
        res.writeHead(429, {
          'content-type': 'application/json',
          'retry-after': '1',
          'x-should-retry': 'false',
        });
        res.end(JSON.stringify({
          error: {
            message: 'mock openai rate limit',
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
        if (wantsToolCall) {
          res.write(
            `data: ${JSON.stringify({ id: 'chatcmpl_e2e_tool_sse', object: 'chat.completion.chunk', created: 1700000000, model: body.model, choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, id: 'call_oai_sse_1', type: 'function', function: { name: 'get_weather', arguments: '{"city":' } }] }, logprobs: null, finish_reason: null }] })}\n\n`
            + `data: ${JSON.stringify({ id: 'chatcmpl_e2e_tool_sse', object: 'chat.completion.chunk', created: 1700000000, model: body.model, choices: [{ index: 0, delta: { tool_calls: [{ index: 0, function: { arguments: '"Tokyo"}' } }] }, logprobs: null, finish_reason: null }] })}\n\n`
            + `data: ${JSON.stringify({ id: 'chatcmpl_e2e_tool_sse', object: 'chat.completion.chunk', created: 1700000000, model: body.model, choices: [{ index: 0, delta: {}, logprobs: null, finish_reason: 'tool_calls' }] })}\n\n`,
          );
        } else {
          const content = hasToolRes ? 'openai-tool-final:Tokyo=22C' : 'openai-sse-ok';
          res.write(
            `data: ${JSON.stringify({ id: 'chatcmpl_e2e_sse', object: 'chat.completion.chunk', created: 1700000000, model: body.model, choices: [{ index: 0, delta: { role: 'assistant', content }, logprobs: null, finish_reason: null }] })}\n\n`
            + `data: ${JSON.stringify({ id: 'chatcmpl_e2e_sse', object: 'chat.completion.chunk', created: 1700000000, model: body.model, choices: [{ index: 0, delta: {}, logprobs: null, finish_reason: 'stop' }] })}\n\n`,
          );
        }
        if (body.stream_options?.include_usage) {
          res.write(
            `data: ${JSON.stringify({ id: 'chatcmpl_e2e_sse', object: 'chat.completion.chunk', created: 1700000000, model: body.model, choices: [], usage: { prompt_tokens: 9, completion_tokens: 4, total_tokens: 13 } })}\n\n`,
          );
        }
        res.write('data: [DONE]\n\n');
        res.end();
        return;
      }

      res.writeHead(200, { 'content-type': 'application/json' });
      if (wantsToolCall) {
        res.end(JSON.stringify({
          id: 'chatcmpl_e2e_tool',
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
                id: 'call_oai_1',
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
        id: 'chatcmpl_e2e_ok',
        object: 'chat.completion',
        created: 1700000000,
        model: body.model,
        choices: [{
          index: 0,
          message: {
            role: 'assistant',
            content: hasToolRes ? 'openai-tool-final:Tokyo=22C' : 'openai-chat-mock-ok',
            refusal: null,
          },
          logprobs: null,
          finish_reason: 'stop',
        }],
        usage: { prompt_tokens: 9, completion_tokens: 4, total_tokens: 13 },
      }));
      return;
    }

    if (req.method === 'POST' && pathname === '/openai-responses/v1/responses') {
      hits.openaiResponses += 1;
      assert.equal(
        req.headers.authorization,
        `Bearer ${OAI_VAULT_SECRET}`,
        'OpenAI Responses upstream must receive Vault Bearer secret',
      );
      assert.equal(req.headers['x-api-key'], undefined, 'Caller x-api-key must never leak to Responses upstream');
      const body = JSON.parse(await readBody(req));
      const hasFnOutput = Array.isArray(body.input) && body.input.some((i) => i?.type === 'function_call_output');
      const wantsToolCall = Array.isArray(body.tools) && body.tools.length > 0 && !hasFnOutput;

      const makeResp = (status, output, usage) => ({
        id: 'resp_e2e_ok',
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
        const text = hasFnOutput ? 'openai-responses-tool-final:Tokyo=22C' : 'openai-responses-sse-ok';
        const msgCompleted = {
          id: 'msg_resp_sse_1',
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
          { type: 'response.output_item.added', output_index: 0, item: { id: 'msg_resp_sse_1', type: 'message', status: 'in_progress', role: 'assistant', content: [] }, sequence_number: 2 },
          { type: 'response.content_part.added', item_id: 'msg_resp_sse_1', output_index: 0, content_index: 0, part: { type: 'output_text', text: '', annotations: [], logprobs: [] }, sequence_number: 3 },
          { type: 'response.output_text.delta', item_id: 'msg_resp_sse_1', output_index: 0, content_index: 0, delta: text, logprobs: [], sequence_number: 4 },
          { type: 'response.output_text.done', item_id: 'msg_resp_sse_1', output_index: 0, content_index: 0, text, logprobs: [], sequence_number: 5 },
          { type: 'response.content_part.done', item_id: 'msg_resp_sse_1', output_index: 0, content_index: 0, part: { type: 'output_text', text, annotations: [], logprobs: [] }, sequence_number: 6 },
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
            id: 'fc_resp_1',
            type: 'function_call',
            status: 'completed',
            call_id: 'call_resp_1',
            name: 'get_weather',
            arguments: '{"city":"Tokyo"}',
          }]
        : [{
            id: 'msg_resp_1',
            type: 'message',
            status: 'completed',
            role: 'assistant',
            content: [{
              type: 'output_text',
              text: hasFnOutput ? 'openai-responses-tool-final:Tokyo=22C' : 'openai-responses-mock-ok',
              annotations: [],
              logprobs: [],
            }],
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

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-llm-gateway-e2e-'));
  const env = deploymentEnv(dir, { identityMode: 'self-managed', controlSealKey: SEAL_KEY });
  const mock = await startMockProviders();
  let server;

  try {
    ({ server } = spawnServer('management-providers', PORT, env));
    await waitForPort(PORT);
    const base = `http://127.0.0.1:${PORT}`;
    const adminToken = fs.readFileSync(path.join(dir, 'identity', 'admin-token'), 'utf8').trim();
    const workspace = fs.readFileSync(path.join(dir, 'identity', 'platform-workspace-id'), 'utf8').trim();
    const adminHeaders = { authorization: `Bearer ${adminToken}` };

    // ── G1: Provision real Anthropic + OpenAI Chat + OpenAI Responses endpoints ──
    for (const conn of [
      {
        idempotency_key: 'gw-e2e-anthropic',
        workspace_id: workspace,
        provider_id: 'anthropic',
        display_name: 'Mock Anthropic',
        dialect: 'anthropic_messages',
        base_url: `${mock.baseUrl}/anthropic/v1/`,
        timeout_secs: 30,
        secret: ANT_VAULT_SECRET,
      },
      {
        idempotency_key: 'gw-e2e-openai-chat',
        workspace_id: workspace,
        provider_id: 'openai',
        display_name: 'Mock OpenAI Chat',
        dialect: 'open_ai_chat',
        base_url: `${mock.baseUrl}/openai-chat/v1/`,
        timeout_secs: 30,
        secret: OAI_VAULT_SECRET,
      },
      {
        idempotency_key: 'gw-e2e-openai-responses',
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
    pass('G1: provisioned Anthropic + OpenAI Chat + OpenAI Responses connections via Control API');

    // ── G2: Official @anthropic-ai/sdk driving Awaken as a Claude Platform gateway ──
    const anthropic = new Anthropic({ baseURL: base, apiKey: adminToken, maxRetries: 0 });
    const weatherAnthropicTool = {
      name: 'get_weather',
      description: 'Look up city weather',
      input_schema: { type: 'object', properties: { city: { type: 'string' } }, required: ['city'] },
    };

    const msg = await anthropic.messages.create({
      model: 'claude-sonnet-4-5',
      max_tokens: 64,
      system: [{ type: 'text', text: 'Be concise.' }],
      messages: [{ role: 'user', content: 'Hello from official SDK' }],
    });
    assert.equal(msg.type, 'message');
    assert.equal(msg.content[0].type, 'text');
    assert.equal(msg.content[0].text, 'anthropic-mock-ok');
    assert.equal(msg.usage.input_tokens, 11);

    // Same-dialect Anthropic SSE streaming
    const stream = anthropic.messages.stream({
      model: 'claude-sonnet-4-5',
      max_tokens: 64,
      messages: [{ role: 'user', content: 'Stream please' }],
    });
    const deltas = [];
    stream.on('text', (delta) => deltas.push(delta));
    const finalMsg = await stream.finalMessage();
    assert.equal(deltas.join(''), 'stream-hello-sdk');
    assert.equal(finalMsg.stop_reason, 'end_turn');
    assert.equal(finalMsg.usage.input_tokens, 14);
    assert.equal(finalMsg.usage.output_tokens, 6);

    // Same-dialect Anthropic multi-turn tool use -> tool_result
    const antTool1 = await anthropic.messages.create({
      model: 'claude-sonnet-4-5',
      max_tokens: 64,
      tools: [weatherAnthropicTool],
      messages: [{ role: 'user', content: 'Weather in Tokyo?' }],
    });
    assert.equal(antTool1.stop_reason, 'tool_use');
    assert.equal(antTool1.content[0].type, 'tool_use');
    assert.equal(antTool1.content[0].name, 'get_weather');
    const antTool2 = await anthropic.messages.create({
      model: 'claude-sonnet-4-5',
      max_tokens: 64,
      tools: [weatherAnthropicTool],
      messages: [
        { role: 'user', content: 'Weather in Tokyo?' },
        { role: 'assistant', content: antTool1.content },
        { role: 'user', content: [{ type: 'tool_result', tool_use_id: antTool1.content[0].id, content: '22C' }] },
      ],
    });
    assert.equal(antTool2.content[0].text, 'anthropic-tool-final:Tokyo=22C');

    // countTokens: same-dialect succeeds, cross-dialect fails closed with BadRequestError (400)
    const counted = await anthropic.messages.countTokens({
      model: 'claude-sonnet-4-5',
      messages: [{ role: 'user', content: 'Count me' }],
    });
    assert.equal(counted.input_tokens, 42);
    await assert.rejects(
      () => anthropic.messages.countTokens({
        model: 'gpt-4.1',
        messages: [{ role: 'user', content: 'Count cross-dialect' }],
      }),
      (err) => err instanceof Anthropic.BadRequestError && err.status === 400,
      'cross-dialect countTokens must raise Anthropic.BadRequestError (400)',
    );

    // Cross-dialect via official @anthropic-ai/sdk -> OpenAI Chat (sync + stream + tool use)
    const crossAntToOai = await anthropic.messages.create({
      model: 'gpt-4.1',
      max_tokens: 64,
      messages: [{ role: 'user', content: 'Cross dialect from Anthropic SDK' }],
    });
    assert.equal(crossAntToOai.type, 'message');
    assert.equal(crossAntToOai.content[0].text, 'openai-chat-mock-ok');

    const crossAntStream = anthropic.messages.stream({
      model: 'gpt-4.1',
      max_tokens: 64,
      messages: [{ role: 'user', content: 'Stream cross dialect' }],
    });
    const crossAntDeltas = [];
    crossAntStream.on('text', (d) => crossAntDeltas.push(d));
    const crossAntFinal = await crossAntStream.finalMessage();
    assert.equal(crossAntDeltas.join(''), 'openai-sse-ok');
    assert.equal(crossAntFinal.stop_reason, 'end_turn');

    const crossAntTool = await anthropic.messages.create({
      model: 'gpt-4.1',
      max_tokens: 64,
      tools: [weatherAnthropicTool],
      messages: [{ role: 'user', content: 'Tool cross dialect' }],
    });
    assert.equal(crossAntTool.stop_reason, 'tool_use');
    assert.equal(crossAntTool.content[0].type, 'tool_use');
    assert.equal(crossAntTool.content[0].name, 'get_weather');

    // Upstream 429 parses cleanly as Anthropic.RateLimitError
    await assert.rejects(
      () => anthropic.messages.create({
        model: 'claude-sonnet-4-5',
        max_tokens: 16,
        messages: [{ role: 'user', content: '__trigger_429__' }],
      }),
      (err) => err instanceof Anthropic.RateLimitError && err.status === 429,
      'upstream 429 must parse as Anthropic.RateLimitError',
    );
    pass('G2: official @anthropic-ai/sdk sync, SSE stream, tools, countTokens, cross-dialect -> OpenAI & error classes');

    // ── G3: Official `openai` Node SDK on /openai/v1 and /v1/openai ──
    const openai = new OpenAI({ baseURL: `${base}/openai/v1`, apiKey: adminToken, maxRetries: 0 });
    const openaiCanonical = new OpenAI({ baseURL: `${base}/v1/openai`, apiKey: adminToken, maxRetries: 0 });
    const weatherOpenAiChatTool = {
      type: 'function',
      function: {
        name: 'get_weather',
        description: 'Look up city weather',
        parameters: { type: 'object', properties: { city: { type: 'string' } }, required: ['city'] },
      },
    };
    const weatherOpenAiRespTool = {
      type: 'function',
      name: 'get_weather',
      description: 'Look up city weather',
      parameters: { type: 'object', properties: { city: { type: 'string' } }, required: ['city'] },
    };

    // Models API on both /openai/v1 and /v1/openai
    const modelsAlias = await openai.models.list();
    const modelIds = modelsAlias.data.map((m) => m.id);
    assert.ok(modelIds.includes('claude-sonnet-4-5'), 'lists claude-sonnet-4-5');
    assert.ok(modelIds.includes('gpt-4.1'), 'lists gpt-4.1');
    assert.ok(modelIds.includes('gpt-5'), 'lists gpt-5');

    const modelsCanonical = await openaiCanonical.models.list();
    assert.deepEqual(modelsCanonical.data.map((m) => m.id), modelIds);

    const retrieved = await openai.models.retrieve('gpt-4.1');
    assert.equal(retrieved.id, 'gpt-4.1');
    assert.equal(retrieved.object, 'model');

    await assert.rejects(
      () => openai.models.retrieve('does-not-exist'),
      (err) => err instanceof OpenAI.NotFoundError && err.status === 404,
      'missing model must raise OpenAI.NotFoundError (404)',
    );

    // Same-dialect OpenAI Chat Completions: sync + developer role + tool calling + SSE stream_options
    const chatResp = await openai.chat.completions.create({
      model: 'gpt-4.1',
      messages: [
        { role: 'developer', content: 'Be terse.' },
        { role: 'user', content: 'Hello OpenAI Chat SDK' },
      ],
    });
    assert.equal(chatResp.choices[0].message.content, 'openai-chat-mock-ok');
    assert.equal(chatResp.usage.total_tokens, 13);

    const chatTool1 = await openai.chat.completions.create({
      model: 'gpt-4.1',
      tools: [weatherOpenAiChatTool],
      messages: [{ role: 'user', content: 'Weather in Tokyo?' }],
    });
    assert.equal(chatTool1.choices[0].finish_reason, 'tool_calls');
    assert.equal(chatTool1.choices[0].message.tool_calls[0].function.name, 'get_weather');
    const chatTool2 = await openai.chat.completions.create({
      model: 'gpt-4.1',
      tools: [weatherOpenAiChatTool],
      messages: [
        { role: 'user', content: 'Weather in Tokyo?' },
        chatTool1.choices[0].message,
        { role: 'tool', tool_call_id: chatTool1.choices[0].message.tool_calls[0].id, content: '22C' },
      ],
    });
    assert.equal(chatTool2.choices[0].message.content, 'openai-tool-final:Tokyo=22C');

    const chatStream = await openaiCanonical.chat.completions.create({
      model: 'gpt-4.1',
      stream: true,
      stream_options: { include_usage: true },
      messages: [{ role: 'user', content: 'Stream OpenAI Chat' }],
    });
    let streamedChatText = '';
    let streamedChatUsage = null;
    for await (const chunk of chatStream) {
      streamedChatText += chunk.choices[0]?.delta?.content ?? '';
      if (chunk.usage) streamedChatUsage = chunk.usage;
    }
    assert.equal(streamedChatText, 'openai-sse-ok');
    assert.equal(streamedChatUsage?.total_tokens, 13);

    // Same-dialect OpenAI Responses API: sync + streaming + multi-turn function_call
    const respSync = await openai.responses.create({
      model: 'gpt-5',
      instructions: 'Be concise.',
      input: 'Hello OpenAI Responses SDK',
    });
    assert.equal(respSync.status, 'completed');
    assert.equal(respSync.output_text, 'openai-responses-mock-ok');
    assert.equal(respSync.usage.total_tokens, 10);

    const respStream = await openai.responses.create({
      model: 'gpt-5',
      stream: true,
      input: 'Stream OpenAI Responses',
    });
    let respStreamText = '';
    let sawRespCompleted = false;
    for await (const evt of respStream) {
      if (evt.type === 'response.output_text.delta') respStreamText += evt.delta;
      if (evt.type === 'response.completed') sawRespCompleted = true;
    }
    assert.equal(respStreamText, 'openai-responses-sse-ok');
    assert.ok(sawRespCompleted, 'Responses SSE must emit response.completed');

    const respTool1 = await openai.responses.create({
      model: 'gpt-5',
      tools: [weatherOpenAiRespTool],
      input: 'Weather in Tokyo?',
    });
    const fnCall = respTool1.output.find((item) => item.type === 'function_call');
    assert.ok(fnCall, 'Responses tool call returned function_call output');
    assert.equal(fnCall.name, 'get_weather');
    const respTool2 = await openai.responses.create({
      model: 'gpt-5',
      tools: [weatherOpenAiRespTool],
      input: [
        { type: 'message', role: 'user', content: 'Weather in Tokyo?' },
        { type: 'function_call', call_id: fnCall.call_id, name: fnCall.name, arguments: fnCall.arguments },
        { type: 'function_call_output', call_id: fnCall.call_id, output: '22C' },
      ],
    });
    assert.equal(respTool2.output_text, 'openai-responses-tool-final:Tokyo=22C');

    // Cross-dialect via official `openai` SDK -> Anthropic (`claude-sonnet-4-5`)
    // 1) Chat Completions sync, stream (+ stream_options.include_usage), and multi-turn tool calls
    const crossOaiChat = await openai.chat.completions.create({
      model: 'claude-sonnet-4-5',
      messages: [
        { role: 'developer', content: 'Be helpful.' },
        { role: 'user', content: 'Cross dialect Chat -> Anthropic' },
      ],
    });
    assert.equal(crossOaiChat.choices[0].message.content, 'anthropic-mock-ok');

    const crossOaiChatStream = await openai.chat.completions.create({
      model: 'claude-sonnet-4-5',
      stream: true,
      stream_options: { include_usage: true },
      messages: [{ role: 'user', content: 'Stream cross dialect Chat -> Anthropic' }],
    });
    let crossChatText = '';
    let crossChatUsage = null;
    for await (const chunk of crossOaiChatStream) {
      crossChatText += chunk.choices[0]?.delta?.content ?? '';
      if (chunk.usage) crossChatUsage = chunk.usage;
    }
    assert.equal(crossChatText, 'stream-hello-sdk');
    assert.ok(crossChatUsage && crossChatUsage.total_tokens > 0, 'cross-dialect include_usage emitted usage chunk');

    const crossOaiTool1 = await openai.chat.completions.create({
      model: 'claude-sonnet-4-5',
      tools: [weatherOpenAiChatTool],
      messages: [{ role: 'user', content: 'Cross dialect tool' }],
    });
    assert.equal(crossOaiTool1.choices[0].finish_reason, 'tool_calls');
    assert.equal(crossOaiTool1.choices[0].message.tool_calls[0].function.name, 'get_weather');
    const crossOaiTool2 = await openai.chat.completions.create({
      model: 'claude-sonnet-4-5',
      tools: [weatherOpenAiChatTool],
      messages: [
        { role: 'user', content: 'Cross dialect tool' },
        crossOaiTool1.choices[0].message,
        { role: 'tool', tool_call_id: crossOaiTool1.choices[0].message.tool_calls[0].id, content: '22C' },
      ],
    });
    assert.equal(crossOaiTool2.choices[0].message.content, 'anthropic-tool-final:Tokyo=22C');

    // 2) OpenAI Responses -> Anthropic (sync, streaming SSE lifecycle, multi-turn function_call)
    const crossRespSync = await openai.responses.create({
      model: 'claude-sonnet-4-5',
      instructions: 'Be concise.',
      input: 'Cross dialect Responses -> Anthropic',
    });
    assert.equal(crossRespSync.status, 'completed');
    assert.equal(crossRespSync.output_text, 'anthropic-mock-ok');

    const crossRespStream = await openai.responses.create({
      model: 'claude-sonnet-4-5',
      stream: true,
      input: 'Stream cross dialect Responses -> Anthropic',
    });
    let crossRespText = '';
    let crossRespCompleted = null;
    for await (const evt of crossRespStream) {
      if (evt.type === 'response.output_text.delta') crossRespText += evt.delta;
      if (evt.type === 'response.completed') crossRespCompleted = evt.response;
    }
    assert.equal(crossRespText, 'stream-hello-sdk');
    assert.equal(crossRespCompleted?.status, 'completed');

    const crossRespTool1 = await openai.responses.create({
      model: 'claude-sonnet-4-5',
      tools: [weatherOpenAiRespTool],
      input: 'Cross dialect Responses tool',
    });
    const crossFnCall = crossRespTool1.output.find((i) => i.type === 'function_call');
    assert.ok(crossFnCall, 'cross-dialect Responses tool call emitted function_call');
    const crossRespTool2 = await openai.responses.create({
      model: 'claude-sonnet-4-5',
      tools: [weatherOpenAiRespTool],
      input: [
        { type: 'message', role: 'user', content: 'Cross dialect Responses tool' },
        { type: 'function_call', call_id: crossFnCall.call_id, name: crossFnCall.name, arguments: crossFnCall.arguments },
        { type: 'function_call_output', call_id: crossFnCall.call_id, output: '22C' },
      ],
    });
    assert.equal(crossRespTool2.output_text, 'anthropic-tool-final:Tokyo=22C');

    // Error classes via official `openai` SDK (429 + 400 unsupported cross-dialect feature)
    await assert.rejects(
      () => openai.chat.completions.create({
        model: 'gpt-4.1',
        messages: [{ role: 'user', content: '__trigger_429__' }],
      }),
      (err) => err instanceof OpenAI.RateLimitError && err.status === 429,
      'upstream 429 must parse as OpenAI.RateLimitError',
    );
    await assert.rejects(
      () => openai.chat.completions.create({
        model: 'claude-sonnet-4-5',
        n: 2,
        messages: [{ role: 'user', content: 'unsupported n>1' }],
      }),
      (err) => err instanceof OpenAI.BadRequestError && err.status === 400,
      'unsupported cross-dialect parameter must raise OpenAI.BadRequestError (400)',
    );
    pass('G3: official `openai` SDK models, chat (sync/SSE/include_usage/tools), responses (sync/SSE/tools) & cross-dialect -> Anthropic');

    // ── G4: AuthN / AuthZ / Fail-closed boundaries via official SDKs ──
    const badKeyAnthropic = new Anthropic({ baseURL: base, apiKey: 'sk-awaken-invalid.key', maxRetries: 0 }); // awaken-allow(secret): dummy invalid key for 401 auth test
    await assert.rejects(
      () => badKeyAnthropic.messages.create({
        model: 'claude-sonnet-4-5',
        max_tokens: 16,
        messages: [{ role: 'user', content: 'nope' }],
      }),
      (err) => err instanceof Anthropic.AuthenticationError && err.status === 401,
      'invalid key -> Anthropic.AuthenticationError (401)',
    );

    const badKeyOpenAi = new OpenAI({ baseURL: `${base}/openai/v1`, apiKey: 'sk-awaken-invalid.key', maxRetries: 0 }); // awaken-allow(secret): dummy invalid key for 401 auth test
    await assert.rejects(
      () => badKeyOpenAi.chat.completions.create({
        model: 'gpt-4.1',
        messages: [{ role: 'user', content: 'nope' }],
      }),
      (err) => err instanceof OpenAI.AuthenticationError && err.status === 401,
      'invalid key -> OpenAI.AuthenticationError (401)',
    );

    const malformedAuth = await apiJson(base, 'POST', '/v1/messages', {
      authorization: 'Basic not-a-bearer',
      'x-api-key': adminToken,
    }, {
      model: 'claude-sonnet-4-5',
      max_tokens: 16,
      messages: [{ role: 'user', content: 'nope' }],
    });
    assert.equal(malformedAuth.status, 401, 'malformed Authorization must not fall back to x-api-key');

    // Read-only token: GET /models 200, POST inference -> PermissionDeniedError (403)
    const roMint = await apiJson(base, 'POST', '/v1/config/iam/tokens', adminHeaders, {
      workspace_id: workspace,
      role: 'workspace_restricted_developer',
    });
    assert.equal(roMint.status, 201, `mint ro token: ${roMint.text}`);
    const roToken = roMint.json.token;

    const roOpenAi = new OpenAI({ baseURL: `${base}/openai/v1`, apiKey: roToken, maxRetries: 0 });
    const roModels = await roOpenAi.models.list();
    assert.ok(roModels.data.length >= 3, 'read-only token can list models');
    await assert.rejects(
      () => roOpenAi.chat.completions.create({
        model: 'gpt-4.1',
        messages: [{ role: 'user', content: 'ro denied' }],
      }),
      (err) => err instanceof OpenAI.PermissionDeniedError && err.status === 403,
      'read-only token -> OpenAI.PermissionDeniedError (403)',
    );

    const roAnthropic = new Anthropic({ baseURL: base, apiKey: roToken, maxRetries: 0 });
    await assert.rejects(
      () => roAnthropic.messages.create({
        model: 'claude-sonnet-4-5',
        max_tokens: 16,
        messages: [{ role: 'user', content: 'ro denied' }],
      }),
      (err) => err instanceof Anthropic.PermissionDeniedError && err.status === 403,
      'read-only token -> Anthropic.PermissionDeniedError (403)',
    );

    // Mint + revoke token -> OpenAI.AuthenticationError (401)
    const tempMint = await apiJson(base, 'POST', '/v1/config/iam/tokens', adminHeaders, {
      workspace_id: workspace,
      role: 'workspace_admin',
    });
    assert.equal(tempMint.status, 201);
    const tempTokenId = tempMint.json.api_token?.id;
    assert.ok(typeof tempTokenId === 'string' && tempTokenId.length > 0, `mint returned api_token.id: ${tempMint.text}`);
    const revokeRes = await apiJson(base, 'DELETE', `/v1/config/iam/tokens/${tempTokenId}`, adminHeaders);
    assert.equal(revokeRes.status, 200);
    const revokedOpenAi = new OpenAI({ baseURL: `${base}/openai/v1`, apiKey: tempMint.json.token, maxRetries: 0 });
    await assert.rejects(
      () => revokedOpenAi.models.list(),
      (err) => err instanceof OpenAI.AuthenticationError && err.status === 401,
      'revoked key -> OpenAI.AuthenticationError (401)',
    );

    // Non-LLM ACP selector rejected 400 with zero extra upstream calls on both SDKs
    const hitsBefore = { ...mock.hits };
    await assert.rejects(
      () => anthropic.messages.create({
        model: 'acp:agy',
        max_tokens: 16,
        messages: [{ role: 'user', content: 'not stateless' }],
      }),
      (err) => err instanceof Anthropic.BadRequestError && err.status === 400,
      'acp selector -> Anthropic.BadRequestError (400)',
    );
    await assert.rejects(
      () => openai.chat.completions.create({
        model: 'acp:agy',
        messages: [{ role: 'user', content: 'not stateless' }],
      }),
      (err) => err instanceof OpenAI.BadRequestError && err.status === 400,
      'acp selector -> OpenAI.BadRequestError (400)',
    );
    assert.deepEqual(mock.hits, hitsBefore, 'ACP rejection must make zero upstream HTTP calls');
    pass('G4: AuthN/AuthZ boundaries via official SDK error classes (401/403/400 ACP with 0 upstream hits)');

    console.log('E2E PASS: stateless LLM Gateway official @anthropic-ai/sdk & openai Node SDK contracts verified.');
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
