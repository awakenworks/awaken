// @formal entrypoint sandbox_continuation.distinct_mutable_roots_share_one_retained_claim_without_aliasing
//! Pure projection of neutral bind material into Kubernetes objects.

use std::collections::BTreeMap;

use awaken_container_contract::RuntimeError;
use awaken_provisioning_contract as pc;
use awaken_sandbox_control::SandboxControlServiceKind;
use awaken_sandbox_control::{
    REPOSITORY_GIT_CREDENTIAL_SOCKET_PATH, SANDBOX_CONTROL_DIRECTORY_PATH,
};
use awaken_sandbox_control_transport::REPOSITORY_GIT_CREDENTIAL_READY_MARKER_PATH;
use k8s_openapi::api::core::v1::{
    ConfigMap, ConfigMapVolumeSource, Container, EmptyDirVolumeSource, EnvVar,
    LocalObjectReference, PersistentVolumeClaimVolumeSource, Pod, PodSecurityContext, PodSpec,
    Secret, SecretVolumeSource, Volume, VolumeMount,
};
use k8s_openapi::api::core::v1::{ContainerPort, ExecAction, Probe};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};

use super::pod_security::{egress_label, hardened_security_context};
use super::{K8sRepositoryGatewayTrust, lifecycle, live_inputs, memory, projection};
use awaken_provisioning_contract::SandboxEffectFence;
use awaken_sandbox_container::engine::{WritableRootTopology, writable_root_topology};
use awaken_sandbox_container::{BindPlan, ContainerPlan};
use awaken_worker_fleet_kubernetes::managed_names::pod_name;
use awaken_worker_fleet_kubernetes::managed_names::{
    cfg_owner_label, configmap_name, credential_secret_name,
};
use awaken_worker_fleet_kubernetes::pod_resources::pod_resources;
use awaken_worker_fleet_kubernetes::sandbox_network_labels;

pub const DEFAULT_REPOSITORY_GIT_CONTROL_PORT: u16 = 7778;
pub(super) const SANDBOX_CONTROL_CONTAINER: &str = "sandbox-control";
pub(super) const SANDBOX_CONTROL_VOLUME: &str = "sandbox-control";

/// Concrete no-secret bridge installed in one hosted Kubernetes Pod.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct K8sSandboxControlForwarder {
    image: String,
    executable: String,
    port: u16,
}

impl K8sSandboxControlForwarder {
    pub fn new(
        image: impl Into<String>,
        executable: impl Into<String>,
        port: u16,
    ) -> Result<Self, RuntimeError> {
        let image = image.into();
        let executable = executable.into();
        let image_is_pinned = image
            .rsplit_once("@sha256:")
            .is_some_and(|(repository, digest)| {
                !repository.is_empty()
                    && digest.len() == 64
                    && digest
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            });
        if image.trim() != image
            || !image_is_pinned
            || image
                .chars()
                .any(|character| character.is_whitespace() || character == '\0')
            // This executable runs inside the Linux Pod, independent of the
            // Coordinator/Worker host's native path syntax.
            || !executable.starts_with('/')
            || executable
                .chars()
                .any(|character| matches!(character, '\r' | '\n' | '\0'))
            || port == 0
        {
            return Err(RuntimeError::Backend(
                "Kubernetes Sandbox control forwarder requires a digest-pinned operator image, absolute executable, and non-zero port".into(),
            ));
        }
        Ok(Self {
            image,
            executable,
            port,
        })
    }

    pub(super) const fn port(&self) -> u16 {
        self.port
    }
}

pub(super) fn control_projection(
    forwarder: &K8sSandboxControlForwarder,
) -> (Volume, VolumeMount, Container) {
    let volume = Volume {
        name: SANDBOX_CONTROL_VOLUME.into(),
        empty_dir: Some(EmptyDirVolumeSource::default()),
        ..Default::default()
    };
    let agent_mount = VolumeMount {
        name: SANDBOX_CONTROL_VOLUME.into(),
        mount_path: SANDBOX_CONTROL_DIRECTORY_PATH.into(),
        read_only: Some(true),
        ..Default::default()
    };
    let forwarder_container = Container {
        name: SANDBOX_CONTROL_CONTAINER.into(),
        image: Some(forwarder.image.clone()),
        image_pull_policy: Some("IfNotPresent".into()),
        command: Some(vec![
            forwarder.executable.clone(),
            "control-forwarder".into(),
            "--unix".into(),
            REPOSITORY_GIT_CREDENTIAL_SOCKET_PATH.into(),
            "--listen".into(),
            format!("127.0.0.1:{}", forwarder.port),
            "--ready".into(),
            REPOSITORY_GIT_CREDENTIAL_READY_MARKER_PATH.into(),
        ]),
        ports: Some(vec![ContainerPort {
            container_port: i32::from(forwarder.port),
            name: Some(SANDBOX_CONTROL_CONTAINER.into()),
            protocol: Some("TCP".into()),
            ..Default::default()
        }]),
        volume_mounts: Some(vec![VolumeMount {
            name: SANDBOX_CONTROL_VOLUME.into(),
            mount_path: SANDBOX_CONTROL_DIRECTORY_PATH.into(),
            read_only: Some(false),
            ..Default::default()
        }]),
        // The trusted forwarder writes this generation marker only after both
        // Unix and loopback listeners bind. The same digest-pinned binary checks
        // PID+starttime through exec; no probe connects to or consumes the
        // one-exchange business port.
        readiness_probe: Some(Probe {
            exec: Some(ExecAction {
                command: Some(vec![
                    forwarder.executable.clone(),
                    "control-forwarder-ready".into(),
                    "--marker".into(),
                    REPOSITORY_GIT_CREDENTIAL_READY_MARKER_PATH.into(),
                ]),
            }),
            failure_threshold: Some(3),
            initial_delay_seconds: Some(0),
            period_seconds: Some(1),
            success_threshold: Some(1),
            timeout_seconds: Some(1),
            ..Default::default()
        }),
        security_context: Some(hardened_security_context()),
        termination_message_path: Some("/dev/termination-log".into()),
        termination_message_policy: Some("File".into()),
        ..Default::default()
    };
    (volume, agent_mount, forwarder_container)
}

