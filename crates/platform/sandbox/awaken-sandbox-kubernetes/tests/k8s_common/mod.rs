use awaken_provisioning_contract as pc;
use awaken_sandbox_container::ContainerHandleCodec as _;

// Some live test binaries only consume the clock and disposal helpers.
#[allow(dead_code)]
pub(crate) mod joined_create;

pub(crate) fn fixture_image() -> String {
    std::env::var("AWAKEN_K8S_FIXTURE_IMAGE").unwrap_or_else(|_| "awaken-bb:1".to_string())
}

/// The repository-owned live runner exports the exact digest after accepting
/// the current Sandbox image. A tag is never substituted for this control role.
pub(crate) fn control_image() -> String {
    std::env::var("AWAKEN_K8S_CONTROL_IMAGE")
        .expect("live control qualification requires a digest-pinned operator image")
}

/// Every live Kubernetes fixture uses the Worker-owned process clock. The
/// production constructor deliberately has no default clock and rejects a
/// fenced effect until composition installs one; tests must make that same
/// installation before exercising physical lifecycle behavior.
pub(crate) async fn connect_with_clock(
    namespace: &str,
    address: std::net::SocketAddr,
) -> Result<awaken_sandbox_kubernetes::K8sRuntime, awaken_container_contract::RuntimeError> {
    awaken_sandbox_kubernetes::K8sRuntime::connect(namespace, address)
        .await
        .map(|runtime| runtime.with_clock(awaken_time::system_clock()))
}

pub(crate) fn container_environment(image: String) -> pc::EnvironmentKind {
    pc::EnvironmentKind::Image { reference: image }
}

// The provider owns the disposal-authorization fixture every engine uses.
#[path = "../../../awaken-sandbox-container/tests/common/disposal.rs"]
pub(crate) mod disposal;
pub(crate) use disposal::{disposal_authorization, effect_fence};

pub(crate) fn spec_with_command(
    scope: &str,
    image: String,
    command: Vec<String>,
) -> pc::SandboxSpec {
    pc::SandboxSpec {
        process_tree_supervision: false,
        scope: scope.into(),
        isolation: pc::IsolationClass::Container,
        environment: Some(container_environment(image)),
        command,
        deny_tool_egress: false,
        mounts: Vec::new(),
        env: Vec::new(),
        packages: Default::default(),
        network: pc::NetworkPolicy::Unrestricted,
        outputs_path: "/mnt/session/outputs".into(),
        requests: Default::default(),
        limits: pc::ResourceLimits::default(),
        filesystem_continuity: pc::FilesystemContinuity::Retained,
        control_services: Default::default(),
        lease_ttl_secs: None,
    }
}

pub(crate) fn container_id(handle: &pc::SandboxHandle) -> String {
    handle
        .container_payload()
        .expect("Kubernetes fixture emits a typed container handle")
        .container_id
        .clone()
}

/// In-container observation run before a test injects `kill -TERM 1` into a
/// fenced Session Pod's `agent` container.
///
/// A fenced create returns once the projection marker is written, but the
/// agent's PID 1 is still the projection gate until its next 100 ms marker
/// poll execs the declared keepalive. The gate installs no TERM handler, and
/// the kernel discards a handler-less signal sent to a PID-namespace init from
/// inside that namespace, so a TERM landing in that window is lost and the Pod
/// never terminates. Decision table: C1 PID 1 catches SIGTERM (bit 14 of
/// `/proc/1/status` SigCgt, set by the keepalive's `trap` and absent from the
/// gate) -> exit 0, and the keepalive never re-execs, so the fact still holds
/// when the fault is sent; C2 not yet caught -> poll again; C3 30 s without C1
/// -> exit 3 before any fault, which the caller asserts. Only shell builtins and
/// `sleep` are used, the same tools the gate itself requires of the image.
#[allow(dead_code)] // This shared fixture module is compiled by multiple test binaries.
pub(crate) const AWAIT_PID1_CATCHES_TERM: [&str; 3] = [
    "sh",
    "-c",
    "attempt=0; \
     while [ \"$attempt\" -lt 600 ]; do \
       mask=; \
       while read -r key value; do [ \"$key\" = SigCgt: ] && mask=$value; done < /proc/1/status; \
       [ -n \"$mask\" ] && [ $(( 0x$mask >> 14 & 1 )) -eq 1 ] && exit 0; \
       attempt=$((attempt + 1)); \
       sleep 0.05; \
     done; \
     exit 3",
];

/// Hold/release only a test-owned finalizer. Preserve production finalizers and
/// fence the patch against concurrent metadata changes; this is never cleanup.
#[allow(dead_code)] // This shared fixture module is compiled by multiple test binaries.
pub(crate) async fn set_test_finalizer<K>(
    api: &kube::Api<K>,
    name: &str,
    finalizer: &str,
    hold: bool,
) where
    K: Clone + std::fmt::Debug + serde::de::DeserializeOwned + kube::Resource<DynamicType = ()>,
{
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut observed = api.get(name).await.expect("read test barrier object");
        let uid = observed
            .meta()
            .uid
            .clone()
            .expect("test barrier object UID");
        for attempt in 0..8 {
            assert_eq!(
                observed.meta().uid.as_ref(),
                Some(&uid),
                "test barrier object was replaced"
            );
            let version = observed
                .meta()
                .resource_version
                .as_ref()
                .expect("test barrier object version");
            let current = observed.meta().finalizers.clone().unwrap_or_default();
            let mut finalizers = current.clone();
            finalizers.retain(|value| value != finalizer);
            if hold {
                finalizers.push(finalizer.into());
            }
            if finalizers == current {
                return;
            }
            match api
                .patch(
                    name,
                    &kube::api::PatchParams::default(),
                    &kube::api::Patch::Merge(serde_json::json!({"metadata": {
                        "uid": uid,
                        "resourceVersion": version,
                        "finalizers": finalizers
                    }})),
                )
                .await
            {
                Ok(_) => return,
                Err(kube::Error::Api(error)) if error.code == 409 && attempt < 7 => {
                    // A storage/Pod controller may publish metadata between GET
                    // and PATCH. Rebase only this barrier onto the same UID;
                    // neither stale finalizer lists nor name reuse are authority.
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    observed = api.get(name).await.expect("reread test barrier object");
                }
                Err(error) => panic!("patch test-owned deletion barrier: {error}"),
            }
        }
    })
    .await
    .expect("test barrier metadata deadline");
}
