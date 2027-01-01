import assert from 'node:assert/strict';
import test from 'node:test';
import http from 'node:http';
import Anthropic from '@anthropic-ai/sdk';
import { startFakeAnthropic } from './fake_anthropic_fixture.mjs';
import { singleFileReference } from './resource_prompt_fixture.mjs';

test('fault responses distinguish a complete envelope from a real body interruption', async () => {
  // W20/W21: C1 complete/truncated body x C2 one-shot/persistent fault. A real
  // client reads the advertised 503 plus every byte for W20; W21 reads 503 but
  // body consumption rejects below Content-Length. C3 a later explicit request
  // => success only for a one-shot fault. Invalid mode rejects before listening.
  // This qualifies the sole HTTP error writer; Runtime reentry is owned by the
  // managed_upstream_faults process decision table, not inferred from this test.
  assert.throws(() => startFakeAnthropic('fixture-key', { faultBodyMode:'unknown' }));
  for (const faultBodyMode of ['complete', 'truncated']) {
    for (const alwaysFail of [false, true]) {
      const upstream = await startFakeAnthropic('fixture-key', {
        faultBodyMode, alwaysFail, failuresBeforeSuccess:1,
      });
      try {
        for (let request = 1; request <= 2; request++) {
          const response = await fetch(`${upstream.url}/v1/messages`, {
            method:'POST', headers:{'x-api-key':'fixture-key', 'content-type':'application/json'}, // awaken-allow(secret): -- synthetic local fixture credential
            body:JSON.stringify({model:'fixture-model', messages:[]}),
          });
          const fault = request === 1 || alwaysFail;
          assert.equal(response.status, fault ? 503 : 200);
          if (fault && faultBodyMode === 'truncated') {
            await assert.rejects(response.text(), /terminated/u);
          } else {
            const body = await response.json();
            assert.equal(body.type, fault ? 'error' : 'message');
            if (fault) assert.equal(body.error.type, 'overloaded_error');
          }
        }
        assert.equal(upstream.attempts, 2, 'only the two explicit requests');
      } finally { await upstream.close(); }
    }
  }
});

test('fragmented HTTP input preserves UTF-8 before parsing the inference request', { timeout:10_000 }, async () => {
  // W17-W19: ASCII/multibyte input x aligned/split UTF-8 code points -> the same
  // exact parsed request. Each internal byte boundary of 2/3/4-byte characters
  // is selected, including JSON-escaped quotes and a long approval payload.
  // The behavior sees original bytes decoded once; U+FFFD substitution fails.
  // Socket fragmentation is exercised through the existing HTTP entry, not a
  // second test decoder. Yield between chunks so the server reads the prefix.
  const seen = [];
  const upstream = await startFakeAnthropic('fixture-key', {
    behavior:body => { seen.push(body); return {text:'done'}; },
  });
  try {
    for (const character of ['A', 'é', '引', '🙂']) {
      const input = {model:'fixture-model', messages:[{role:'user', content:
        'approval "\\"\n' + character + ' long'.repeat(5000)}]};
      const bytes = Buffer.from(JSON.stringify(input));
      const start = bytes.indexOf(Buffer.from(character));
      assert.ok(start >= 0);
      for (let cut = 1; cut <= Buffer.byteLength(character); cut++) {
        await new Promise((resolve, reject) => {
          const req = http.request(`${upstream.url}/v1/messages`, {
            method:'POST', headers:{'x-api-key':'fixture-key','content-type':'application/json'}, // awaken-allow(secret): -- loopback-only synthetic fixture credential
          }, res => {
            res.resume();
            res.on('end', () => res.statusCode === 200 ? resolve() : reject(new Error(`HTTP ${res.statusCode}`)));
            res.on('error', reject);
          });
          req.on('error', reject);
          req.write(bytes.subarray(0, start + cut));
          setTimeout(() => req.end(bytes.subarray(start + cut)), 20);
        });
        assert.deepEqual(seen.at(-1), input, `${character}: split after byte ${cut}`);
      }
    }
    assert.equal(seen.length, 10);
  } finally { await upstream.close(); }
});

