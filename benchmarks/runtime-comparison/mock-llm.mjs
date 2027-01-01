/**
 * Zero-jitter local deterministic Mock LLM server for fair runtime-overhead benchmarking.
 * Speaks:
 *  - GET  /v1/models, /models
 *  - POST /v1/chat/completions (OpenAI Chat Completions — SSE streaming & JSON)
 *  - POST /v1/responses        (OpenAI Responses API — SSE streaming & JSON)
 *  - POST /v1/messages         (Anthropic Messages API — SSE streaming & JSON)
 *
 * Deterministic 2-turn protocol:
 *  - Turn 1 (no tool result yet, and request advertises tools): emits a deterministic tool call
 *    matching the first advertised tool (`lookup_policy` or `read` etc.).
 *  - Turn 2 (tool result present, or no tools advertised): emits a deterministic final text answer.
 */
import http from 'node:http';
import { setTimeout as delay } from 'node:timers/promises';

const FINAL_ANSWER = 'BENCH_OK: STAY-180 policy verified (cap USD 180/night, submitted USD 210, overage USD 30 -> escalate).';

function hasToolResultInOpenAiMessages(messages = []) {
  for (const m of messages) {
    if (m.role === 'tool' || m.role === 'function') return true;
    if (Array.isArray(m.content) && m.content.some((b) => b?.type === 'tool_result' || b?.type === 'function_call_output')) {
      return true;
    }
  }
  return false;
}

function hasToolResultInResponsesInput(input) {
  if (!Array.isArray(input)) return false;
  return input.some((item) => item?.type === 'function_call_output' || item?.role === 'tool');
}

function hasToolResultInAnthropicMessages(messages = []) {
  for (const m of messages) {
    if (Array.isArray(m.content) && m.content.some((b) => b?.type === 'tool_result')) return true;
  }
  return false;
}

function pickToolCall(tools, fixturePath) {
  if (!Array.isArray(tools) || tools.length === 0) return null;
  const preferred = tools.find((t) => {
    const name = t?.function?.name || t?.name || '';
    return name === 'lookup_policy' || name === 'read';
  }) || tools[0];
  const name = preferred?.function?.name || preferred?.name || '';
  if (!name) return null;
  if (name === 'lookup_policy') return { name, args: { policy_id: 'STAY-180' } };
  if (name === 'read') return { name, args: { path: fixturePath } };
  return null;
}

function splitAnswerChunks(text, count) {
  const n = Math.max(1, Math.min(Number(count) || 1, text.length));
  if (n === 1) return [text];
  const chunks = [];
  const step = Math.ceil(text.length / n);
  for (let i = 0; i < text.length; i += step) {
    chunks.push(text.slice(i, i + step));
  }
  return chunks;
}

