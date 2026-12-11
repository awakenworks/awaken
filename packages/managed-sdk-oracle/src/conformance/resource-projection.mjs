const BETA_SELECTOR = 'beta=true';

/**
 * Derive the wire projection selected by an official SDK Beta namespace from
 * its generated operations. Files and Skills keep beta=true after GA, so the
 * endpoint capability—not an SDK version table—is the authoritative signal.
 */
export function officialBetaResourceProjection(operations, family) {
  const prefix = `beta.${family}.`;
  const familyOperations = operations.filter(({ id }) => id.startsWith(prefix));
  if (familyOperations.length === 0) {
    throw new Error(`official SDK exposes no ${prefix} operations`);
  }
  // Sub-resources with their own dedicated capability headers (e.g.
  // `beta.userProfiles.eligibilityLists.*` and `beta.userProfiles.providers.*`)
  // are gated separately from the root resource family's Beta/GA projection.
  const selected = family === 'userProfiles'
    ? familyOperations.filter(({ id }) => !id.startsWith('beta.userProfiles.eligibilityLists.')
      && !id.startsWith('beta.userProfiles.providers.'))
    : familyOperations;

  const signatures = new Set();
  const transportQueries = new Set();
  for (const operation of selected) {
    if (operation.transport_query !== undefined && operation.transport_query !== BETA_SELECTOR) {
      throw new Error(`${operation.id} has an unsupported transport selector ${operation.transport_query}`);
    }
    if (!Array.isArray(operation.betas) || operation.betas.length > 1) {
      throw new Error(`${operation.id} has an ambiguous endpoint capability`);
    }
    if (operation.betas.length === 1 && operation.transport_query !== BETA_SELECTOR) {
      throw new Error(`${operation.id} must retain the exact ${BETA_SELECTOR} transport selector`);
    }
    signatures.add(operation.betas[0] ?? '');
    transportQueries.add(operation.transport_query ?? '');
  }
  if (signatures.size !== 1) {
    throw new Error(`official SDK ${prefix} operations disagree on endpoint capability`);
  }

  const capability = [...signatures][0];
  return Object.freeze({
    projection: capability === '' ? 'ga' : 'beta',
    ...(capability === '' ? {} : { capability }),
  });
}