test('held inference observes cancellation without blocking another request', { timeout:10_000 }, async () => {
  // W12/W13: JSON/SSE x held reply + another request -> independent completion
  // and original request ordinal. W14/W15: cancel held JSON/SSE -> callback
  // observes connection closure; its late tool reply is never emitted. A fresh
  // request still succeeds. W16: rejected behavior -> bounded wire 500, no
  // unhandled rejection. These are socket facts, not Runtime cancellation proof.
  const held = [];
  const upstream = await startFakeAnthropic('fixture-key', {
    behavior:async (body, ordinal, signal) => {
      if (body.model === 'reject') throw new Error('synthetic failure');
      if (body.model === 'hold') {
        let release;
        const gate = new Promise(resolve => { release = resolve; });
        const closed = new Promise(resolve => signal.addEventListener('abort', resolve, { once:true }));
        held.push({ release, closed });
        await Promise.race([gate, closed]);
      }
      return { text:`reply-${ordinal}` };
    },
  });
  const client = new Anthropic({ baseURL:upstream.url, apiKey:'fixture-key', maxRetries:0 }); // awaken-allow(secret): -- synthetic local test credential
  const params = { max_tokens:32, messages:[{ role:'user', content:'fixture' }] };
  let ordinal = 0;
  const controllers = [];
  try {
    for (const stream of [false, true]) {
      for (const cancel of [false, true]) {
        const controller = new AbortController(); controllers.push(controller);
        const index = held.length;
        const response = stream
          ? client.messages.stream({ ...params, model:'hold' }, { signal:controller.signal }).finalMessage()
          : client.messages.create({ ...params, model:'hold' }, { signal:controller.signal });
        const outcome = Promise.resolve(response).then(value => ({ value }), error => ({ error }));
        const deadline = Date.now() + 2_000;
        while (held.length === index && Date.now() < deadline) await new Promise(resolve => setTimeout(resolve, 5));
        assert.equal(held.length, index + 1, 'inference reached its barrier');
        const original = ++ordinal;
        const other = await client.messages.create({ ...params, model:'ready' });
        assert.equal(other.id, `msg_${++ordinal}`);
        if (cancel) {
          controller.abort(); await held[index].closed;
          assert.ok((await outcome).error);
        } else {
          held[index].release();
          const { value } = await outcome;
          assert.equal(value.id, `msg_${original}`);
          assert.equal(value.content[0].text, `reply-${original}`);
        }
      }
    }
    await assert.rejects(client.messages.create({ ...params, model:'reject' }), error => error.status === 500);
    assert.equal((await client.messages.create({ ...params, model:'ready' })).stop_reason, 'end_turn');
  } finally {
    for (const controller of controllers) controller.abort();
    for (const item of held) item.release();
    await upstream.close();
  }
});

test('explicit bind address serves the same authenticated model wire', async () => {
  // W10 default address -> loopback URL; W11 explicit reachable bind address ->
  // exact advertised host and unchanged discovery/inference/authentication. The
  // real Docker Cowork rows supply the live bridge gateway to this same option.
  for (const listenHost of [undefined, process.platform === 'linux' ? '127.0.0.2' : '127.0.0.1']) {
    const upstream = await startFakeAnthropic('fixture-key', { listenHost, models:['fixture-model'] });
    try {
      assert.equal(new URL(upstream.url).hostname, listenHost ?? '127.0.0.1');
      const response = await fetch(`${upstream.url}/v1/models`, {headers:{'x-api-key':'fixture-key'}}); // awaken-allow(secret): -- synthetic local test credential
      assert.equal(response.status, 200);
      assert.equal((await response.json()).data[0].id, 'fixture-model');
      assert.equal((await fetch(`${upstream.url}/v1/models`)).status, 401);
    } finally { await upstream.close(); }
  }
});

