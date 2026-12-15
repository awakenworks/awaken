// Workspace narrowing of the content-capture ceiling (ADR-0050 D3, amended
// 2026-10-09): the deployment configuration holds the binding ceiling in a
// self-hosted deployment and a Workspace may only tighten it. This drives the
// real binary: the authored narrowing changes what a real attributed Session
// turn persists, and a wider narrowing is rejected.
//
// Cause graph / decision table:
//   C1 typed deployment ceiling=full; C2 telemetry consent granted for the
//   subject; C3 the Workspace narrowing authored through /v1/config/telemetry.
//
// | Rule | C1 | C2 | C3 (narrowing) | Effect |
// |---|---|---|---|---|
// | N1 | full | Y | unset | an attributed turn persists subject-owned content |
// | N2 | full | Y | structured | the next attributed turn persists no content |
// | N3 | full | Y | (stale revision) | 409, the stored narrowing is unchanged |
// | N4 | full | Y | cleared | content capture resumes on the next turn |
// | N5 | full | Y | unset / structured / cleared | both read entry points --
//   `GET /v1/user_profiles/:id/capture-decision` and
//   `GET /v1/awaken/sessions/:id/content-capture` attributed to the subject --
//   report the same decision as the Run (`ceiling` and `effective` follow the
//   narrowing); an unattributed Session read reports `consent: null`, and the
//   Managed Session object itself gains no field |
//
// A narrowing above the deployment ceiling cannot be authored: with the
// ceiling at full there is no wider level, so N3 covers the CAS edge and the
// Rust route table covers the wider-than-ceiling 400.
//
// Run: (from e2e/)  node management_workspace_capture_narrowing_e2e.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import Anthropic from '@anthropic-ai/sdk';
import {
  USER_PROFILES_BETA,
  deploymentEnv,
  withRealServer,
  waitForSessionEventReceipt,
  pass,
} from './harness.mjs';
import { sqliteRows } from './sqlite.mjs';
import { readSpans } from './trace_validate.mjs';

const BETAS = ['managed-agents-2026-04-01'];
const SUBJECT = 'dsub_ws_narrowing';
const PROFILE_HEADERS = { 'anthropic-beta': USER_PROFILES_BETA };

async function putTelemetry(base, body) {
  const res = await fetch(`${base}/v1/config/telemetry`, {
    method: 'PUT',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });
  return { status: res.status, body: await res.json() };
}

// N5: the decision both read entry points report for SUBJECT in the request
// Workspace. They share the Run boundary's kernel and sources, so they agree.
async function readDecisions(base, sessionId) {
  const profile = await fetch(`${base}/v1/user_profiles/${SUBJECT}/capture-decision`, {
    headers: PROFILE_HEADERS,
  });
  assert.equal(profile.status, 200, `capture-decision status ${profile.status}`);
  const projection = `${base}/v1/awaken/sessions/${sessionId}/content-capture`;
  const attributed = await fetch(projection, {
    headers: { 'anthropic-user-profile-id': SUBJECT },
  });
  assert.equal(attributed.status, 200, `content-capture status ${attributed.status}`);
  const unattributed = await fetch(projection);
  assert.equal(unattributed.status, 200, `content-capture status ${unattributed.status}`);
  const session = await fetch(`${base}/v1/sessions/${sessionId}`, {
    headers: { 'anthropic-beta': BETAS[0] },
  });
  assert.equal(session.status, 200, `session status ${session.status}`);
  assert.equal((await session.json()).content_capture, undefined, 'N5 the Session wire is unchanged');
  const fromProfile = await profile.json();
  const fromSession = await attributed.json();
  const open = await unattributed.json();
  assert.deepEqual(fromSession, fromProfile, 'N5 both read entry points agree');
  assert.equal(open.consent, null, 'N5 an unattributed read has no consent');
  assert.equal(open.ceiling, fromProfile.ceiling, 'N5 one ceiling per Workspace');
  return fromProfile;
}

async function fileSinkCeiling() {
  // D7 cause/effect table: F1 the actual process selects the file sink;
  // F2 deployment asks Full and the attributed subject grants Full; F3 a
  // synthetic turn reaches its exact committed reply. F1+F2 must report the
  // same Structured upper ceiling through Control and Session before F3.
  // With F3, the Run must emit structural spans but no captured content.
  // The first decision assertion precedes every turn: the old wiring's red
  // result therefore records no Full prompt/output. No real provider is used.
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-file-capture-'));
  const traceFile = path.join(directory, 'structured.jsonl');
  const env = deploymentEnv(directory, {
    identityMode: 'no-login',
    fields: { content_capture: 'full', content_redaction: 'regex' },
  });
  try {
    await withRealServer('echo', Number(process.env.E2E_PORT), async (base) => {
      const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: base });
      const consent = await fetch(`${base}/v1/user_profiles/${SUBJECT}/consent`, {
        method: 'POST',
        headers: { ...PROFILE_HEADERS, 'content-type': 'application/json' },
        body: JSON.stringify({ purpose: 'telemetry_content', version: 'v1' }),
      });
      assert.equal(consent.status, 200, 'F2 synthetic subject consent');
      const session = await client.beta.sessions.create({
        agent: 'assistant', environment_id: 'env_default', betas: BETAS,
      });
      const decision = await readDecisions(base, session.id);
      assert.deepEqual(decision, {
        requested: 'full', ceiling: 'structured', consent: 'full',
        effective: 'structured', reason: 'clamped_by_ceiling',
      }, 'D7 actual file selection bounds both read projections before any turn');
      const receipt = await client.beta.sessions.events.send(session.id, {
        betas: BETAS,
        events: [{ type: 'user.message', content: [{ type: 'text', text: 'synthetic file ceiling probe' }] }],
      }, { headers: { 'anthropic-user-profile-id': SUBJECT } });
      await waitForSessionEventReceipt(client, session.id, receipt.data[0]?.id, BETAS,
        ({ delta }) => delta.some((event) => event.type === 'agent.message')
          && delta.some((event) => event.type === 'session.status_idle'),
        'F3 synthetic file-ceiling turn commits its reply');
      assert.equal(sqliteRows(path.join(directory, 'state', 'captured_content.db'),
        'SELECT content FROM coordinator_data_capture_captured WHERE subject = ?', SUBJECT).length,
      0, 'D7 Run has the same Structured ceiling as both reads');
    }, { mode: 'management', extraEnv: { ...env, AWAKEN_TRACE_FILE: traceFile } });
    const spans = readSpans(traceFile);
    assert.ok(spans.some((span) => span.attributes?.['gen_ai.operation.name'] === 'chat'),
      'F3 the actual model invocation produced a structural span');
    for (const span of spans) {
      assert.equal(span.attributes?.['gen_ai.input.messages'], undefined, 'D7 no file prompt content');
      assert.equal(span.attributes?.['gen_ai.output.messages'], undefined, 'D7 no file output content');
    }
    pass('D7 actual file sink gives Control, Session and Run one Structured ceiling');
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
}

