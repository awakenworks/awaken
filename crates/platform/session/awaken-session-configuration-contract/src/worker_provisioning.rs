// @formal surface requirement=runtime.executable_snapshots.immutable_snapshot
// @formal reason: Validates the existing frozen Environment provisioning/runtime compatibility before Session effects.
//! Session runtime compatibility with frozen Environment provisioning.
use awaken_provisioning_contract::SandboxProvisioning;
use awaken_runtime_contract::runs::RunError;

/// One set-wide locality decision for published and frozen model candidates.
/// A remote primary with any local fallback still needs a local Environment.
pub fn requires_local_session_environment<'a>(
    backend_refs: impl IntoIterator<Item = &'a str>,
) -> bool {
    backend_refs.into_iter().any(|backend| {
        !matches!(
            awaken_runtime_contract::resolved::Backend::from_ref(backend),
            awaken_runtime_contract::resolved::Backend::Remote(_)
        )
    })
}
pub fn is_native_session_runtime(runtime: Option<&str>) -> bool {
    runtime.is_none_or(|backend_ref| {
        matches!(
            awaken_runtime_contract::resolved::Backend::from_ref(backend_ref),
            awaken_runtime_contract::resolved::Backend::Native
        )
    })
}

pub fn validate_sandbox_provisioning_runtime(
    provisioning: SandboxProvisioning,
    runtime: Option<&str>,
) -> Result<(), RunError> {
    if provisioning == SandboxProvisioning::OnToolUse && !is_native_session_runtime(runtime) {
        return Err(RunError::bad_request(format!(
            "sandbox_provisioning_unsupported: `on_tool_use` requires a native backend, got `{}`",
            runtime.unwrap_or_default()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn locality_uses_every_frozen_candidate_without_changing_backend_identity() {
        // DT-LOCALITY: Native or ACP primary/fallback -> local Environment;
        // exclusively A2A or an empty set -> none. A remote primary cannot hide
        // a Native fallback; this SAME predicate serves roots and publications.
        for (backends, local) in [
            (vec!["native"], true),
            (vec!["genai"], true),
            (vec!["acp:claude"], true),
            (vec!["a2a:http://remote.invalid"], false),
            (vec!["a2a:http://remote.invalid", "genai"], true),
            (vec![], false),
        ] {
            assert_eq!(super::requires_local_session_environment(backends), local);
        }
    }
}