test('one fixture serves discovery, token probes and inference with the same authentication', async () => {
  // Decision table W1-W6: three routes x valid/invalid credential. Only valid
  // inference invokes the callback; discovery/token probes do not advance the
  // inference sequence or consume injected faults. Query params preserve route
  // identity. Unauthorized calls return 401 and never invoke test behavior.
  const seen = [];
  const upstream = await startFakeAnthropic('fixture-key', {
    models:['fixture-model'], behavior:(_body, ordinal) => { seen.push(ordinal); return { text:'done' }; },
  });
  try {
    for (const [route, method] of [['models','GET'], ['messages/count_tokens','POST'], ['messages','POST']]) {
      for (const authorized of [false, true]) {
        const response = await fetch(`${upstream.url}/v1/${route}?beta=true`, {
          method, headers:{ 'x-api-key':authorized ? 'fixture-key' : 'wrong', 'content-type':'application/json' },
          ...(method === 'POST' ? { body:JSON.stringify({ model:'fixture-model', messages:[] }) } : {}),
        });
        assert.equal(response.status, authorized ? 200 : 401, `${route}/${authorized}`);
        const body = await response.json();
        if (authorized && route === 'models') assert.equal(body.data[0].id, 'fixture-model');
        if (authorized && route === 'messages/count_tokens') assert.equal(body.input_tokens, 10);
      }
      assert.deepEqual(seen, route === 'messages' ? [1] : []);
    }
    assert.equal(upstream.unauthorized, 3);
    assert.equal(upstream.attempts, 1);
  } finally { await upstream.close(); }
});

test('a credential predicate decides per route and records every presented credential', async () => {
  // Decision table P1-P5: route {models, messages} x credential {directory key,
  // minted token, revoked token}. The predicate alone decides; each decision is
  // recorded in arrival order with the exact presented credential, and a
  // refusal never reaches inference behavior.
  const revoked = new Set(['minted-1']);
  const upstream = await startFakeAnthropic((presented, { pathname }) => (pathname.endsWith('/messages')
    ? presented.startsWith('minted-') && !revoked.has(presented)
    : presented === 'directory-key'), { models:['fixture-model'] });
  try {
    const cases = [
      ['models', 'GET', 'directory-key', true], ['models', 'GET', 'minted-2', false],
      ['messages', 'POST', 'directory-key', false], ['messages', 'POST', 'minted-1', false],
      ['messages', 'POST', 'minted-2', true],
    ];
    for (const [route, method, credential, accepted] of cases) {
      const response = await fetch(`${upstream.url}/v1/${route}`, {
        method, headers:{ authorization:`Bearer ${credential}`, 'content-type':'application/json' },
        ...(method === 'POST' ? { body:JSON.stringify({ model:'fixture-model', messages:[] }) } : {}),
      });
      assert.equal(response.status, accepted ? 200 : 401, `${route}/${credential}`);
      await response.text();
    }
    assert.deepEqual(upstream.credentials, cases.map(([route, method, presented, accepted]) =>
      ({ method, pathname:`/v1/${route}`, presented, accepted })));
    assert.equal(upstream.unauthorized, 3);
    assert.equal(upstream.attempts, 1, 'only the accepted inference reached behavior');
  } finally { await upstream.close(); }
});

