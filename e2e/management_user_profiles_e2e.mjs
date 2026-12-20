// The user-profiles family, driven by the official Anthropic TypeScript SDK
// (`client.beta.userProfiles.*`): create / retrieve / update / list / enrollment
// URL. Any wire-shape drift from the official `BetaUserProfile` /
// `BetaUserProfileEnrollmentURL` types surfaces as an SDK decode error.
//
// Run: (from e2e/)  node management_user_profiles_e2e.mjs
//
// Causal graph: profile create -> metadata patch -> enrollment request -> scoped
// expiring URL; missing profiles fail before any enrollment side effect.
// Decision table:
// | profile | patch/enrollment | observable behavior |
// | present | empty-string metadata | key removed |
// | present | nullable fields = null | fields clear; relationship resets external |
// | access_type only | application/passthrough | relationship derives external/resold |
// | legacy relationship only | any supported relationship | access_type omitted |
// | both vocabularies | equivalent/conflicting | accept one aggregate / reject pre-write |
// | generated beta | 2026-03-24 / 2026-08-18 | both enter this one family |
// | beta absent | any request | 400, no profile created |
// | present | enrollment | URL contains profile id and expiry |
// | any | unknown request field | 400; profile state unchanged |
// | missing | read/update/enrollment | 404, no profile created |
// Effects: accepted rows project one canonical profile/enrollment DTO; rejected
// rows preserve prior state and create no side effect. Constraints/invariant:
// access_type and legacy relationship are two wire vocabularies for one profile
// aggregate, not parallel authorities. Decision rules are the table rows above.

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import Anthropic from '@anthropic-ai/sdk';
import { USER_PROFILES_BETA, withScenarioServer, pass } from './harness.mjs';

const CURRENT_USER_PROFILES_BETA = 'user-profiles-2026-08-18';
const EXTERNAL_USER_PROFILES_BETA = 'user-profiles-2026-09-04';
const EFS_ATTESTATION_BETA = 'platform-efs-attestation-2026-11-05';
const GOOGLE_DATA_CONTROLS_BETA = 'google-managed-data-controls-2026-09-01';
const USER_PROFILES_PROJECTION =
  process.env.AWAKEN_MANAGED_SDK_USER_PROFILES_PROJECTION ?? 'ga';
assert.match(
  USER_PROFILES_PROJECTION,
  /^(?:legacy|current|ga)$/u,
  'invalid selected SDK User Profiles projection',
);
const gaUserProfiles = USER_PROFILES_PROJECTION === 'ga';
const currentUserProfiles = USER_PROFILES_PROJECTION === 'current' || gaUserProfiles;
const hasGaUserProfiles =
  (process.env.AWAKEN_MANAGED_SDK_HAS_GA_USER_PROFILES ?? (gaUserProfiles ? '1' : '0')) === '1';
const supportsRelationship =
  (process.env.AWAKEN_MANAGED_SDK_USER_PROFILES_RELATIONSHIP ?? (gaUserProfiles ? '0' : '1')) === '1';
const supportsOnboardedAt =
  (process.env.AWAKEN_MANAGED_SDK_USER_PROFILES_ONBOARDED_AT ?? '0') === '1';
const supportsOrderBy =
  (process.env.AWAKEN_MANAGED_SDK_USER_PROFILES_ORDER_BY ?? (gaUserProfiles ? '1' : '0')) === '1';
// SDK 0.125+ states `external_user_details` under `user-profiles-2026-09-04` and GA.
const supportsExternalDetails =
  (process.env.AWAKEN_MANAGED_SDK_USER_PROFILES_EXTERNAL_DETAILS ?? (gaUserProfiles ? '1' : '0')) === '1';
const selectedUserProfilesBeta = gaUserProfiles
  ? null
  : currentUserProfiles
    ? CURRENT_USER_PROFILES_BETA
    : USER_PROFILES_BETA;
const selectedBetaHeaders = selectedUserProfilesBeta
  ? { 'anthropic-beta': selectedUserProfilesBeta }
  : {};

async function assertInvalidRequest(response, message, rule) {
  assert.equal(response.status, 400, `${rule}: status`);
  const body = await response.json();
  assert.equal(body.type, 'error', `${rule}: envelope`);
  assert.equal(body.error?.type, 'invalid_request_error', `${rule}: discriminator`);
  assert.match(body.error?.message ?? '', message, `${rule}: cause`);
}

async function drain(pagePromise) {
  const items = [];
  for await (const item of pagePromise) items.push(item);
  return items;
}

