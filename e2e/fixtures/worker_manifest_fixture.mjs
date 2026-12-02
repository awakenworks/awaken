// Canonical secret-free evidence for a test driver that stands in for the
// installed Native provider adapter while it claims (but never executes) a
// production-authored seed dispatch. Keep the wire encoding here so fixtures do
// not grow independently ordered copies of the credential capability contract.
export const WORKER_PROVIDER_CREDENTIAL_CAPABILITY =
  'credential-realization.awaken.dev/v2:{"holders":[{"boundary":"worker","trust_domain":"awaken.worker"}],"material_sources":["control_plane_reference"],"realization_kinds":["worker_provider_adapter"],"recipient_bound_envelopes":false,"envelope_required":false}';

export const WORKER_INHERITED_TOOLSETS_CAPABILITY = 'inherited-toolsets/v1';

// Explicit installed-peer support, not an inferred capability for arbitrary manifests.
export const WORKER_TOOL_RESULT_JOURNAL_CAPABILITY = 'tool-result-journal/v1';

// One raw registration manifest for external E2E drivers that emulate a
// database-less workdir Worker. Callers own the capability evidence and build
// identity; this fixture owns only the repeated wire shape and applies no
// placement or credential inference.
export function workdirWorkerManifestFixture({ buildDigest, capabilities }) {
  return {
    manifest_version: 1,
    build_digest: buildDigest,
    capabilities: structuredClone(capabilities),
    zone: null,
    architecture: process.arch,
    sandbox: {
      isolation: 'workdir',
      tool_transparent: false,
      path_fidelity: false,
      enforced_readonly: false,
      network_isolation: false,
      secret_egress_substitution: false,
      resource_limits: false,
      custom_rootfs: false,
    },
    sandbox_backends: [],
    dispatch_contract: { min: 1, max: 1 },
    // V6 closes PendingInput into Delivery/Operator. These seed drivers only
    // claim/commit fresh roots; they do not consume pending input or execute
    // operators. Actual execution and ACK use the shipped Native Worker.
    // This exact codec range adds no capability; the original floor guard
    // rejects unreviewed future versions instead of auto-upgrading this peer.
    runtime_protocol: { min: 6, max: 6 },
    checkpoint_formats: ['stream-v1'],
    capacity: { max_concurrent: 1, resources: {} },
  };
}

// These variants replace a seed HostExecutor with an explicit Provider model.
// The caller names its selected model demands; every independent frozen codec,
// resource and future capability remains required. No support is inferred.
export function replaceHostModelCapabilitiesFixture(requiredCapabilities, selectedModelCapabilities) {
  return [...new Set([...requiredCapabilities.filter((capability) => capability !== 'host-executor/v1'), ...selectedModelCapabilities])];
}