test('official SDK decodes the same callback tool arguments over JSON and SSE', async () => {
  // W7/W8: JSON/SSE x custom behavior -> exact tool id/arguments, including
  // Unicode and split escaped strings. W9: named behavior remains unchanged.
  // Decode with the official SDK, not another fixture-side SSE implementation.
  const input = { command:'echo "中文"\nnext' };
  const upstream = await startFakeAnthropic('fixture-key', {
    behavior:(_body, ordinal) => ({ tool:{ id:`tool-${ordinal}`, name:'Bash', input } }),
  });
  const client = new Anthropic({ baseURL:upstream.url, apiKey:'fixture-key', maxRetries:0 }); // awaken-allow(secret): -- loopback-only synthetic fixture credential
  const params = { model:'fixture-model', max_tokens:32, messages:[{ role:'user', content:'fixture' }] };
  try {
    const replies = [await client.messages.create(params, { query:{ beta:'true' } }),
      await client.messages.stream(params, { query:{ beta:'true' } }).finalMessage()];
    for (const [index, reply] of replies.entries()) {
      assert.equal(reply.stop_reason, 'tool_use');
      assert.deepEqual(reply.content, [{ type:'tool_use', id:`tool-${index + 1}`, name:'Bash', input }]);
    }
  } finally { await upstream.close(); }
  const named = await startFakeAnthropic('fixture-key');
  try {
    const reply = await new Anthropic({ baseURL:named.url, apiKey:'fixture-key', maxRetries:0 }).messages.create(params); // awaken-allow(secret): -- loopback-only synthetic fixture credential
    assert.equal(reply.content[0].text, 'FAKE:fixture');
  } finally { await named.close(); }
});


test('Native and ACP resource peers consume one exact Runtime File reference', () => {
  // Causes: C1 one/zero/multiple references; C2 complete/missing/invalid fields;
  // C3 absolute/relative path; C4 quotes, newline and Unicode as literal data.
  // Effects: R1 C1=one+C2=complete -> preserve every field without path rewriting
  // (cross both C3 rows and C4); R2 all other rows -> fail, never guess a mount.
  const render = record => `Read-only file reference (JSON data): ${JSON.stringify(record)}`;
  for (const path of ['/mnt/session/uploads/报告.md', '../mnt/session/uploads/报告.md']) {
    const reference = {file_id:'file-"quoted\n{{awaken.resource.path}}',binding_id:'binding-a',path};
    assert.deepEqual(singleFileReference(`Resource list\n${render(reference)}\nOther instructions`),reference);
  }
  const valid = {file_id:'file-a',binding_id:'binding-a',path:'../input.txt'};
  for (const input of ['', 'A file is mounted read-only at `/input.txt`.',
    `${render(valid)}\n${render(valid)}`, 'Read-only file reference (JSON data): {broken']) {
    assert.throws(() => singleFileReference(input));
  }
  for (const field of ['file_id','binding_id','path']) {
    for (const value of [undefined,null,'',' ',42]) {
      assert.throws(() => singleFileReference(render({...valid,[field]:value})));
    }
  }
});


test('Memory wire proposals match the canonical write arguments', async (t) => {
  // M1 default fact / M2 distinct fact tag / M3 latest authored rule, crossed
  // with JSON/SSE delivery. The existing WriteMemoryArgs owns exactly
  // {name, content}; full object equality rejects obsolete/unknown fields.
  // Each input independently selects the expected literal, not a second
  // runtime decoder or a simulated MemoryStore write.
  for (const [rule, user, input, stream] of [
    ['M1', 'remember the sky', {name:'sky-color', content:'the sky is green today'}, false],
    ['M2', 'remember fact-zebra7', {name:'fact-zebra7', content:'remember fact-zebra7'}, true],
    ['M3', 'memory-rule-format=compact memory-rule-format=expanded',
      {name:'rule-format', content:'memory-rule-format=expanded'}, false],
  ]) {
    await t.test(rule, async () => {
      const upstream = await startFakeAnthropic('fixture-key', {behavior:'memory'});
      const client = new Anthropic({baseURL:upstream.url, apiKey:'fixture-key', maxRetries:0}); // awaken-allow(secret): -- synthetic loopback fixture
      try {
        const params = {model:'fixture-model', max_tokens:128,
          system:'You are the memory extraction Agent.', messages:[{role:'user', content:user}]};
        const reply = stream ? await client.messages.stream(params).finalMessage()
          : await client.messages.create(params);
        assert.equal(reply.stop_reason, 'tool_use', rule);
        assert.deepEqual(reply.content, [{type:'tool_use', id:'memwrite-1', name:'write_memory', input}], rule);
        assert.equal(upstream.attempts, 1, `${rule} one explicit inference`);
      } finally { await upstream.close(); }
    });
  }
});

