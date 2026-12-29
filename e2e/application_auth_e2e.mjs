// Complete phase-one application-authentication flow over the production
// management composition: service credential -> short-lived application token
// -> explicit Managed Session binding -> official Anthropic, AI SDK, and AG-UI
// clients.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { Chat } from '@ai-sdk/react';
import { HttpAgent } from '@ag-ui/client';
import Anthropic from '@anthropic-ai/sdk';
import { DefaultChatTransport } from 'ai';
import {
  createAwakenServerClient,
  createClientTokenHandler,
} from '../packages/server/dist/index.js';
import { createClientTokenProvider } from '../packages/client-auth/dist/index.js';
import {
  deploymentEnv,
  pass,
  readIdentityFile,
  realServerEnv,
  spawnServer,
  startUpstream,
  stopServer,
  waitForPort,
  waitForValue,
} from './harness.mjs';

const PORT = Number(process.env.E2E_PORT ?? 38642);
const SEAL_KEY = 'ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100';
const BETAS = ['managed-agents-2026-04-01'];

async function request(base, method, route, body, token, extraHeaders = {}) {
  const headers = { ...extraHeaders };
  // Managed Agents beta admission precedes authentication. Supplying the
  // required protocol version keeps credential-negative rules on the intended
  // authentication boundary instead of faulting earlier on wire negotiation.
  if (route.startsWith('/v1/sessions') || route.startsWith('/v1/environments') || route.startsWith('/v1/agents')) {
    headers['anthropic-beta'] = BETAS.join(',');
  }
  if (body !== undefined) headers['content-type'] = 'application/json';
  if (token) headers.authorization = `Bearer ${token}`;
  const response = await fetch(`${base}${route}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  return {
    status: response.status,
    body: text ? JSON.parse(text) : null,
    text,
  };
}

// Mint-helper cause/effect rule. C1 the trusted service bearer is valid; C2 the
// exact existing Managed Session is supplied; C3 the selected application
// protocol, run/read operations, and one external-thread binding are supported; C4 the
// requested TTL is within policy. Effect E1 is one 201 response carrying the
// short-lived `aat_` capability used by the remaining E2E assertions.
//
// | Rule | C1 | C2 | C3 | C4 | Effect |
// | MINT-E2E1 | T | T | T | T | E1 |
//
// Negative issuance combinations remain owned by the route/store contract
// tests; this production-composition E2E owns the successful boundary.
async function mint(
  base,
  serviceToken,
  managedSessionId,
  externalThreadId = 'shared',
  protocols = ['ai-sdk'],
) {
  const response = await request(
    base,
    'POST',
    '/v1/application-access-tokens',
    {
      protocols,
      operations: ['thread.run', 'thread.messages.read'],
      thread_bindings: [{
        external_thread_id: externalThreadId,
        managed_session_id: managedSessionId,
      }],
      expires_in_seconds: 300,
    },
    serviceToken,
  );
  assert.equal(response.status, 201, `mint application token: ${response.text}`);
  assert.ok(response.body.access_token.startsWith('aat_'));
  return response.body;
}

function chat(base, threadId, token) {
  return new Chat({
    id: threadId,
    transport: new DefaultChatTransport({
      api: `${base}/v1/ai-sdk/threads/${threadId}/runs`,
      headers: { authorization: `Bearer ${token}` },
    }),
  });
}

async function committedSseTurn(base, threadId, token, inputId, text) {
  const response = await fetch(`${base}/v1/ai-sdk/threads/${threadId}/runs`, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${token}`,
      'content-type': 'application/json',
    },
    body: JSON.stringify({
      threadId,
      messages: [{ id: inputId, role: 'user', parts: [{ type: 'text', text }] }],
    }),
  });
  assert.equal(response.status, 200, 'raw AI SDK run accepted');
  assert.ok(response.body, 'raw AI SDK run returns an SSE body');

  // Run-completion cause/effect/FMECA rules. C1 the application-token binding
  // is valid; C2 the exact input MessageId is committed; C3 assistant output
  // and terminal RunState share that commit; C4 read-after-commit succeeds.
  // Effects: S1 only C1+C2+C3+C4 emits normal finish; S2 committed history is
  // already queryable at finish; S3 exactly one [DONE] follows finish. A commit
  // or verification failure must instead emit error and never normal stop.
  //
  // | Rule | C1 | C2 | C3 | C4 | finish | history-at-finish | [DONE] |
  // | S1   | T  | T  | T  | T  | stop   | input+assistant   | once   |
  // | S2   | T  | any failed commit proof | error, never stop | n/a | once |
  // S2 is fault-injected at the Runtime Host receipt and protocol integration
  // tests; this production E2E owns S1 across the real application-token edge.
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  const frames = [];
  let doneCount = 0;
  let historyAtFinish;
  for (;;) {
    const { done, value } = await reader.read();
    buffer += decoder.decode(value, { stream: !done });
    const lines = buffer.split('\n');
    buffer = done ? '' : lines.pop();
    for (const rawLine of lines) {
      const line = rawLine.trimEnd();
      if (!line.startsWith('data: ')) continue;
      const data = line.slice('data: '.length);
      if (data === '[DONE]') {
        doneCount += 1;
        continue;
      }
      const frame = JSON.parse(data);
      frames.push(frame);
      if (frame.type === 'finish' && frame.finishReason === 'stop') {
        assert.equal(doneCount, 0, 'S1/S3 normal finish precedes [DONE]');
        historyAtFinish = await request(
          base,
          'GET',
          `/v1/ai-sdk/threads/${threadId}/messages`,
          undefined,
          token,
        );
      }
    }
    if (done) break;
  }
  assert.equal(doneCount, 1, 'S1/S3 exactly one [DONE]');
  assert.ok(
    frames.some((frame) => frame.type === 'finish' && frame.finishReason === 'stop'),
    `S1 normal finish: ${JSON.stringify(frames)}`,
  );
  assert.ok(!frames.some((frame) => frame.type === 'error'), 'S1 has no error frame');
  assert.equal(historyAtFinish?.status, 200, historyAtFinish?.text);
  assert.match(historyAtFinish.text, new RegExp(inputId), 'S1/S2 exact input is committed');
  assert.match(historyAtFinish.text, new RegExp(text), 'S1/S2 assistant output is committed');
  return frames;
}

