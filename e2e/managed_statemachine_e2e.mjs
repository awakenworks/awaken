// Tool state machine end-to-end via the official Anthropic TS SDK.
//
// The `statemachine` server agent activates the tool state machine with a machine
// that defines `glob` as the single transition out of the initial state. The
// driving model calls `glob` twice:
//   1. the first advances the machine s0 -> s1 (and fires its emit), and runs;
//   2. the second is a precondition violation (glob is only defined from s0), so
//      the machine gate denies it — the model gets an error result carrying the
//      violation reason, then ends the turn.
//
// This exercises the state machine's gate (allow + deny), state advance, emit, and
// violation paths — and the shared tool-pattern matcher the transitions use —
// through HTTP with the real SDK.
//
// Run: (from e2e/)  node managed_statemachine_e2e.mjs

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

const PORT = Number(process.env.E2E_PORT ?? 38151);
const BETAS = ['managed-agents-2026-04-01'];
const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: `http://127.0.0.1:${PORT}` });

async function main() {
  const upstream = await startUpstream('stateMachine');
  const { server } = spawnServer('statemachine', PORT, realServerEnv('stateMachine', upstream, { mode: 'statemachine' }));
  await waitForPort(PORT);
  try {
    const session = await client.beta.sessions.create({
      agent: 'assistant',
      environment_id: 'env_default',
      betas: BETAS,
    });
    // C1=exact User receipt; C2=both gated calls and end_turn commit. E1=the
    // post-receipt delta owns both calls/results. K: older Session history cannot
    // satisfy C2. Decision S1 C1&&!C2=>retry; S2 C1+C2=>assert the machine path.
    const receipt = await client.beta.sessions.events.send(session.id, {
      events: [{ type: 'user.message', content: [{ type: 'text', text: 'walk the machine' }] }],
      betas: BETAS,
    });

    const receiptId = receipt.data[0]?.id;
    assert.equal(typeof receiptId, 'string', 'S1 exact state-machine User Event receipt');
    const { delta: events } = await waitForSessionEventReceipt(
      client,
      session.id,
      receiptId,
      BETAS,
      ({ delta }) => delta.filter((event) => event.type === 'agent.tool_use').length === 2
        && delta.filter((event) => event.type === 'agent.tool_result').length === 2
        && [...delta].reverse().find((event) => event.type === 'session.status_idle')?.stop_reason?.type === 'end_turn',
      'S1 state-machine Run to commit its complete gated sequence',
    );

    const toolUses = events.filter((e) => e.type === 'agent.tool_use');
    assert.equal(toolUses.length, 2, 'the model made two glob calls');
    assert.ok(
      toolUses.every((t) => t.name === 'glob'),
      'both calls are the machine-gated glob tool',
    );
    pass('two glob calls issued through the machine gate');

    const results = events.filter((e) => e.type === 'agent.tool_result');
    const secondResult = JSON.stringify(results.at(-1)?.content ?? '');
    assert.ok(
      secondResult.includes('glob is only allowed from the start state'),
      'the out-of-order second call was denied by the machine with its violation reason',
    );
    pass('state machine advanced on the first call and denied the second as a violation');

    const lastIdle = [...events].reverse().find((e) => e.type === 'session.status_idle');
    assert.equal(lastIdle.stop_reason.type, 'end_turn', 'run completed after the gated sequence');
    pass('run completed end_turn after the gated tool sequence');

    console.log('E2E PASS: tool state machine gate + advance + emit + violation via TS SDK.');
  } finally {
    await stopServer(server);
    upstream.close();
  }
}

main().catch((err) => {
  console.error('E2E FAIL:', err);
  process.exitCode = 1;
});