test('Memory wire proposal stops after the original tool result', async () => {
  // M4: a canonical assistant write proposal followed by its tool_result
  // terminates with the existing saved reply, never a repeated write. This
  // is only fixture response sequencing; the Memory controller still owns
  // successful committed results, mutation CAS and durable receipts.
  const upstream = await startFakeAnthropic('fixture-key', {behavior:'memory'});
  const client = new Anthropic({baseURL:upstream.url, apiKey:'fixture-key', maxRetries:0}); // awaken-allow(secret): -- synthetic loopback fixture
  try {
    const reply = await client.messages.create({model:'fixture-model', max_tokens:128,
      system:'You are the memory extraction Agent.', messages:[
        {role:'user', content:'remember the sky'},
        {role:'assistant', content:[{type:'tool_use', id:'memwrite-1', name:'write_memory',
          input:{name:'sky-color', content:'the sky is green today'}}]},
        {role:'user', content:[{type:'tool_result', tool_use_id:'memwrite-1', content:'saved memory /sky-color.md'}]},
      ]});
    assert.equal(reply.stop_reason, 'end_turn');
    assert.deepEqual(reply.content, [{type:'text', text:'memory saved'}]);
    assert.equal(upstream.attempts, 1, 'only the explicitly supplied continuation');
  } finally { await upstream.close(); }
});


test('Memory selector response is scoped to its canonical role prefix', async (t) => {
  // M5/M6: default selector role -> the existing strict bracket-index wire;
  // M7/M8: an ordinary parent merely quoting that prefix -> normal recall
  // echo. JSON/SSE both use the same response owner. This fixed probe selects
  // one valid candidate; Memory's parser, bounds and live manifest stay native.
  const selector = "You select which of a user's saved memories are relevant to their current message.";
  for (const [rule, exactRole, stream] of [['M5',true,false],['M6',true,true],['M7',false,false],['M8',false,true]]) {
    await t.test(rule, async () => {
      const upstream = await startFakeAnthropic('fixture-key', {behavior:'memory'});
      const client = new Anthropic({baseURL:upstream.url, apiKey:'fixture-key', maxRetries:0}); // awaken-allow(secret): -- synthetic loopback fixture
      try {
        const system = exactRole ? selector : `Parent recall quotes: ${selector}`;
        const user = exactRole ? 'User message:\nquery\n\nSaved memories:\n[0] durable fact\n\nReturn up to 40 relevant indices.' : 'ordinary query';
        const params = {model:'fixture-model',max_tokens:128,system,messages:[{role:'user',content:user}]};
        const reply = stream ? await client.messages.stream(params).finalMessage() : await client.messages.create(params);
        assert.equal(reply.stop_reason, 'end_turn', rule);
        assert.deepEqual(reply.content, [{type:'text',text:exactRole ? '[0]' : `recall:[${system}] echo:${user}`}], rule);
        assert.equal(upstream.attempts, 1, `${rule} only one explicit request`);
      } finally { await upstream.close(); }
    });
  }
});

test('a paused text reply streams its head, waits, then streams the rest', { timeout:10_000 }, async () => {
  // P1 the first `chars` characters arrive before the pause is released and
  // nothing after them does; P2 `onPaused` fires once the head is written;
  // P3 the release delivers the tail and the stream ends normally; the
  // assembled text equals the whole reply. Without `pauseAfterText` the
  // existing one-burst behavior is unchanged (covered by the other tests).
  let release;
  const until = new Promise((resolve) => { release = resolve; });
  let paused;
  const reached = new Promise((resolve) => { paused = resolve; });
  const upstream = await startFakeAnthropic('fixture-key', {
    behavior:() => ({ text:'Hello paused world', pauseAfterText:{ chars:5, until, onPaused:paused } }),
  });
  try {
    const response = await fetch(`${upstream.url}/v1/messages`, {
      method:'POST', headers:{'x-api-key':'fixture-key', 'content-type':'application/json'}, // awaken-allow(secret): -- synthetic local fixture credential
      body:JSON.stringify({model:'fixture-model', stream:true, messages:[{role:'user', content:'hi'}]}),
    });
    assert.equal(response.status, 200);
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let wire = '';
    const textOf = () => [...wire.matchAll(/"text_delta","text":"([^"]*)"/gu)].map((match) => match[1]).join('');
    await reached;
    while (textOf() !== 'Hello') {
      const chunk = await reader.read();
      assert.ok(!chunk.done, 'the head arrives before the release');
      wire += decoder.decode(chunk.value, { stream:true });
    }
    assert.ok(!wire.includes('message_stop'), 'P1 nothing past the head before the release');
    release();
    for (;;) {
      const chunk = await reader.read();
      if (chunk.done) break;
      wire += decoder.decode(chunk.value, { stream:true });
    }
    assert.equal(textOf(), 'Hello paused world', 'P3 the tail follows the release');
    assert.ok(wire.includes('message_stop'), 'P3 the stream ends normally');
  } finally { await upstream.close(); }
});

