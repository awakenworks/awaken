// Managed-agents MCP OAuth REFRESH + live-validate e2e driven by the
// **official** Anthropic TypeScript SDK. A vault-held `mcp_oauth` credential
// starts with an EXPIRED access token plus a public-client refresh
// configuration ({client_id, refresh_token, token_endpoint}, no client_secret):
// the first connect hits the 401 challenge, the host refresher exchanges the
// fixed refresh token at the fixture's `/token` endpoint
// (`grant_type=refresh_token&refresh_token=...&client_id=...` form-encoded),
// and the turn still succeeds with `Bearer new-token` on the wire. The fresh
// token is RESEALED under the credential, so later turns AND a second session
// connect with zero additional grants, and `mcpOAuthValidate` now live-probes
// it `valid`. The invalid arm pins the fail-closed side: a wrong token with NO
// refresh validates `invalid` (http_status 401) and fails Session realization
// on its first registered-Worker Run with one terminal session.error naming the challenge. The confidential-client arm
// enters an mcp_oauth credential whose refresh uses `client_secret_basic`: the
// client_secret is sealed (never echoed by any route), and the grant carries
// the RFC 6749 §2.3.1 `Authorization: Basic
// base64(urlencode(client_id):urlencode(client_secret))` header with NO
// client_id in the form body. Mirrors the in-process Rust tests in
// crates/agents/awaken-server/tests/mcp_sessions.rs.
//
// Run: (from e2e/)  npm install && node managed_mcp_refresh_e2e.mjs

import assert from 'node:assert/strict';
import Anthropic from '@anthropic-ai/sdk';
import { withScenarioServer, pass, waitForSessionEventReceipt } from './harness.mjs';
import { startCalcFixture } from './fixtures/mcp_calc_fixture.mjs';
import { alwaysAllowMcpAgent, labeledMcpResult } from './fixtures/managed_mcp_session.ts';

const BETAS = ['managed-agents-2026-04-01'];
const EXPIRED_TOKEN = 'expired-token-e2e'; // awaken-allow(secret):
const REFRESH_TOKEN = 'rt-fixed-e2e'; // awaken-allow(secret):
const NEW_TOKEN = 'new-token'; // awaken-allow(secret):
const WRONG_TOKEN = 'wrong-token-e2e'; // awaken-allow(secret):
const CLIENT_ID = 'cli-e2e';

// Confidential-client arm. The secret contains a space and an '&' so the test
// pins that both halves are form-urlencoded BEFORE the base64 (RFC 6749 §2.3.1).
const CONF_CLIENT_ID = 'cli-conf-e2e';
const CONF_CLIENT_SECRET = 'conf s3cret&e2e'; // awaken-allow(secret):
const CONF_EXPIRED_TOKEN = 'conf-expired-e2e'; // awaken-allow(secret):
const CONF_REFRESH_TOKEN = 'rt-conf-e2e'; // awaken-allow(secret):
const CONF_NEW_TOKEN = 'conf-new-token'; // awaken-allow(secret):
// The exact §2.3.1 wire: 'cli-conf-e2e' is identity under form-urlencoding and
// 'conf s3cret&e2e' encodes to 'conf+s3cret%26e2e' (the pair is hardcoded, so
// this pins the encoding rather than mirroring the server).
const CONF_BASIC_HEADER =
  `Basic ${Buffer.from('cli-conf-e2e:conf+s3cret%26e2e').toString('base64')}`;
const POST_CLIENT_ID = 'cli-post-e2e';
const POST_CLIENT_SECRET = 'post s3cret&e2e'; // awaken-allow(secret):
const POST_EXPIRED_TOKEN = 'post-expired-e2e'; // awaken-allow(secret):
const POST_REFRESH_TOKEN = 'rt-post-e2e'; // awaken-allow(secret):
const POST_NEW_TOKEN = 'post-new-token'; // awaken-allow(secret):

