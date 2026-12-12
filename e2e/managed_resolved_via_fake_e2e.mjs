// Resolver-backed provider path WITHOUT a live key: drives `real` mode, whose
// model the harness binds through the config-plane API (provider connection +
// inference profile, resolved by the publication resolver and realized from the
// vault), against a fake Anthropic upstream. Exercises the config → resolve → run path end to end
// (model-catalog + credential + config-resolver + genai over the wire) that the
// key-gated managed_resolved_real e2e otherwise skips. Deterministic, CI-safe.
//
// Run: (from e2e/)  node managed_resolved_via_fake_e2e.mjs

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
const FAKE_KEY = 'sk-fake-resolved-key'; // awaken-allow(secret):

async function main() {
  const upstream = await startFakeAnthropic(FAKE_KEY);
  try {
    await withServer('real', Number(process.env.E2E_PORT), async (baseUrl) => {
      const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });
      const session = await client.beta.sessions.create({
        agent: 'assistant',
        environment_id: 'env_default',
        betas: BETAS,
      });
      assert.ok(session.id.startsWith('sesn_'));
      // C1=exact resolved-route receipt; C2=wire reply+terminal. E1=C2 after C1.
      // K: resolver configuration remains the execution authority. Decision
      // R1 C1&&!C2=>retry; R2 C1+C2=>assert the resolved upstream proof.
      const receipt = await client.beta.sessions.events.send(session.id, {
        events: [{ type: 'user.message', content: [{ type: 'text', text: 'resolve me' }] }],
        betas: BETAS,
      });
      const receiptId = receipt.data[0]?.id;
      assert.equal(typeof receiptId, 'string', 'R1 exact resolver-backed User Event receipt');
      const { delta: events } = await waitForSessionEventReceipt(
        client,
        session.id,
        receiptId,
        BETAS,
        ({ delta }) => delta.some((event) => event.type === 'agent.message')
          && delta.some((event) => event.type === 'session.status_idle'),
        'R1 resolver-backed Run to commit its wire reply',
      );
      const msg = events.find((e) => e.type === 'agent.message');
      assert.ok(msg, `expected an agent.message in ${events.map((e) => e.type)}`);
      const text = (msg.content ?? []).map((c) => c.text ?? '').join('');
      assert.ok(text.includes('FAKE:resolve me'), `the resolver-backed executor hit the wire: ${text}`);
      assert.ok(upstream.requests.length >= 1, 'the fake upstream received the resolved inference call');
      pass('config → resolve → run drove the resolver-backed executor over the wire');
    }, modelUpstreamEnv(upstream, { apiKey: FAKE_KEY }));
    console.log('E2E PASS: resolver-backed provider path over a fake upstream (config → resolve → run).');
    process.exitCode = 0;
  } catch (err) {
    console.error('E2E FAIL:', err);
    process.exitCode = 1;
  } finally {
    upstream.close();
  }
}

main();
