// AI SDK reconnect (`GET /v1/ai-sdk/threads/{thread}/stream`) and
// regeneration over the REAL server binary, real HTTP and the real provider
// path against a deterministic, gated fake Anthropic upstream.
//
// Cause/effect decision table. Causes: C1 a Run is / is not in flight on the
// Thread; C2 the client's original POST stream is cut mid-Run; C3 the reconnect
// cursor names the last committed message the client holds; C4 two clients
// reconnect at once; C5 the client asks `regenerate-message` for an answered
// input. Effects:
//   E1 204 No Content (nothing to resume);
//   E2 the cut never cancels the Run: the gated inference is not aborted and
//      runs exactly once;
//   E3 each reconnect is one UI Message Stream that carries only what follows
//      the cursor (the answer text exactly once, no earlier step) and ends with
//      `finish` + `[DONE]`;
//   E4 committed history holds the answer exactly once;
//   E5 regeneration starts a new inference and commits a second answer, while
//      an exact resubmission of the same input replays without inferring.
//   E6 a reconnect while the step is half-streamed replays the streamed prefix
//      from the hub's retained preview, then the live tail: the step's text
//      exactly once, in order.
// Rules: R1 !C1 -> E1; R2 C1+C2+C3 -> E2+E3+E4; R3 C1+C4 -> E3 for both;
// R4 settled Run -> E1; R5 C5 -> E5; R6 C1+C2 mid-step -> E6.
//
// Run: (from e2e/)  node ai_sdk_reconnect_e2e.mjs

import assert from 'node:assert/strict';
import { pass, withRealServer } from './harness.mjs';

const MARK = 'reconnect-turn';
const MIDSTEP = 'midstep-turn';

// ---- deterministic, gated model -----------------------------------------------
function lastUserText(request) {
  const users = (request.messages ?? []).filter((message) => message.role === 'user');
  const content = users.at(-1)?.content ?? '';
  return typeof content === 'string' ? content
    : content.map((block) => (block.type === 'text' ? block.text : '')).join('');
}
const gate = { calls: 0, signals: [] };
gate.arrived = new Promise((resolve) => { gate.arrive = resolve; });
gate.released = new Promise((resolve) => { gate.release = resolve; });
let answers = 0;

// The first answer waits for the test; later answers (regeneration) do not.
// A committed tool Step before the cursor is covered by the cross-node test,
// whose production Agent runs tools without an approval boundary.
const midstep = {};
midstep.paused = new Promise((resolve) => { midstep.pause = resolve; });
midstep.released = new Promise((resolve) => { midstep.release = resolve; });

async function behavior(request, _ordinal, signal) {
  if (lastUserText(request).includes(MIDSTEP)) {
    return {
      text: 'Hello paused world',
      pauseAfterText: { chars: 5, until: midstep.released, onPaused: midstep.pause },
    };
  }
  if (!lastUserText(request).includes(MARK)) return { text: 'auxiliary' };
  answers += 1;
  if (answers === 1) {
    gate.calls += 1;
    gate.signals.push(signal);
    gate.arrive();
    await gate.released;
    return { text: 'reconnected answer' };
  }
  return { text: `regenerated answer ${answers}` };
}