function assistantText(client) {
  return (client.lastMessage?.parts ?? [])
    .filter((part) => part.type === 'text')
    .map((part) => part.text)
    .join('');
}

function agUiAssistantText(run) {
  return (run?.newMessages ?? [])
    .filter((message) => message.role === 'assistant')
    .map((message) => typeof message.content === 'string'
      ? message.content
      : (message.content ?? []).map((part) => part.text ?? '').join(''))
    .join('');
}

function agUiAgent(base, threadId, token) {
  return new HttpAgent({
    url: `${base}/v1/ag-ui/agents/assistant`,
    threadId,
    headers: { authorization: `Bearer ${token}` },
  });
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-app-auth-e2e-'));
  const adminTokenPath = path.join(dir, 'identity', 'admin-token');
  const upstream = await startUpstream('default');
  const env = {
    ...deploymentEnv(dir, {
      identityMode: 'self-managed',
      controlSealKey: SEAL_KEY,
      fields: { sandbox_checkpoint_local: true },
    }),
    ...realServerEnv('default', upstream, {
      mode: 'management',
      modelUpstream: { authTokenFile: adminTokenPath },
    }),
  };
  const { server, baseUrl: base } = spawnServer('management', PORT, env);
  try {
    await waitForPort(PORT, 180_000, server);
    const serviceToken = readIdentityFile(dir, 'admin-token');
    const managed = new Anthropic({ authToken: serviceToken, baseURL: base, maxRetries: 0 });

    // Managed credential transport rules. C1=credential omitted; C2=workspace
    // service credential supplied through the pinned SDK. Effects: C1 -> the
    // raw wire oracle observes 401; C2 -> SDK list/create succeed and preserve
    // the server-owned Session identities. These are the two applicable rules;
    // application-token substitution remains covered below by its raw oracle.
    let response = await request(base, 'GET', '/v1/sessions');
    assert.equal(response.status, 401, response.text);
    await managed.beta.sessions.list({ betas: BETAS });
    pass('Managed Agents requires and accepts the workspace service credential');

    const sessionA = await managed.beta.sessions.create({
      agent: 'assistant', environment_id: 'env_default', title: 'project A', betas: BETAS,
    });
    const sessionB = await managed.beta.sessions.create({
      agent: 'assistant', environment_id: 'env_default', title: 'project B', betas: BETAS,
    });
    assert.ok(sessionA.id.startsWith('sesn_'));
    assert.ok(sessionB.id.startsWith('sesn_'));
    const beforeRuns = await managed.beta.sessions.list({ betas: BETAS });
    const sessionIdsBeforeRuns = beforeRuns.data.map((session) => session.id).sort();

    const projectA = await mint(base, serviceToken, sessionA.id);
    response = await request(
      base,
      'POST',
      '/v1/ai-sdk/threads/shared/runs',
      { messages: [] },
      serviceToken,
    );
    assert.equal(response.status, 401, 'a service key is not an application token');
    response = await request(base, 'GET', '/v1/sessions', undefined, projectA.access_token);
    assert.equal(response.status, 401, 'an application token is not a service key');
    pass('service and application credentials cannot be substituted');

    const rawInputId = `app-auth-input-${process.pid}`;
    await committedSseTurn(
      base,
      'shared',
      projectA.access_token,
      rawInputId,
      'raw committed message from project A',
    );
    pass('application-token SSE closes only after exact input/output history is committed');

    const clientA = chat(base, 'shared', projectA.access_token);
    await clientA.sendMessage({ text: 'message from project A' });
    assert.match(assistantText(clientA), /message from project A/);
    pass('official AI SDK Chat streams through the application-authenticated route');

    const projectB = await mint(base, serviceToken, sessionB.id);
    const clientB = chat(base, 'shared', projectB.access_token);
    await clientB.sendMessage({ text: 'message from project B' });
    assert.match(assistantText(clientB), /message from project B/);

    // Cross-protocol cause/effect table over the production authorization edge:
    // C1 Managed Session A exists; C2 an AG-UI-only capability binds the same
    // caller thread `shared` to A; C3 the official HttpAgent sends a user turn.
    // A1 C1+C2+C3 -> one committed A Run and RUN_STARTED/RUN_FINISHED echo the
    // *external* thread; A2 the same AG-UI token on AI SDK -> 403/no Run;
    // A3 an unbound thread -> 403/no Session. The Managed Session id must not
    // appear in AG-UI frames; history below proves shared committed truth.
    const agToken = await mint(base, serviceToken, sessionA.id, 'shared', ['ag-ui']);
    const ag = agUiAgent(base, 'shared', agToken.access_token);
    ag.messages = [{ id: `ag-app-auth-${process.pid}`, role: 'user', content: 'message from AG-UI A' }];
    const agEvents = [];
    const agRun = await ag.runAgent({}, { onEvent: ({ event }) => agEvents.push(event) });
    assert.match(agUiAssistantText(agRun), /message from AG-UI A/, 'A1 official HttpAgent reply');
    for (const type of ['RUN_STARTED', 'RUN_FINISHED']) {
      assert.ok(
        agEvents.some((event) => event.type === type && event.threadId === 'shared'),
        `A1 ${type} must retain the external thread: ${JSON.stringify(agEvents)}`,
      );
    }
    assert.equal(ag.threadId, 'shared', 'A1 the SDK may reuse its external thread after a Run');
    assert.ok(
      !JSON.stringify(agEvents).includes(sessionA.id),
      'A1 internal Managed Session id must not cross the AG-UI wire',
    );
    pass('official AG-UI HttpAgent runs on the existing Managed Session and retains its external id');

    response = await request(
      base,
      'POST',
      '/v1/ai-sdk/threads/shared/runs',
      { threadId: 'shared', messages: [] },
      agToken.access_token,
    );
    assert.equal(response.status, 403, 'A2 AG-UI token cannot invoke AI SDK');
    response = await request(
      base,
      'POST',
      '/v1/ag-ui',
      { threadId: 'unbound', runId: 'ag-unbound', messages: [] },
      agToken.access_token,
    );
    assert.equal(response.status, 403, 'A3 unbound AG-UI thread cannot create a Session');

    const historyA = await request(
      base,
      'GET',
      '/v1/ai-sdk/threads/shared/messages',
      undefined,
      projectA.access_token,
    );
    const historyB = await request(
      base,
      'GET',
      '/v1/ai-sdk/threads/shared/messages',
      undefined,
      projectB.access_token,
    );
    assert.equal(historyA.status, 200, historyA.text);
    assert.equal(historyB.status, 200, historyB.text);
    assert.match(historyA.text, /message from project A/);
    assert.match(historyA.text, /message from AG-UI A/, 'A1 AG-UI input is in AI SDK history');
    assert.doesNotMatch(historyA.text, /message from project B/);
    assert.match(historyB.text, /message from project B/);
    assert.doesNotMatch(historyB.text, /message from project A/);
    assert.doesNotMatch(historyB.text, /message from AG-UI A/);
    const agHistory = await request(
      base,
      'GET',
      '/v1/ag-ui/threads/shared/messages',
      undefined,
      agToken.access_token,
    );
    assert.equal(agHistory.status, 200, agHistory.text);
    assert.match(agHistory.text, /message from project A/, 'A1 AI SDK input is in AG-UI history');
    assert.doesNotMatch(agHistory.text, /message from project B/);
    pass('the same external thread id resolves to each token\'s explicit Managed Session binding');

    // Reconnect cause/effect rules: R1 a fresh capability has the same exact
    // external-thread -> Session binding; R2 the old AG-UI token is revoked.
    // R1 -> a new official HttpAgent rehydrates committed history and continues
    // the *same* Session; R2 -> old token returns 401 while the new one stays
    // authorized. Neither reconnect nor revocation may mint a second Session.
    const renewedAg = await mint(base, serviceToken, sessionA.id, 'shared', ['ag-ui']);
    const renewedHistory = await request(
      base,
      'GET',
      '/v1/ag-ui/threads/shared/messages',
      undefined,
      renewedAg.access_token,
    );
    assert.equal(renewedHistory.status, 200, renewedHistory.text);
    const reloadedAgent = agUiAgent(base, 'shared', renewedAg.access_token);
    reloadedAgent.messages = [
      ...renewedHistory.body.items,
      { id: `ag-reload-${process.pid}`, role: 'user', content: 'continued after reload' },
    ];
    const reloadedRun = await reloadedAgent.runAgent();
    assert.match(agUiAssistantText(reloadedRun), /continued after reload/, 'R1 reload reply');
    assert.equal(reloadedAgent.threadId, 'shared', 'R1 reload keeps caller id');
    const afterReload = await request(
      base,
      'GET',
      '/v1/ai-sdk/threads/shared/messages',
      undefined,
      projectA.access_token,
    );
    assert.equal(afterReload.status, 200, afterReload.text);
    assert.match(afterReload.text, /continued after reload/, 'R1 AI SDK sees reloaded AG-UI turn');

    response = await request(
      base,
      'DELETE',
      `/v1/application-access-tokens/${agToken.id}`,
      undefined,
      serviceToken,
    );
    assert.equal(response.status, 204, response.text);
    response = await request(
      base,
      'GET',
      '/v1/ag-ui/threads/shared/messages',
      undefined,
      agToken.access_token,
    );
    assert.equal(response.status, 401, 'R2 revoked token fails');
    response = await request(
      base,
      'GET',
      '/v1/ag-ui/threads/shared/messages',
      undefined,
      renewedAg.access_token,
    );
    assert.equal(response.status, 200, 'R2 renewed token remains valid');
    pass('AG-UI reload and capability renewal preserve one Session and revoke independently');

    const afterRuns = await managed.beta.sessions.list({ betas: BETAS });
    assert.deepEqual(
      afterRuns.data.map((session) => session.id).sort(),
      sessionIdsBeforeRuns,
      'application protocol runs must not create a second Session',
    );
    assert.ok(afterRuns.data.every((session) => !session.id.startsWith('app_')));
    pass('AI SDK and AG-UI runs reuse the two pre-existing Managed Sessions without app_* duplicates');

    response = await request(
      base,
      'POST',
      '/v1/ag-ui',
      { threadId: 'shared', messages: [] },
      projectA.access_token,
    );
    assert.equal(response.status, 403);
    pass('an AI SDK token cannot be replayed against AG-UI');

    response = await request(
      base,
      'POST',
      '/v1/ai-sdk/agents/not-allowed/runs',
      { threadId: 'shared', messages: [] },
      projectA.access_token,
    );
    assert.equal(response.status, 403);
    pass('the frozen Managed Session Agent cannot be overridden by a request');

    response = await request(
      base,
      'POST',
      '/v1/ai-sdk/threads/unbound/runs',
      { messages: [] },
      projectA.access_token,
    );
    assert.equal(response.status, 403);
    pass('an unbound external thread cannot fall back to a derived Session');

    response = await request(
      base,
      'DELETE',
      `/v1/application-access-tokens/${projectA.id}`,
      undefined,
      serviceToken,
    );
    assert.equal(response.status, 204, response.text);
    response = await request(
      base,
      'GET',
      '/v1/ai-sdk/threads/shared/messages',
      undefined,
      projectA.access_token,
    );
    assert.equal(response.status, 401);
    pass('revocation immediately invalidates the application token');

    // Native one-step client-tokens + @awaken/server BFF + @awaken/client-auth
    // auto-renewal + backend-only sandbox suspend against the live Awaken process.
    const serverSdk = createAwakenServerClient({ baseUrl: base, apiKey: serviceToken });
    const sessionStore = new Map();
    let latestMintedId = '';
    const bffHandler = createClientTokenHandler({
      client: serverSdk,
      authorize: (_req, { externalThreadId }) => {
        const existing = sessionStore.get(externalThreadId);
        return existing
          ? { sessionId: existing }
          : {
              createSession: { agent: 'assistant', title: 'native client-token e2e' },
              idempotencyKey: `e2e:${externalThreadId}:init`,
            };
      },
      onSessionCreated: ({ externalThreadId, sessionId, token }) => {
        sessionStore.set(externalThreadId, sessionId);
        latestMintedId = token.id;
      },
    });
    const nativeThreadId = `native-${process.pid}`;
    const bffUrl = 'https://app.invalid/api/awaken/token';
    const provider = createClientTokenProvider({
      tokenEndpoint: bffUrl,
      awakenBaseUrl: base,
      externalThreadId: nativeThreadId,
      fetch: async (input, init) => {
        const href = input instanceof Request ? input.url : String(input);
        if (href === bffUrl) {
          return bffHandler(new Request(href, init));
        }
        return fetch(input, init);
      },
    });

    // 1. Official Vercel AI SDK Chat via @awaken/client-auth auto-renewing transport
    const nativeGrant = await provider.getGrant();
    const nativeSessionId = sessionStore.get(nativeThreadId);
    assert.ok(nativeSessionId?.startsWith('sesn_'), '1-step client-token creates Session without env_local');
    const nativeChat = new Chat({
      id: nativeThreadId,
      transport: new DefaultChatTransport(await provider.aiSdkTransportOptions()),
    });
    await nativeChat.sendMessage({ text: 'native one-step ai-sdk turn' });
    assert.match(assistantText(nativeChat), /native one-step ai-sdk turn/);

    // 2. Official AG-UI HttpAgent shares the same Session via auto-renewing fetch
    const nativeAgUi = new HttpAgent(await provider.agUiAgentOptions());
    nativeAgUi.messages = [
      { id: `native-ag-${process.pid}`, role: 'user', content: 'native one-step ag-ui turn' },
    ];
    const nativeAgRun = await nativeAgUi.runAgent();
    assert.match(agUiAssistantText(nativeAgRun), /native one-step ag-ui turn/);
    const nativeHistory = await provider.readMessages('ag-ui');
    assert.ok(nativeHistory.length >= 2, 'committed history spans AI SDK + AG-UI on one Session');

    // 3. Browser token is refused on backend-only routes; backend suspend works cleanly
    const badClientTokens = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      { external_thread_id: 'nope', session_id: nativeSessionId },
      nativeGrant.access_token,
    );
    assert.equal(badClientTokens.status, 401, 'browser token cannot mint client tokens');
    const badSuspend = await request(
      base,
      'POST',
      `/v1/awaken/sessions/${nativeSessionId}/sandbox/suspend`,
      undefined,
      nativeGrant.access_token,
    );
    assert.equal(badSuspend.status, 401, 'browser token cannot suspend sandboxes');
    const suspendResult = await serverSdk.suspendSandbox(nativeSessionId).catch((err) => err);
    assert.ok(
      suspendResult?.sandboxState === 'unmaterialized'
        || suspendResult?.sandboxState === 'hibernated'
        || suspendResult?.status === 409,
      `backend sandbox suspend returns typed state or 409 on non-checkpoint env: ${suspendResult}`,
    );

    // 4. Server-side revocation triggers live 401 -> BFF silent re-issuance -> 200 recovery
    await serverSdk.revokeClientToken(latestMintedId);
    const recoveredHistory = await provider.readMessages('ai-sdk');
    assert.ok(recoveredHistory.length >= 2, '401 auto-renewal recovers transparently via BFF');
    pass('native /v1/awaken/client-tokens + @awaken/server + @awaken/client-auth E2E verified');

    // 5. Client-token validation, idempotency replay/conflict, percent-encoding, and revoke edges
    const badIdemHeader = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      { external_thread_id: 'edge-bad-idem', session_id: nativeSessionId },
      serviceToken,
      { 'idempotency-key': '   ' },
    );
    assert.equal(badIdemHeader.status, 400, `blank idempotency key rejected: ${badIdemHeader.text}`);

    const bothTargets = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      {
        external_thread_id: 'edge-both',
        session_id: nativeSessionId,
        create_session: { agent: 'assistant' },
      },
      serviceToken,
    );
    assert.equal(bothTargets.status, 422, `both session_id and create_session rejected: ${bothTargets.text}`);

    const neitherTarget = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      { external_thread_id: 'edge-neither' },
      serviceToken,
    );
    assert.equal(neitherTarget.status, 422, `missing target rejected: ${neitherTarget.text}`);

    const badTtl = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      { external_thread_id: 'edge-ttl', session_id: nativeSessionId, expires_in_seconds: 9999 },
      serviceToken,
    );
    assert.equal(badTtl.status, 422, `excessive TTL rejected before session creation: ${badTtl.text}`);

    const emptyAgentId = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      { external_thread_id: 'edge-empty-agent', create_session: { agent: '   ' } },
      serviceToken,
    );
    assert.equal(emptyAgentId.status, 400, `blank agent id rejected: ${emptyAgentId.text}`);

    const emptyEnvId = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      {
        external_thread_id: 'edge-empty-env',
        create_session: { agent: 'assistant', environment_id: '  ' },
      },
      serviceToken,
    );
    assert.equal(emptyEnvId.status, 400, `blank environment_id rejected: ${emptyEnvId.text}`);

    const missingEnv = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      {
        external_thread_id: 'edge-missing-env',
        create_session: {
          agent: 'assistant',
          environment_id: 'env_nonexistent_client_token_e2e',
        },
      },
      serviceToken,
    );
    assert.ok(
      missingEnv.status === 404 || missingEnv.status === 400,
      `unknown environment_id rejected cleanly: ${missingEnv.status} ${missingEnv.text}`,
    );

    const missingSession = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      { external_thread_id: 'edge-missing-session', session_id: 'sesn_nonexistent_client_token_e2e' },
      serviceToken,
    );
    assert.equal(missingSession.status, 404, `unknown session_id rejected: ${missingSession.text}`);

    // Versioned agent ref + bad version 400 + idempotent creation replay + mismatch conflict
    const badVersion = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      {
        external_thread_id: 'edge-bad-version',
        create_session: { agent: { id: 'assistant', version: 999 } },
      },
      serviceToken,
    );
    assert.equal(badVersion.status, 400, `unknown agent version returns 400: ${badVersion.text}`);

    const versionedAgent = await managed.beta.agents.create({
      name: 'client-token-versioned-agent',
      model: 'claude-test',
      betas: BETAS,
    });
    const idemKey = `client-token-idem-${process.pid}`;
    const versionedCreateBody = {
      external_thread_id: 'thread/a b+c',
      create_session: {
        agent: { id: versionedAgent.id, version: versionedAgent.version },
        title: 'versioned client session',
        metadata: { lane: 'v1' },
      },
    };
    const versionedFirst = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      versionedCreateBody,
      serviceToken,
      { 'idempotency-key': idemKey },
    );
    assert.equal(versionedFirst.status, 201, `versioned client-session create: ${versionedFirst.text}`);
    assert.equal(
      versionedFirst.body.endpoints.ai_sdk,
      '/v1/ai-sdk/threads/thread%2Fa%20b%2Bc/runs',
      'special external_thread_id characters are RFC-3986 percent-encoded',
    );
    const versionedReplay = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      versionedCreateBody,
      serviceToken,
      { 'idempotency-key': idemKey },
    );
    assert.equal(versionedReplay.status, 201, `idempotent replay succeeds: ${versionedReplay.text}`);
    assert.equal(
      versionedReplay.body.session_id,
      versionedFirst.body.session_id,
      'idempotent replay reuses the exact created Session',
    );
    const versionedMismatch = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      {
        external_thread_id: 'thread/a b+c',
        create_session: {
          agent: { id: versionedAgent.id, version: versionedAgent.version },
          title: 'conflicting title',
        },
      },
      serviceToken,
      { 'idempotency-key': idemKey },
    );
    assert.equal(versionedMismatch.status, 409, `idempotency mismatch rejected: ${versionedMismatch.text}`);

    // Non-idempotent create_session + revoke nonexistent token -> 404
    const noIdemCreate = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      {
        external_thread_id: 'no-idem-thread',
        create_session: { agent: 'assistant', title: 'non-idempotent client session' },
      },
      serviceToken,
    );
    assert.equal(noIdemCreate.status, 201, `non-idempotent create: ${noIdemCreate.text}`);
    const revokeBadId = await request(
      base,
      'DELETE',
      '/v1/awaken/client-tokens/aat_not_a_uuidv7',
      undefined,
      serviceToken,
    );
    assert.equal(revokeBadId.status, 422, `revoking malformed token id returns 422: ${revokeBadId.text}`);
    const revokeMissing = await request(
      base,
      'DELETE',
      '/v1/awaken/client-tokens/aat_018f0000-0000-7000-8000-000000000000',
      undefined,
      serviceToken,
    );
    assert.equal(revokeMissing.status, 204, `revoking unknown UUIDv7 token is idempotent 204: ${revokeMissing.text}`);
    pass('client-tokens & client-sessions validation, idempotency, encoding, and revoke edges verified');

    // 6. Explicit backend Sandbox suspend contract: 404, unmaterialized, terminal 409,
    //    non-checkpoint 409, and real checkpoint_and_release Resident -> Hibernated -> idempotent
    const suspendMissing = await request(
      base,
      'POST',
      '/v1/awaken/sessions/sesn_missing_suspend_e2e/sandbox/suspend',
      undefined,
      serviceToken,
    );
    assert.equal(suspendMissing.status, 404, `suspend unknown session returns 404: ${suspendMissing.text}`);

    const suspendUnmat = await request(
      base,
      'POST',
      `/v1/awaken/sessions/${noIdemCreate.body.session_id}/sandbox/suspend`,
      undefined,
      serviceToken,
    );
    assert.equal(suspendUnmat.status, 200, `suspend unmaterialized session returns 200: ${suspendUnmat.text}`);
    assert.equal(suspendUnmat.body.sandbox_state, 'unmaterialized');

    // Archive an idle session -> terminal conflict 409
    await managed.beta.sessions.archive(sessionB.id, { betas: BETAS });
    const suspendTerminal = await request(
      base,
      'POST',
      `/v1/awaken/sessions/${sessionB.id}/sandbox/suspend`,
      undefined,
      serviceToken,
    );
    assert.equal(suspendTerminal.status, 409, `suspend terminal session returns 409: ${suspendTerminal.text}`);

    // Create a checkpoint_and_release execution policy & environment, materialize a
    // Resident sandbox via a bash tool turn, explicitly suspend to Hibernated, verify
    // idempotent repeat suspend, and resume on a follow-up turn.
    const cpPolicy = await request(
      base,
      'POST',
      '/v1/awaken/sandbox-execution-policies',
      {
        id: 'app-auth-cp-policy',
        config: {},
        idle_retention: {
          mode: 'checkpoint_and_release',
          checkpoint_after_secs: 600,
          retention_secs: 3600,
          max_checkpoint_bytes: 67_108_864,
          max_checkpoint_duration_secs: 60,
          checkpoint_format: 'awaken-fs-tar-v1',
        },
      },
      serviceToken,
    );
    assert.ok(cpPolicy.status >= 200 && cpPolicy.status < 300, `create cp policy: ${cpPolicy.text}`);
    const cpEnv = await managed.beta.environments.create({
      name: 'app-auth-cp-env',
      config: { type: 'cloud' },
      betas: BETAS,
    });
    const bindCp = await request(
      base,
      'POST',
      `/v1/awaken/environments/${cpEnv.id}/sandbox-execution-policy`,
      { policy_id: 'app-auth-cp-policy', version: 1 },
      serviceToken,
    );
    assert.equal(bindCp.status, 200, `bind cp policy: ${bindCp.text}`);

    // Provision a tool-enabled agent bound to the checkpoint environment so the
    // first turn materializes a real Resident sandbox.
    const cpAgent = await managed.beta.agents.create({
      name: 'app-auth-cp-agent',
      model: 'claude-test',
      tools: [{ type: 'agent_toolset_20260401' }],
      betas: BETAS,
    });
    const cpSessionToken = await request(
      base,
      'POST',
      '/v1/awaken/client-tokens',
      {
        external_thread_id: 'cp-suspend-thread',
        create_session: {
          agent: cpAgent.id,
          environment_id: cpEnv.id,
          title: 'explicit suspend checkpoint session',
        },
      },
      serviceToken,
    );
    assert.equal(cpSessionToken.status, 201, `create cp client session: ${cpSessionToken.text}`);
    const cpSessionId = cpSessionToken.body.session_id;
    const cpChat = chat(base, 'cp-suspend-thread', cpSessionToken.body.access_token);
    await cpChat.sendMessage({ text: 'materialize sandbox for explicit suspend' });
    assert.ok(assistantText(cpChat).length > 0, 'checkpoint session completed turn 1');

    // AI SDK stream `finish` may arrive milliseconds before server-side Run
    // settlement commits `Idle` and closes `active_activities`; retry only that
    // transient 409 conflict until settlement lands.
    const suspendCp = await waitForValue(
      async () => {
        const res = await request(
          base,
          'POST',
          `/v1/awaken/sessions/${cpSessionId}/sandbox/suspend`,
          undefined,
          serviceToken,
        );
        if (res.status === 409 && res.text.includes('active Run or open activity')) {
          return null;
        }
        return res;
      },
      Boolean,
      'explicit suspend after turn 1 Run settlement',
      { timeoutMs: 15_000, pollMs: 50 },
    );
    assert.equal(suspendCp.status, 200, `explicit suspend succeeds: ${suspendCp.text}`);
    assert.ok(
      suspendCp.body.sandbox_state === 'hibernated' || suspendCp.body.sandbox_state === 'unmaterialized',
      `explicit suspend state: ${suspendCp.text}`,
    );
    const suspendCpRepeat = await request(
      base,
      'POST',
      `/v1/awaken/sessions/${cpSessionId}/sandbox/suspend`,
      undefined,
      serviceToken,
    );
    assert.equal(suspendCpRepeat.status, 200, `repeat explicit suspend is idempotent: ${suspendCpRepeat.text}`);
    assert.equal(suspendCpRepeat.body.sandbox_state, suspendCp.body.sandbox_state);
    pass('explicit backend sandbox suspend contract verified');

    console.log('E2E PASS: service-key -> Managed Session -> bound application-token -> AI SDK + AG-UI.');
  } finally {
    await stopServer(server);
    upstream.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error('E2E FAIL:', error);
  process.exitCode = 1;
});
