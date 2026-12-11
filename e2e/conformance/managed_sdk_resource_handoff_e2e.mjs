// Representative CRUD and cross-version ownership transfer for every shared
// non-Session Managed resource family. Focused E2Es own the full state machines;
// this suite owns old-create/current-operate and current-create/old-operate.
//
// Cause/effect graph: creator SDK -> canonical resource row -> operator SDK ->
// update/list/subresource/terminal mutation. Effect: one wire schema and one
// aggregate survive the client change without a compatibility copy.
// Decision table: every pair of distinct supported creator/operator anchors;
// each resource must cross the handoff and terminate through the opposite
// generated client. Same-version lifecycles are owned by the canonical hosted
// runner, so they are deliberately not duplicated here.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import {
  loadConformanceClients,
  qualifiedClient,
} from '../../packages/managed-sdk-oracle/src/conformance/clients.mjs';
import { extractOperationsFromPackageRoot } from '../../packages/managed-sdk-oracle/src/extract-operations.mjs';
import {
  FAKE_KEY, pass, withScenarioServer, provisionProviderTestModel,
  publishManagementAgent, publishedProviderModel,
} from '../harness.mjs';
import { officialBetaResourceProjection } from './official_sdk_resource_projection.mjs';

const QUALIFIED_CLIENTS = await loadConformanceClients();
const SCOPE = JSON.parse(readFileSync(
  resolve(import.meta.dirname, '../../packages/managed-sdk-oracle/config/scope.json'),
  'utf8',
));
// Projection graph: a candidate may retain the Beta namespace while adopting
// GA Files/Skills request and DTO shapes. The exact generated operation
// inventory selects that projection for each client. Cross-version handoff
// therefore compares aggregate identity, not incompatible projection-local
// fields or a hard-coded SDK version threshold.
const CLIENTS = QUALIFIED_CLIENTS.map(({ version, Client, toFile, root }) => {
  const operations = extractOperationsFromPackageRoot(root, SCOPE).operations;
  return {
    version,
    Client,
    toFile,
    skillProjection: officialBetaResourceProjection(operations, 'skills').projection,
  };
});
const QUALIFIED_VERSIONS = QUALIFIED_CLIENTS.map(({ version }) => version).join(', ');

async function drain(items) {
  const values = [];
  for await (const item of items) values.push(item);
  return values;
}

function skillMarkdown(name, revision) {
  return `---\nname: ${name}\ndescription: SDK handoff ${revision}\n---\n# ${name}\nRevision ${revision}.\n`;
}