async function sendMessage(client, sessionId, text, predicate, description) {
  // Refresh-turn rule R0: C1=one exact User receipt and C2=the caller's MCP
  // result/message effect; E1=return only committed events after C1. Constraint:
  // prior turns and connection probes cannot satisfy C2. C1&&!C2=>observe;
  // C1+C2=>E1; refresh/auth assertions remain scenario-owned below.
  const receipt = await client.beta.sessions.events.send(sessionId, {
    events: [{ type: 'user.message', content: [{ type: 'text', text }] }],
    betas: BETAS,
  });
  return waitForSessionEventReceipt(
    client,
    sessionId,
    receipt.data[0]?.id,
    BETAS,
    predicate,
    description,
  );
}

// The retired placeholder every Vault object used to report. Timestamps must be
// real clock instants: RFC 3339, recent, and never this constant.
const RETIRED_PLACEHOLDER_AT = '2026-01-01T00:00:00Z';

function assertRealInstant(value, label, notBefore) {
  assert.equal(typeof value, 'string', `${label} is an RFC 3339 string`);
  assert.notEqual(value, RETIRED_PLACEHOLDER_AT, `${label} is not the fixed placeholder`);
  const millis = Date.parse(value);
  assert.ok(Number.isFinite(millis), `${label} parses as RFC 3339 (got ${value})`);
  assert.ok(millis >= notBefore - 5_000, `${label} is not before the test started (got ${value})`);
  assert.ok(millis <= Date.now() + 5_000, `${label} is not in the future (got ${value})`);
}

const agentMessages = (events) =>
  events.filter((e) => e.type === 'agent.message').map((e) => e.content[0].text);

const mcpAgent = (url) => alwaysAllowMcpAgent(
  'assistant',
  [{ name: 'calc', type: 'url', url }],
);

/// Assert one add-turn: tool_use mcp__calc__add + tool_result <sum> + labeled provider echo.
function assertAddTurn(events, sum) {
  // An MCP tool call projects as the distinct agent.mcp_tool_use / mcp_tool_result
  // events (not the builtin agent.tool_use), matching managed_mcp_e2e.
  assert.ok(
    events.some((e) => e.type === 'agent.mcp_tool_use' && e.name === 'mcp__calc__add'),
    `an mcp__calc__add mcp_tool_use: ${JSON.stringify(events.map((e) => e.type))}`,
  );
  assert.ok(
    events.some((e) => e.type === 'agent.mcp_tool_result' && e.content[0].text === String(sum)),
    `an mcp_tool_result of ${sum}`,
  );
  assert.ok(
    agentMessages(events).includes(labeledMcpResult(sum)),
    `a final message reporting labeled result: ${sum} — got ${JSON.stringify(agentMessages(events))}`,
  );
}