/// Render the canonical demanded-control Pod shape using one validated,
/// digest-pinned operator forwarder artifact.
#[must_use]
pub fn pod_for_plan_with_control_forwarder(
    id: &str,
    plan: &ContainerPlan,
    forwarder: &K8sSandboxControlForwarder,
) -> Pod {
    build_pod_with_continuation(
        id,
        plan,
        &None,
        None,
        &[],
        None,
        None,
        Some(forwarder),
        None,
    )
}

pub(super) fn build_pod(
    id: &str,
    plan: &ContainerPlan,
    owner: &Option<OwnerReference>,
    rendezvous: Option<&str>,
    image_pull_secrets: &[String],
) -> k8s_openapi::api::core::v1::Pod {
    build_pod_with_continuation(
        id,
        plan,
        owner,
        rendezvous,
        image_pull_secrets,
        None,
        None,
        None,
        None,
    )
}

/// Render the ordinary Pod shape. A demanded control service must use the
/// explicit operator-forwarder projection instead of silently omitting it.
#[must_use]
pub fn pod_for_plan(id: &str, plan: &ContainerPlan) -> k8s_openapi::api::core::v1::Pod {
    assert!(
        plan.control_services.is_empty(),
        "pod_for_plan cannot omit a demanded Sandbox control forwarder"
    );
    build_pod(id, plan, &None, None, &[])
}

impl super::K8sRuntime {
    pub(super) fn pod(&self, id: &str, plan: &ContainerPlan) -> k8s_openapi::api::core::v1::Pod {
        self.pod_for_effect(id, plan, None)
    }
}

pub(super) const CONFIGMAP_KEY: &str = "content";
pub(super) const CONTINUATION_VOLUME: &str = "continuation-state";

pub(super) fn append_writable_and_cache_volumes(
    plan: &ContainerPlan,
    continuation_claim: Option<&str>,
    volumes: &mut Vec<Volume>,
    agent_mounts: &mut Vec<VolumeMount>,
) {
    let writable = awaken_sandbox_container::engine::writable_dirs(plan);
    if let Some(claim_name) = continuation_claim {
        volumes.push(Volume {
            name: CONTINUATION_VOLUME.to_owned(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: claim_name.to_owned(),
                read_only: Some(false),
            }),
            ..Default::default()
        });
    }
    for (index, directory) in writable.into_iter().enumerate() {
        match writable_root_topology(continuation_claim.is_some(), index) {
            WritableRootTopology::Retained {
                claim_slot,
                subpath_slot,
            } => {
                debug_assert_eq!(claim_slot, 0);
                let subpath = format!("root-{subpath_slot}");
                // Kubelet safely creates missing subPath directories using the
                // volume's fsGroup permissions before mounting this container.
                agent_mounts.push(VolumeMount {
                    name: CONTINUATION_VOLUME.to_owned(),
                    mount_path: directory,
                    sub_path: Some(subpath),
                    read_only: Some(false),
                    ..Default::default()
                });
            }
            WritableRootTopology::Ephemeral { volume_slot } => {
                let name = format!("rw-{volume_slot}");
                volumes.push(Volume {
                    name: name.clone(),
                    empty_dir: Some(EmptyDirVolumeSource::default()),
                    ..Default::default()
                });
                agent_mounts.push(VolumeMount {
                    name,
                    mount_path: directory,
                    ..Default::default()
                });
            }
        }
    }
    for (index, bind) in plan.binds.iter().enumerate() {
        let Some(claim) = bind
            .source_ref
            .strip_prefix(awaken_sandbox_container::engine::PVC_BIND_REF_PREFIX)
        else {
            continue;
        };
        let name = format!("cache-{index}");
        volumes.push(Volume {
            name: name.clone(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: claim.to_owned(),
                read_only: Some(bind.read_only),
            }),
            ..Default::default()
        });
        agent_mounts.push(VolumeMount {
            name,
            mount_path: bind.mount_path.clone(),
            read_only: Some(bind.read_only),
            ..Default::default()
        });
    }
}