test('gitRepo AWK_RESOURCE_MISSION parses multi-block cached Anthropic system arrays', async () => {
  // Regression for Anthropic prompt caching: when multiple Role::System messages
  // are serialized as separate `{ type: "text", text }` blocks (with cache_control),
  // systemText() must separate blocks with LF so singleFileReference JSON and
  // line-anchored AWK_* fields never concatenate across block boundaries.
  const upstream = await startFakeAnthropic('fixture-key', { behavior: 'gitRepo' });
  const client = new Anthropic({ baseURL: upstream.url, apiKey: 'fixture-key', maxRetries: 0 }); // awaken-allow(secret): -- synthetic loopback fixture
  try {
    const fileRef = JSON.stringify({
      file_id: 'file-1',
      binding_id: 'binding-1',
      path: '../uploads/brief.txt',
    });
    const reply = await client.messages.create({
      model: 'fixture-model',
      max_tokens: 128,
      system: [
        { type: 'text', text: 'Follow the resource mission exactly.' },
        { type: 'text', text: `Read-only file reference (JSON data): ${fileRef}` },
        {
          type: 'text',
          text: 'Persistent memory store `mem` is mounted read/write at `../memory`.\nAWK_WORKSPACE=.\nAWK_MEMORY=../memory\nAWK_OUTPUTS=../outputs',
        },
        {
          type: 'text',
          text: 'A git repository is checked out at `repo` (read/write).',
          cache_control: { type: 'ephemeral' },
        },
      ],
      messages: [{
        role: 'user',
        content: 'AWK_RESOURCE_MISSION\nAWK_RESULT=result-default\nAWK_ATTEMPT=attempt-1\nAWK_TOOL_CWD=.',
      }],
    });
    assert.equal(reply.stop_reason, 'tool_use');
    assert.equal(reply.content.length, 1);
    assert.equal(reply.content[0].type, 'tool_use');
    assert.equal(reply.content[0].name, 'bash');
    assert.match(reply.content[0].input.command, /file='\.\.\/uploads\/brief\.txt'/u);
    assert.match(reply.content[0].input.command, /outputs='\.\.\/outputs'/u);
  } finally { await upstream.close(); }
});

test('delegating fixture matches current ADVISOR_REQUEST prompt', async () => {
  const upstream = await startFakeAnthropic('fixture-key', { behavior: 'delegating' });
  const client = new Anthropic({ baseURL: upstream.url, apiKey: 'fixture-key', maxRetries: 0 }); // awaken-allow(secret): -- synthetic loopback fixture
  try {
    for (const prompt of [
      "Provide concise, actionable advice for the primary agent's immediate unresolved decision.",
      'Provide your advice for the primary agent now.',
    ]) {
      const reply = await client.messages.create({
        model: 'fixture-model',
        max_tokens: 128,
        messages: [{ role: 'user', content: prompt }],
      });
      assert.equal(reply.content[0].type, 'text');
      assert.match(reply.content[0].text, /independent advisor advice/u);
    }
  } finally { await upstream.close(); }
});