export function startMockLlmServer({
  port = 0,
  firstTokenMs = 0,
  streamChunks = 1,
  interTokenMs = 0,
  fixturePath = '/tmp/bench-policy.txt',
} = {}) {
  let reqCount = 0;
  let currentDelayMs = firstTokenMs;
  let currentStreamChunks = Math.max(1, Number(streamChunks) || 1);
  let currentInterTokenMs = Math.max(0, Number(interTokenMs) || 0);
  let currentFixturePath = fixturePath;

  const server = http.createServer((req, res) => {
    const pathname = (req.url || '').split('?', 1)[0];
    if (req.method === 'GET' && (pathname === '/models' || pathname.endsWith('/models'))) {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({
        object: 'list',
        data: [{ id: 'bench-model', object: 'model', type: 'model', display_name: 'Bench Model' }],
        has_more: false,
      }));
      return;
    }
    if (req.method === 'GET' && pathname === '/healthz') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({
        ok: true,
        requests: reqCount,
        firstTokenMs: currentDelayMs,
        streamChunks: currentStreamChunks,
        interTokenMs: currentInterTokenMs,
      }));
      return;
    }

    let raw = '';
    req.on('data', (c) => { raw += c; });
    req.on('end', () => {
      void (async () => {
        reqCount += 1;
        if (currentDelayMs > 0) await delay(currentDelayMs);
        let body = {};
        try { body = JSON.parse(raw || '{}'); } catch {}
        const model = body.model || 'bench-model';
        const callId = `call_${reqCount}`;

        // 1. OpenAI Chat Completions (/v1/chat/completions)
        if (req.method === 'POST' && pathname.endsWith('/chat/completions')) {
          const wantTool = !hasToolResultInOpenAiMessages(body.messages) ? pickToolCall(body.tools, currentFixturePath) : null;
          if (body.stream) {
            res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8', 'cache-control': 'no-cache' });
            const emit = (obj) => res.write(`data: ${JSON.stringify(obj)}\n\n`);
            const id = `chatcmpl_${reqCount}`;
            if (wantTool) {
              emit({
                id, object: 'chat.completion.chunk', created: Math.floor(Date.now() / 1000), model,
                choices: [{ index: 0, delta: { role: 'assistant', content: null, tool_calls: [{ index: 0, id: callId, type: 'function', function: { name: wantTool.name, arguments: JSON.stringify(wantTool.args) } }] }, finish_reason: null }],
              });
              emit({
                id, object: 'chat.completion.chunk', created: Math.floor(Date.now() / 1000), model,
                choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }],
                usage: { prompt_tokens: 48, completion_tokens: 18, total_tokens: 66 },
              });
            } else {
              const chunks = splitAnswerChunks(FINAL_ANSWER, currentStreamChunks);
              for (let ci = 0; ci < chunks.length; ci += 1) {
                if (ci > 0 && currentInterTokenMs > 0) await delay(currentInterTokenMs);
                emit({
                  id, object: 'chat.completion.chunk', created: Math.floor(Date.now() / 1000), model,
                  choices: [{ index: 0, delta: ci === 0 ? { role: 'assistant', content: chunks[ci] } : { content: chunks[ci] }, finish_reason: null }],
                });
              }
              emit({
                id, object: 'chat.completion.chunk', created: Math.floor(Date.now() / 1000), model,
                choices: [{ index: 0, delta: {}, finish_reason: 'stop' }],
                usage: { prompt_tokens: 64, completion_tokens: 24, total_tokens: 88 },
              });
            }
            res.write('data: [DONE]\n\n');
            res.end();
            return;
          }
          res.writeHead(200, { 'content-type': 'application/json' });
          if (wantTool) {
            res.end(JSON.stringify({
              id: `chatcmpl_${reqCount}`, object: 'chat.completion', created: Math.floor(Date.now() / 1000), model,
              choices: [{ index: 0, message: { role: 'assistant', content: null, tool_calls: [{ id: callId, type: 'function', function: { name: wantTool.name, arguments: JSON.stringify(wantTool.args) } }] }, finish_reason: 'tool_calls' }],
              usage: { prompt_tokens: 48, completion_tokens: 18, total_tokens: 66 },
            }));
          } else {
            res.end(JSON.stringify({
              id: `chatcmpl_${reqCount}`, object: 'chat.completion', created: Math.floor(Date.now() / 1000), model,
              choices: [{ index: 0, message: { role: 'assistant', content: FINAL_ANSWER }, finish_reason: 'stop' }],
              usage: { prompt_tokens: 64, completion_tokens: 24, total_tokens: 88 },
            }));
          }
          return;
        }

        // 2. OpenAI Responses API (/v1/responses)
        if (req.method === 'POST' && pathname.endsWith('/responses')) {
          const wantTool = !hasToolResultInResponsesInput(body.input) ? pickToolCall(body.tools, currentFixturePath) : null;
          const respId = `resp_${reqCount}`;
          const output = wantTool
            ? [{ id: `fc_${reqCount}`, type: 'function_call', call_id: callId, name: wantTool.name, arguments: JSON.stringify(wantTool.args), status: 'completed' }]
            : [{ id: `msg_${reqCount}`, type: 'message', role: 'assistant', status: 'completed', content: [{ type: 'output_text', text: FINAL_ANSWER, annotations: [] }] }];
          const fullResp = {
            id: respId, object: 'response', created_at: Math.floor(Date.now() / 1000), status: 'completed', model,
            output, output_text: wantTool ? '' : FINAL_ANSWER,
            usage: { input_tokens: 52, output_tokens: 22, total_tokens: 74 },
          };
          if (body.stream) {
            res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8', 'cache-control': 'no-cache' });
            const emit = (ev, data) => res.write(`event: ${ev}\ndata: ${JSON.stringify(data)}\n\n`);
            emit('response.created', { type: 'response.created', response: { ...fullResp, status: 'in_progress', output: [] } });
            if (wantTool) {
              emit('response.output_item.added', { type: 'response.output_item.added', output_index: 0, item: { ...output[0], status: 'in_progress', arguments: '' } });
              emit('response.function_call_arguments.delta', { type: 'response.function_call_arguments.delta', item_id: output[0].id, output_index: 0, delta: output[0].arguments });
              emit('response.function_call_arguments.done', { type: 'response.function_call_arguments.done', item_id: output[0].id, output_index: 0, arguments: output[0].arguments });
              emit('response.output_item.done', { type: 'response.output_item.done', output_index: 0, item: output[0] });
            } else {
              emit('response.output_item.added', { type: 'response.output_item.added', output_index: 0, item: { ...output[0], status: 'in_progress', content: [] } });
              emit('response.content_part.added', { type: 'response.content_part.added', item_id: output[0].id, output_index: 0, content_index: 0, part: { type: 'output_text', text: '', annotations: [] } });
              const chunks = splitAnswerChunks(FINAL_ANSWER, currentStreamChunks);
              for (let ci = 0; ci < chunks.length; ci += 1) {
                if (ci > 0 && currentInterTokenMs > 0) await delay(currentInterTokenMs);
                emit('response.output_text.delta', { type: 'response.output_text.delta', item_id: output[0].id, output_index: 0, content_index: 0, delta: chunks[ci] });
              }
              emit('response.output_text.done', { type: 'response.output_text.done', item_id: output[0].id, output_index: 0, content_index: 0, text: FINAL_ANSWER });
              emit('response.output_item.done', { type: 'response.output_item.done', output_index: 0, item: output[0] });
            }
            emit('response.completed', { type: 'response.completed', response: fullResp });
            res.end();
            return;
          }
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(JSON.stringify(fullResp));
          return;
        }

        // 3. Anthropic Messages API (/v1/messages)
        if (req.method === 'POST' && pathname.endsWith('/messages')) {
          const wantTool = !hasToolResultInAnthropicMessages(body.messages) ? pickToolCall(body.tools, currentFixturePath) : null;
          const msgId = `msg_${reqCount}`;
          if (body.stream) {
            res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8', 'cache-control': 'no-cache' });
            const emit = (ev, data) => res.write(`event: ${ev}\ndata: ${JSON.stringify(data)}\n\n`);
            emit('message_start', { type: 'message_start', message: { id: msgId, type: 'message', role: 'assistant', content: [], model, stop_reason: null, stop_sequence: null, usage: { input_tokens: 50, output_tokens: 1 } } });
            if (wantTool) {
              emit('content_block_start', { type: 'content_block_start', index: 0, content_block: { type: 'tool_use', id: callId, name: wantTool.name, input: {} } });
              emit('content_block_delta', { type: 'content_block_delta', index: 0, delta: { type: 'input_json_delta', partial_json: JSON.stringify(wantTool.args) } });
              emit('content_block_stop', { type: 'content_block_stop', index: 0 });
              emit('message_delta', { type: 'message_delta', delta: { stop_reason: 'tool_use', stop_sequence: null }, usage: { output_tokens: 18 } });
            } else {
              emit('content_block_start', { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } });
              const chunks = splitAnswerChunks(FINAL_ANSWER, currentStreamChunks);
              for (let ci = 0; ci < chunks.length; ci += 1) {
                if (ci > 0 && currentInterTokenMs > 0) await delay(currentInterTokenMs);
                emit('content_block_delta', { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: chunks[ci] } });
              }
              emit('content_block_stop', { type: 'content_block_stop', index: 0 });
              emit('message_delta', { type: 'message_delta', delta: { stop_reason: 'end_turn', stop_sequence: null }, usage: { output_tokens: 24 } });
            }
            emit('message_stop', { type: 'message_stop' });
            res.end();
            return;
          }
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(JSON.stringify({
            id: msgId, type: 'message', role: 'assistant', model,
            content: wantTool
              ? [{ type: 'tool_use', id: callId, name: wantTool.name, input: wantTool.args }]
              : [{ type: 'text', text: FINAL_ANSWER }],
            stop_reason: wantTool ? 'tool_use' : 'end_turn',
            usage: { input_tokens: 50, output_tokens: 24 },
          }));
          return;
        }

        res.writeHead(404, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: `Unhandled mock LLM route: ${req.method} ${pathname}` }));
      })();
    });
  });

  return new Promise((resolve) => {
    server.listen(port, '127.0.0.1', () => {
      const addr = server.address();
      resolve({
        server,
        port: addr.port,
        baseUrl: `http://127.0.0.1:${addr.port}`,
        getRequestCount: () => reqCount,
        resetRequestCount: () => { reqCount = 0; },
        setFirstTokenMs: (ms) => { currentDelayMs = Math.max(0, Number(ms) || 0); },
        setFixturePath: (p) => { currentFixturePath = p; },
        setStreamingProfile: ({ firstTokenMs: ft, streamChunks: sc, interTokenMs: it } = {}) => {
          if (ft !== undefined) currentDelayMs = Math.max(0, Number(ft) || 0);
          if (sc !== undefined) currentStreamChunks = Math.max(1, Number(sc) || 1);
          if (it !== undefined) currentInterTokenMs = Math.max(0, Number(it) || 0);
        },
        close: () => new Promise((r) => server.close(() => r())),
      });
    });
  });
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const port = Number(process.env.MOCK_LLM_PORT || 0);
  const firstTokenMs = Number(process.env.MOCK_LLM_DELAY_MS || 0);
  const inst = await startMockLlmServer({ port, firstTokenMs });
  console.log(JSON.stringify({ ready: true, baseUrl: inst.baseUrl }));
}