// ---- small protocol helpers -----------------------------------------------------
function withDeadline(promise, ms, label) {
  let timer;
  const expired = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${label}: not settled in ${ms}ms`)), ms);
  });
  return Promise.race([promise, expired]).finally(() => clearTimeout(timer));
}

/** Read UI Message Stream frames until `until(frames)` holds or the body ends. */
async function readFrames(body, until = () => false) {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  const frames = [];
  let buffer = '';
  let done = false;
  for (;;) {
    const chunk = await reader.read();
    if (chunk.done) break;
    buffer += decoder.decode(chunk.value, { stream: true });
    let cut;
    while ((cut = buffer.indexOf('\n\n')) >= 0) {
      const line = buffer.slice(0, cut);
      buffer = buffer.slice(cut + 2);
      if (!line.startsWith('data: ')) continue;
      const data = line.slice('data: '.length);
      if (data === '[DONE]') { done = true; continue; }
      frames.push(JSON.parse(data));
    }
    if (until(frames)) return { frames, done, reader };
  }
  return { frames, done, reader };
}

const textOf = (frames) => frames.filter((frame) => frame.type === 'text-delta').map((frame) => frame.delta).join('');

async function history(base, thread) {
  const response = await fetch(`${base}/v1/ai-sdk/threads/${thread}/messages`);
  assert.equal(response.status, 200, await response.clone().text());
  return (await response.json()).items;
}

function reconnect(base, thread, after) {
  const query = after ? `?after=${encodeURIComponent(after)}` : '';
  return fetch(`${base}/v1/ai-sdk/threads/${thread}/stream${query}`);
}

async function main() {
  await withRealServer(behavior, Number(process.env.E2E_PORT), async (base, upstream) => {
    const thread = `ai-sdk-reconnect-${process.pid}`;

    // R1: nothing has run on this Thread yet.
    const idle = await reconnect(base, thread);
    assert.equal(idle.status, 204, 'R1 an idle Thread has nothing to resume');
    pass('R1 reconnect to an idle Thread is 204');

    // R2: submit, wait until the answer inference holds, then cut the stream.
    const cut = new AbortController();
    const submitted = await fetch(`${base}/v1/ai-sdk/threads/${thread}/runs`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        messages: [{ id: 'u-reconnect', role: 'user', parts: [{ type: 'text', text: `${MARK} please` }] }],
      }),
      signal: cut.signal,
    });
    assert.equal(submitted.status, 200);
    const original = await withDeadline(
      readFrames(submitted.body, (frames) => frames.some((frame) => frame.type === 'start')),
      60_000,
      'start on the original stream',
    );
    await withDeadline(gate.arrived, 60_000, 'the answer inference');
    cut.abort();
    await original.reader.cancel().catch(() => undefined);

    const committed = await history(base, thread);
    const cursor = committed.at(-1).id;
    assert.equal(
      committed.at(-1)?.id,
      'u-reconnect',
      `the Run's input is committed before the reconnect: ${JSON.stringify(committed)}`,
    );

    // R3: two clients reconnect after the same cursor before the answer exists.
    const [first, second] = await Promise.all([reconnect(base, thread, cursor), reconnect(base, thread, cursor)]);
    assert.equal(first.status, 200, 'R2 a Run in flight is resumable');
    assert.equal(second.status, 200, 'R3 a second observer attaches too');
    assert.equal(first.headers.get('x-vercel-ai-ui-message-stream'), 'v1');
    gate.release();
    const [left, right] = await Promise.all([
      withDeadline(readFrames(first.body), 30_000, 'first reconnect stream'),
      withDeadline(readFrames(second.body), 30_000, 'second reconnect stream'),
    ]);
    for (const [label, stream] of [['first', left], ['second', right]]) {
      assert.equal(stream.frames[0]?.type, 'start', `${label} starts with start`);
      assert.equal(textOf(stream.frames), 'reconnected answer', `${label} carries the answer exactly once`);
      assert.ok(
        !JSON.stringify(stream.frames).includes(`${MARK} please`),
        `${label} does not replay the input before its cursor`,
      );
      assert.equal(stream.frames.at(-1)?.type, 'finish', `${label} ends with the committed finish`);
      assert.ok(stream.done, `${label} ends with [DONE]`);
    }
    assert.equal(gate.calls, 1, 'E2 the answer inference ran exactly once');
    assert.equal(gate.signals[0].aborted, false, 'E2 cutting the original stream did not cancel the Run');
    pass('R2/R3 a cut stream resumes on two observers after the cursor, without cancelling the Run');

    const settled = await history(base, thread);
    const answersCommitted = JSON.stringify(settled).split('reconnected answer').length - 1;
    assert.equal(answersCommitted, 1, `E4 the answer is committed once: ${JSON.stringify(settled)}`);

    // R4: the Run has settled.
    const after = await reconnect(base, thread, settled.at(-1).id);
    assert.equal(after.status, 204, 'R4 a settled Run has nothing to resume');
    pass('R4 reconnect after settlement is 204');

    // R5: an exact resubmission replays; regeneration infers again.
    const inferencesBefore = upstream.requests.length;
    const replay = await fetch(`${base}/v1/ai-sdk/threads/${thread}/runs`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        messages: [{ id: 'u-reconnect', role: 'user', parts: [{ type: 'text', text: `${MARK} please` }] }],
      }),
    });
    await readFrames(replay.body);
    assert.equal(upstream.requests.length, inferencesBefore, 'R5 an exact resubmission infers nothing');
    const answer = settled.findLast((message) => message.role === 'assistant');
    const regenerate = await fetch(`${base}/v1/ai-sdk/threads/${thread}/runs`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        trigger: 'regenerate-message',
        messageId: answer.id,
        messages: [{ id: 'u-reconnect', role: 'user', parts: [{ type: 'text', text: `${MARK} please` }] }],
      }),
    });
    const regenerated = await withDeadline(readFrames(regenerate.body), 30_000, 'regeneration stream');
    assert.match(textOf(regenerated.frames), /regenerated answer/, 'R5 regeneration produced a new answer');
    assert.ok(upstream.requests.length > inferencesBefore, 'R5 regeneration inferred again');
    const regeneratedHistory = JSON.stringify(await history(base, thread));
    assert.ok(regeneratedHistory.includes('reconnected answer'), 'R5 the first answer stays committed');
    assert.ok(regeneratedHistory.includes('regenerated answer'), 'R5 the regenerated answer is committed');
    pass('R5 resubmission replays; regenerate-message starts a new Run');

    // R6: cut the stream while the answer is half-streamed, then reconnect.
    const midThread = `ai-sdk-midstep-${process.pid}`;
    const midCut = new AbortController();
    const midSubmitted = await fetch(`${base}/v1/ai-sdk/threads/${midThread}/runs`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        messages: [{ id: 'u-midstep', role: 'user', parts: [{ type: 'text', text: `${MIDSTEP} please` }] }],
      }),
      signal: midCut.signal,
    });
    assert.equal(midSubmitted.status, 200);
    await withDeadline(midstep.paused, 60_000, 'the half-streamed answer');
    const midOriginal = await withDeadline(
      readFrames(midSubmitted.body, (frames) => textOf(frames) === 'Hello'),
      60_000,
      'the streamed prefix on the original stream',
    );
    midCut.abort();
    await midOriginal.reader.cancel().catch(() => undefined);
    const midResumed = await reconnect(base, midThread, 'u-midstep');
    assert.equal(midResumed.status, 200, 'R6 the half-streamed Run is resumable');
    midstep.release();
    const midStream = await withDeadline(readFrames(midResumed.body), 60_000, 'the mid-step reconnect stream');
    assert.equal(
      textOf(midStream.frames),
      'Hello paused world',
      'R6 retained prefix + live tail, each fragment exactly once and in order',
    );
    assert.equal(midStream.frames.at(-1)?.type, 'finish', 'R6 ends with the committed finish');
    assert.ok(midStream.done, 'R6 ends with [DONE]');
    const midHistory = JSON.stringify(await history(base, midThread));
    assert.equal(midHistory.split('Hello paused world').length - 1, 1, 'R6 the answer is committed once');
    pass('R6 a reconnect mid-step replays the retained prefix, then the live tail');
  });
  console.log('E2E PASS: AI SDK reconnect and regeneration over the real server.');
}

main().then(
  () => { process.exitCode = 0; },
  (error) => { console.error('E2E FAIL:', error); process.exitCode = 1; },
);
