// Reusable Shopify Toxiproxy control-plane supervisor for L2/L3 TCP fault injection
// (latency, TCP RST via reset_peer, black-hole timeout, packet slicing, bandwidth).
//
// Fails closed if `toxiproxy-server` is not installed (no silent degradation).
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { waitForValue } from '../harness.mjs';

export const PINNED_TOXIPROXY_VERSION = '2.13.0';
export const PINNED_TOXIPROXY_LINUX_AMD64_SHA256 =
  'bf529e8bb9a05cd293f45a3f1d0aa66ff9469680dcdca7e0ebeae21f1b83de89';

function reserveLoopbackPort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address();
      const port = typeof addr === 'object' && addr ? addr.port : 0;
      srv.close((err) => (err ? reject(err) : resolve(port)));
    });
  });
}

export function resolveToxiproxyBinary() {
  const explicit = process.env.AWAKEN_TOXIPROXY_BIN?.trim();
  if (explicit) {
    if (!fs.existsSync(explicit)) {
      throw new Error(`AWAKEN_TOXIPROXY_BIN does not exist: ${explicit}`);
    }
    return explicit;
  }
  const candidates = [
    path.join(os.homedir(), '.local', 'bin', 'toxiproxy-server'),
    '/usr/local/bin/toxiproxy-server',
    '/usr/bin/toxiproxy-server',
  ];
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  }
  const pathDirs = (process.env.PATH || '').split(path.delimiter).filter(Boolean);
  for (const dir of pathDirs) {
    const bin = path.join(dir, process.platform === 'win32' ? 'toxiproxy-server.exe' : 'toxiproxy-server');
    if (fs.existsSync(bin)) {
      return bin;
    }
  }
  throw new Error(
    `toxiproxy-server (${PINNED_TOXIPROXY_VERSION}) not found in AWAKEN_TOXIPROXY_BIN, ~/.local/bin, or PATH`
  );
}

async function waitForControlApi(baseUrl, child, timeoutMs = 5000) {
  return waitForValue(
    async () => {
      if (child.exitCode !== null) {
        throw new Error(`toxiproxy-server exited prematurely with code ${child.exitCode}`);
      }
      try {
        const res = await fetch(`${baseUrl}/version`, { signal: AbortSignal.timeout(500) });
        if (res.ok) {
          return await res.json();
        }
      } catch {
        // retry until control port binds
      }
      return null;
    },
    (version) => version !== null,
    `toxiproxy-server control API readiness at ${baseUrl}`,
    { timeoutMs, pollMs: 40 },
  );
}

export async function startToxiproxy({ binary = resolveToxiproxyBinary() } = {}) {
  const apiPort = await reserveLoopbackPort();
  const baseUrl = `http://127.0.0.1:${apiPort}`;
  const stderrChunks = [];
  const child = spawn(binary, ['-host', '127.0.0.1', '-port', String(apiPort)], {
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  child.stderr.on('data', (chunk) => stderrChunks.push(chunk));

  let version;
  try {
    version = await waitForControlApi(baseUrl, child);
  } catch (err) {
    child.kill('SIGKILL');
    const detail = Buffer.concat(stderrChunks).toString('utf8').trim();
    throw new Error(`${err.message}${detail ? `\nstderr: ${detail}` : ''}`);
  }

  async function api(method, apiPath, body) {
    const res = await fetch(`${baseUrl}${apiPath}`, {
      method,
      headers: body !== undefined ? { 'content-type': 'application/json' } : undefined,
      body: body !== undefined ? JSON.stringify(body) : undefined,
      signal: AbortSignal.timeout(5000),
    });
    const text = await res.text();
    if (!res.ok) {
      throw new Error(`toxiproxy ${method} ${apiPath} failed (${res.status}): ${text}`);
    }
    return text ? JSON.parse(text) : null;
  }

  return {
    baseUrl,
    version,
    async createProxy({ name, upstream, listen }) {
      const targetListen = listen ?? `127.0.0.1:${await reserveLoopbackPort()}`;
      const created = await api('POST', '/proxies', {
        name,
        listen: targetListen,
        upstream,
        enabled: true,
      });
      const port = Number(created.listen.split(':').pop());
      return { ...created, port };
    },
    async addToxic(proxyName, { name, type, stream = 'downstream', toxicity = 1.0, attributes = {} }) {
      return api('POST', `/proxies/${encodeURIComponent(proxyName)}/toxics`, {
        name,
        type,
        stream,
        toxicity,
        attributes,
      });
    },
    async removeToxic(proxyName, toxicName) {
      return api(
        'DELETE',
        `/proxies/${encodeURIComponent(proxyName)}/toxics/${encodeURIComponent(toxicName)}`
      );
    },
    async resetAll() {
      return api('POST', '/reset');
    },
    async stop() {
      if (child.exitCode !== null) {
        return;
      }
      child.kill('SIGTERM');
      await new Promise((resolve) => {
        const timer = setTimeout(() => {
          child.kill('SIGKILL');
          resolve();
        }, 2000);
        child.once('exit', () => {
          clearTimeout(timer);
          resolve();
        });
      });
    },
  };
}
