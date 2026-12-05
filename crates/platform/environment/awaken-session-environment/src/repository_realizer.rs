//! Repository projection adapter for a realized Session environment.

use async_trait::async_trait;
use awaken_provisioning_contract as pc;

use super::{SandboxEnvironment, container_repositories};

#[async_trait]
impl pc::RepositoryRealizer for SandboxEnvironment {
    async fn realize_repository(
        &self,
        plan: &pc::RepositoryRealizationPlan,
        credential: Option<&pc::RepositoryHttpBasicCredential>,
        intent: pc::RepositoryRealizationIntent,
    ) -> Result<(), pc::SandboxError> {
        self.check_credentialed_repository(credential)?;
        match self {
            Self::Workdir { sandbox, .. } => {
                sandbox.realize_repository(plan, credential, intent).await
            }
            Self::Namespace { sandbox, .. } => sandbox.provision_repo(plan, credential, intent),
            Self::Container {
                sandbox,
                hand,
                clock,
                ..
            } => {
                container_repositories::provision(
                    sandbox.as_ref(),
                    hand.binary_path(),
                    plan,
                    credential,
                    clock,
                    intent,
                )
                .await
            }
        }
    }

    async fn publish_repository(
        &self,
        plan: &pc::RepositoryRealizationPlan,
        expectation: &pc::RepositoryPublicationExpectation,
        credential: Option<&pc::RepositoryHttpBasicCredential>,
    ) -> Result<pc::RepositoryPublicationReceipt, pc::RepositoryPublicationError> {
        self.check_credentialed_repository(credential)
            .map_err(pc::RepositoryPublicationError::Unavailable)?;
        match self {
            Self::Workdir { sandbox, .. } => {
                sandbox
                    .publish_repository(plan, expectation, credential)
                    .await
            }
            Self::Namespace { sandbox, .. } => sandbox.push_repo(plan, expectation, credential),
            Self::Container {
                sandbox,
                hand,
                clock,
                ..
            } => {
                container_repositories::push(
                    sandbox.as_ref(),
                    hand.binary_path(),
                    plan,
                    expectation,
                    credential,
                    clock,
                )
                .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use awaken_provisioning_contract as pc;

    use crate::SandboxEnvironmentProvider;

    fn workdir_spec(scope: &str) -> pc::SandboxSpec {
        let mut spec = crate::test_support::spec();
        spec.scope = scope.into();
        spec
    }

    fn credentialed_plan(url: &str) -> pc::RepositoryRealizationPlan {
        pc::RepositoryRealizationPlan {
            repository_id: "repo".into(),
            mount_path: "/workspace/repo".into(),
            source_remote_url: url.into(),
            transport_url: url.into(),
            initial_branch: Some("main".into()),
            initial_commit: None,
            access: pc::MountAccess::ReadWrite,
        }
    }

    fn publication_expectation() -> pc::RepositoryPublicationExpectation {
        pc::RepositoryPublicationExpectation {
            branch: "feature/test".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            expected_prior_commit: None,
        }
    }

    #[tokio::test]
    async fn credentialed_repository_gate_admits_only_trusted_host_workdir() {
        // Cause/effect decision table for Workdir credentialed Repository effects:
        // R1 ordinary Workdir + credential -> rejected with container-Sandbox error
        // R2 TrustedHost Workdir + credential -> passes adapter gate into LocalSandbox
        //    transport validation (rejects non-HTTPS URL instead of container gate)
        let base = tempfile::tempdir().unwrap();
        let credential = pc::RepositoryHttpBasicCredential::new(
            "x-access-token".to_owned(),
            "secret".to_owned(),
        );
        let plan = credentialed_plan("http://example.invalid/owner/repo.git");
        let expectation = publication_expectation();

        let ordinary =
            SandboxEnvironmentProvider::workdir(base.path().join("ordinary")).into_provider_roles();
        let ordinary_env = ordinary
            .realizer()
            .create_unattached(&workdir_spec("ordinary-repo"))
            .await
            .unwrap();
        let ordinary_realize = ordinary_env
            .repositories()
            .realize_repository(
                &plan,
                Some(&credential),
                pc::RepositoryRealizationIntent::Initialize,
            )
            .await
            .unwrap_err();
        assert!(
            ordinary_realize
                .to_string()
                .contains("credentialed Repository effects require a container Sandbox"),
            "R1 realize: {ordinary_realize}"
        );
        let ordinary_publish = ordinary_env
            .repositories()
            .publish_repository(&plan, &expectation, Some(&credential))
            .await
            .unwrap_err();
        assert!(
            ordinary_publish
                .to_string()
                .contains("credentialed Repository effects require a container Sandbox"),
            "R1 publish: {ordinary_publish}"
        );
        ordinary_env.lifecycle().dispose().await.unwrap();

        let trusted = SandboxEnvironmentProvider::trusted_host_workdir_with_agent_stderr(
            base.path().join("trusted"),
            false,
        )
        .into_provider_roles();
        let trusted_env = trusted
            .realizer()
            .create_unattached(&workdir_spec("trusted-repo"))
            .await
            .unwrap();
        let trusted_realize = trusted_env
            .repositories()
            .realize_repository(
                &plan,
                Some(&credential),
                pc::RepositoryRealizationIntent::Initialize,
            )
            .await
            .unwrap_err();
        assert!(
            !trusted_realize
                .to_string()
                .contains("credentialed Repository effects require a container Sandbox"),
            "R2 realize must delegate into LocalSandbox transport validation: {trusted_realize}"
        );
        let trusted_publish = trusted_env
            .repositories()
            .publish_repository(&plan, &expectation, Some(&credential))
            .await
            .unwrap_err();
        assert!(
            !trusted_publish
                .to_string()
                .contains("credentialed Repository effects require a container Sandbox"),
            "R2 publish must delegate into LocalSandbox transport validation: {trusted_publish}"
        );
        trusted_env.lifecycle().dispose().await.unwrap();
    }
}
