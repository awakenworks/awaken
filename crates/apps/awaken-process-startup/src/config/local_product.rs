use awaken_acp_contract::AcpWorkerProfile;

use super::ResolvedDeployment;

impl ResolvedDeployment {
    pub fn ensure_data_layout(&self) -> Result<(), String> {
        self.data_layout.ensure_directories()
    }

    /// Apply the canonical host-discovery result to the one runtime profile.
    /// Explicit `acp_clis` constrain the discovered set; an unconfigured Local
    /// install advertises every detected catalog row. Missing/broken CLIs are
    /// retained only in the diagnostic read model and never in Worker routes.
    pub fn apply_local_acp_observations(
        &mut self,
        observations: Vec<awaken_acp_contract::AcpHostObservation>,
        routable_cli_ids: Vec<String>,
    ) -> Result<(), String> {
        self.runtime.acp = if routable_cli_ids.is_empty() {
            None
        } else {
            Some(AcpWorkerProfile::new(
                routable_cli_ids,
                awaken_acp_catalog::acp_adapter_policy(),
            )?)
        };
        self.local_acp_observations = observations;
        Ok(())
    }
}