async function main() {
  // Fixture A: the "expired initial token" mode — EXPIRED_TOKEN always 401s;
  // only the /token grant (fixed REFRESH_TOKEN) issues the accepted NEW_TOKEN.
  const fixtureA = await startCalcFixture(EXPIRED_TOKEN, {
    expiredInitial: true,
    refreshToken: REFRESH_TOKEN,
    issueToken: NEW_TOKEN,
  });
  // Fixture B: a plain static-bearer instance whose accepted token the invalid
  // arm's credential does NOT hold (and no refresh escape hatch).
  const fixtureB = await startCalcFixture('calc-b-accepted-token'); // awaken-allow(secret):
  // Fixture C: the confidential-client arm — expired initial token, and the
  // /token grant must authenticate with the §2.3.1 Basic header.
  const fixtureC = await startCalcFixture(CONF_EXPIRED_TOKEN, {
    expiredInitial: true,
    refreshToken: CONF_REFRESH_TOKEN,
    issueToken: CONF_NEW_TOKEN,
    clientAuth: { method: 'basic', clientId: CONF_CLIENT_ID, clientSecret: CONF_CLIENT_SECRET },
  });
  // Fixture D covers the other confidential-client decision-table arm:
  // client_secret_post carries both client fields in the form and no Basic header.
  const fixtureD = await startCalcFixture(POST_EXPIRED_TOKEN, {
    expiredInitial: true,
    refreshToken: POST_REFRESH_TOKEN,
    issueToken: POST_NEW_TOKEN,
    clientAuth: { method: 'post', clientId: POST_CLIENT_ID, clientSecret: POST_CLIENT_SECRET },
  });
  try {
    await withScenarioServer('management', 'mcp', Number(process.env.E2E_PORT), async (baseUrl) => {
      const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });
      const startedAt = Date.now();

      // --- vault + refreshable mcp_oauth credential (all secrets write-only) ---
      const vault = await client.beta.vaults.create({ display_name: 'MCP refresh vault', betas: BETAS });
      assert.equal(vault.type, 'vault');
      assertRealInstant(vault.created_at, 'vault.created_at', startedAt);
      assert.equal(vault.updated_at, vault.created_at, 'a new vault was last updated at creation');
      const cred = await client.beta.vaults.credentials.create(vault.id, {
        type: 'mcp_oauth',
        mcp_server_url: fixtureA.url,
        access_token: EXPIRED_TOKEN,
        refresh: {
          client_id: CLIENT_ID,
          refresh_token: REFRESH_TOKEN,
          token_endpoint: fixtureA.tokenUrl,
          token_endpoint_auth: { type: 'none' }, // public client — no client_secret
          scope: 'tools',
        },
        betas: BETAS,
      });
      assert.equal(cred.type, 'vault_credential');
      assertRealInstant(cred.created_at, 'credential.created_at', startedAt);
      assert.equal(cred.updated_at, cred.created_at, 'a new credential was last updated at creation');
      assert.ok(Date.parse(cred.created_at) >= Date.parse(vault.created_at), 'credential created after its vault');
      assert.equal(cred.auth.type, 'mcp_oauth');
      assert.equal(cred.auth.mcp_server_url, fixtureA.url);
      assert.deepEqual(
        cred.auth.refresh,
        {
          client_id: CLIENT_ID,
          token_endpoint: fixtureA.tokenUrl,
          token_endpoint_auth: { type: 'none' },
          scope: 'tools',
        },
        'the refresh projection is configuration-only',
      );
      const credJson = JSON.stringify(cred);
      assert.ok(!credJson.includes(EXPIRED_TOKEN), 'access token must not be echoed');
      assert.ok(!credJson.includes(REFRESH_TOKEN), 'refresh token must not be echoed');
      pass('credentials.create(mcp_oauth + refresh) -> secret-free, refresh config echoed');

      // --- (a) session 1, turn 1: the expired token is refreshed mid-connect ---
      const session1 = await client.beta.sessions.create({
        agent: mcpAgent(fixtureA.url),
        environment_id: 'env_default',
        vault_ids: [vault.id],
        betas: BETAS,
      });
      let observed = await sendMessage(
        client,
        session1.id,
        'add 2 3',
        ({ delta }) => agentMessages(delta).includes(labeledMcpResult(5)),
        'refresh turn 1 commits result 5 after its exact receipt',
      );
      assertAddTurn(observed.delta, 5);
      pass('turn 1: add 2 3 -> result 5 despite the expired initial token');

      // Exactly one grant, carrying the documented form-encoded wire.
      assert.equal(fixtureA.grants.length, 1, `one challenge, one grant — got ${fixtureA.grants.length}`);
      const grant = fixtureA.grants[0];
      assert.ok(
        grant.contentType.includes('application/x-www-form-urlencoded'),
        `the grant is form-encoded — got ${grant.contentType}`,
      );
      const form = new URLSearchParams(grant.body);
      assert.equal(form.get('grant_type'), 'refresh_token', grant.body);
      assert.equal(form.get('refresh_token'), REFRESH_TOKEN, grant.body);
      assert.equal(form.get('client_id'), CLIENT_ID, grant.body);
      assert.equal(form.get('scope'), 'tools', grant.body);
      pass('exactly one grant: grant_type=refresh_token&refresh_token=...&client_id=...&scope=tools');

      // The expired bearer was presented exactly once (the challenged
      // handshake); the actual tools/call carried the freshly issued token.
      assert.equal(
        fixtureA.tokenRequests[EXPIRED_TOKEN], 1,
        `the expired bearer is never sent again after the refresh — counts ${JSON.stringify(fixtureA.tokenRequests)}`,
      );
      let toolCalls = fixtureA.calls.filter((c) => c.method === 'tools/call');
      assert.equal(toolCalls.length, 1);
      assert.equal(toolCalls[0].authorization, `Bearer ${NEW_TOKEN}`, 'tools/call carried Bearer new-token');
      pass('expired bearer seen exactly once; tools/call carried `Bearer new-token`');

      // --- (b) turn 2 on the SAME session: zero additional grants ---
      observed = await sendMessage(
        client,
        session1.id,
        'add 40 2',
        ({ delta }) => agentMessages(delta).includes(labeledMcpResult(42)),
        'refresh turn 2 commits result 42 after its exact receipt',
      );
      assertAddTurn(observed.delta, 42);
      assert.equal(fixtureA.grants.length, 1, 'no new grant for the second turn');
      pass('turn 2 (same session): add 40 2 -> result 42 with ZERO additional grants');

      // --- (b) a SECOND session on the same vault/credential: the RESEALED
      // token materializes and connects with zero additional grants ---
      const session2 = await client.beta.sessions.create({
        agent: mcpAgent(fixtureA.url),
        environment_id: 'env_default',
        vault_ids: [vault.id],
        betas: BETAS,
      });
      observed = await sendMessage(
        client,
        session2.id,
        'add 1 2',
        ({ delta }) => agentMessages(delta).includes(labeledMcpResult(3)),
        'resealed-token Session commits result 3 after its exact receipt',
      );
      assertAddTurn(observed.delta, 3);
      assert.equal(fixtureA.grants.length, 1, 'the resealed token connects the second session with no new grant');
      assert.equal(
        fixtureA.tokenRequests[EXPIRED_TOKEN], 1,
        'the second session never presented the expired token',
      );
      toolCalls = fixtureA.calls.filter((c) => c.method === 'tools/call');
      assert.equal(toolCalls.length, 3, `three tools/call in total, got ${toolCalls.length}`);
      for (const c of toolCalls) assert.equal(c.authorization, `Bearer ${NEW_TOKEN}`);
      pass('second session: add 1 2 -> result 3 from the RESEALED token, still one grant total');

      // --- (c) mcpOAuthValidate live-probes the resealed credential valid ---
      const validation = await client.beta.vaults.credentials.mcpOAuthValidate(cred.id, {
        vault_id: vault.id,
        betas: BETAS,
      });
      assert.equal(validation.type, 'vault_credential_validation');
      assert.equal(validation.status, 'valid');
      assert.equal(validation.has_refresh_token, true);
      // BetaManagedAgentsMCPProbe is the FAILING step; a completed probe has
      // none, and an accepted token needs no refresh exchange.
      assert.equal(validation.mcp_probe, null);
      assert.equal(validation.refresh, null);
      const validationJson = JSON.stringify(validation);
      assert.ok(!validationJson.includes(NEW_TOKEN), 'the probe detail never carries the token');
      assert.ok(!validationJson.includes(REFRESH_TOKEN), 'nor the refresh token');
      assertRealInstant(validation.validated_at, 'validation.validated_at', startedAt);
      assert.ok(
        Date.parse(validation.validated_at) >= Date.parse(cred.created_at),
        'the validation ran after the credential was created',
      );
      pass('mcpOAuthValidate -> valid, has_refresh_token=true, mcp_probe null, refresh null');

      // Reads after sessions, refresh and validation keep the durable creation
      // instants: created_at is stored once, never re-sampled per read.
      const vaultAgain = await client.beta.vaults.retrieve(vault.id, { betas: BETAS });
      assert.equal(vaultAgain.created_at, vault.created_at, 'vault.created_at is stable across reads');
      assert.equal(vaultAgain.updated_at, vault.updated_at, 'an unmutated vault keeps updated_at');
      const credAgain = await client.beta.vaults.credentials.retrieve(cred.id, {
        vault_id: vault.id,
        betas: BETAS,
      });
      assert.equal(credAgain.created_at, cred.created_at, 'credential.created_at is stable across reads');
      const listed = await client.beta.vaults.credentials.list(vault.id, { betas: BETAS });
      const listedCred = listed.data.find((c) => c.id === cred.id);
      assert.equal(listedCred?.created_at, cred.created_at, 'list reports the same creation instant');
      pass('vault/credential created_at are real instants, stable across retrieve and list');

      // --- (d) invalid arm: wrong token, NO refresh, second fixture instance ---
      const vault2 = await client.beta.vaults.create({ display_name: 'MCP invalid vault', betas: BETAS });
      const badCred = await client.beta.vaults.credentials.create(vault2.id, {
        type: 'mcp_oauth',
        mcp_server_url: fixtureB.url,
        access_token: WRONG_TOKEN,
        betas: BETAS,
      });
      const badValidation = await client.beta.vaults.credentials.mcpOAuthValidate(badCred.id, {
        vault_id: vault2.id,
        betas: BETAS,
      });
      assert.equal(badValidation.status, 'invalid');
      assert.equal(badValidation.has_refresh_token, false);
      assert.deepEqual(badValidation.mcp_probe, {
        method: 'initialize',
        http_response: { body: '', body_truncated: false, content_type: '', status_code: 401 },
      });
      assert.deepEqual(badValidation.refresh, { http_response: null, status: 'no_refresh_token' });
      pass('mcpOAuthValidate (wrong token, no refresh) -> invalid, mcp_probe initialize/401, refresh no_refresh_token');

      // Cause/effect graph for registered-Worker exact-generation staging:
      // C1 accepted token -> activate; !C1 + C2 exact refresh succeeds ->
      // reseal and activate; !C1 + !C2 -> create remains accepted, its first
      // Run fails terminally before any MCP tool executes. C3 is whether the
      // accepted Run is claimed before or after Session failure. Creation does not
      // perform physical realization on the shipped Worker topology.
      // | Rule | C1 accepted | C2 refresh | C3 claimed first | result |
      // | O1 | yes | - | either | activate |
      // | O2 | no | succeeds | either | refresh + activate |
      // | O3 | no | absent | either | one auth cause; optional distinct Run refusal; no tool effect |
      const wrongProbesBeforeRun = fixtureB.tokenRequests[WRONG_TOKEN] ?? 0;
      const rejectedSession = await client.beta.sessions.create({
        agent: mcpAgent(fixtureB.url),
        environment_id: 'env_default',
        vault_ids: [vault2.id],
        betas: BETAS,
      });
      const rejectedTurn = await sendMessage(
        client, rejectedSession.id, 'add 1 2',
        ({ delta }) => delta.some((event) => event.type === 'session.status_terminated'),
        'O3 first Worker Run commits the terminal MCP authentication failure',
      );
      const failures = rejectedTurn.delta.filter((event) => event.type === 'session.error');
      const original = failures.filter((event) => event.error?.type === 'mcp_authentication_failed_error');
      assert.equal(original.length, 1, `O3 exactly one original auth failure: ${JSON.stringify(failures)}`);
      const secondary = failures.filter((event) => event.error?.type !== 'mcp_authentication_failed_error');
      assert.ok(secondary.length <= 1 && secondary.every((event) =>
        event.error?.type === 'unknown_error'
          && event.error?.retry_status?.type === 'exhausted'
          && event.error?.message?.includes('Session realization is terminal')),
      `O3 only a distinct terminal Run refusal may follow: ${JSON.stringify(failures)}`);
      const failure = original[0].error;
      assert.equal(failure.type, 'mcp_authentication_failed_error');
      assert.equal(failure.retry_status?.type, 'terminal');
      assert.equal(failure.mcp_server_name, 'calc');
      assert.ok(failure.message.includes('mcp server `calc`'), failure.message);
      assert.ok(failure.message.includes('auth challenge: HTTP 401'), failure.message);
      assert.ok(!JSON.stringify(failure).includes(WRONG_TOKEN), 'O3 never echoes the bearer');
      assert.ok(rejectedTurn.delta.every((event) => event.type !== 'agent.mcp_tool_result'), 'O3 no tool effect');
      const terminated = await client.beta.sessions.retrieve(rejectedSession.id, { betas: BETAS });
      assert.equal(terminated.status, 'terminated');
      assert.ok(fixtureB.tokenRequests[WRONG_TOKEN] > wrongProbesBeforeRun, 'O3 the first Worker Run probed the exact failed pin');
      assert.equal(fixtureB.grants.length, 0, 'no refresh config -> no grant was ever attempted');
      assert.ok(fixtureB.tokenRequests[WRONG_TOKEN] > 0, 'the exact pinned token reached only its target');
      pass('O3: wrong token without refresh rejects realization before Session activation');

      // --- (e) confidential client: client_secret_basic refresh ---
      const vault3 = await client.beta.vaults.create({ display_name: 'MCP confidential vault', betas: BETAS });
      const confCred = await client.beta.vaults.credentials.create(vault3.id, {
        type: 'mcp_oauth',
        mcp_server_url: fixtureC.url,
        access_token: CONF_EXPIRED_TOKEN,
        refresh: {
          client_id: CONF_CLIENT_ID,
          refresh_token: CONF_REFRESH_TOKEN,
          token_endpoint: fixtureC.tokenUrl,
          token_endpoint_auth: { type: 'client_secret_basic', client_secret: CONF_CLIENT_SECRET },
        },
        betas: BETAS,
      });
      assert.deepEqual(
        confCred.auth.refresh.token_endpoint_auth,
        { type: 'client_secret_basic' },
        'the auth projection is tag-only',
      );
      assert.ok(
        !JSON.stringify(confCred).includes(CONF_CLIENT_SECRET),
        'the client_secret must not be echoed on create',
      );
      pass('credentials.create(mcp_oauth + client_secret_basic refresh) -> secret-free, tag-only auth');

      // The expired token still converses: the grant authenticated with the
      // Basic header and the fresh token carried the tool call.
      const session4 = await client.beta.sessions.create({
        agent: mcpAgent(fixtureC.url),
        environment_id: 'env_default',
        vault_ids: [vault3.id],
        betas: BETAS,
      });
      observed = await sendMessage(
        client,
        session4.id,
        'add 19 23',
        ({ delta }) => agentMessages(delta).includes(labeledMcpResult(42)),
        'confidential refresh commits result 42 after its exact receipt',
      );
      assertAddTurn(observed.delta, 42);
      pass('confidential arm: add 19 23 -> result 42 despite the expired initial token');

      // Exactly one grant, carrying the EXACT §2.3.1 Basic wire — and the
      // client_id/client_secret stay OUT of the form body.
      assert.equal(fixtureC.grants.length, 1, `one challenge, one grant — got ${fixtureC.grants.length}`);
      const confGrant = fixtureC.grants[0];
      assert.equal(confGrant.authorization, CONF_BASIC_HEADER, confGrant.body);
      const confForm = new URLSearchParams(confGrant.body);
      assert.equal(confForm.get('grant_type'), 'refresh_token', confGrant.body);
      assert.equal(confForm.get('refresh_token'), CONF_REFRESH_TOKEN, confGrant.body);
      assert.ok(!confForm.has('client_id'), `client_id must stay out of the form: ${confGrant.body}`);
      assert.ok(!confForm.has('client_secret'), `client_secret must stay out of the form: ${confGrant.body}`);
      const confToolCalls = fixtureC.calls.filter((c) => c.method === 'tools/call');
      assert.equal(confToolCalls.length, 1);
      assert.equal(confToolCalls[0].authorization, `Bearer ${CONF_NEW_TOKEN}`);
      pass(`exactly one grant carrying \`Authorization: ${CONF_BASIC_HEADER}\`, no client_id/client_secret in the form`);

      // The client_secret never appears in ANY HTTP response body from the
      // server: raw fetches of credential retrieve + validate, no SDK shaping.
      // Admission rule V1: managed beta present -> reach the credential route;
      // V2: beta absent -> 400 before retrieval. These secret-nonleak assertions
      // exercise V1 explicitly so an admission failure cannot masquerade as an
      // empty, therefore apparently secret-free, success body.
      const rawHeaders = { 'anthropic-beta': BETAS.join(',') };
      const rawRetrieve = await fetch(
        `${baseUrl}/v1/vaults/${vault3.id}/credentials/${confCred.id}`,
        { headers: rawHeaders },
      );
      assert.equal(rawRetrieve.status, 200);
      const rawRetrieveBody = await rawRetrieve.text();
      assert.ok(!rawRetrieveBody.includes(CONF_CLIENT_SECRET), rawRetrieveBody);
      assert.ok(!rawRetrieveBody.includes(CONF_REFRESH_TOKEN), rawRetrieveBody);
      const rawValidate = await fetch(
        `${baseUrl}/v1/vaults/${vault3.id}/credentials/${confCred.id}/mcp_oauth_validate`,
        { method: 'POST', headers: rawHeaders },
      );
      assert.equal(rawValidate.status, 200);
      const rawValidateBody = await rawValidate.text();
      assert.ok(!rawValidateBody.includes(CONF_CLIENT_SECRET), rawValidateBody);
      assert.ok(!rawValidateBody.includes(CONF_NEW_TOKEN), rawValidateBody);
      assert.equal(JSON.parse(rawValidateBody).status, 'valid', 'the resealed token live-probes valid');
      pass('client_secret absent from raw credential retrieve + validate bodies; validate -> valid');

      // --- (f) confidential client: client_secret_post refresh ---
      // | token_endpoint_auth | Authorization | form client_id/secret | result |
      // | none                | absent        | id only               | refresh |
      // | client_secret_basic | Basic         | absent                | refresh |
      // | client_secret_post  | absent        | both                  | refresh |
      const vault4 = await client.beta.vaults.create({ display_name: 'MCP post-auth vault', betas: BETAS });
      const postCred = await client.beta.vaults.credentials.create(vault4.id, {
        type: 'mcp_oauth',
        mcp_server_url: fixtureD.url,
        access_token: POST_EXPIRED_TOKEN,
        refresh: {
          client_id: POST_CLIENT_ID,
          refresh_token: POST_REFRESH_TOKEN,
          token_endpoint: fixtureD.tokenUrl,
          token_endpoint_auth: { type: 'client_secret_post', client_secret: POST_CLIENT_SECRET },
        },
        betas: BETAS,
      });
      assert.deepEqual(postCred.auth.refresh.token_endpoint_auth, { type: 'client_secret_post' });
      assert.ok(!JSON.stringify(postCred).includes(POST_CLIENT_SECRET), 'post client secret is write-only');
      const postSession = await client.beta.sessions.create({
        agent: mcpAgent(fixtureD.url),
        environment_id: 'env_default',
        vault_ids: [vault4.id],
        betas: BETAS,
      });
      observed = await sendMessage(
        client,
        postSession.id,
        'add 20 22',
        ({ delta }) => agentMessages(delta).includes(labeledMcpResult(42)),
        'client_secret_post refresh commits result 42 after its exact receipt',
      );
      assertAddTurn(observed.delta, 42);
      assert.equal(fixtureD.grants.length, 1, 'post authentication performs one exact refresh');
      const postGrant = fixtureD.grants[0];
      assert.equal(postGrant.authorization, null, 'client_secret_post emits no Authorization header');
      const postForm = new URLSearchParams(postGrant.body);
      assert.equal(postForm.get('client_id'), POST_CLIENT_ID);
      assert.equal(postForm.get('client_secret'), POST_CLIENT_SECRET);
      assert.equal(postForm.get('refresh_token'), POST_REFRESH_TOKEN);
      assert.equal(
        fixtureD.calls.find((call) => call.method === 'tools/call')?.authorization,
        `Bearer ${POST_NEW_TOKEN}`,
      );
      pass('client_secret_post refreshes through its exact form transform and remains secret-free on read-back');

      // --- (g) validate attempts the refresh exchange after a refused probe ---
      // | Rule | token endpoint     | status  | refresh               | mcp_probe       |
      // | G1   | issues a token     | valid   | succeeded + 200 body  | null (re-probe) |
      // | G2   | refuses the grant  | invalid | failed + 400 body     | initialize/401  |
      const vault5 = await client.beta.vaults.create({ display_name: 'MCP validate-refresh vault', betas: BETAS });
      const grantsBefore = fixtureA.grants.length;
      const g1Cred = await client.beta.vaults.credentials.create(vault5.id, {
        type: 'mcp_oauth',
        mcp_server_url: fixtureA.url,
        access_token: EXPIRED_TOKEN,
        refresh: { client_id: CLIENT_ID, refresh_token: REFRESH_TOKEN, token_endpoint: fixtureA.tokenUrl },
        betas: BETAS,
      });
      const g1 = await client.beta.vaults.credentials.mcpOAuthValidate(g1Cred.id, {
        vault_id: vault5.id,
        betas: BETAS,
      });
      assert.equal(g1.status, 'valid', JSON.stringify(g1));
      assert.equal(g1.mcp_probe, null, JSON.stringify(g1));
      assert.equal(g1.refresh.status, 'succeeded', JSON.stringify(g1));
      assert.equal(g1.refresh.http_response.status_code, 200);
      assert.equal(g1.refresh.http_response.content_type, 'application/json');
      assert.equal(g1.refresh.http_response.body_truncated, false);
      assert.deepEqual(
        JSON.parse(g1.refresh.http_response.body),
        { access_token: '[REDACTED]', token_type: 'Bearer' },
        'the token endpoint body is reported with the issued token scrubbed',
      );
      assert.equal(fixtureA.grants.length, grantsBefore + 1, 'validate performed exactly one exchange');
      for (const secret of [EXPIRED_TOKEN, REFRESH_TOKEN, NEW_TOKEN]) {
        assert.ok(!JSON.stringify(g1).includes(secret), `validate never echoes ${secret}`);
      }
      const g2Cred = await client.beta.vaults.credentials.create(vault5.id, {
        type: 'mcp_oauth',
        mcp_server_url: fixtureB.url,
        access_token: WRONG_TOKEN,
        refresh: { client_id: CLIENT_ID, refresh_token: REFRESH_TOKEN, token_endpoint: fixtureB.tokenUrl },
        betas: BETAS,
      });
      const g2 = await client.beta.vaults.credentials.mcpOAuthValidate(g2Cred.id, {
        vault_id: vault5.id,
        betas: BETAS,
      });
      assert.equal(g2.status, 'invalid', JSON.stringify(g2));
      assert.deepEqual(g2.mcp_probe, {
        method: 'initialize',
        http_response: { body: '', body_truncated: false, content_type: '', status_code: 401 },
      });
      assert.deepEqual(g2.refresh, {
        http_response: {
          body: '{"error":"invalid_grant"}',
          body_truncated: false,
          content_type: 'application/json',
          status_code: 400,
        },
        status: 'failed',
      });
      pass('mcpOAuthValidate exchanges after a refused probe: succeeded -> re-probed valid; refused grant -> failed with the endpoint response');
    }, {}, { placement: 'worker' });

    console.log('E2E PASS: mcp_oauth refresh exchange (public + confidential client), reseal persistence, and live validate round-trip through the official @anthropic-ai/sdk.');
    process.exitCode = 0;
  } catch (err) {
    console.error('E2E FAIL:', err);
    process.exitCode = 1;
  } finally {
    await fixtureA.close();
    await fixtureB.close();
    await fixtureC.close();
    await fixtureD.close();
  }
}

main();
