/**
 * Pi Coding Agent (@earendil-works/pi-coding-agent) + Anthropic @anthropic-ai/sandbox-runtime (bwrap).
 * Every tool call executes inside a real Linux Bubblewrap (`bwrap`) sandbox constructed by
 * Anthropic's official `@anthropic-ai/sandbox-runtime` `SandboxManager.wrapWithSandbox`.
 */
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { exec } from 'node:child_process';
import { promisify } from 'node:util';
import { fileURLToPath } from 'node:url';
import {
  createAgentSessionFromServices,
  createAgentSessionServices,
  SessionManager,
} from '@earendil-works/pi-coding-agent';
import { SandboxManager } from '../node-srt/node_modules/@anthropic-ai/sandbox-runtime/dist/index.js';

const execAsync = promisify(exec);
const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PI_VERSION = JSON.parse(
  fs.readFileSync(path.join(__dirname, 'node_modules/@earendil-works/pi-coding-agent/package.json'), 'utf8'),
).version;
const SRT_VERSION = JSON.parse(
  fs.readFileSync(path.join(__dirname, '../node-srt/node_modules/@anthropic-ai/sandbox-runtime/package.json'), 'utf8'),
).version;

const MOCK_LLM_URL = process.env.MOCK_LLM_URL || 'http://127.0.0.1:48000';
const PORT = Number(process.env.BENCH_PORT || 48113);
const FIXTURE_PATH = process.env.BENCH_FIXTURE_PATH || '';

const agentDir = fs.mkdtempSync(path.join(os.tmpdir(), 'bench-pi-bwrap-'));
const sessionsDir = path.join(agentDir, 'sessions');
fs.mkdirSync(sessionsDir, { recursive: true });
const policyCopy = path.join(agentDir, 'policy.txt');
if (FIXTURE_PATH && fs.existsSync(FIXTURE_PATH)) {
  fs.copyFileSync(FIXTURE_PATH, policyCopy);
} else {
  fs.writeFileSync(policyCopy, 'Policy STAY-180: max USD 180/night tax included; escalate overage to manual review.\n');
}

await SandboxManager.initialize({
  network: { allowedDomains: [], deniedDomains: [] },
  filesystem: { denyRead: [], allowWrite: [agentDir], denyWrite: [] },
});

fs.writeFileSync(path.join(agentDir, 'auth.json'), JSON.stringify({
  bench: { type: 'api_key', key: 'bench-key' },
}));
fs.writeFileSync(path.join(agentDir, 'models.json'), JSON.stringify({
  providers: {
    bench: {
      baseUrl: `${MOCK_LLM_URL}/v1`,
      api: 'openai-completions',
      apiKey: 'bench-key', // awaken-allow(secret): local mock benchmark placeholder
      models: [{
        id: 'bench-model',
        name: 'Bench Model',
        reasoning: false,
        input: ['text'],
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
        contextWindow: 128000,
        maxTokens: 4096,
      }],
    },
  },
}));

const sandboxedReadTool = {
  name: 'lookup_policy',
  label: 'Lookup Policy (bwrap)',
  description: 'Read corporate travel policy inside a Linux Bubblewrap sandbox.',
  parameters: {
    type: 'object',
    properties: { policy_id: { type: 'string' } },
    required: ['policy_id'],
  },
  async execute(_toolCallId, params) {
    const pid = params?.policy_id || 'STAY-180';
    const cmd = await SandboxManager.wrapWithSandbox(`cat "${policyCopy}"`);
    const { stdout } = await execAsync(cmd, { timeout: 15_000 });
    return {
      content: [{ type: 'text', text: stdout.trim() }],
      details: { policy_id: pid, sandbox: 'bwrap' },
    };
  },
};

const services = await createAgentSessionServices({
  cwd: agentDir,
  agentDir,
  resourceLoaderOptions: {
    noExtensions: true,
    noSkills: true,
    noPromptTemplates: true,
    noThemes: true,
    systemPrompt: 'You are a corporate travel expense auditor. Always verify policy STAY-180 via lookup_policy.',
  },
});

const benchModel = services.modelRuntime.getModel('bench', 'bench-model');
if (!benchModel) throw new Error('Failed to resolve bench/bench-model');

const sessions = new Map();
async function getOrCreateSession(sessionId) {
  let entry = sessions.get(sessionId);
  if (!entry) {
    const mgr = SessionManager.create(agentDir, sessionsDir);
    const created = await createAgentSessionFromServices({
      services,
      sessionManager: mgr,
      model: benchModel,
      noTools: 'builtin',
      customTools: [sandboxedReadTool],
    });
    entry = created.session;
    sessions.set(sessionId, entry);
  }
  return entry;
}

const server = http.createServer((req, res) => {
  if (req.method === 'GET' && req.url === '/healthz') {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true, runtime: 'pi-bwrap', piVersion: PI_VERSION, srtVersion: SRT_VERSION }));
    return;
  }
  if (req.method === 'POST' && req.url === '/cleanup') {
    sessions.clear();
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ cleaned: true }));
    return;
  }
  if (req.method === 'POST' && req.url === '/run') {
    let raw = '';
    req.on('data', (c) => { raw += c; });
    req.on('end', () => {
      void (async () => {
        try {
          const { session_id, prompt } = JSON.parse(raw || '{}');
          const session = await getOrCreateSession(session_id);
          await session.prompt(prompt);
          const msgs = session.messages || [];
          const last = [...msgs].reverse().find((m) => m.role === 'assistant');
          const text = Array.isArray(last?.content)
            ? last.content.filter((b) => b.type === 'text').map((b) => b.text).join('')
            : String(last?.content || '');
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: text.includes('BENCH_OK'), output: text, messages: msgs.length }));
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

process.on('SIGTERM', async () => {
  try { await SandboxManager.reset(); } catch {}
  try { fs.rmSync(agentDir, { recursive: true, force: true }); } catch {}
  process.exit(0);
});

server.listen(PORT, '127.0.0.1', () => {
  console.log(JSON.stringify({ ready: true, runtime: 'pi-bwrap', port: PORT, piVersion: PI_VERSION, srtVersion: SRT_VERSION }));
});
