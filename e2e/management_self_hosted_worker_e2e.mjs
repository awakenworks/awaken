// The self-hosted worker data plane, driven by the official Anthropic TS SDK.
//
// Faithful to the Managed Agents self-hosted model (docs: "the self_hosted
// environment acts as a work queue: when a session is assigned to it, Anthropic
// enqueues the session as a work item"). One custom worker drains the seeded
// healthcheck and three Sessions through the raw SDK methods. It owns each
// lease, answers its own `submit_answer` call, and confirms completion.
//
// Run: (from e2e/)  node management_self_hosted_worker_e2e.mjs

import assert from 'node:assert/strict';
import Anthropic from '@anthropic-ai/sdk';
import {
  spawnServer,
  stopServer,
  waitForPort,
  waitForSessionEventReceipt,
  pass,
} from './harness.mjs';

const BETAS = ['managed-agents-2026-04-01'];
const PORT = Number(process.env.E2E_PORT ?? 38290);

async function drain(pagePromise) {
  const items = [];
  for await (const item of pagePromise) items.push(item);
  return items;
}

async function main() {
  // Lifecycle rules: H1 three Sessions assigned to one Environment create
  // three original items and one seeded healthcheck. H2 claiming one item
  // makes exactly one lease pending. H3 answering each exact tool Event
  // yields only that Session's result and creates no additional Work. H4/H5
  // one terminal receipt releases each original lease, leaving depth zero.
  const { server, baseUrl } = spawnServer('worker', PORT);
  try {
    await waitForPort(PORT);
    {
      const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });

      // A self-hosted environment: sessions on it dispatch through its work queue.
      const env = await client.beta.environments.create({
        name: 'self-hosted-prod',
        config: { type: 'self_hosted' },
        betas: BETAS,
      });
      assert.equal(env.config.type, 'self_hosted');
      const completeWork = async (work) => {
        const stopped = await client.beta.environments.work.stop(work.id, {
          environment_id: env.id,
          force: true,
          betas: BETAS,
        });
        assert.equal(stopped.id, work.id, 'completion returns the original Work item');
        assert.equal(stopped.state, 'stopped', 'the worker releases the original Work lease');
        assert.ok(stopped.stopped_at, 'completion records the terminal time');
      };

      const sessionIds = [];
      for (let index = 0; index < 3; index += 1) {
        const session = await client.beta.sessions.create({
          agent: 'assistant',
          environment_id: env.id,
          betas: BETAS,
        });
        sessionIds.push(session.id);
      }
      const queued = await drain(client.beta.environments.work.list(env.id, { betas: BETAS }));
      assert.deepEqual(queued.map((item) => item.data.type).sort(), ['healthcheck', 'session', 'session', 'session']);
      assert.deepEqual(
        queued.filter((item) => item.data.type === 'session').map((item) => item.data.id).sort(),
        sessionIds.sort(),
      );
      const originalIds = queued.map((item) => item.id).sort();
      const initial = await client.beta.environments.work.stats(env.id, { betas: BETAS });
      assert.equal(initial.depth, queued.length);
      assert.equal(initial.pending, 0);
      pass('three assigned Sessions enqueue their own Work beside one healthcheck');

      // -- Act as the worker: poll the queue and handle each item ------------
      // Single active lease per environment (the open-tier single-worker cap), so
      // claim → handle → stop one at a time until the session work is done.
      const claimedIds = new Set();
      const handledSessions = new Set();
      const poll = () => client.beta.environments.work.poll(env.id, { block_ms: null, betas: BETAS });
      for (const _ of queued) {
        const work = await poll();
        assert.ok(work, 'poll leases a queued item');
        assert.equal(work.state, 'active', 'a claimed item is active');
        assert.ok(!claimedIds.has(work.id), 'the worker claims each original item once');
        claimedIds.add(work.id);
        const stats = await client.beta.environments.work.stats(env.id, { betas: BETAS });
        assert.equal(stats.pending, 1, 'one lease is in flight');

        if (work.data.type === 'healthcheck') {
          // H4: the owned healthcheck has no Session execution. Completing it
          // releases its lease so the next poll can claim the queued Session.
          await completeWork(work);
          continue;
        }

        // The session work: this is the real payload. Claim it and run the session.
        assert.equal(work.data.type, 'session');
        const sessionId = work.data.id;
        assert.ok(sessionIds.includes(sessionId), 'the lease refers to an assigned Session');
        assert.ok(!handledSessions.has(sessionId), 'each Session is driven once');
        const acked = await client.beta.environments.work.ack(work.id, {
          environment_id: env.id,
          betas: BETAS,
        });
        assert.ok(acked.acknowledged_at, 'the worker acked the session work');

        const hb = await client.beta.environments.work.heartbeat(work.id, {
          environment_id: env.id,
          betas: BETAS,
        });
        assert.equal(hb.lease_extended, true, 'heartbeat extends the lease');

        // Cause/effect graph: C1 the claimed Session receives a User Event; C2
        // `submit_answer` is declared client-executed and therefore projects an
        // `agent.custom_tool_use`; C3 the worker answers the exact public Event
        // id with its matching custom-result family. Effects: E1 the Run parks at
        // requires_action; E2 one result resumes it; E3 one terminal Agent Message
        // contains only its own Session-specific answer; E4 no additional
        // environment Work is enqueued.
        // Decision table: W1=C1+C2 -> E1; W2=C1+C2+C3 -> E2+E3+E4. A generic
        // `user.tool_result` is excluded because it answers only `agent.tool_use`.
        const taskReceipt = await client.beta.sessions.events.send(sessionId, {
          betas: BETAS,
          events: [{ type: 'user.message', content: [{ type: 'text', text: 'run the task' }] }],
        });
        const { delta: events } = await waitForSessionEventReceipt(
          client,
          sessionId,
          taskReceipt.data[0]?.id,
          BETAS,
          ({ delta }) => delta.some((event) => event.type === 'agent.custom_tool_use')
            && delta.some((event) =>
              event.type === 'session.status_idle'
                && event.stop_reason?.type === 'requires_action'),
          'W1 custom tool reaches its durable requires_action boundary',
        );
        const toolUse = events.find((e) => e.type === 'agent.custom_tool_use');
        assert.ok(toolUse, `session awaiting on a tool call, got ${events.map((e) => e.type)}`);
        const idle = events.find((e) => e.type === 'session.status_idle');
        assert.equal(idle.stop_reason.type, 'requires_action', 'the session awaits the worker to run the tool');

        // The worker RUNS the tool call locally and posts the result back.
        const answer = `handled-${sessionId}`;
        const resultReceipt = await client.beta.sessions.events.send(sessionId, {
          betas: BETAS,
          events: [
            { type: 'user.custom_tool_result', custom_tool_use_id: toolUse.id, content: [{ type: 'text', text: answer }] },
          ],
        });
        const { delta } = await waitForSessionEventReceipt(
          client,
          sessionId,
          resultReceipt.data[0]?.id,
          BETAS,
          ({ delta: current }) => current.some((message) => message.type === 'agent.message'
            && (message.content ?? []).some((content) => (content.text ?? '').includes(answer)))
            && current.some((event) => event.type === 'session.status_idle'
              && event.stop_reason?.type === 'end_turn'),
          'W2 exact custom result reaches the Agent reply and end_turn',
        );
        const replies = delta.filter((event) => event.type === 'agent.message')
          .flatMap((event) => event.content ?? []).map((content) => content.text ?? '').join('\n');
        assert.ok(sessionIds.every((id) => id === sessionId || !replies.includes(`handled-${id}`)),
          'the reply does not contain another Session result');

        const afterDrive = await drain(client.beta.environments.work.list(env.id, { betas: BETAS }));
        assert.deepEqual(
          afterDrive.map((item) => item.id).sort(),
          originalIds,
          'driving the session with messages must not enqueue new work (work != dispatch)',
        );

        // H5: the same lease is owned and the client-tool Run reached end_turn.
        // The worker confirms completion with force:true and gets its terminal
        // Work receipt. The official Worker scenario owns graceful shutdown.
        await completeWork(work);
        handledSessions.add(sessionId);
      }
      assert.deepEqual([...claimedIds].sort(), originalIds);
      assert.deepEqual([...handledSessions].sort(), sessionIds);
      const drained = await client.beta.environments.work.stats(env.id, { betas: BETAS });
      assert.equal(drained.depth, 0, 'the worker drained the queue');
      assert.equal(drained.pending, 0, 'no lease remains in flight');
      assert.equal(await poll(), null, 'the drained queue grants no further work');
      pass('the worker completes all three tool Runs with isolated results and drains their original Work');
    }

    console.log('E2E PASS: self-hosted worker claims a session, runs its tool calls, and stops the work.');
    process.exitCode = 0;
  } catch (err) {
    console.error('E2E FAIL:', err);
    process.exitCode = 1;
  } finally {
    await stopServer(server);
  }
}

main();