pub(super) fn content_binds(plan: &ContainerPlan) -> Vec<&BindPlan> {
    plan.binds
        .iter()
        .filter(|bind| bind.content.is_some() || bind.content_bytes.is_some())
        .collect()
}

pub(super) fn credential_binds(plan: &ContainerPlan) -> Vec<&BindPlan> {
    plan.binds
        .iter()
        .filter(|bind| bind.secret_content.is_some())
        .collect()
}

pub(super) fn credential_key(bind: &BindPlan) -> &str {
    bind.credential_file_path
        .as_deref()
        .and_then(|path| path.rsplit('/').next())
        .filter(|name| !name.is_empty())
        .unwrap_or(CONFIGMAP_KEY)
}

pub(super) fn build_configmap(
    id: &str,
    index: usize,
    content: Option<&str>,
    content_bytes: Option<&[u8]>,
    owner: &Option<OwnerReference>,
) -> ConfigMap {
    let mut labels = BTreeMap::new();
    labels.insert("app".to_string(), "awaken-sandbox".to_string());
    labels.insert("awaken-cfg-owner".to_string(), cfg_owner_label(id));
    let (data, binary_data) = match (content, content_bytes) {
        (Some(text), _) => (
            Some(BTreeMap::from([(
                CONFIGMAP_KEY.to_string(),
                text.to_string(),
            )])),
            None,
        ),
        (None, Some(bytes)) => (
            None,
            Some(BTreeMap::from([(
                CONFIGMAP_KEY.to_string(),
                k8s_openapi::ByteString(bytes.to_vec()),
            )])),
        ),
        (None, None) => (Some(BTreeMap::new()), None),
    };
    ConfigMap {
        metadata: ObjectMeta {
            name: Some(configmap_name(id, index)),
            labels: Some(labels),
            owner_references: owner.clone().map(|reference| vec![reference]),
            ..Default::default()
        },
        data,
        binary_data,
        immutable: Some(true),
    }
}