async function main() {
  await fileSinkCeiling();
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'awaken-ws-capture-'));
  const env = deploymentEnv(directory, {
    identityMode: 'no-login',
    fields: { content_capture: 'full' },
  });
  const captured = () =>
    sqliteRows(
      path.join(directory, 'state', 'captured_content.db'),
      'SELECT content FROM coordinator_data_capture_captured WHERE subject = ?',
      SUBJECT,
    ).length;
  try {
    await withRealServer(
      'echo',
      Number(process.env.E2E_PORT),
      async (base) => {
        const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: base });
        const consent = await fetch(`${base}/v1/user_profiles/${SUBJECT}/consent`, {
          method: 'POST',
          headers: { ...PROFILE_HEADERS, 'content-type': 'application/json' },
          body: JSON.stringify({ purpose: 'telemetry_content', version: 'v1' }),
        });
        assert.equal(consent.status, 200, `consent status ${consent.status}`);

        const initial = await (await fetch(`${base}/v1/config/telemetry`)).json();
        assert.equal(initial.revision, 0, JSON.stringify(initial));
        assert.equal(initial.ceiling, 'full');
        assert.equal(initial.effective, 'full');

        const session = await client.beta.sessions.create({
          agent: 'assistant',
          environment_id: 'env_default',
          betas: BETAS,
        });
        const turn = async (text) => {
          const receipt = await client.beta.sessions.events.send(
            session.id,
            { betas: BETAS, events: [{ type: 'user.message', content: [{ type: 'text', text }] }] },
            { headers: { 'anthropic-user-profile-id': SUBJECT } },
          );
          await waitForSessionEventReceipt(
            client,
            session.id,
            receipt.data[0]?.id,
            BETAS,
            ({ delta }) => delta.some((event) => event.type === 'agent.message'),
            `turn "${text}" reaches its committed reply`,
          );
        };

        const opened = await readDecisions(base, session.id);
        assert.deepEqual(opened, {
          requested: 'full', ceiling: 'full', consent: 'full', effective: 'full', reason: 'ok',
        });

        await turn('captured under the deployment ceiling');
        const afterOpen = captured();
        assert.ok(afterOpen > 0, 'N1 an attributed turn persists subject-owned content');
        pass('N1 unset Workspace narrowing inherits the full deployment ceiling');

        const narrowed = await putTelemetry(base, {
          expected_revision: 0,
          content_capture: 'structured',
        });
        assert.equal(narrowed.status, 200, JSON.stringify(narrowed.body));
        assert.equal(narrowed.body.effective, 'structured');
        const narrowedRead = await readDecisions(base, session.id);
        assert.deepEqual(narrowedRead, {
          requested: 'full',
          ceiling: 'structured',
          consent: 'full',
          effective: 'structured',
          reason: 'clamped_by_ceiling',
        });
        await turn('not captured under the Workspace narrowing');
        assert.equal(captured(), afterOpen, 'N2 the narrowed Workspace persists no content');
        pass('N2 Workspace narrowing to structured stops content capture on the next Run');

        const stale = await putTelemetry(base, { expected_revision: 0 });
        assert.equal(stale.status, 409, JSON.stringify(stale.body));
        const current = await (await fetch(`${base}/v1/config/telemetry`)).json();
        assert.equal(current.content_capture, 'structured', 'N3 stale write changed nothing');
        pass('N3 a stale narrowing write is a conflict');

        const cleared = await putTelemetry(base, { expected_revision: 1 });
        assert.equal(cleared.status, 200, JSON.stringify(cleared.body));
        assert.equal(cleared.body.effective, 'full');
        await turn('captured again after clearing the narrowing');
        assert.ok(captured() > afterOpen, 'N4 capture resumes once the narrowing is cleared');
        pass('N4 clearing the narrowing restores the deployment ceiling');
        const clearedRead = await readDecisions(base, session.id);
        assert.equal(clearedRead.effective, 'full', 'N5 cleared narrowing reads full');
        assert.equal(clearedRead.reason, 'ok');
        pass('N5 the capture-decision and Session reads report the decision the Run makes');
      },
      { mode: 'management', extraEnv: env },
    );
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