async function exerciseResources(baseURL, creatorSpec, operatorSpec) {
  const {
    version: creatorVersion,
    Client: Creator,
    toFile: creatorToFile,
    skillProjection: creatorSkillProjection,
  } = creatorSpec;
  const {
    version: operatorVersion,
    Client: Operator,
    toFile: operatorToFile,
    skillProjection: operatorSkillProjection,
  } = operatorSpec;
  const creator = new Creator({ apiKey: 'e2e-dummy', baseURL });
  const operator = new Operator({ apiKey: 'e2e-dummy', baseURL });
  const suffix = `${creatorVersion.replaceAll('.', '')}-${operatorVersion.replaceAll('.', '')}`;

  const environment = await creator.beta.environments.create({
    name: `compat-env-${suffix}`,
    config: { type: 'self_hosted' },
  });
  assert.equal((await operator.beta.environments.retrieve(environment.id)).id, environment.id);
  const environmentUpdate = await operator.beta.environments.update(environment.id, {
    description: `updated-by-${operatorVersion}`,
  });
  assert.equal(environmentUpdate.description, `updated-by-${operatorVersion}`);

  const agent = await creator.beta.agents.create({
    name: `compat-agent-${suffix}`,
    model: 'claude-opus-4-8',
    system: 'cross-version fixture',
  });
  assert.equal((await operator.beta.agents.retrieve(agent.id)).id, agent.id);
  const agentUpdate = await operator.beta.agents.update(agent.id, {
    version: agent.version,
    system: `updated-by-${operatorVersion}`,
  });
  assert.equal(agentUpdate.version, agent.version + 1);
  assert.deepEqual(
    (await drain(creator.beta.agents.versions.list(agent.id))).map((item) => item.version),
    [1, 2],
  );

  const deployment = await creator.beta.deployments.create({
    agent: agent.id,
    environment_id: environment.id,
    name: `compat-deployment-${suffix}`,
    initial_events: [{
      type: 'user.message',
      content: [{ type: 'text', text: 'compatibility handoff' }],
    }],
  });
  assert.equal((await operator.beta.deployments.retrieve(deployment.id)).id, deployment.id);
  assert.equal((await operator.beta.deployments.update(deployment.id, {
    description: `updated-by-${operatorVersion}`,
  })).description, `updated-by-${operatorVersion}`);
  assert.equal((await creator.beta.deployments.pause(deployment.id)).status, 'paused');
  assert.equal((await operator.beta.deployments.unpause(deployment.id)).status, 'active');
  assert.ok((await operator.beta.deployments.archive(deployment.id)).archived_at);

  const vault = await creator.beta.vaults.create({
    display_name: `compat-vault-${suffix}`,
    metadata: { creator: creatorVersion },
  });
  assert.equal((await operator.beta.vaults.retrieve(vault.id)).id, vault.id);
  assert.equal((await operator.beta.vaults.update(vault.id, {
    display_name: `compat-vault-updated-${suffix}`,
  })).display_name, `compat-vault-updated-${suffix}`);
  const credential = await creator.beta.vaults.credentials.create(vault.id, {
    type: 'environment_variable',
    secret_name: `SDK_COMPAT_${suffix.replace('-', '_')}`,
    secret_value: 'sdk-compat-placeholder', // awaken-allow(secret):
    networking: { type: 'unrestricted' },
  });
  assert.equal((await operator.beta.vaults.credentials.retrieve(credential.id, {
    vault_id: vault.id,
  })).id, credential.id);
  assert.equal((await operator.beta.vaults.credentials.delete(credential.id, {
    vault_id: vault.id,
  })).type, 'vault_credential_deleted');
  assert.ok((await creator.beta.vaults.archive(vault.id)).archived_at);
  assert.equal((await operator.beta.vaults.delete(vault.id)).type, 'vault_deleted');

  const profile = await creator.beta.userProfiles.create({
    external_id: `compat-${suffix}`,
    name: `Profile ${suffix}`,
    relationship: 'external',
  });
  assert.equal((await operator.beta.userProfiles.retrieve(profile.id)).id, profile.id);
  assert.equal((await operator.beta.userProfiles.update(profile.id, {
    name: `Updated ${suffix}`,
  })).name, `Updated ${suffix}`);
  assert.ok((await drain(creator.beta.userProfiles.list())).some((item) => item.id === profile.id));
  assert.equal((await operator.beta.userProfiles.createEnrollmentURL(profile.id)).type, 'enrollment_url');

  const skillName = `compat-${suffix}`;
  const skill = await creator.beta.skills.create({
    ...(creatorSkillProjection === 'beta'
      ? { display_title: `Compat ${suffix}` }
      : { display_name: `Compat ${suffix}` }),
    files: [await creatorToFile(Buffer.from(skillMarkdown(skillName, 'one')), 'SKILL.md')],
  });
  assert.equal((await operator.beta.skills.retrieve(skill.id)).id, skill.id);
  const secondVersion = await operator.beta.skills.versions.create(skill.id, {
    files: [await operatorToFile(Buffer.from(skillMarkdown(skillName, 'two')), 'SKILL.md')],
  });
  const operatorReference = operatorSkillProjection === 'beta'
    ? secondVersion.version
    : secondVersion.id;
  assert.equal(typeof operatorReference, 'string', 'operator decodes its Version identity');
  assert.equal(
    (await operator.beta.skills.versions.retrieve(operatorReference, { skill_id: skill.id })).skill_id,
    skill.id,
  );
  const creatorVersions = await drain(creator.beta.skills.versions.list(skill.id));
  assert.equal(creatorVersions.length, 2, 'creator observes both immutable Versions');
  const firstReference = creatorSkillProjection === 'beta'
    ? skill.latest_version
    : skill.latest_version_id;
  const creatorReferences = creatorVersions.map((item) => (
    creatorSkillProjection === 'beta' ? item.version : item.id
  ));
  const creatorSecondReference = creatorReferences.find((reference) => reference !== firstReference);
  assert.equal(typeof creatorSecondReference, 'string', 'creator projects the operator-created Version');
  assert.equal(
    (await creator.beta.skills.versions.retrieve(creatorSecondReference, { skill_id: skill.id })).skill_id,
    skill.id,
  );
  assert.equal((await operator.beta.skills.delete(skill.id)).type, 'skill_deleted');

  const file = await creator.beta.files.upload({
    file: await creatorToFile(Buffer.from(`file-${suffix}`), `compat-${suffix}.txt`),
  });
  assert.equal((await operator.beta.files.retrieveMetadata(file.id)).id, file.id);
  assert.equal((await operator.beta.files.delete(file.id)).type, 'file_deleted');

  assert.ok((await creator.beta.agents.archive(agent.id)).archived_at);
  assert.ok((await operator.beta.environments.archive(environment.id)).archived_at);
  assert.equal((await creator.beta.environments.delete(environment.id)).type, 'environment_deleted');
  pass(`shared resource CRUD handoff ${creatorVersion} -> ${operatorVersion}`);
}

