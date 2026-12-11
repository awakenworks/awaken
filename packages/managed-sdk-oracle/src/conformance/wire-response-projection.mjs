import assert from 'node:assert/strict';

function capabilitySet(betas, operationID) {
  assert.ok(Array.isArray(betas), `${operationID}: beta capabilities must be an array`);
  assert.ok(
    betas.every((beta) => typeof beta === 'string' && beta.length > 0),
    `${operationID}: beta capabilities must be non-empty strings`,
  );
  return [...new Set(betas)].sort();
}

// API-date-gated response fields added under `anthropic-version: 2026-10-21`
// while preserving the same `anthropic-beta` capability header. When a
// historical SDK sends `anthropic-version: 2023-06-01`, the server omits these
// fields while still emitting additive fields added under that beta capability.
const API_DATE_GATED_FIELDS = Object.freeze(['execution_identity']);

function schemaContainsProperty(schema, fieldName) {
  if (!schema || typeof schema !== 'object') return false;
  if (schema.kind === 'union') {
    return schema.variants.some((variant) => schemaContainsProperty(variant, fieldName));
  }
  if (schema.kind === 'array') return schemaContainsProperty(schema.item, fieldName);
  if (schema.kind === 'object') {
    if (fieldName in schema.properties) return true;
    if (Object.values(schema.properties).some((prop) => schemaContainsProperty(prop.value, fieldName))) {
      return true;
    }
    return schema.additional && typeof schema.additional === 'object'
      ? schemaContainsProperty(schema.additional, fieldName)
      : false;
  }
  return false;
}

function relaxRequiredProperties(schema, fieldNames) {
  if (!schema || typeof schema !== 'object' || fieldNames.size === 0) return schema;
  if (schema.kind === 'union') {
    return Object.freeze({
      ...schema,
      variants: Object.freeze(schema.variants.map((variant) => relaxRequiredProperties(variant, fieldNames))),
    });
  }
  if (schema.kind === 'array') {
    return Object.freeze({
      ...schema,
      item: relaxRequiredProperties(schema.item, fieldNames),
    });
  }
  if (schema.kind === 'object') {
    const properties = Object.fromEntries(
      Object.entries(schema.properties).map(([name, prop]) => [
        name,
        Object.freeze({
          required: fieldNames.has(name) ? false : prop.required,
          value: relaxRequiredProperties(prop.value, fieldNames),
        }),
      ]),
    );
    const additional = schema.additional && typeof schema.additional === 'object'
      ? relaxRequiredProperties(schema.additional, fieldNames)
      : schema.additional;
    return Object.freeze({ ...schema, properties: Object.freeze(properties), additional });
  }
  return schema;
}

function capabilityProjection(operation) {
  const betas = capabilitySet(operation.betas, operation.id);
  return {
    method: operation.method,
    path: operation.path,
    betas,
  };
}

function wireRequestProjection(operation) {
  return {
    ...capabilityProjection(operation),
    transport_query: operation.transport_query ?? undefined,
  };
}

function uniqueByID(operations, label) {
  assert.ok(Array.isArray(operations), `${label} operations must be an array`);
  const byID = new Map();
  for (const operation of operations) {
    assert.equal(typeof operation?.id, 'string', `${label} operation id`);
    assert.ok(!byID.has(operation.id), `${label} operation ${operation.id} is duplicated`);
    byID.set(operation.id, operation);
  }
  return byID;
}

function additiveWireContract(current, selected, operationID) {
  if (JSON.stringify(current) === JSON.stringify(selected)) return current;
  assert.equal(current.kind, selected.kind, `${operationID}: SDK response media disagree`);
  assert.equal(current.kind, 'json', `${operationID}: non-JSON response shape changed in place`);
  const absentApiDateFields = new Set(
    API_DATE_GATED_FIELDS.filter(
      (field) => schemaContainsProperty(current.schema, field)
        && !schemaContainsProperty(selected.schema, field),
    ),
  );
  const currentSchema = absentApiDateFields.size > 0
    ? relaxRequiredProperties(current.schema, absentApiDateFields)
    : current.schema;
  return Object.freeze({
    kind: 'json',
    schema: Object.freeze({
      kind: 'union',
      variants: Object.freeze([currentSchema, selected.schema]),
    }),
  });
}

export function projectWireResponseContracts({
  selectedOperations,
  currentOperations,
  selectedResponseContracts,
  currentResponseContracts,
}) {
  const selectedByID = uniqueByID(selectedOperations, 'selected');
  const currentByID = uniqueByID(currentOperations, 'current');
  assert.equal(
    selectedByID.size,
    selectedOperations.length,
    'selected operation identities must be unique',
  );
  return Object.fromEntries(selectedOperations.map((operation) => {
    const current = currentByID.get(operation.id);
    assert.ok(current, `${operation.id}: selected operation is absent from the current oracle`);
    const sameCapabilityProjection = JSON.stringify(capabilityProjection(operation))
      === JSON.stringify(capabilityProjection(current));
    const selectedContract = selectedResponseContracts[operation.id];
    assert.ok(selectedContract, `${operation.id}: selected wire projection has no response contract`);
    if (!sameCapabilityProjection) return [operation.id, selectedContract];
    const currentContract = currentResponseContracts[operation.id];
    assert.ok(currentContract, `${operation.id}: current wire projection has no response contract`);
    const gaMirrorId = operation.id.startsWith('beta.') ? operation.id.slice(5) : null;
    const gaMirror = gaMirrorId ? currentByID.get(gaMirrorId) : null;
    if (
      gaMirror
      && Object.hasOwn(currentResponseContracts, gaMirrorId)
      && JSON.stringify(wireRequestProjection(operation)) === JSON.stringify(wireRequestProjection(gaMirror))
    ) {
      const gaContract = currentResponseContracts[gaMirrorId];
      return [operation.id, additiveWireContract(gaContract, currentContract, operation.id)];
    }
    return [operation.id, additiveWireContract(currentContract, selectedContract, operation.id)];
  }));
}