pub(super) fn build_credential_secret(
    id: &str,
    index: usize,
    key: &str,
    bytes: &[u8],
    owner: &Option<OwnerReference>,
) -> Secret {
    let mut labels = BTreeMap::new();
    labels.insert("app".to_string(), "awaken-sandbox".to_string());
    labels.insert("awaken-cfg-owner".to_string(), cfg_owner_label(id));
    Secret {
        metadata: ObjectMeta {
            name: Some(credential_secret_name(id, index)),
            labels: Some(labels),
            owner_references: owner.clone().map(|reference| vec![reference]),
            ..Default::default()
        },
        immutable: Some(true),
        data: Some(BTreeMap::from([(
            key.to_string(),
            k8s_openapi::ByteString(bytes.to_vec()),
        )])),
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_pod_with_continuation(
    id: &str,
    plan: &ContainerPlan,
    owner: &Option<OwnerReference>,
    rendezvous: Option<&str>,
    image_pull_secrets: &[String],
    continuation_claim: Option<&str>,
    effect_fence: Option<&SandboxEffectFence>,
    sandbox_control_forwarder: Option<&K8sSandboxControlForwarder>,
    repository_gateway_trust: Option<&K8sRepositoryGatewayTrust>,
) -> Pod {
    assert!(
        plan.control_services.is_empty() || sandbox_control_forwarder.is_some(),
        "a demanded Sandbox control service requires an installed trusted forwarder"
    );
    {
        let mut agent_env: Vec<EnvVar> = plan
            .env
            .iter()
            .map(|(k, v)| EnvVar {
                name: k.clone(),
                value: Some(v.clone()),
                value_from: None,
            })
            .collect();
        if let Some(trust) = repository_gateway_trust
            && plan.env.iter().any(|(key, _)| key == "HTTPS_PROXY")
        {
            agent_env.retain(|variable| variable.name != "NO_PROXY");
            agent_env.push(EnvVar {
                name: "NO_PROXY".into(),
                value: Some(format!("localhost,127.0.0.1,{}", trust.host)),
                value_from: None,
            });
        }
        if let Some(addr) = rendezvous {
            agent_env.push(EnvVar {
                name: "AWAKEN_ACP_RENDEZVOUS".into(),
                value: Some(addr.to_string()),
                value_from: None,
            });
        }

        // Each Memory store uses one authoritative host-side mounter. Its bounded
        // snapshot is streamed by a runtime-only projector into a pod-scoped
        // emptyDir before create returns; disposal reads that exact tree back and
        // lets the retained mounter perform the canonical CAS harvest. The Pod
        // receives neither a second Memory database nor Resource-authority credentials.
        let mut volumes: Vec<Volume> = Vec::new();
        let mut agent_mounts: Vec<VolumeMount> = Vec::new();
        if let Some(trust) = repository_gateway_trust {
            volumes.push(Volume {
                name: "repository-gateway-trust".into(),
                secret: Some(SecretVolumeSource {
                    secret_name: Some(trust.ca_secret_name.clone()),
                    items: Some(vec![k8s_openapi::api::core::v1::KeyToPath {
                        key: trust.ca_secret_key.clone(),
                        path: "ca.crt".into(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            });
            agent_mounts.push(VolumeMount {
                name: "repository-gateway-trust".into(),
                mount_path: awaken_container_contract::REPOSITORY_GATEWAY_CA_PATH
                    .strip_suffix("/ca.crt")
                    .expect("Repository CA path has one file component")
                    .into(),
                read_only: Some(true),
                ..Default::default()
            });
        }
        let mut sidecars: Vec<Container> = Vec::new();
        let mut init_containers: Vec<Container> = Vec::new();
        let mut memory_projector_mounts = Vec::new();
        for (i, mm) in plan.memory_mounts.iter().enumerate() {
            let vol = format!("mem-{i}");
            volumes.push(Volume {
                name: vol.clone(),
                empty_dir: Some(EmptyDirVolumeSource::default()),
                ..Default::default()
            });
            agent_mounts.push(VolumeMount {
                name: vol.clone(),
                mount_path: mm.mount_path.clone(),
                read_only: Some(mm.access == pc::MountAccess::ReadOnly),
                ..Default::default()
            });
            memory_projector_mounts.push(VolumeMount {
                name: vol,
                mount_path: format!("/memory/{i}"),
                ..Default::default()
            });
        }
        if !memory_projector_mounts.is_empty() {
            let effect_fence = effect_fence.expect(
                "canonical Kubernetes Memory projection requires an Environment effect fence",
            );
            memory_projector_mounts.push(VolumeMount {
                name: projection::PROJECTION_VOLUME.into(),
                mount_path: projection::PROJECTION_ROOT.into(),
                read_only: Some(true),
                ..Default::default()
            });
            sidecars.push(Container {
                name: memory::PROJECTOR.into(),
                image: Some(plan.image.clone()),
                command: Some(projection::projector_keepalive_command(effect_fence)),
                env: Some(vec![EnvVar {
                    name: projection::PROJECTION_FENCE_ENV.into(),
                    value: Some(projection::projection_fence_value(effect_fence)),
                    value_from: None,
                }]),
                volume_mounts: Some(memory_projector_mounts),
                security_context: Some(hardened_security_context()),
                ..Default::default()
            });
        }

        append_writable_and_cache_volumes(
            plan,
            continuation_claim,
            &mut volumes,
            &mut agent_mounts,
        );
        live_inputs::append_projection(
            plan,
            effect_fence,
            &mut volumes,
            &mut agent_mounts,
            &mut sidecars,
        );
        if plan
            .control_services
            .contains(&SandboxControlServiceKind::RepositoryGitCredential)
            && let Some(forwarder) = sandbox_control_forwarder
        {
            let (volume, agent_mount, forwarder_container) = control_projection(forwarder);
            volumes.push(volume);
            agent_mounts.push(agent_mount);
            sidecars.push(forwarder_container);
        }

        // Inline content has no host path a Pod can bind, so every item is backed by
        // a ConfigMap created alongside the Pod, except Managed Files whose initial
        // and later generations share the runtime-owned live projector. Other paths
        // keep the exact read-only subPath projection used by bwrap parity.
        for (i, bind) in content_binds(plan).iter().enumerate() {
            if awaken_sandbox_container::engine::manages_live_input(bind) {
                continue;
            }
            let vol = format!("cfg-{i}");
            volumes.push(Volume {
                name: vol.clone(),
                config_map: Some(ConfigMapVolumeSource {
                    name: configmap_name(id, i),
                    ..Default::default()
                }),
                ..Default::default()
            });
            agent_mounts.push(VolumeMount {
                name: vol,
                mount_path: bind.mount_path.clone(),
                sub_path: Some(CONFIGMAP_KEY.to_string()),
                read_only: Some(bind.read_only),
                ..Default::default()
            });
        }

        // A Kubernetes Secret volume is immutable/read-only. Seed each native OAuth
        // credential into a pod-scoped writable emptyDir in an init container, then
        // mount that config directory at the CLI's native home. The worker harvests it via the
        // exec subresource before terminating the agent and writes it back to the broker.
        for (i, bind) in credential_binds(plan).iter().enumerate() {
            let seed_vol = format!("credential-seed-{i}");
            if bind.credential_file_path.is_none() {
                volumes.push(Volume {
                    name: seed_vol.clone(),
                    secret: Some(SecretVolumeSource {
                        secret_name: Some(credential_secret_name(id, i)),
                        default_mode: Some(0o440),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                agent_mounts.push(VolumeMount {
                    name: seed_vol,
                    mount_path: bind.mount_path.clone(),
                    sub_path: Some(credential_key(bind).to_string()),
                    read_only: Some(true),
                    ..Default::default()
                });
                continue;
            }
            let writable_vol = format!("credential-rw-{i}");
            volumes.push(Volume {
                name: seed_vol.clone(),
                secret: Some(SecretVolumeSource {
                    secret_name: Some(credential_secret_name(id, i)),
                    default_mode: Some(0o400),
                    ..Default::default()
                }),
                ..Default::default()
            });
            volumes.push(Volume {
                name: writable_vol.clone(),
                empty_dir: Some(EmptyDirVolumeSource::default()),
                ..Default::default()
            });
            init_containers.push(Container {
                name: format!("credential-init-{i}"),
                image: Some(plan.image.clone()),
                command: Some(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "cp -a /seed/. /writable/ && chmod 600 /writable/*".into(),
                ]),
                volume_mounts: Some(vec![
                    VolumeMount {
                        name: seed_vol,
                        mount_path: "/seed".into(),
                        read_only: Some(true),
                        ..Default::default()
                    },
                    VolumeMount {
                        name: writable_vol.clone(),
                        mount_path: "/writable".into(),
                        ..Default::default()
                    },
                ]),
                security_context: Some(hardened_security_context()),
                ..Default::default()
            });
            agent_mounts.push(VolumeMount {
                name: writable_vol,
                mount_path: bind.mount_path.clone(),
                read_only: Some(false),
                ..Default::default()
            });
        }

        let agent_command = projection::agent_command(&plan.command, effect_fence);
        let mut containers = vec![Container {
            name: "agent".into(),
            image: Some(plan.image.clone()),
            // Session environment: PID 1 keeps the namespaces alive; attempt agents
            // are attached exec processes created by `spawn_agent`.
            command: Some(agent_command),
            env: Some(agent_env),
            // Enforce the advertised resource caps as the container's limits.
            resources: pod_resources(&plan.requests, &plan.limits),
            volume_mounts: (!agent_mounts.is_empty()).then_some(agent_mounts),
            // Harden the untrusted agent: no privilege escalation, all caps dropped.
            security_context: Some(hardened_security_context()),
            ..Default::default()
        }];
        containers.extend(sidecars);

        // Label the Pod with its egress posture so a platform-managed NetworkPolicy
        // selects and enforces it (deny-all-except-proxy/DNS for `restricted`). The
        // per-cluster NetworkPolicy holds the real proxy/DNS addresses; the adapter
        // only declares the posture — it does not invent IPs it doesn't have.
        let labels = sandbox_network_labels(Some(egress_label(&plan.network)));

        Pod {
            metadata: ObjectMeta {
                name: Some(pod_name(id)),
                labels: Some(labels),
                // native GC: the platform reaps this Pod when the owner is deleted.
                owner_references: owner.clone().map(|o| vec![o]),
                ..Default::default()
            },
            spec: Some(PodSpec {
                init_containers: (!init_containers.is_empty()).then_some(init_containers),
                containers,
                volumes: (!volumes.is_empty()).then_some(volumes),
                security_context: Some(PodSecurityContext {
                    fs_group: Some(awaken_sandbox_container::engine::SANDBOX_EXECUTION_ID),
                    ..Default::default()
                }),
                // a finished agent Pod is reaped, not looped.
                restart_policy: Some("Never".into()),
                // Disposable child/probe environments have no continuity to flush.
                // Make their canonical Pod deletion complete inside the bounded
                // provider-disposal contract; retained Sessions keep Kubernetes'
                // normal graceful-termination default.
                termination_grace_period_seconds: lifecycle::termination_grace_period(
                    plan.filesystem_continuity,
                ),
                // The untrusted agent must NOT reach the kube API (no SA token): its
                // only control-plane channel is the ACP data channel, nothing else.
                automount_service_account_token: Some(false),
                enable_service_links: Some(false),
                image_pull_secrets: (!image_pull_secrets.is_empty()).then(|| {
                    image_pull_secrets
                        .iter()
                        .map(|name| LocalObjectReference { name: name.clone() })
                        .collect()
                }),
                host_aliases: repository_gateway_trust.map(|trust| {
                    vec![k8s_openapi::api::core::v1::HostAlias {
                        hostnames: Some(vec![trust.host.clone()]),
                        ip: trust.address.to_string(),
                    }]
                }),
                ..Default::default()
            }),
            status: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use awaken_provisioning_contract as pc;

    use super::*;
    use awaken_sandbox_container::{ContainerPlan, NetworkMode, RootfsPlan};

    #[test]
    fn cache_volume_projects_the_exact_existing_pvc() {
        // FMECA: F1 K8s ignores a CacheVolume bind (S7 O5 D3, RPN105);
        // F2 node hostPath is substituted for a portable claim (S9 O3 D4,
        // RPN108); F3 read-only intent is lost (S8 O2 D3, RPN48). The provider
        // resolves CacheVolume to a namespaced PVC reference before this pure
        // Pod projection; no second cache implementation exists here.
        // Cause graph: C1=PVC reference present; C2=read-only; C3=ordinary bind.
        // Effects: E1=PVC volume+mount; E2=read-only preserved; E3=no PVC.
        // | Rule | C1 | C2 | C3 | Effect |
        // | K1   | 1  | 1  | 0  | E1,E2  |
        // | K2   | 0  | -  | 1  | E3     |
        let plan = ContainerPlan {
            image: "agent:1".into(),
            command: vec!["sleep".into(), "30".into()],
            env: Vec::new(),
            control_services: Default::default(),
            packages: Default::default(),
            binds: vec![awaken_sandbox_container::BindPlan {
                source_ref: format!(
                    "{}build-cache-v7",
                    awaken_sandbox_container::engine::PVC_BIND_REF_PREFIX
                ),
                mount_path: "/workspace/.cache/build".into(),
                read_only: true,
                content: None,
                content_bytes: None,
                secret_content: None,
                secret_writeback: false,
                credential_file_path: None,
            }],
            outputs_volume: "/mnt/session/outputs".into(),
            network: NetworkMode::Open,
            egress_identity: Default::default(),
            requests: pc::ResourceRequests::default(),
            limits: pc::ResourceLimits::default(),
            filesystem_continuity: pc::FilesystemContinuity::Retained,
            memory_mounts: Vec::new(),
            rootfs: RootfsPlan::HostUserland,
        };
        let mut volumes = Vec::new();
        let mut mounts = Vec::new();
        append_writable_and_cache_volumes(&plan, None, &mut volumes, &mut mounts);
        let volume = volumes
            .iter()
            .find(|volume| volume.persistent_volume_claim.is_some())
            .expect("K1 PVC volume");
        assert_eq!(
            volume.persistent_volume_claim.as_ref().unwrap().claim_name,
            "build-cache-v7",
            "K1"
        );
        let mount = mounts
            .iter()
            .find(|mount| mount.name == volume.name)
            .expect("K1 PVC mount");
        assert_eq!(mount.mount_path, "/workspace/.cache/build", "K1");
        assert_eq!(mount.read_only, Some(true), "K1/K2");
    }

    fn plan_with_command(command: Vec<String>) -> ContainerPlan {
        ContainerPlan {
            image: "sandbox:1".into(),
            command,
            env: Vec::new(),
            control_services: Default::default(),
            packages: Default::default(),
            binds: Vec::new(),
            outputs_volume: "/mnt/session/outputs".into(),
            network: NetworkMode::Open,
            egress_identity: Default::default(),
            requests: pc::ResourceRequests::default(),
            limits: pc::ResourceLimits::default(),
            filesystem_continuity: pc::FilesystemContinuity::Ephemeral,
            memory_mounts: Vec::new(),
            rootfs: RootfsPlan::Image("sandbox:1".into()),
        }
    }

    #[test]
    fn agent_command_projection_decision_table_unifies_fenced_and_unfenced_tini_contract() {
        /* Exhaustive 2 x 6 decision table:
         *   effect_fence in {None, Some}
         *   x command in {
         *       C1: canonical resident Hand (--listen 127.0.0.1:7777),
         *       C2: canonical resident Hand (--unix /rv/hand.sock),
         *       C3: non-canonical fixture (sleep 30),
         *       C4: non-canonical keepalive (/bin/sh -c ...),
         *       C5: already tini-prefixed command (idempotency guard: no double-wrap),
         *       C6: empty command [],
         *     }
         * Effects:
         *   E1: effect_fence=None + canonical => ["/usr/bin/tini", "--", command...]
         *   E2: effect_fence=None + non-canonical/empty => command unchanged
         *   E3: effect_fence=Some + canonical => projection-gate ending with `exec /usr/bin/tini -- "$@"` + command
         *   E4: effect_fence=Some + non-canonical/empty => projection-gate ending with `exec "$@"` + command
         */
        let fence =
            SandboxEffectFence::new("op-dt", "owner-dt", "rt-dt", 1, u64::MAX).expect("fence");
        let expected_hash = projection::projection_fence_value(&fence);
        let hand_listen = vec![
            "/usr/local/bin/awaken-sandbox".to_string(),
            "hand".to_string(),
            "--listen".to_string(),
            "127.0.0.1:7777".to_string(),
        ];
        let hand_unix = vec![
            "/usr/local/bin/awaken-sandbox".to_string(),
            "hand".to_string(),
            "--unix".to_string(),
            "/rv/hand.sock".to_string(),
        ];
        let fixture = vec!["sleep".to_string(), "30".to_string()];
        let keepalive = awaken_sandbox_container::engine::environment_keepalive_command();
        let already_tini = vec![
            "/usr/bin/tini".to_string(),
            "--".to_string(),
            "/usr/local/bin/awaken-sandbox".to_string(),
            "hand".to_string(),
            "--listen".to_string(),
            "127.0.0.1:7777".to_string(),
        ];
        let empty: Vec<String> = Vec::new();

        let cases: [(&str, &Vec<String>, bool); 6] = [
            ("C1_canonical_listen", &hand_listen, true),
            ("C2_canonical_unix", &hand_unix, true),
            ("C3_fixture", &fixture, false),
            ("C4_keepalive", &keepalive, false),
            ("C5_already_tini", &already_tini, false),
            ("C6_empty", &empty, false),
        ];

        for (label, command, is_canonical) in cases {
            let plan = plan_with_command(command.clone());

            // Unfenced path: build_pod_with_continuation(..., None, ...) AND public pod_for_plan
            let unfenced_pod = build_pod_with_continuation(
                "unfenced-dt",
                &plan,
                &None,
                None,
                &[],
                None,
                None,
                None,
                None,
            );
            let unfenced_cmd = unfenced_pod.spec.as_ref().expect("spec").containers[0]
                .command
                .as_ref()
                .expect("agent command");
            let public_pod = pod_for_plan("unfenced-dt", &plan);
            assert_eq!(
                public_pod.spec.as_ref().unwrap().containers[0]
                    .command
                    .as_ref(),
                Some(unfenced_cmd),
                "{label}: pod_for_plan must match build_pod_with_continuation"
            );
            if is_canonical {
                let mut expected = vec!["/usr/bin/tini".to_string(), "--".to_string()];
                expected.extend(command.iter().cloned());
                assert_eq!(unfenced_cmd, &expected, "{label}/E1 unfenced canonical");
            } else {
                assert_eq!(unfenced_cmd, command, "{label}/E2 unfenced non-canonical");
            }

            // Fenced path: build_pod_with_continuation(..., Some(&fence), ...)
            let fenced_pod = build_pod_with_continuation(
                "fenced-dt",
                &plan,
                &None,
                None,
                &[],
                None,
                Some(&fence),
                None,
                None,
            );
            let fenced_cmd = fenced_pod.spec.as_ref().expect("spec").containers[0]
                .command
                .as_ref()
                .expect("agent command");
            assert_eq!(fenced_cmd[0..2], ["/bin/sh", "-ec"], "{label} gate shell");
            assert_eq!(
                fenced_cmd[3], "awaken-projection-gate",
                "{label} gate argv0"
            );
            assert_eq!(fenced_cmd[4], expected_hash, "{label} gate fence hash");
            assert_eq!(
                &fenced_cmd[5..],
                command.as_slice(),
                "{label} trailing argv"
            );
            if is_canonical {
                assert!(
                    fenced_cmd[2].ends_with("shift; exec /usr/bin/tini -- \"$@\""),
                    "{label}/E3 fenced canonical must exec tini"
                );
            } else {
                assert!(
                    fenced_cmd[2].ends_with("shift; exec \"$@\""),
                    "{label}/E4 fenced non-canonical must not inject tini"
                );
                assert!(
                    !fenced_cmd[2].contains("/usr/bin/tini"),
                    "{label}/E4 fenced non-canonical must not reference tini"
                );
            }
        }
    }

    #[tokio::test]
    async fn unfenced_pod_projection_satisfies_resident_hand_quiescence_pid1_contract() {
        /* Cross-crate contract proof:
         * Feeds the EXACT `spec.containers[0].command` emitted by `pod_projection`
         * (for both `--listen` and `--unix`, across `build_pod_with_continuation`,
         * `pod_for_plan`, `pod_for_plan_with_control_forwarder`, and `K8sRuntime::pod`)
         * directly into the real `/proc/1/exe` + `/proc/1/cmdline` validation block
         * extracted from `awaken_sandbox_container::exec_attempts::resident_hand_quiescence_command`.
         *
         * Also executes the historical buggy unfenced argv (without `/usr/bin/tini --`)
         * against the exact same script to prove it reproduces `exit 125`.
         */
        let quiesce = awaken_sandbox_container::test_support::resident_hand_quiescence_command(
            "/usr/local/bin/awaken-sandbox",
        );
        assert_eq!(quiesce.argv[0..2], ["sh", "-ec"]);
        assert_eq!(quiesce.argv[3], "awaken-resident-quiescence");
        assert_eq!(quiesce.argv[4], "/usr/local/bin/awaken-sandbox");

        let full_script = &quiesce.argv[2];
        let start = full_script
            .find("hand_bin=$1\n")
            .expect("quiescence script binds hand_bin=$1");
        let end = full_script
            .find("\npid=1; read_identity || exit 125; init_start=$current_start")
            .expect("quiescence script validates PID 1 before reading init_start");
        let pid1_preamble = &full_script[start..end];
        let adapted = format!(
            "{}\nprintf '%s|%s' \"$expected_mode\" \"$expected_endpoint\"",
            pid1_preamble
                .replace("$(readlink /proc/1/exe)", "\"$MOCK_INIT_EXE\"")
                .replace("/proc/1/cmdline", "\"$MOCK_CMDLINE\"")
        );

        let run_pid1_check = |pid1_argv: &[String]| -> (Option<i32>, String) {
            let tmp = tempfile::tempdir().expect("tempdir");
            let cmdline_path = tmp.path().join("cmdline");
            let mut raw = Vec::new();
            for arg in pid1_argv {
                raw.extend_from_slice(arg.as_bytes());
                raw.push(0);
            }
            std::fs::write(&cmdline_path, raw).expect("write mock cmdline");
            let out = std::process::Command::new(&quiesce.argv[0])
                .args(["-ec", &adapted, &quiesce.argv[3], &quiesce.argv[4]])
                .env(
                    "MOCK_INIT_EXE",
                    pid1_argv.first().map_or("", String::as_str),
                )
                .env("MOCK_CMDLINE", &cmdline_path)
                .output()
                .expect("execute quiescence PID-1 contract check");
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
            )
        };

        let fence =
            SandboxEffectFence::new("op-contract", "owner-c", "rt-c", 2, u64::MAX).expect("fence");
        let runtime = crate::K8sRuntime::for_test("127.0.0.1:1".parse().unwrap());
        let forwarder = K8sSandboxControlForwarder::new(
            format!("registry.test/awaken-sandbox@sha256:{}", "a".repeat(64)),
            "/usr/local/bin/awaken-sandbox",
            DEFAULT_REPOSITORY_GIT_CONTROL_PORT,
        )
        .unwrap();

        for (mode, endpoint) in [("--listen", "127.0.0.1:7777"), ("--unix", "/rv/hand.sock")] {
            let raw_hand_cmd = vec![
                "/usr/local/bin/awaken-sandbox".to_string(),
                "hand".to_string(),
                mode.to_string(),
                endpoint.to_string(),
            ];
            let plan = plan_with_command(raw_hand_cmd.clone());

            // Every unfenced Pod projection entry point must emit the exact 6-arg tini shape.
            let unfenced_pod = pod_for_plan("probe-pod", &plan);
            let runtime_pod = runtime.pod("restore-pod", &plan);
            let mut control_plan = plan.clone();
            control_plan
                .control_services
                .insert(SandboxControlServiceKind::RepositoryGitCredential);
            let control_pod =
                pod_for_plan_with_control_forwarder("control-pod", &control_plan, &forwarder);

            for (source, pod) in [
                ("pod_for_plan", &unfenced_pod),
                ("K8sRuntime::pod", &runtime_pod),
                ("pod_for_plan_with_control_forwarder", &control_pod),
            ] {
                let cmd = pod.spec.as_ref().unwrap().containers[0]
                    .command
                    .as_ref()
                    .unwrap();
                assert_eq!(cmd.len(), 6, "{source} ({mode}) must emit 6 argv elements");
                assert_eq!(cmd[0], "/usr/bin/tini", "{source} ({mode}) $1");
                assert_eq!(cmd[1], "--", "{source} ({mode}) $2");
                assert_eq!(
                    cmd[2], "/usr/local/bin/awaken-sandbox",
                    "{source} ({mode}) $3"
                );
                assert_eq!(cmd[3], "hand", "{source} ({mode}) $4");
                assert_eq!(cmd[4], mode, "{source} ({mode}) $5");
                assert_eq!(cmd[5], endpoint, "{source} ({mode}) $6");

                let (code, stdout) = run_pid1_check(cmd);
                assert_eq!(
                    code,
                    Some(0),
                    "{source} ({mode}) must satisfy resident_hand_quiescence_command PID-1 check"
                );
                assert_eq!(stdout, format!("{mode}|{endpoint}"), "{source} ({mode})");
            }

            // Parity check: fenced projection after gate `exec /usr/bin/tini -- "$@"` yields
            // the IDENTICAL 6-element PID-1 argv as unfenced projection.
            let fenced_pod = build_pod_with_continuation(
                "fenced-pod",
                &plan,
                &None,
                None,
                &[],
                None,
                Some(&fence),
                None,
                None,
            );
            let fenced_cmd = fenced_pod.spec.as_ref().unwrap().containers[0]
                .command
                .as_ref()
                .unwrap();
            assert!(fenced_cmd[2].ends_with("shift; exec /usr/bin/tini -- \"$@\""));
            let mut post_exec_pid1 = vec!["/usr/bin/tini".to_string(), "--".to_string()];
            post_exec_pid1.extend(fenced_cmd[5..].iter().cloned());
            assert_eq!(
                &post_exec_pid1,
                unfenced_pod.spec.as_ref().unwrap().containers[0]
                    .command
                    .as_ref()
                    .unwrap(),
                "({mode}) fenced post-exec PID-1 argv and unfenced PID-1 argv must be identical"
            );
            let (fenced_code, fenced_out) = run_pid1_check(&post_exec_pid1);
            assert_eq!(fenced_code, Some(0), "({mode}) fenced post-exec PID-1");
            assert_eq!(fenced_out, format!("{mode}|{endpoint}"));

            // Negative witness: legacy buggy unfenced command WITHOUT `/usr/bin/tini --`
            // fails the exact same script with exit 125.
            let (legacy_code, _) = run_pid1_check(&raw_hand_cmd);
            assert_eq!(
                legacy_code,
                Some(125),
                "({mode}) bare awaken-sandbox as PID 1 must fail quiescence with exit 125"
            );
        }

        // Negative controls for invalid mode & non-canonical fixture under the quiescence contract
        let (bad_mode_code, _) = run_pid1_check(&[
            "/usr/bin/tini".into(),
            "--".into(),
            "/usr/local/bin/awaken-sandbox".into(),
            "hand".into(),
            "--stdio".into(),
            "-".into(),
        ]);
        assert_eq!(
            bad_mode_code,
            Some(125),
            "non-listen/unix mode must exit 125"
        );
        let (fixture_code, _) = run_pid1_check(&["sleep".into(), "30".into()]);
        assert_eq!(fixture_code, Some(125), "fixture command must exit 125");
    }
}
