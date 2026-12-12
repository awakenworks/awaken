// A richer tool state machine (coverage): a per-key machine whose transitions gate
// on the tool RESULT (`when: success` / `when: {status, content}`) rather than just
// the call args, plus a `key` template + normalizer. The model calls `glob` twice
// with the same pattern: unlike the basic statemachine e2e (where the second call
// is an out-of-order VIOLATION), here both calls advance — s0 → s1 on a success
// result, then s1 → s2 on a matching result. So the second glob is NOT denied; it
// succeeds. This exercises the result matchers (status + content) and the key
// template that the basic machine never touches.
//
// Run: (from e2e/)  node managed_statemachine_rich_e2e.mjs

import assert from 'node:assert/strict';
import Anthropic from '@anthropic-ai/sdk';
import {
  spawnServer,
  stopServer,
  waitForPort,
  pass,
  startUpstream,
  realServerEnv,
  waitForSessionEventReceipt,
} from './harness.mjs';

const PORT = Number(process.env.E2E_PORT ?? 38188);
const BASE = `http://127.0.0.1:${PORT}`;
const BETAS = ['managed-agents-2026-04-01'];
const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: BASE });

async function main() {
  const upstream = await startUpstream('stateMachine');
  const { server } = spawnServer('statemachine-rich', PORT, realServerEnv('stateMachine', upstream, { mode: 'statemachine-rich' }));
  await waitForPort(PORT);
  try {
    const session = await client.beta.sessions.create({ agent: 'assistant', environment_id: 'env_default', betas: BETAS });
    // C1=exact User receipt; C2=two successful result-gated transitions and
    // end_turn. E1=the post-C1 delta owns both transitions. K: prior terminal
    // history is ineligible. Decision R1 C1&&!C2=>retry; R2 C1+C2=>assert s2.
    const receipt = await client.beta.sessions.events.send(session.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'walk the keyed machine' }] }],
      betas: BETAS,
    });
    const receiptId = receipt.data[0]?.id;
    assert.equal(typeof receiptId, 'string', 'R1 exact rich-machine User Event receipt');
    const { delta: events } = await waitForSessionEventReceipt(
      client,
      session.id,
      receiptId,
      BETAS,
      ({ delta }) => delta.filter((event) => event.type === 'agent.tool_use').length === 2
        && delta.filter((event) => event.type === 'agent.tool_result').length === 2
        && [...delta].reverse().find((event) => event.type === 'session.status_idle')?.stop_reason?.type === 'end_turn',
      'R1 rich state-machine Run to commit both transitions',
    );

    const toolUses = events.filter((e) => e.type === 'agent.tool_use');
    assert.equal(toolUses.length, 2, 'the model made two glob calls');
    assert.ok(toolUses.every((t) => t.name === 'glob'), 'both calls are the machine-gated glob tool');
    pass('two glob calls issued through the result-gated machine');

    // Both calls ADVANCED (result-gated transitions): neither result is a machine
    // violation — the second glob succeeded from s1 rather than being denied.
    const results = events.filter((e) => e.type === 'agent.tool_result');
    const anyViolation = results.some((r) => JSON.stringify(r.content ?? '').includes('violation') || JSON.stringify(r.content ?? '').includes('only allowed'));
    assert.ok(!anyViolation, 'no violation — both result-gated transitions advanced (s0→s1→s2)');
    pass('result matchers advanced the machine on both calls (when: success / {status, content})');

    const lastIdle = [...events].reverse().find((e) => e.type === 'session.status_idle');
    assert.equal(lastIdle.stop_reason.type, 'end_turn', 'run completed after reaching the terminal state');
    pass('run completed end_turn after reaching the terminal state s2');

    console.log('E2E PASS: result-gated + keyed tool state machine (result matchers + key template).');
  } finally {
    await stopServer(server);
    upstream.close();
  }
}

main().catch((err) => {
  console.error('E2E FAIL:', err);
  process.exitCode = 1;
});
