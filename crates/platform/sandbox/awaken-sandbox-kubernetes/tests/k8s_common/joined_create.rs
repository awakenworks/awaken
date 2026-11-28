//! Shared live guarded-Create fixture. Seal and ticket transitions use the
//! production state machine. The in-memory carrier is local to these API tests.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use awaken_container_contract::{
    CreateTicket, CreateTicketRequest, K8sCreateRequest, K8sCreateResponse, RequestJoin,
    RuntimeError, TicketAdmission, TicketResult, create_request_digest, stamp_admitted_create,
};
use awaken_provisioning_contract as pc;
use awaken_sandbox_container::ContainerHandleCodec as _;
use awaken_worker_fleet_kubernetes::{K8sCreateTransport, WorkerCreateLedgerState};
use k8s_openapi::api::core::v1::{ConfigMap, PersistentVolumeClaim, Pod};
use kube::Api;
use kube::api::PostParams;
use kube::core::{ApiResource, DynamicObject};
use pc::test_support::EffectAuthority;

const GROUP: &str = "live-joined-pair";

pub(crate) async fn assert_original_guard(
    client: kube::Client,
    namespace: &str,
    handle: &pc::SandboxHandle,
    guarded: bool,
) {
    let name = super::container_id(handle);
    let pods: Api<Pod> = Api::namespaced(client, namespace);
    let pod = pods
        .get(&name)
        .await
        .expect("observe the original live Pod");
    let uid = handle
        .container_physical_incarnation()
        .expect("durable handle retains the original Pod UID");
    assert_eq!(pod.metadata.uid.as_deref(), Some(uid.as_str()));
    assert_eq!(pod.metadata.name.as_deref(), Some(name.as_str()));
    assert_eq!(pod.metadata.namespace.as_deref(), Some(namespace));
    assert!(pod.metadata.deletion_timestamp.is_none());
    let spec = pod.spec.as_ref().expect("original live Pod has a spec");
    assert_ne!(spec.host_pid, Some(true));
    assert_ne!(spec.share_process_namespace, Some(true));
    assert_eq!(
        pod.metadata.finalizers.as_ref().is_some_and(|finalizers| {
            finalizers
                .iter()
                .any(|name| name == awaken_container_contract::ORIGINAL_GUARD_FINALIZER)
        }),
        guarded,
        "original Create guard on {namespace}/{name}"
    );
}

pub(crate) async fn dispose_original(
    sandbox: &dyn pc::SessionSandbox,
    fence: &pc::SandboxEffectFence,
) -> Result<(), pc::SandboxError> {
    let prepared = sandbox
        .prepare_disposal_for_effect(fence, &EffectAuthority::new(fence))
        .await?;
    let authorization = super::disposal_authorization(&prepared);
    sandbox
        .dispose_for_effect(
            &authorization,
            &EffectAuthority::new(authorization.effect_fence()),
        )
        .await
}

pub(crate) struct JoinedCreateBroker {
    client: kube::Client,
    namespace: String,
    scope: String,
    predecessor: pc::SandboxEffectFence,
    state: Mutex<WorkerCreateLedgerState>,
    completed_api_creates: AtomicUsize,
}

impl JoinedCreateBroker {
    pub(crate) fn new(
        client: kube::Client,
        namespace: &str,
        scope: &str,
        predecessor: &pc::SandboxEffectFence,
    ) -> Self {
        Self {
            client,
            namespace: namespace.into(),
            scope: scope.into(),
            predecessor: predecessor.clone(),
            state: Mutex::new(WorkerCreateLedgerState::default()),
            completed_api_creates: AtomicUsize::new(0),
        }
    }

    pub(crate) fn completed_api_creates(&self) -> usize {
        self.completed_api_creates.load(Ordering::SeqCst)
    }

    pub(crate) fn joined_tickets(&self) -> RequestJoin {
        self.state.lock().unwrap().join_sealed_worker_group(GROUP)
    }
}

#[async_trait::async_trait]
impl K8sCreateTransport for JoinedCreateBroker {
    async fn create(&self, request: K8sCreateRequest) -> Result<K8sCreateResponse, RuntimeError> {
        let collection = format!("/api/v1/namespaces/{}/", self.namespace);
        let api_resource = match request.path.strip_prefix(&collection) {
            Some("pods") => ApiResource::erase::<Pod>(&()),
            Some("persistentvolumeclaims") => ApiResource::erase::<PersistentVolumeClaim>(&()),
            Some("configmaps") => ApiResource::erase::<ConfigMap>(&()),
            _ => {
                return Err(RuntimeError::Backend(
                    "test broker rejects another Kubernetes collection".into(),
                ));
            }
        };
        let resource = api_resource.plural.as_str();
        let name = request.object["metadata"]["name"]
            .as_str()
            .ok_or_else(|| RuntimeError::Backend("test Create omitted its exact name".into()))?
            .to_owned();
        let original_body = serde_json::to_vec(&request.object)
            .map_err(|error| RuntimeError::Backend(error.to_string()))?;
        let digest = create_request_digest(&request.path, &original_body);
        let ticket = CreateTicketRequest::new(GROUP, resource, &self.namespace, &name, digest)?;
        // KPV4 admission uses the SAME pure production transitions. Retain
        // one nonce before the API call; an in-flight request cannot become
        // Complete merely because sealing raced its response. The counter
        // below observes effects only and never grants admission or join.
        let admitted: CreateTicket = {
            let mut state = self.state.lock().unwrap();
            let nonce = uuid::Uuid::new_v4().simple().to_string();
            if state.admit(&ticket, &nonce)? != TicketAdmission::Forward {
                return Err(RuntimeError::Backend(
                    "test Create did not win its original admission".into(),
                ));
            }
            state
                .ticket(&ticket)
                .expect("admitted ticket retained")
                .clone()
        };
        let stamped = stamp_admitted_create(
            &original_body,
            resource,
            &admitted.isolation_id,
            &admitted.request.digest,
        )
        .map_err(|error| RuntimeError::Backend(error.to_string()))?;
        let desired: DynamicObject = serde_json::from_slice(&stamped)
            .map_err(|error| RuntimeError::Backend(error.to_string()))?;
        let created = Api::<DynamicObject>::namespaced_with(
            self.client.clone(),
            &self.namespace,
            &api_resource,
        )
        .create(&PostParams::default(), &desired)
        .await
        .map_err(|error| RuntimeError::Backend(error.to_string()))?;
        let uid = created
            .metadata
            .uid
            .clone()
            .ok_or_else(|| RuntimeError::Backend("Kubernetes Create has no UID".into()))?;
        let object = serde_json::to_value(created)
            .map_err(|error| RuntimeError::Backend(error.to_string()))?;
        self.state
            .lock()
            .unwrap()
            .finish(&ticket, TicketResult::Created { uid })?;
        self.completed_api_creates.fetch_add(1, Ordering::SeqCst);
        Ok(K8sCreateResponse {
            status: 201,
            object,
        })
    }

    async fn seal_predecessor(
        &self,
        scope: &str,
        predecessor: &awaken_provisioning_contract::SandboxEffectFence,
        _: &str,
    ) -> Result<RequestJoin, RuntimeError> {
        if scope != self.scope || !predecessor.same_effect_identity(&self.predecessor) {
            return Ok(RequestJoin::Unknown);
        }
        let mut state = self.state.lock().unwrap();
        state.seal_worker();
        state.seal_group(GROUP)?;
        Ok(state.join_sealed_worker_group(GROUP))
    }
}