async function configureModelDirectory(baseURL, upstreamURL) {
  // W1 the edge owns the current Workspace; a body cannot invent "default".
  // W2 configuration/discovery/publication reuse the same real Control helper
  // as task qualification; this handoff suite owns only the Models assertion.
  const context = await fetch(`${baseURL}/v1/config/workspace-context`);
  assert.equal(context.status, 200, 'current Workspace context is available');
  const { workspace_id: workspace } = await context.json();
  assert.ok(typeof workspace === 'string' && workspace.length > 0);
  const providerID = `sdk-compat-${process.pid}`;
  const selected = await provisionProviderTestModel(baseURL, workspace, {
    id:providerID, provider_id:providerID, model_id:'fake-haiku',
    dialect:'anthropic_messages', base_url:`${upstreamURL}/v1/`,
    timeout_secs:30, secret:FAKE_KEY,
  }, 'sdk-compat-profile');
  await publishManagementAgent(baseURL, 'sdk-compat-model', {
    id:'sdk-compat-model', name:'SDK compatibility model',
    system:'Expose one model for the SDK differential.',
    model:selected.model, tools:[],
  });
  return selected;
}

await withScenarioServer(
  'management',
  'mcp',
  Number(process.env.E2E_PORT),
  async (baseURL) => {
    for (const creator of CLIENTS) {
      for (const operator of CLIENTS) {
        if (creator !== operator) await exerciseResources(baseURL, creator, operator);
      }
    }
  },
);

