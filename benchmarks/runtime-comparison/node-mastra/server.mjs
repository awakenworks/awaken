/**
 * Real Mastra (@mastra/core + @ai-sdk/openai) benchmark server.
 * Exposes:
 *  GET  /healthz -> {"ok": true, "runtime": "mastra", "version": "..."}
 *  POST /run     -> {"session_id": "...", "prompt": "..."} -> {"ok": true, "output": "..."}
 */
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { Agent } from '@mastra/core/agent';
import { createTool } from '@mastra/core/tools';
import { createOpenAI } from '@ai-sdk/openai';
import { z } from 'zod';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const MASTRA_VERSION = JSON.parse(
  fs.readFileSync(path.join(__dirname, 'node_modules/@mastra/core/package.json'), 'utf8'),
).version;

const MOCK_LLM_URL = process.env.MOCK_LLM_URL || 'http://127.0.0.1:48000';
const PORT = Number(process.env.BENCH_PORT || 48102);

const openai = createOpenAI({
  apiKey: 'bench-key', // awaken-allow(secret): local mock benchmark placeholder
  baseURL: `${MOCK_LLM_URL}/v1`,
});

const lookupPolicyTool = createTool({
  id: 'lookup_policy',
  description: 'Look up corporate travel policy limit by ID.',
  inputSchema: z.object({ policy_id: z.string() }),
  execute: async (input) => ({
    policy_id: input?.policy_id || input?.context?.policy_id || 'STAY-180',
    rule: 'Max USD 180/night tax included; escalate overage to manual review.',
  }),
});

const agent = new Agent({
  id: 'bench-mastra-agent',
  name: 'bench-mastra-agent',
  instructions: 'You are a corporate travel expense auditor. Always verify policy STAY-180 via lookup_policy.',
  model: openai.chat('bench-model'),
  tools: { lookup_policy: lookupPolicyTool },
});

const sessions = new Map();

const server = http.createServer((req, res) => {
  if (req.method === 'GET' && req.url === '/healthz') {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true, runtime: 'mastra', version: MASTRA_VERSION }));
    return;
  }
  if (req.method === 'POST' && req.url === '/run') {
    let raw = '';
    req.on('data', (c) => { raw += c; });
    req.on('end', () => {
      void (async () => {
        try {
          const { session_id, prompt } = JSON.parse(raw || '{}');
          const history = sessions.get(session_id) || [];
          const result = await agent.generate(
            [...history, { role: 'user', content: prompt }],
            { maxSteps: 4 },
          );
          const text = result?.text || '';
          sessions.set(session_id, [...history, { role: 'user', content: prompt }, { role: 'assistant', content: text }]);
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: true, output: text, steps: result?.steps?.length || 1 }));
        } catch (err) {
          res.writeHead(500, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: false, error: String(err?.message || err) }));
        }
      })();
    });
    return;
  }
  res.writeHead(404);
  res.end();
});

server.listen(PORT, '127.0.0.1', () => {
  console.log(JSON.stringify({ ready: true, runtime: 'mastra', port: PORT, version: MASTRA_VERSION }));
});
