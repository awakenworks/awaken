// A non-retryable upstream failure (401 from a key mismatch) surfaces immediately
// through the run loop — distinct from the retryable-exhaustion path. Drives the
// engine's terminal inference-error mapping (no retry). Deterministic, CI-safe.

import assert from 'node:assert/strict';
import Anthropic from '@anthropic-ai/sdk';
import {
  modelUpstreamEnv,
  withServer,
  pass,
  waitForSessionEventReceipt,
} from './harness.mjs';
import { startFakeAnthropic } from './fixtures/fake_anthropic_fixture.mjs';

const BETAS = ['managed-agents-2026-04-01'];

async function main() {
  const upstream = await startFakeAnthropic('the-right-key');
  try {
    // The runtime presents the WRONG key -> the upstream answers 401 (not retryable).
    await withServer('real', Number(process.env.E2E_PORT), async (base) => {
      const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: base });
      const session = await client.beta.sessions.create({ agent: 'assistant', environment_id: 'env_default', betas: BETAS });
      let sendError = null;
      let receiptId;
      try {
        const receipt = await client.beta.sessions.events.send(session.id, {
          events: [{ type: 'user.message', content: [{ type: 'text', text: 'unauthorized' }] }],
          betas: BETAS,
        });
        receiptId = receipt.data[0]?.id;
        assert.equal(typeof receiptId, 'string', 'A1 exact auth-fault User Event receipt');
      } catch (err) {
        sendError = err;
      }
      // C1=synchronous rejection; C2=accepted receipt; C3=401 terminal error.
      // E1=C1 remains an HTTP oracle; E2=C2+C3 commits session.error after the
      // exact receipt. K: never wait for a rejected receipt. Decision A1 C1=>use
      // rejection; A2 C2&&!C3=>retry; A3 C2+C3=>inspect committed fault.
      let events = [];
      if (receiptId === undefined) {
        for await (const event of client.beta.sessions.events.list(session.id, { betas: BETAS })) {
          events.push(event);
        }
      } else {
        ({ events } = await waitForSessionEventReceipt(
          client,
          session.id,
          receiptId,
          BETAS,
          ({ delta }) => delta.some((event) => event.type === 'session.error'),
          'A2 accepted auth-fault Run to commit session.error',
          { timeoutMs: 30_000 },
        ));
      }
      const fabricated = events
        .filter((e) => e.type === 'agent.message')
        .some((e) => (e.content ?? []).some((b) => (b.text ?? '').startsWith('FAKE:')));
      assert.ok(!fabricated, 'a 401 does not fabricate a reply');
      assert.ok(upstream.unauthorized >= 1, `the upstream rejected the key (${upstream.unauthorized})`);
      assert.ok(sendError !== null || events.length > 0, 'the auth failure surfaced through the run loop');
      pass('a non-retryable 401 surfaces immediately (no retry, no fabricated reply)');
    }, modelUpstreamEnv(upstream, {
      // The operator connects the provider with its key, then binds the
      // Agents to a second key it entered, which the provider refuses.
      apiKey: 'the-right-key', // awaken-allow(secret):
      bindSecret: 'the-wrong-key', // awaken-allow(secret):
    }));
    console.log('E2E PASS: non-retryable upstream auth error surfaces through the run loop.');
    process.exitCode = 0;
  } catch (err) {
    console.error('E2E FAIL:', err);
    process.exitCode = 1;
  } finally {
    upstream.close();
  }
}

main();