await withScenarioServer(
  'management-providers',
  'mcp',
  Number(process.env.E2E_PORT),
  async (baseURL, upstream) => {
    const published = await configureModelDirectory(baseURL, upstream.url);
    const oldest = qualifiedClient(QUALIFIED_CLIENTS, 'oldest_supported');
    const changePoint = qualifiedClient(QUALIFIED_CLIENTS, 'protocol_change_point');
    const current = qualifiedClient(QUALIFIED_CLIENTS, 'current_oracle');
    const oldClient = new oldest.Client({ apiKey: 'e2e-dummy', baseURL });
    const currentClient = new changePoint.Client({ apiKey: 'e2e-dummy', baseURL });
    const latestClient = new current.Client({ apiKey: 'e2e-dummy', baseURL });
    const oldModels = await drain(oldClient.beta.models.list());
    const currentModels = await drain(currentClient.beta.models.list());
    const latestModels = await drain(latestClient.beta.models.list());
    // The same frozen endpoint gives one public id. All SDK versions must
    // preserve that id in list results and send it unchanged to retrieve.
    const { id: modelId } = publishedProviderModel(
      currentModels, published.offering.model_id, published.endpoint.id,
    );
    assert.deepEqual(
      oldModels.map((model) => [model.id, Object.keys(model).sort()]),
      currentModels.map((model) => [model.id, Object.keys(model).sort()]),
      'Models list DTOs are cross-version identical',
    );
    assert.equal((await oldClient.beta.models.retrieve(modelId)).id, modelId);
    assert.equal((await currentClient.beta.models.retrieve(modelId)).id, modelId);
    const latestMajor = Number(String(current.version).split('.')[0]);
    if (Number.isFinite(latestMajor) && latestMajor >= 1) {
      // SDK 1.18+ dropped `?beta=true` on `beta.models.*`, making its wire
      // request identical to GA `GET /v1/models` (which omits `allowed_fallback_models`).
      assert.deepEqual(
        latestModels,
        currentModels.map(({ allowed_fallback_models: _omitted, ...gaFields }) => gaFields),
        `${current.version} Beta Models shares the exact GA wire projection after ?beta=true removal`,
      );
    } else {
      assert.deepEqual(
        latestModels,
        currentModels,
        `${current.version} Beta Models retains the ${changePoint.version} DTO`,
      );
    }
    assert.equal((await latestClient.beta.models.retrieve(modelId)).id, modelId);
    // M1 catalog offering exists after the shared Provider Connection setup;
    // M2 each official anchor, including a selected candidate, calls GA Models.
    // E1 list/retrieve decode the same id; E2 GA omits the Beta-only fallback
    // field. Rule M1+M2=>E1+E2; the echo-only canary cannot assert M1.
    for (const { version, Client } of QUALIFIED_CLIENTS) {
      const gaClient = new Client({ apiKey: 'e2e-dummy', baseURL });
      const gaModels = await drain(gaClient.models.list());
      assert.deepEqual(gaModels.map((model) => model.id), currentModels.map((model) => model.id),
        `${version} GA Models list`);
      assert.ok(gaModels.every((model) => !Object.hasOwn(model, 'allowed_fallback_models')),
        `${version} GA Models shape`);
      assert.equal((await gaClient.models.retrieve(modelId)).id, modelId,
        `${version} GA Models retrieve`);
      // M3 one locally executable publication -> active, with unknown vendor
      // lifecycle dates/line/capabilities explicitly null; M4 inactive filters
      // -> empty on the same inventory; M5 active filter -> the same identity.
      // All anchors tolerate the additive response, and the candidate's actual
      // generated query serializer exercises the new lifecycle[] admission.
      for (const resource of [gaClient.models, gaClient.beta.models]) {
        const model = await resource.retrieve(modelId);
        assert.equal(model.lifecycle, 'active', `${version} M3 executable lifecycle`);
        for (const field of ['line', 'deprecated_at', 'retires_at', 'capabilities']) {
          assert.equal(model[field], null, `${version} M3 ${field} is explicit unknown`);
        }
        assert.deepEqual((await drain(resource.list({ lifecycle: ['retired', 'deprecated'] }))), [], `${version} M4 inactive`);
        assert.ok((await drain(resource.list({ lifecycle: ['active'], limit: 1 }))).some(({ id }) => id === model.id), `${version} M5 active`);
      }
    }
    pass(`Models list/retrieve decode identically in SDK ${QUALIFIED_VERSIONS}`);
  },
  {},
  { upstream: { models: ['fake-haiku'] } },
);

console.log('E2E PASS: all shared Managed resource families survive bidirectional SDK handoff.');