async function main() {
  try {
    await withScenarioServer('management', 'mcp', Number(process.env.E2E_PORT), async (baseUrl) => {
      const client = new Anthropic({ apiKey: 'e2e-dummy', baseURL: baseUrl });

      // Base /v1/user_profiles graduated to GA in 1.18.0 (no beta header required),
      // while EFS eligibility lists and Google managed data controls still gate on
      // their dedicated capability headers.
      const gaCreateRaw = await fetch(`${baseUrl}/v1/user_profiles`, {
        method: 'POST', headers: { 'content-type': 'application/json' }, body: '{}',
      });
      assert.equal(gaCreateRaw.status, 200, 'GA /v1/user_profiles succeeds without beta header');
      const gaCreateBody = await gaCreateRaw.json();
      assert.equal(gaCreateBody.enforcement_status, 'unrestricted');
      assert.deepEqual(gaCreateBody.programs, { cyber: null, efs: null });

      const missingEfsBeta = await fetch(`${baseUrl}/v1/user_profiles/eligibility_lists?policy=efs_edc_20261119`);
      await assertInvalidRequest(
        missingEfsBeta,
        /platform-efs-attestation-2026-11-05/u,
        'missing EFS capability',
      );
      const missingGoogleBeta = await fetch(
        `${baseUrl}/v1/user_profiles/${gaCreateBody.id}/providers/google/data_controls`,
      );
      await assertInvalidRequest(
        missingGoogleBeta,
        /google-managed-data-controls-2026-09-01/u,
        'missing Google data controls capability',
      );

      const latestBeta = await fetch(`${baseUrl}/v1/user_profiles`, {
        method: 'POST',
        headers: {
          'content-type': 'application/json',
          'anthropic-beta': CURRENT_USER_PROFILES_BETA,
        },
        body: JSON.stringify({ access_type: 'application' }),
      });
      assert.equal(latestBeta.status, 200);
      assert.equal((await latestBeta.json()).access_type, 'application');

      const profile = await client.beta.userProfiles.create({
        ...(gaUserProfiles
          ? { external_user_details: { reference_id: 'end-user-42' } }
          : { external_id: 'end-user-42' }),
        name: 'Acme Corp',
        ...(currentUserProfiles ? { access_type: 'passthrough' } : { relationship: 'resold' }),
        ...(supportsOnboardedAt
          ? { external_user_onboarded_at: '2026-09-03T01:02:03Z' }
          : {}),
        metadata: { tier: 'gold' },
      });
      assert.equal(profile.type, 'user_profile');
      assert.ok(profile.id.startsWith('uprof_'), `id: ${profile.id}`);
      assert.equal(profile.relationship, currentUserProfiles ? undefined : 'resold');
      assert.equal(profile.access_type, currentUserProfiles ? 'passthrough' : undefined);
      if (supportsOnboardedAt) {
        assert.equal(profile.external_user_onboarded_at, '2026-09-03T01:02:03Z');
      }
      if (gaUserProfiles) {
        assert.equal(profile.trust_grants, undefined);
        assert.equal(profile.enforcement_status, 'unrestricted');
        assert.deepEqual(profile.enforcement_actions, []);
        assert.deepEqual(profile.programs, { cyber: null, efs: null });
        assert.equal(profile.external_user_details?.reference_id, 'end-user-42');
      } else {
        assert.ok(profile.trust_grants && typeof profile.trust_grants === 'object');
      }
      pass('beta.userProfiles.create -> BetaUserProfile');

      // Access vocabulary cause/effect rules: 0.120 `access_type` and legacy
      // `relationship` enter one profile aggregate. An access-only write derives
      // the matching legacy projection; a legacy-only write clears the access
      // projection; equivalent dual input is accepted and conflicting dual input
      // fails before revision/state mutation.
      if (currentUserProfiles) {
        const accessProfile = await client.beta.userProfiles.create({
          access_type: 'passthrough',
          name: 'Resold Company',
        });
        assert.equal(accessProfile.access_type, 'passthrough');
        assert.equal(accessProfile.relationship, undefined);
        const applicationProfile = await client.beta.userProfiles.update(accessProfile.id, {
          access_type: 'application',
        });
        assert.equal(applicationProfile.access_type, 'application');
        assert.equal(applicationProfile.relationship, undefined);
        if (supportsRelationship) {
          const legacyProfile = await client.beta.userProfiles.update(accessProfile.id, {
            relationship: 'resold',
          });
          assert.equal(legacyProfile.access_type, undefined);
          assert.equal(legacyProfile.relationship, undefined);
        }
        const conflictingAccess = await fetch(`${baseUrl}/v1/user_profiles/${accessProfile.id}`, {
          method: 'POST',
          headers: {
            'content-type': 'application/json',
            'anthropic-beta': CURRENT_USER_PROFILES_BETA,
          },
          body: JSON.stringify({ access_type: 'application', relationship: 'resold' }),
        });
        await assertInvalidRequest(
          conflictingAccess,
          /access_type and relationship describe different profile access models/u,
          'conflicting dual vocabulary',
        );
        const conflictingNullRelationship = await fetch(
          `${baseUrl}/v1/user_profiles/${accessProfile.id}`,
          {
            method: 'POST',
            headers: {
              'content-type': 'application/json',
              'anthropic-beta': CURRENT_USER_PROFILES_BETA,
            },
            body: JSON.stringify({ access_type: 'passthrough', relationship: null }),
          },
        );
        await assertInvalidRequest(
          conflictingNullRelationship,
          /access_type and relationship describe different profile access models/u,
          'access with cleared relationship',
        );
        const afterConflictingAccess = await client.beta.userProfiles.retrieve(accessProfile.id);
        assert.equal(
          afterConflictingAccess.access_type,
          supportsRelationship ? undefined : 'application',
        );
        assert.equal(afterConflictingAccess.relationship, undefined);
        const legacyProjection = await fetch(`${baseUrl}/v1/user_profiles/${accessProfile.id}`, {
          headers: { 'anthropic-beta': USER_PROFILES_BETA },
        });
        assert.equal(legacyProjection.status, 200, 'legacy vocabulary reads the same aggregate');
        assert.equal(
          (await legacyProjection.json()).relationship,
          supportsRelationship ? 'resold' : 'external',
        );
      } else {
        const rejectedLegacyAccess = await fetch(`${baseUrl}/v1/user_profiles`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': USER_PROFILES_BETA },
          body: JSON.stringify({ access_type: 'application' }),
        });
        await assertInvalidRequest(
          rejectedLegacyAccess,
          /access_type requires the user-profiles-2026-08-18 beta capability/u,
          'legacy field fence',
        );
      }
      for (const [body, cause] of [
        [{ access_type: null }, /access_type: expected value/u],
        [{ relationship: null }, /relationship: expected value/u],
      ]) {
        const rejectedCreateNull = await fetch(`${baseUrl}/v1/user_profiles`, {
          method: 'POST',
          headers: {
            'content-type': 'application/json',
            ...selectedBetaHeaders,
          },
          body: JSON.stringify(body),
        });
        await assertInvalidRequest(
          rejectedCreateNull,
          cause,
          `non-null create field ${JSON.stringify(body)}`,
        );
      }
      pass(`beta.userProfiles ${USER_PROFILES_PROJECTION} access vocabulary decision table`);

      const got = await client.beta.userProfiles.retrieve(profile.id);
      assert.equal(got.id, profile.id);
      pass('beta.userProfiles.retrieve -> BetaUserProfile');

      const updated = await client.beta.userProfiles.update(profile.id, {
        name: 'Acme Inc',
        metadata: { tier: '', region: 'us' }, // empty string removes `tier`
      });
      assert.equal(updated.name, 'Acme Inc');
      assert.equal(updated.metadata.region, 'us');
      assert.ok(!('tier' in updated.metadata), 'empty-string metadata value removes the key');
      pass('beta.userProfiles.update -> metadata merge (empty-string removes)');

      const rejectedUpdate = await fetch(`${baseUrl}/v1/user_profiles/${profile.id}`, {
        method: 'POST',
        headers: {
          'content-type': 'application/json',
          ...selectedBetaHeaders,
        },
        body: JSON.stringify({ parallel_profile_config: true }),
      });
      await assertInvalidRequest(
        rejectedUpdate,
        /unknown field/u,
        'unknown update field',
      );
      const afterRejectedUpdate = await client.beta.userProfiles.retrieve(profile.id);
      assert.equal(afterRejectedUpdate.name, 'Acme Inc', 'rejected patch has no state effect');

      const cleared = await client.beta.userProfiles.update(profile.id, {
        ...(gaUserProfiles ? { external_user_details: { reference_id: null } } : { external_id: null }),
        name: null,
        ...(supportsRelationship ? { relationship: null } : {}),
        ...(supportsOnboardedAt
          ? { external_user_onboarded_at: '2026-09-03T04:05:06Z' }
          : {}),
      });
      if (gaUserProfiles) {
        assert.equal(cleared.external_user_details.reference_id, null);
        assert.equal(cleared.name, null);
        assert.equal(cleared.trust_grants, undefined);
      } else {
        assert.equal(cleared.external_id, undefined);
        assert.equal(cleared.name, undefined);
        assert.equal(cleared.relationship, currentUserProfiles ? undefined : 'external');
        if (supportsOnboardedAt) {
          assert.equal(cleared.external_user_onboarded_at, '2026-09-03T04:05:06Z');
        }
        assert.deepEqual(cleared.trust_grants, {});
      }
      pass('beta.userProfiles.update -> explicit null is distinct from omission');
      if (supportsExternalDetails && currentUserProfiles) {
        // Cause/effect graph: X1 the 09-04 selector and GA admit external_user_details
        // and state every field (null until said); X2 the 08-18 selector
        // neither admits nor shows it; X3 a patch keeps unnamed fields, null
        // clears, a value replaces.
        const stated = await client.beta.userProfiles.update(profile.id, {
          betas: [EXTERNAL_USER_PROFILES_BETA],
          external_user_details: { account_status: 'active', country: 'DE', reference_id: 'ref-1' },
        });
        assert.deepEqual(
          stated.external_user_details,
          {
            account_status: 'active', country: 'DE', email_hash: null, entity_type: null,
            name_hash: null, onboarded_at: null, reference_id: 'ref-1',
          },
          'X1 every field is present, null until stated',
        );
        const underLegacy0818 = await fetch(`${baseUrl}/v1/user_profiles/${profile.id}`, {
          headers: { 'anthropic-beta': CURRENT_USER_PROFILES_BETA },
        });
        assert.equal(underLegacy0818.status, 200);
        assert.equal((await underLegacy0818.json()).external_user_details, undefined, 'X2 08-18 omits the field');
        const rejected = await fetch(`${baseUrl}/v1/user_profiles/${profile.id}`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': CURRENT_USER_PROFILES_BETA },
          body: JSON.stringify({ external_user_details: { country: 'FR' } }),
        });
        await assertInvalidRequest(
          rejected,
          /external_user_details requires the user-profiles-2026-09-04 beta capability/u,
          'X2 08-18 does not admit the field',
        );
        const patched = await client.beta.userProfiles.update(profile.id, {
          betas: [EXTERNAL_USER_PROFILES_BETA],
          external_user_details: { country: null, entity_type: 'business' },
        });
        assert.equal(patched.external_user_details.account_status, 'active', 'X3 unnamed kept');
        assert.equal(patched.external_user_details.country, null, 'X3 null clears');
        assert.equal(patched.external_user_details.entity_type, 'business', 'X3 value replaces');
        pass('beta.userProfiles.update -> external_user_details under user-profiles-2026-09-04');
      }

      // Ordering causal graph: the application supplies one deterministic
      // creation/id order; asc preserves it, desc reverses it, and ordering is
      // applied before cursor pagination. Empty/null SDK query spellings equal
      // omission; an invalid value fails before a page is read.
      await client.beta.userProfiles.create({ name: 'ordering-probe' });
      const ascending = (await drain(client.beta.userProfiles.list({ order: 'asc' })))
        .map((p) => p.id);
      const descending = (await drain(client.beta.userProfiles.list({ order: 'desc' })))
        .map((p) => p.id);
      assert.ok(ascending.includes(profile.id), 'list returns the profile');
      assert.deepEqual(descending, [...ascending].reverse());
      const nullOrder = (await drain(client.beta.userProfiles.list({
        order: null, limit: null, page: null,
      }))).map((p) => p.id);
      assert.deepEqual(nullOrder, ascending, 'TypeScript null query equals omission/asc');
      const invalidOrder = await fetch(`${baseUrl}/v1/user_profiles?order=newest`, {
        headers: { ...selectedBetaHeaders },
      });
      await assertInvalidRequest(invalidOrder, /order/u, 'invalid order');
      if (supportsOrderBy) {
        await client.beta.userProfiles.create({ name: 'Zulu' });
        await client.beta.userProfiles.create({ name: 'Alpha' });
        const byName = await drain(client.beta.userProfiles.list({
          order: 'asc', order_by: 'name',
        }));
        assert.ok(
          byName.findIndex(({ name }) => name === 'Alpha')
            < byName.findIndex(({ name }) => name === 'Zulu'),
          'candidate order_by=name sorts before cursor pagination',
        );
        const byNameDescending = await drain(client.beta.userProfiles.list({
          order: 'desc', order_by: 'name',
        }));
        assert.deepEqual(
          byNameDescending.map(({ id }) => id),
          [...byName].reverse().map(({ id }) => id),
          'candidate order desc reverses the selected name ordering',
        );
      }
      pass(`beta.userProfiles.list order -> PageCursor<BetaUserProfile> (${ascending.length})`);

      const enroll = await client.beta.userProfiles.createEnrollmentURL(profile.id);
      assert.equal(enroll.type, 'enrollment_url');
      assert.ok(enroll.url.startsWith('/enroll/'), 'enrollment URL uses the public handoff route');
      assert.ok(
        !enroll.url.includes(profile.id),
        'the signed handoff keeps the profile id out of the visible URL path',
      );
      assert.ok(enroll.expires_at, 'enrollment URL has an expiry');
      pass('beta.userProfiles.createEnrollmentURL -> BetaUserProfileEnrollmentURL');

      if (hasGaUserProfiles) {
        // GA UserProfiles + 1.18.0 Beta subresources (delete, action_urls,
        // eligibility_lists, providers.google.data_controls, policy_attestations,
        // enforcement_status[] filtering).
        const gaCreated = await client.userProfiles.create({
          name: 'GA Entity',
          access_type: 'application',
          external_user_details: { reference_id: 'ga-ref-1', country: 'US' },
          metadata: { env: 'ga' },
        });
        assert.equal(gaCreated.type, 'user_profile');
        assert.equal(gaCreated.enforcement_status, 'unrestricted');
        assert.equal(Object.hasOwn(gaCreated, 'policy_attestations'), false);
        pass('userProfiles.create -> UserProfile');

        const gaRetrieved = await client.userProfiles.retrieve(gaCreated.id);
        assert.equal(gaRetrieved.id, gaCreated.id);
        pass('userProfiles.retrieve -> UserProfile');

        const gaUpdated = await client.userProfiles.update(gaCreated.id, {
          name: 'GA Entity Updated',
          metadata: { env: 'ga-v2' },
        });
        assert.equal(gaUpdated.name, 'GA Entity Updated');
        pass('userProfiles.update -> UserProfile');

        const gaListed = await drain(client.userProfiles.list({
          enforcement_status: ['unrestricted'],
          order: 'asc',
        }));
        assert.ok(gaListed.some((item) => item.id === gaCreated.id), 'GA list includes profile');
        const gaBanned = await drain(client.userProfiles.list({
          enforcement_status: ['banned'],
        }));
        assert.deepEqual(gaBanned, [], 'enforcement_status=[banned] filters out unrestricted');
        const rejectedLegacyFilter = await fetch(
          `${baseUrl}/v1/user_profiles?enforcement_status[]=unrestricted`,
          { headers: { 'anthropic-beta': EXTERNAL_USER_PROFILES_BETA } },
        );
        await assertInvalidRequest(
          rejectedLegacyFilter,
          /enforcement_status/u,
          'legacy beta rejects enforcement_status filter',
        );
        pass('userProfiles.list -> PageCursor<UserProfile>');

        const gaActionUrl = await client.userProfiles.actionURLs.create(gaCreated.id, {
          action: { type: 'enroll_end_user' },
        });
        assert.equal(gaActionUrl.type, 'user_profile_action_url');
        assert.ok(gaActionUrl.url.startsWith('/enroll/'));
        assert.ok(gaActionUrl.expires_at);
        pass('userProfiles.actionURLs.create -> UserProfileActionURL');

        const betaActionUrl = await client.beta.userProfiles.actionURLs.create(gaCreated.id, {
          action: { type: 'enroll_end_user' },
        });
        assert.equal(betaActionUrl.type, 'user_profile_action_url');
        assert.ok(betaActionUrl.url.startsWith('/enroll/'));
        pass('beta.userProfiles.actionURLs.create -> BetaUserProfileActionURL');

        // EFS eligibility lists (list / retrieve / download) + policy_attestations
        const eligibilityLists = await drain(client.beta.userProfiles.eligibilityLists.list({
          policy: 'efs_edc_20261119',
        }));
        assert.ok(eligibilityLists.length >= 1, 'eligibilityLists.list returns built-in policy list');
        const listMeta = eligibilityLists[0];
        assert.equal(listMeta.type, 'eligibility_list');
        assert.equal(listMeta.policy, 'efs_edc_20261119');
        pass('beta.userProfiles.eligibilityLists.list -> PageCursor<BetaEligibilityList>');

        const retrievedList = await client.beta.userProfiles.eligibilityLists.retrieve(listMeta.id);
        assert.equal(retrievedList.id, listMeta.id);
        assert.equal(retrievedList.file.sha256, listMeta.file.sha256);
        pass('beta.userProfiles.eligibilityLists.retrieve -> BetaEligibilityList');

        const downloaded = await client.beta.userProfiles.eligibilityLists.download(listMeta.id);
        const bytes = Buffer.from(await downloaded.arrayBuffer());
        assert.equal(bytes.length, retrievedList.file.size_bytes);
        assert.equal(
          createHash('sha256').update(bytes).digest('hex'),
          retrievedList.file.sha256,
          'downloaded eligibility list bytes match advertised sha256',
        );
        pass('beta.userProfiles.eligibilityLists.download -> binary matches sha256');

        // Policy attestation write/read requires platform-efs-attestation-2026-11-05
        const noBetaAttest = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}`, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ policy_attestations: { efs_edc_20261119: { type: 'policy' } } }),
        });
        await assertInvalidRequest(noBetaAttest, /platform-efs-attestation/u, 'policy_attestations requires EFS beta');
        const emptyAttestKey = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': EFS_ATTESTATION_BETA },
          body: JSON.stringify({ policy_attestations: { '  ': { type: 'policy' } } }),
        });
        await assertInvalidRequest(emptyAttestKey, /1 to 128/u, 'blank attestation key rejected');
        const emptyListId = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': EFS_ATTESTATION_BETA },
          body: JSON.stringify({ policy_attestations: { efs_edc_20261119: { type: 'list', eligibility_list_id: '  ' } } }),
        });
        await assertInvalidRequest(emptyListId, /non-empty/u, 'empty eligibility_list_id rejected');

        // Eligibility list validation & 404/beta guards
        const noBetaEl = await fetch(`${baseUrl}/v1/user_profiles/eligibility_lists?policy=efs_edc_20261119`);
        await assertInvalidRequest(noBetaEl, /platform-efs-attestation/u, 'eligibility_lists requires EFS beta');
        const noPolicyEl = await fetch(`${baseUrl}/v1/user_profiles/eligibility_lists`, {
          headers: { 'anthropic-beta': EFS_ATTESTATION_BETA },
        });
        await assertInvalidRequest(noPolicyEl, /policy/u, 'eligibility_lists requires policy');
        const badLimitEl = await fetch(`${baseUrl}/v1/user_profiles/eligibility_lists?policy=efs_edc_20261119&limit=abc`, {
          headers: { 'anthropic-beta': EFS_ATTESTATION_BETA },
        });
        await assertInvalidRequest(badLimitEl, /limit/u, 'eligibility_lists invalid limit');
        const unknownParamEl = await fetch(`${baseUrl}/v1/user_profiles/eligibility_lists?policy=efs_edc_20261119&bogus=1`, {
          headers: { 'anthropic-beta': EFS_ATTESTATION_BETA },
        });
        await assertInvalidRequest(unknownParamEl, /unknown/u, 'eligibility_lists unknown param');
        const pagedEl = await fetch(`${baseUrl}/v1/user_profiles/eligibility_lists?policy=other_policy&limit=1&page=p1`, {
          headers: { 'anthropic-beta': EFS_ATTESTATION_BETA },
        });
        assert.equal(pagedEl.status, 200);
        assert.deepEqual((await pagedEl.json()).data, []);
        const missingElRetrieve = await fetch(`${baseUrl}/v1/user_profiles/eligibility_lists/elst_missing`, {
          headers: { 'anthropic-beta': EFS_ATTESTATION_BETA },
        });
        assert.equal(missingElRetrieve.status, 404);
        const missingElDownload = await fetch(`${baseUrl}/v1/user_profiles/eligibility_lists/elst_missing/content`, {
          headers: { 'anthropic-beta': EFS_ATTESTATION_BETA },
        });
        assert.equal(missingElDownload.status, 404);
        const badEnforcement = await fetch(`${baseUrl}/v1/user_profiles?enforcement_status[]=invalid_status`);
        await assertInvalidRequest(badEnforcement, /enforcement_status/u, 'invalid enforcement_status rejected');
        const badListLimit = await fetch(`${baseUrl}/v1/user_profiles?limit=notanumber`);
        await assertInvalidRequest(badListLimit, /limit/u, 'invalid user_profiles limit rejected');
        const badOrderBy = await fetch(`${baseUrl}/v1/user_profiles?order_by=unknown_field`);
        await assertInvalidRequest(badOrderBy, /order_by/u, 'invalid user_profiles order_by rejected');
        const unknownListParam = await fetch(`${baseUrl}/v1/user_profiles?unexpected_param=1`);
        await assertInvalidRequest(unknownListParam, /unknown/u, 'unknown user_profiles query param rejected');
        const badControlsEmpty = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}/providers/google/data_controls`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': GOOGLE_DATA_CONTROLS_BETA },
          body: JSON.stringify({ cmek: { type: 'enabled', external_key_ids: { us: '  ' } } }),
        });
        await assertInvalidRequest(badControlsEmpty, /external_key_id|non-empty|empty/u, 'blank CMEK key rejected');
        const badStorageEmpty = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}/providers/google/data_controls`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': GOOGLE_DATA_CONTROLS_BETA },
          body: JSON.stringify({ storage: { type: 'enabled', buckets: { us: { bucket_name: ' ', project_number: '123' } } } }),
        });
        await assertInvalidRequest(badStorageEmpty, /bucket|non-empty|empty/u, 'blank storage bucket rejected');
        const mixedBetas = await fetch(`${baseUrl}/v1/user_profiles`, {
          headers: { 'anthropic-beta': `${USER_PROFILES_BETA},${CURRENT_USER_PROFILES_BETA}` },
        });
        await assertInvalidRequest(mixedBetas, /cannot be combined/u, 'legacy+current betas rejected');
        const noBetaControls = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}/providers/google/data_controls`);
        await assertInvalidRequest(noBetaControls, /google-managed-data-controls/u, 'google data controls requires beta');

        const attestedPolicy = await client.beta.userProfiles.create({
          betas: [EFS_ATTESTATION_BETA],
          name: 'Policy Attested',
          policy_attestations: { efs_edc_20261119: { type: 'policy' } },
        });
        assert.deepEqual(attestedPolicy.policy_attestations.efs_edc_20261119, { type: 'policy' });
        await client.userProfiles.delete(attestedPolicy.id);

        const attested = await client.beta.userProfiles.update(gaCreated.id, {
          betas: [EFS_ATTESTATION_BETA],
          policy_attestations: {
            efs_edc_20261119: { type: 'list', eligibility_list_id: listMeta.id },
          },
        });
        assert.equal(
          attested.policy_attestations.efs_edc_20261119?.eligibility_list_id,
          listMeta.id,
        );
        const hiddenWithoutEfs = await client.userProfiles.retrieve(gaCreated.id);
        assert.equal(Object.hasOwn(hiddenWithoutEfs, 'policy_attestations'), false);
        const withdrawn = await client.beta.userProfiles.update(gaCreated.id, {
          betas: [EFS_ATTESTATION_BETA],
          policy_attestations: { efs_edc_20261119: null },
        });
        assert.deepEqual(withdrawn.policy_attestations, {});

        // Google managed data controls (retrieve / update / rotate-while-enabled / retire)
        const initialControls = await client.beta.userProfiles.providers.google.dataControls.retrieve(
          gaCreated.id,
        );
        assert.equal(initialControls.type, 'google_managed_data_controls');
        assert.equal(initialControls.cmek.type, 'disabled');
        assert.equal(initialControls.storage.type, 'disabled');
        pass('beta.userProfiles.providers.google.dataControls.retrieve -> BetaGoogleManagedDataControls');

        const updatedControls = await client.beta.userProfiles.providers.google.dataControls.update(
          gaCreated.id,
          {
            cmek: {
              type: 'enabled',
              external_key_ids: { us: 'ekey_011AwakenE2eKeyUs' },
            },
            storage: {
              type: 'enabled',
              buckets: {
                us: {
                  bucket_name: 'awaken-e2e-bucket',
                  project_number: '123456789012',
                },
              },
            },
          },
        );
        assert.equal(updatedControls.cmek.type, 'enabled');
        assert.equal(updatedControls.cmek.external_key_ids.us, 'ekey_011AwakenE2eKeyUs');
        assert.equal(updatedControls.storage.type, 'enabled');
        assert.equal(updatedControls.storage.buckets.us?.bucket_name, 'awaken-e2e-bucket');
        const rotatedControls = await client.beta.userProfiles.providers.google.dataControls.update(
          gaCreated.id,
          {
            cmek: {
              type: 'enabled',
              external_key_ids: { us: 'ekey_011AwakenE2eKeyUsV2' },
            },
            storage: {
              type: 'enabled',
              buckets: {
                us: {
                  bucket_name: 'awaken-e2e-bucket-v2',
                  project_number: '123456789012',
                },
              },
            },
          },
        );
        assert.equal(rotatedControls.cmek.type, 'enabled');
        assert.equal(rotatedControls.cmek.retired_keys.length, 1);
        assert.equal(rotatedControls.storage.type, 'enabled');
        assert.equal(rotatedControls.storage.retired_buckets.length, 1);
        const retiredControls = await client.beta.userProfiles.providers.google.dataControls.update(
          gaCreated.id,
          {
            cmek: { type: 'disabled' },
            storage: { type: 'disabled' },
          },
        );
        assert.equal(retiredControls.cmek.type, 'disabled');
        assert.ok(retiredControls.cmek.retired_keys.length >= 1);
        assert.equal(retiredControls.storage.type, 'disabled');
        assert.ok(retiredControls.storage.retired_buckets.length >= 1);

        // Idempotent disable-when-disabled, blank region rejection, multi-region removal + sort,
        // last-region removal rejection, and duplicate bucket across regions rejection.
        const stillDisabled = await client.beta.userProfiles.providers.google.dataControls.update(
          gaCreated.id,
          { cmek: { type: 'disabled' }, storage: { type: 'disabled' } },
        );
        assert.equal(stillDisabled.cmek.type, 'disabled');
        assert.equal(stillDisabled.storage.type, 'disabled');

        const blankCmekRegion = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}/providers/google/data_controls`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': GOOGLE_DATA_CONTROLS_BETA },
          body: JSON.stringify({ cmek: { type: 'enabled', external_key_ids: { '  ': 'ekey_blank' } } }),
        });
        await assertInvalidRequest(blankCmekRegion, /region/u, 'blank CMEK region rejected');

        const blankStorageRegion = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}/providers/google/data_controls`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': GOOGLE_DATA_CONTROLS_BETA },
          body: JSON.stringify({
            storage: { type: 'enabled', buckets: { '  ': { bucket_name: 'b', project_number: '1' } } },
          }),
        });
        await assertInvalidRequest(blankStorageRegion, /region/u, 'blank storage region rejected');

        const dupBucketRegions = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}/providers/google/data_controls`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': GOOGLE_DATA_CONTROLS_BETA },
          body: JSON.stringify({
            storage: {
              type: 'enabled',
              buckets: {
                us: { bucket_name: 'shared-bucket', project_number: '123456789012' },
                eu: { bucket_name: 'shared-bucket', project_number: '123456789012' },
              },
            },
          }),
        });
        await assertInvalidRequest(dupBucketRegions, /only one region/u, 'duplicate storage bucket across regions rejected');

        const twoRegions = await client.beta.userProfiles.providers.google.dataControls.update(
          gaCreated.id,
          {
            cmek: {
              type: 'enabled',
              external_key_ids: { us: 'ekey_us_multi', eu: 'ekey_eu_multi' },
            },
            storage: {
              type: 'enabled',
              buckets: {
                us: { bucket_name: 'bucket-us-multi', project_number: '123456789012' },
                eu: { bucket_name: 'bucket-eu-multi', project_number: '123456789012' },
              },
            },
          },
        );
        assert.equal(twoRegions.cmek.external_key_ids.eu, 'ekey_eu_multi');
        const removedEu = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}/providers/google/data_controls`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': GOOGLE_DATA_CONTROLS_BETA },
          body: JSON.stringify({
            cmek: { type: 'enabled', external_key_ids: { eu: null } },
            storage: { type: 'enabled', buckets: { eu: null } },
          }),
        });
        assert.equal(removedEu.status, 200, await removedEu.clone().text());
        const removedEuBody = await removedEu.json();
        assert.ok(removedEuBody.cmek.retired_keys.length >= 2);
        assert.ok(removedEuBody.storage.retired_buckets.length >= 2);

        const removeLastCmek = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}/providers/google/data_controls`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': GOOGLE_DATA_CONTROLS_BETA },
          body: JSON.stringify({ cmek: { type: 'enabled', external_key_ids: { us: null } } }),
        });
        await assertInvalidRequest(removeLastCmek, /at least one region key/u, 'removing last CMEK key rejected');

        const removeLastStorage = await fetch(`${baseUrl}/v1/user_profiles/${gaCreated.id}/providers/google/data_controls`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'anthropic-beta': GOOGLE_DATA_CONTROLS_BETA },
          body: JSON.stringify({ storage: { type: 'enabled', buckets: { us: null } } }),
        });
        await assertInvalidRequest(removeLastStorage, /at least one region bucket/u, 'removing last storage bucket rejected');
        pass('beta.userProfiles.providers.google.dataControls.update -> CMEK & storage lifecycle');

        // Delete via both GA and Beta roots (+ 404 on unknown delete)
        await assert.rejects(
          () => client.userProfiles.delete('uprof_does_not_exist'),
          (err) => err?.status === 404,
        );
        const gaDeleted = await client.userProfiles.delete(gaCreated.id);
        assert.equal(gaDeleted.type, 'user_profile_deleted');
        assert.equal(gaDeleted.id, gaCreated.id);
        pass('userProfiles.delete -> UserProfileDeleted');

        const betaToDelete = await client.beta.userProfiles.create({ name: 'Delete via beta' });
        const betaDeleted = await client.beta.userProfiles.delete(betaToDelete.id);
        assert.equal(betaDeleted.type, 'user_profile_deleted');
        assert.equal(betaDeleted.id, betaToDelete.id);
        pass('beta.userProfiles.delete -> BetaUserProfileDeleted');
      }
    });

    console.log('E2E PASS: the user-profiles family round-trips through the official @anthropic-ai/sdk.');
    process.exitCode = 0;
  } catch (err) {
    console.error('E2E FAIL:', err);
    process.exitCode = 1;
  }
}

main();
