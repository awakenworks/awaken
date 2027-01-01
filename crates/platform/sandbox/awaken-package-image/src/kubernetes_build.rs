// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: This source implements the repository-controlled remote worker product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! Kubernetes-native realization of immutable Environment package images.

use awaken_container_contract::RuntimeError;
use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use awaken_provisioning_contract as pc;
use k8s_openapi::api::batch::v1::{Job, JobSpec};
use k8s_openapi::api::core::v1::{
    ConfigMap, Container, LocalObjectReference, Pod, PodSpec, PodTemplateSpec,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{DeleteParams, ListParams, Preconditions};
use kube::{Api, Client};

use crate::package_realization::{
    PACKAGE_BUILD_JOB_KIND, PACKAGE_IMAGE_CHECK_JOB_KIND, bind_package_job_to_config,
    exact_package_job_pods, package_build_name, package_config_annotations,
    package_image_check_name, stamp_package_config_map, verified_package_build_result,
    verified_package_image_check_result, verify_exact_package_config_map, verify_exact_package_job,
};
use awaken_container_contract::ForwardProxy;
use awaken_container_contract::PackageImageProvisioner;
use awaken_worker_fleet_kubernetes::object_realization::{
    create_or_verify_exact, stamp_realization,
};
use awaken_worker_fleet_kubernetes::{
    K8sCreateTransport, backend, brokered_client, sandbox_network_labels,
};

use awaken_container_contract::DEFAULT_K8S_KANIKO_IMAGE;
// A cold desktop/multimedia image installs hundreds of Debian packages. On a
// fresh k3d node the package indexes alone can consume most of ten minutes, so
// the former ten-minute deadline killed a healthy package-build Job while it was
// downloading archives and the reconciler immediately restarted the same work.
// Keep the build bounded, but give cold package realization its own wider
// window instead of coupling it to the much cheaper image-pull probe below.
mod stages;
const PACKAGE_BUILD_TIMEOUT_SECS: i64 = 30 * 60;
// A desktop/browser Environment image can take several minutes to pull after
// kubelet garbage collection. Keep the availability check alive for the same
// bounded window; terminal pull errors are still detected and returned
// immediately by `terminal_image_pull_reason`. It does not need the package
// build's installation window.
const IMAGE_CHECK_TIMEOUT_SECS: i64 = 10 * 60;
const IMAGE_CHECK_CLIENT_GRACE_SECS: u64 = 10;
// A completed kubelet check is the exact, API-observed availability proof for
// this immutable image. Retain it across ordinary Session creation instead of
// scheduling another pull one minute after every successful check.
const IMAGE_CHECK_SUCCESS_REUSE_SECS: i32 = 60 * 60;

fn image_check_client_timeout() -> std::time::Duration {
    std::time::Duration::from_secs(IMAGE_CHECK_TIMEOUT_SECS as u64 + IMAGE_CHECK_CLIENT_GRACE_SECS)
}

enum ImageCheckObservation {
    Missing,
    Present(Box<k8s_openapi::api::batch::v1::JobStatus>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageCheckDisposition {
    Available,
    Continue,
    Missing,
    Unavailable(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobPodSnapshotDisposition {
    Pending,
    RecreateStaleJob,
    TimedOut,
    Verify,
    InvalidCardinality,
}

// Allow ~1s (4 × 250ms) of transient GET-Job / LIST-Pods skew before treating
// a `Succeeded` Job incarnation with zero Pods as stale (e.g. Pod GC'd or
// reaped while the Job remains within its 1h TTL) and recreating it cleanly.
const STALE_PODLESS_JOB_POLL_THRESHOLD: u32 = 4;

fn job_pod_snapshot_disposition(
    same_incarnation: bool,
    exact_pod_count: usize,
    consecutive_podless_polls: u32,
    deadline_passed: bool,
) -> JobPodSnapshotDisposition {
    if same_incarnation && exact_pod_count == 1 {
        JobPodSnapshotDisposition::Verify
    } else if same_incarnation && exact_pod_count > 1 {
        JobPodSnapshotDisposition::InvalidCardinality
    } else if deadline_passed {
        JobPodSnapshotDisposition::TimedOut
    } else if !same_incarnation {
        JobPodSnapshotDisposition::Pending
    } else if consecutive_podless_polls >= STALE_PODLESS_JOB_POLL_THRESHOLD {
        JobPodSnapshotDisposition::RecreateStaleJob
    } else {
        JobPodSnapshotDisposition::Pending
    }
}

fn same_job_incarnation(before: &Job, after: Option<&Job>) -> bool {
    let before_uid = before.metadata.uid.as_deref();
    before_uid.is_some() && before_uid == after.and_then(|job| job.metadata.uid.as_deref())
}

fn exact_owner_pod_count(job: &Job, pods: &[Pod]) -> usize {
    let Some(job_uid) = job.metadata.uid.as_deref() else {
        return 0;
    };
    pods.iter()
        .filter(|pod| {
            pod.metadata.deletion_timestamp.is_none()
                && pod
                    .metadata
                    .owner_references
                    .as_deref()
                    .is_some_and(|owners| {
                        owners.len() == 1
                            && owners[0].api_version == "batch/v1"
                            && owners[0].kind == "Job"
                            && owners[0].uid == job_uid
                            && owners[0].controller == Some(true)
                    })
        })
        .count()
}

fn exact_job_delete_params(job: &Job) -> Result<DeleteParams, RuntimeError> {
    let uid = job
        .metadata
        .uid
        .clone()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| backend("package Job has no UID for exact deletion"))?;
    let resource_version = job
        .metadata
        .resource_version
        .clone()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| backend("package Job has no resourceVersion for exact deletion"))?;
    Ok(DeleteParams::background().preconditions(Preconditions {
        uid: Some(uid),
        resource_version: Some(resource_version),
    }))
}

async fn delete_exact_job(jobs: &Api<Job>, job: &Job) -> Result<(), RuntimeError> {
    let name = job
        .metadata
        .name
        .as_deref()
        .ok_or_else(|| backend("package Job has no name for exact deletion"))?;
    match jobs.delete(name, &exact_job_delete_params(job)?).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(response)) if response.code == 404 || response.code == 409 => Ok(()),
        Err(error) => Err(backend(error)),
    }
}

fn image_check_observation(job: Option<Job>) -> ImageCheckObservation {
    match job {
        Some(job) => ImageCheckObservation::Present(Box::new(job.status.unwrap_or_default())),
        None => ImageCheckObservation::Missing,
    }
}

fn immutable_registry_identity(identity: Option<String>) -> Option<String> {
    identity.filter(|reference| crate::package_realization::immutable_image(reference).is_ok())
}

fn package_image_matches_stored_identity(observed: Option<String>, stored: &str) -> bool {
    immutable_registry_identity(Some(stored.to_owned())).is_some()
        && immutable_registry_identity(observed).as_deref() == Some(stored)
}

fn require_unrestricted_package_build(network: &pc::NetworkPolicy) -> Result<(), RuntimeError> {
    if network.is_restricted() {
        return Err(backend(
            "Kubernetes package builder cannot prove a no-bypass restricted build network",
        ));
    }
    Ok(())
}

fn image_check_identity(pods: Vec<Pod>) -> Option<String> {
    pods.into_iter()
        .find_map(|pod| {
            pod.status?
                .container_statuses?
                .into_iter()
                .find(|status| status.name == "verify")
                .map(|status| status.image_id)
        })
        .map(|identity| {
            identity
                .split_once("://")
                .map_or(identity.clone(), |(_, reference)| reference.to_owned())
        })
}

fn terminal_image_pull_reason(reason: Option<&str>) -> bool {
    matches!(
        reason,
        Some("ErrImagePull" | "ImagePullBackOff" | "InvalidImageName")
    )
}

fn image_check_disposition(
    job_succeeded: bool,
    pull_failed: bool,
    job_failed: bool,
    timed_out: bool,
) -> ImageCheckDisposition {
    if job_succeeded {
        ImageCheckDisposition::Available
    } else if pull_failed {
        ImageCheckDisposition::Missing
    } else if job_failed {
        ImageCheckDisposition::Unavailable("Job failed before kubelet reported image availability")
    } else if timed_out {
        ImageCheckDisposition::Unavailable("timed out before kubelet reported image availability")
    } else {
        ImageCheckDisposition::Continue
    }
}

/// A short-lived Kaniko Job builds one deterministic destination and
/// pushes it to the shared Registry. Coordinator's database remains the sole
/// job and lease authority.
pub struct K8sPackageImageProvisioner {
    client: Client,
    namespace: String,
    registry: String,
    kaniko_image: String,
    push_secret: Option<String>,
    image_pull_secrets: Vec<String>,
    registry_insecure: bool,
    forward_proxy: Option<ForwardProxy>,
}

impl K8sPackageImageProvisioner {
    pub async fn connect(
        namespace: impl Into<String>,
        registry: impl Into<String>,
        image_pull_secrets: Vec<String>,
        registry_insecure: bool,
    ) -> Result<Self, RuntimeError> {
        Self::connect_with_create_transport(
            namespace.into(),
            registry.into(),
            image_pull_secrets,
            registry_insecure,
            None,
        )
        .await
    }

    /// Worker-owned package/image-check Jobs use the same signed Create port
    /// as Session Pods. The Coordinator's separate build-loop adapter calls
    /// `connect` and retains its existing durable build-row authority.
    pub async fn connect_with_create_transport(
        namespace: impl Into<String>,
        registry: impl Into<String>,
        image_pull_secrets: Vec<String>,
        registry_insecure: bool,
        transport: Option<Arc<dyn K8sCreateTransport>>,
    ) -> Result<Self, RuntimeError> {
        let client = awaken_worker_fleet_kubernetes::connect_control_client().await?;
        let client = match transport {
            Some(broker) => brokered_client(client, broker),
            None => client,
        };
        Self::new(
            client,
            namespace,
            registry,
            image_pull_secrets,
            registry_insecure,
        )
    }

    pub(crate) fn new(
        client: Client,
        namespace: impl Into<String>,
        registry: impl Into<String>,
        image_pull_secrets: Vec<String>,
        registry_insecure: bool,
    ) -> Result<Self, RuntimeError> {
        let namespace = namespace.into();
        let registry = registry.into().trim_end_matches('/').to_owned();
        if namespace.trim().is_empty() || registry.trim().is_empty() {
            return Err(backend(
                "Kubernetes package builder requires a namespace and Registry repository prefix",
            ));
        }
        if !registry.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | ':' | '/')
        }) {
            return Err(backend(
                "Kubernetes package Registry prefix contains unsupported characters",
            ));
        }
        Ok(Self {
            client,
            namespace,
            registry,
            kaniko_image: DEFAULT_K8S_KANIKO_IMAGE.into(),
            push_secret: None,
            image_pull_secrets,
            registry_insecure,
            forward_proxy: None,
        })
    }

    /// Override the Kaniko image with an operator-managed mirror.
    /// Air-gapped and rate-limited clusters must not depend on an implicit
    /// upstream registry pull at Environment materialization time.
    pub fn with_kaniko_image(mut self, image: impl Into<String>) -> Result<Self, RuntimeError> {
        let image = image.into();
        if image.trim().is_empty() || image.chars().any(char::is_whitespace) {
            return Err(backend(
                "Kubernetes Kaniko image must be one non-empty OCI reference",
            ));
        }
        self.kaniko_image = image;
        Ok(self)
    }

    /// Mount an existing namespace Docker-config Secret for executor pull/push.
    /// Kubelet pull secrets remain separate and are never assumed writable.
    pub fn with_registry_push_secret(
        mut self,
        name: impl Into<String>,
    ) -> Result<Self, RuntimeError> {
        let name = name.into();
        if name.len() > 253
            || name.split('.').any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || !label.as_bytes()[0].is_ascii_alphanumeric()
                    || !label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                    || !label
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            })
        {
            return Err(backend(
                "Kubernetes package push Secret must be one DNS subdomain name",
            ));
        }
        self.push_secret = Some(name);
        Ok(self)
    }

    /// Reuse the deployment's cooperative container proxy while realizing an
    /// Environment image. Kaniko itself receives the proxy for remote image
    /// access and predefined build args carry it into package-manager RUN
    /// steps without persisting it in the resulting image.
    pub fn with_forward_proxy(mut self, proxy: ForwardProxy) -> Result<Self, RuntimeError> {
        if proxy.url.trim().is_empty()
            || proxy.url.chars().any(char::is_whitespace)
            || proxy.url.contains('@')
            || !(proxy.url.starts_with("http://") || proxy.url.starts_with("https://"))
        {
            return Err(backend(
                "Kubernetes package builder forward proxy must be one HTTP(S) URL",
            ));
        }
        self.forward_proxy = Some(proxy);
        Ok(self)
    }

    pub(crate) fn build_objects(
        &self,
        base_image: &str,
        packages: &awaken_environment_contract::PackageRequirements,
    ) -> Result<(ConfigMap, Job, String), RuntimeError> {
        let (containerfile, fingerprint) =
            awaken_container_contract::package_image_recipe(base_image, "", packages)?;
        let name = package_build_name(&fingerprint)?;
        let destination = format!("{}/awaken-packages:{fingerprint}", self.registry);
        let registry_host = self
            .registry
            .split('/')
            .next()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| backend("package Registry prefix has no host"))?;
        let data = BTreeMap::from([("Dockerfile".into(), containerfile)]);
        let mut config = ConfigMap {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                namespace: Some(self.namespace.clone()),
                annotations: Some(package_config_annotations(&fingerprint, &destination)?),
                ..Default::default()
            },
            data: Some(data),
            ..Default::default()
        };
        stamp_package_config_map(&mut config)?;
        stamp_realization(&mut config)?;
        let mut labels = sandbox_network_labels(Some("open"));
        labels.insert(
            "app.kubernetes.io/managed-by".into(),
            "awaken-environment-builder".into(),
        );
        let job = Job {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                namespace: Some(self.namespace.clone()),
                labels: Some(labels.clone()),
                ..Default::default()
            },
            spec: Some(JobSpec {
                active_deadline_seconds: Some(PACKAGE_BUILD_TIMEOUT_SECS),
                backoff_limit: Some(0),
                ttl_seconds_after_finished: Some(300),
                template: PodTemplateSpec {
                    metadata: Some(ObjectMeta {
                        labels: Some(labels),
                        ..Default::default()
                    }),
                    spec: Some(stages::build_pod(
                        self,
                        base_image,
                        &name,
                        &destination,
                        registry_host,
                    )),
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        Ok((config, job, destination))
    }

    async fn ensure_package_config(&self, desired: &ConfigMap) -> Result<ConfigMap, RuntimeError> {
        let configs: Api<ConfigMap> = Api::namespaced(self.client.clone(), &self.namespace);
        create_or_verify_exact(&configs, desired, verify_exact_package_config_map).await
    }

    fn bind_package_job(
        &self,
        config: &ConfigMap,
        mut job: Job,
        kind: &str,
    ) -> Result<Job, RuntimeError> {
        bind_package_job_to_config(&mut job, config, kind)?;
        stamp_realization(&mut job)?;
        Ok(job)
    }

    async fn run_job(&self, job: Job) -> Result<String, RuntimeError> {
        let name = job
            .metadata
            .name
            .clone()
            .ok_or_else(|| backend("package build Job has no name"))?;
        let jobs: Api<Job> = Api::namespaced(self.client.clone(), &self.namespace);
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        create_or_verify_exact(&jobs, &job, verify_exact_package_job).await?;
        let deadline = awaken_time::mono::MonoDeadline::after(std::time::Duration::from_secs(
            PACKAGE_BUILD_TIMEOUT_SECS as u64 + 30,
        ));
        loop {
            let observed = jobs.get(&name).await.map_err(backend)?;
            let status = observed.status.as_ref().cloned().unwrap_or_default();
            if status.succeeded.unwrap_or_default() > 0 {
                let listed = pods
                    .list(&ListParams::default().labels(&format!("job-name={name}")))
                    .await
                    .map_err(backend)?;
                // The Job TTL retains the API-observed UID and controller-owned
                // Pod long enough for the composing release observer. Deleting
                // either object here would make a successful build unverifiable.
                return verified_package_build_result(&observed, &listed.items, &self.namespace);
            }
            if status.failed.unwrap_or_default() > 0 {
                let _ = delete_exact_job(&jobs, &observed).await;
                return Err(backend(format!("Kaniko Job `{name}` failed")));
            }
            if deadline.has_passed() {
                let _ = delete_exact_job(&jobs, &observed).await;
                return Err(backend(format!("Kaniko Job `{name}` timed out")));
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    pub(crate) fn image_check_job(
        &self,
        image: &str,
        package_config: Option<&ConfigMap>,
    ) -> Result<(String, Job), RuntimeError> {
        // A kubelet pull is the shared Registry truth for base identity and
        // persisted Ready verification; builder-local cache is never trusted.
        let name = package_image_check_name(image)?;
        let labels = sandbox_network_labels(None);
        let mut job = Job {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                namespace: Some(self.namespace.clone()),
                labels: Some(labels.clone()),
                ..Default::default()
            },
            spec: Some(JobSpec {
                active_deadline_seconds: Some(IMAGE_CHECK_TIMEOUT_SECS),
                backoff_limit: Some(0),
                ttl_seconds_after_finished: Some(IMAGE_CHECK_SUCCESS_REUSE_SECS),
                template: PodTemplateSpec {
                    metadata: Some(ObjectMeta {
                        labels: Some(labels),
                        ..Default::default()
                    }),
                    spec: Some(PodSpec {
                        automount_service_account_token: Some(false),
                        containers: vec![Container {
                            name: "verify".into(),
                            image: Some(image.into()),
                            image_pull_policy: Some("Always".into()),
                            command: Some(vec!["/usr/bin/env".into(), "true".into()]),
                            ..Default::default()
                        }],
                        image_pull_secrets: Some(
                            self.image_pull_secrets
                                .iter()
                                .cloned()
                                .map(|name| LocalObjectReference { name })
                                .collect(),
                        ),
                        restart_policy: Some("Never".into()),
                        ..Default::default()
                    }),
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        if let Some(config) = package_config {
            bind_package_job_to_config(&mut job, config, PACKAGE_IMAGE_CHECK_JOB_KIND)?;
        }
        stamp_realization(&mut job)?;
        Ok((name, job))
    }

    async fn resolve_image_identity(
        &self,
        image: &str,
        package_config: Option<&ConfigMap>,
    ) -> Result<Option<String>, RuntimeError> {
        let (name, job) = self.image_check_job(image, package_config)?;
        let package = package_config.is_some();
        let jobs: Api<Job> = Api::namespaced(self.client.clone(), &self.namespace);
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        create_or_verify_exact(&jobs, &job, |desired, observed| {
            if package {
                verify_exact_package_job(desired, observed)
            } else {
                Ok(())
            }
        })
        .await?;
        let deadline = awaken_time::mono::MonoDeadline::after(image_check_client_timeout());
        let mut podless_job_uid: Option<String> = None;
        let mut consecutive_podless_polls: u32 = 0;
        loop {
            let observed = awaken_worker_fleet_kubernetes::get_optional(&jobs, &name).await?;
            let status = match image_check_observation(observed.clone()) {
                ImageCheckObservation::Present(status) => status,
                ImageCheckObservation::Missing => {
                    podless_job_uid = None;
                    consecutive_podless_polls = 0;
                    if deadline.has_passed() {
                        return Err(backend(format!(
                            "Kubernetes image check `{name}` timed out"
                        )));
                    }
                    // Image checks deliberately use a deterministic name so concurrent
                    // callers share the kubelet pull. A peer can observe the terminal
                    // Job and delete it between this caller's polls. Recreate that
                    // disposable observation instead of surfacing a false 404 to the
                    // Environment realization retry path.
                    create_or_verify_exact(&jobs, &job, |desired, observed| {
                        if package {
                            verify_exact_package_job(desired, observed)
                        } else {
                            Ok(())
                        }
                    })
                    .await?;
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    continue;
                }
            };
            let listed = pods
                .list(&ListParams::default().labels(&format!("job-name={name}")))
                .await
                .map_err(backend)?;
            let pull_failed = listed.items.iter().any(|pod| {
                pod.status
                    .as_ref()
                    .and_then(|status| status.container_statuses.as_ref())
                    .into_iter()
                    .flatten()
                    .filter(|status| status.name == "verify")
                    .any(|status| {
                        terminal_image_pull_reason(
                            status
                                .state
                                .as_ref()
                                .and_then(|state| state.waiting.as_ref())
                                .and_then(|waiting| waiting.reason.as_deref()),
                        )
                    })
            });
            match image_check_disposition(
                status.succeeded.unwrap_or_default() > 0,
                pull_failed,
                status.failed.unwrap_or_default() > 0,
                deadline.has_passed(),
            ) {
                ImageCheckDisposition::Available => {
                    let observed_job = observed.as_ref().expect("present image-check observation");
                    let exact_package_pods = if package {
                        Some(
                            exact_package_job_pods(observed_job, &listed.items, &self.namespace)
                                .map_err(|error| backend(error.to_string()))?,
                        )
                    } else {
                        None
                    };
                    let exact_pod_count = exact_package_pods.as_ref().map_or_else(
                        || exact_owner_pod_count(observed_job, &listed.items),
                        Vec::len,
                    );
                    let refreshed =
                        awaken_worker_fleet_kubernetes::get_optional(&jobs, &name).await?;
                    let same_incarnation = same_job_incarnation(observed_job, refreshed.as_ref());
                    if same_incarnation && exact_pod_count == 0 {
                        if podless_job_uid.as_deref() == observed_job.metadata.uid.as_deref() {
                            consecutive_podless_polls = consecutive_podless_polls.saturating_add(1);
                        } else {
                            podless_job_uid = observed_job.metadata.uid.clone();
                            consecutive_podless_polls = 1;
                        }
                    } else {
                        podless_job_uid = None;
                        consecutive_podless_polls = 0;
                    }
                    match job_pod_snapshot_disposition(
                        same_incarnation,
                        exact_pod_count,
                        consecutive_podless_polls,
                        deadline.has_passed(),
                    ) {
                        JobPodSnapshotDisposition::Pending => {
                            // GET Job and LIST Pods are not one Kubernetes snapshot.
                            // TTL collection or same-name recreation may occur
                            // between them. Absence cannot become either success or
                            // permanent failure; observe the current incarnation.
                            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                            continue;
                        }
                        JobPodSnapshotDisposition::RecreateStaleJob => {
                            // The same `Succeeded` Job incarnation persisted with
                            // zero Pods (e.g., kubelet GC or Pod reaping while the
                            // Job stays within its 1h TTL). Delete this exact UID/RV
                            // incarnation and recreate cleanly on the next poll.
                            delete_exact_job(&jobs, observed_job).await?;
                            podless_job_uid = None;
                            consecutive_podless_polls = 0;
                            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                            continue;
                        }
                        JobPodSnapshotDisposition::TimedOut => {
                            delete_exact_job(&jobs, observed_job).await?;
                            return Err(backend(format!(
                                "Kubernetes image check `{name}` timed out"
                            )));
                        }
                        JobPodSnapshotDisposition::Verify => {}
                        JobPodSnapshotDisposition::InvalidCardinality => {
                            return Err(backend(format!(
                                "Kubernetes image check `{name}` has multiple Pods for one Job incarnation"
                            )));
                        }
                    }
                    let identity = if package {
                        Some(verified_package_image_check_result(
                            observed_job,
                            exact_package_pods
                                .as_deref()
                                .expect("package image-check exact Pod set"),
                            &self.namespace,
                        )?)
                    } else {
                        image_check_identity(listed.items)
                    };
                    // The Job's TTL is the cleanup owner. Retaining a successful
                    // deterministic observation lets concurrent readiness,
                    // warmup, and registration callers share one kubelet result
                    // instead of deleting and recreating the same Job in a loop.
                    return Ok(identity);
                }
                ImageCheckDisposition::Continue => {}
                ImageCheckDisposition::Missing => {
                    if let Some(observed) = observed.as_ref() {
                        delete_exact_job(&jobs, observed).await?;
                    }
                    return Ok(None);
                }
                ImageCheckDisposition::Unavailable(reason) => {
                    if let Some(observed) = observed.as_ref() {
                        delete_exact_job(&jobs, observed).await?;
                    }
                    return Err(backend(format!("Kubernetes image check `{name}` {reason}")));
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }
}

#[async_trait]
impl PackageImageProvisioner for K8sPackageImageProvisioner {
    /// The Kaniko Jobs this builder creates live in its namespace; reading
    /// one page proves the API answers and the identity may list them.
    async fn probe_builder(&self) -> Result<(), RuntimeError> {
        let jobs: Api<Job> = Api::namespaced(self.client.clone(), &self.namespace);
        jobs.list(&ListParams::default().limit(1))
            .await
            .map(|_| ())
            .map_err(awaken_worker_fleet_kubernetes::backend)
    }

    async fn package_base_image_identity(&self, reference: &str) -> Result<String, RuntimeError> {
        // An operator-supplied digest is already the immutable identity required
        // by durable demand. Probing it again would create a second availability
        // path beside the Kaniko pull and Session readiness checks.
        if let Some(identity) = immutable_registry_identity(Some(reference.to_owned())) {
            return Ok(identity);
        }
        self.resolve_image_identity(reference, None)
            .await?
            .filter(|identity| identity.contains("@sha256:"))
            .ok_or_else(|| backend("kubelet returned no immutable base-image digest"))
    }

    async fn prepare_package_image(
        &self,
        base_image: &str,
        packages: &awaken_environment_contract::PackageRequirements,
        network: &pc::NetworkPolicy,
    ) -> Result<String, RuntimeError> {
        if packages.is_empty() {
            return Ok(base_image.to_owned());
        }
        require_unrestricted_package_build(network)?;
        let (desired_config, job, destination) = self.build_objects(base_image, packages)?;
        let config = self.ensure_package_config(&desired_config).await?;
        let job = self.bind_package_job(&config, job, PACKAGE_BUILD_JOB_KIND)?;
        // The destination tag is a content fingerprint.  Coordinator build
        // records can be rebuilt after restart, but the shared Registry is the
        // cross-process source of truth.  Reuse its immutable digest instead of
        // downloading and reinstalling the same package set on every restart.
        if let Some(image) = immutable_registry_identity(
            self.resolve_image_identity(&destination, Some(&config))
                .await?,
        ) {
            return Ok(image);
        }
        let built = self.run_job(job).await?;
        let checked = self
            .resolve_image_identity(&destination, Some(&config))
            .await?
            .ok_or_else(|| backend("built package image is absent from the shared Registry"))?;
        if checked != built {
            return Err(backend(
                "Kaniko result differs from the mandatory kubelet image check",
            ));
        }
        Ok(checked)
    }

    async fn package_image_available(
        &self,
        base_image: &str,
        packages: &awaken_environment_contract::PackageRequirements,
        network: &pc::NetworkPolicy,
        image: &str,
    ) -> Result<bool, RuntimeError> {
        if packages.is_empty() {
            return Ok(self.resolve_image_identity(image, None).await?.is_some());
        }
        require_unrestricted_package_build(network)?;
        let (desired_config, _, destination) = self.build_objects(base_image, packages)?;
        let name = desired_config
            .metadata
            .name
            .as_deref()
            .ok_or_else(|| backend("package ConfigMap has no name"))?;
        let configs: Api<ConfigMap> = Api::namespaced(self.client.clone(), &self.namespace);
        let Some(config) = awaken_worker_fleet_kubernetes::get_optional(&configs, name).await?
        else {
            return Ok(false);
        };
        verify_exact_package_config_map(&desired_config, &config)?;
        let observed = self
            .resolve_image_identity(&destination, Some(&config))
            .await?;
        Ok(package_image_matches_stored_identity(observed, image))
    }
}

#[cfg(test)]
mod tests {
    use awaken_container_contract::ForwardProxy;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use super::{
        IMAGE_CHECK_TIMEOUT_SECS, ImageCheckDisposition, ImageCheckObservation,
        JobPodSnapshotDisposition, K8sPackageImageProvisioner, exact_job_delete_params,
        exact_owner_pod_count, image_check_client_timeout, image_check_disposition,
        image_check_identity, image_check_observation, immutable_registry_identity,
        job_pod_snapshot_disposition, package_image_matches_stored_identity, same_job_incarnation,
        terminal_image_pull_reason,
    };
    use crate::package_realization::{
        K8S_PACKAGE_REALIZATION_CONTRACT_VERSION, PACKAGE_BUILD_JOB_KIND,
        PACKAGE_CONFIG_MAP_UID_ANNOTATION, PACKAGE_IMAGE_CHECK_JOB_KIND,
        PACKAGE_IMAGE_DESTINATION_ANNOTATION, PACKAGE_JOB_KIND_ANNOTATION,
        PACKAGE_REALIZATION_CONTRACT_ANNOTATION, PACKAGE_RECIPE_FINGERPRINT_ANNOTATION,
    };
    use k8s_openapi::api::batch::v1::Job;
    use k8s_openapi::api::core::v1::Pod;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
    use kube::client::Body;

    fn test_builder() -> K8sPackageImageProvisioner {
        let config = kube::Config::new("http://127.0.0.1:1/".parse().unwrap());
        let client = awaken_outbound_http::kubernetes_control_client(config).unwrap();
        K8sPackageImageProvisioner::new(
            client,
            "awaken-system",
            "registry.local:5000/environments",
            vec!["registry-auth".into()],
            true,
        )
        .unwrap()
        .with_registry_push_secret("registry-auth")
        .unwrap()
        .with_forward_proxy(awaken_container_contract::ForwardProxy {
            url: "http://proxy.internal:8080".into(),
        })
        .unwrap()
    }

    fn package_requirements() -> awaken_environment_contract::PackageRequirements {
        awaken_environment_contract::PackageRequirements {
            managers: [("npm".into(), vec!["@playwright/mcp@latest".into()])]
                .into_iter()
                .collect(),
            resolution_id: Some("env-browser:3".into()),
        }
    }

    fn observed_job(uid: &str, resource_version: &str) -> Job {
        Job {
            metadata: ObjectMeta {
                name: Some("shared-check".into()),
                uid: Some(uid.into()),
                resource_version: Some(resource_version.into()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn owned_pod(job_uid: &str) -> Pod {
        Pod {
            metadata: ObjectMeta {
                owner_references: Some(vec![OwnerReference {
                    api_version: "batch/v1".into(),
                    kind: "Job".into(),
                    name: "shared-check".into(),
                    uid: job_uid.into(),
                    controller: Some(true),
                    block_owner_deletion: Some(true),
                }]),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn job_pod_snapshot_decision_table_retries_incoherent_reads() {
        /* Causes: C1 deadline_passed; C2 same_incarnation; C3 exact_pod_count
         * (0, 1, >=2); C4 consecutive_podless_polls >= STALE_PODLESS_JOB_POLL_THRESHOLD.
         * Effects: E1 Pending (transient retry); E2 RecreateStaleJob (fenced
         * delete + recreate); E3 TimedOut (bounded deadline); E4 Verify;
         * E5 InvalidCardinality. */
        assert_eq!(
            job_pod_snapshot_disposition(false, 1, 0, false),
            JobPodSnapshotDisposition::Pending,
            "R1: transient incarnation skew"
        );
        assert_eq!(
            job_pod_snapshot_disposition(true, 0, 1, false),
            JobPodSnapshotDisposition::Pending,
            "R2a: brief pod-less skew below threshold"
        );
        assert_eq!(
            job_pod_snapshot_disposition(
                true,
                0,
                super::STALE_PODLESS_JOB_POLL_THRESHOLD - 1,
                false
            ),
            JobPodSnapshotDisposition::Pending,
            "R2b: max transient boundary"
        );
        assert_eq!(
            job_pod_snapshot_disposition(true, 0, super::STALE_PODLESS_JOB_POLL_THRESHOLD, false),
            JobPodSnapshotDisposition::RecreateStaleJob,
            "R2c: stale pod-less Job triggers fenced recreation"
        );
        assert_eq!(
            job_pod_snapshot_disposition(false, 0, 0, true),
            JobPodSnapshotDisposition::TimedOut,
            "R3a: incarnation churn past deadline times out"
        );
        assert_eq!(
            job_pod_snapshot_disposition(true, 0, 1, true),
            JobPodSnapshotDisposition::TimedOut,
            "R3b: pod-less Job past deadline times out"
        );
        assert_eq!(
            job_pod_snapshot_disposition(true, 1, 0, false),
            JobPodSnapshotDisposition::Verify,
            "R4a: exact 1-Pod match verifies"
        );
        assert_eq!(
            job_pod_snapshot_disposition(true, 1, 0, true),
            JobPodSnapshotDisposition::Verify,
            "R4b: exact 1-Pod match on final tick still verifies"
        );
        assert_eq!(
            job_pod_snapshot_disposition(true, 2, 0, false),
            JobPodSnapshotDisposition::InvalidCardinality,
            "R5: multiple exact Pods rejected"
        );
    }

    #[test]
    fn exact_job_identity_ignores_same_name_pods_from_another_incarnation() {
        /* Causes: C1 current Job UID A and Pod owner A; C2 same-name Pod owner
         * B; C3 re-read Job remains A or becomes B. Effects: E1 count only A;
         * E2 reject cross-incarnation snapshots. */
        let job_a = observed_job("uid-a", "1");
        let job_b = observed_job("uid-b", "2");
        assert_eq!(exact_owner_pod_count(&job_a, &[owned_pod("uid-a")]), 1);
        assert_eq!(exact_owner_pod_count(&job_a, &[owned_pod("uid-b")]), 0);
        assert!(same_job_incarnation(&job_a, Some(&job_a)));
        assert!(!same_job_incarnation(&job_a, Some(&job_b)));
        assert!(!same_job_incarnation(&job_a, None));
    }

    #[test]
    fn package_job_cleanup_is_fenced_by_uid_and_resource_version() {
        /* Causes: C1 an exact observed Job has UID and resourceVersion; C2
         * either coordinate is absent. Effects: E1 emit both Kubernetes delete
         * preconditions; E2 refuse to express an unfenced deletion. */
        let params = exact_job_delete_params(&observed_job("uid-a", "7")).unwrap();
        let preconditions = params.preconditions.expect("exact delete preconditions");
        assert_eq!(preconditions.uid.as_deref(), Some("uid-a"));
        assert_eq!(preconditions.resource_version.as_deref(), Some("7"));
        assert!(exact_job_delete_params(&observed_job("", "7")).is_err());
        assert!(exact_job_delete_params(&observed_job("uid-a", "")).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn package_build_failures_delete_only_the_exact_observed_job() {
        // Cause graph: C1 original run_job sees failure or its unchanged 1830s
        // deadline; C2 observed A has UID+resourceVersion or either is missing;
        // C3 DELETE sees A, same-name B, or absence; C4 DELETE returns normally,
        // unavailable, or loses its response after removing A. Effects: E1 only
        // exact A can be removed; E2 B is preserved; E3 missing coordinates emit
        // no DELETE; E4 every row keeps the original failure/timeout error.
        // | row (cross failure/timeout) | C2 | C3/C4 | effects |
        // | same | exact | A/normal | E1,E4 |
        // | replacement | exact | B/409 | E2,E4 |
        // | response-loss | exact | remove A, B appears, response lost | E1,E2,E4 |
        // | missing-uid/version | missing | A | E3,E4 |
        // | already-gone | exact | absent/404 | E4, no removal |
        // | unavailable | exact | A/503 | E4, no removal |
        // Timeout advances the existing Tokio monotonic clock inside GET after
        // run_job constructs its original deadline; no production clock or
        // budget changes. The loss replay invokes the same helper with original
        // observed A, never another run_job/new build or a GET of B as A proof.
        // The API mock enforces real UID/RV preconditions; an unfenced mutant
        // deletes current B and fails E2. This is adapter, not cluster evidence.
        struct State {
            current: Option<Job>,
            deletes: Vec<serde_json::Value>,
            removals: usize,
            creates: usize,
            reads: usize,
        }
        for timed_out in [false, true] {
            for row in [
                "same",
                "replacement",
                "response-loss",
                "missing-uid",
                "missing-version",
                "already-gone",
                "unavailable",
            ] {
                let builder = test_builder();
                let (mut config, job, _) = builder
                    .build_objects("registry.local/base@sha256:exact", &package_requirements())
                    .unwrap();
                config.metadata.uid = Some("config-a".into());
                let desired = builder
                    .bind_package_job(&config, job, PACKAGE_BUILD_JOB_KIND)
                    .unwrap();
                let name = desired.metadata.name.clone().unwrap();
                let mut observed = desired.clone();
                observed.metadata.uid = Some("job-a".into());
                observed.metadata.resource_version = Some("7".into());
                observed.status = Some(k8s_openapi::api::batch::v1::JobStatus {
                    failed: Some(i32::from(!timed_out)),
                    ..Default::default()
                });
                let mut successor = observed.clone();
                successor.metadata.uid = Some("job-b".into());
                successor.metadata.resource_version = Some("8".into());
                successor.status = Some(Default::default());
                let mut readback = observed.clone();
                if row == "missing-uid" {
                    readback.metadata.uid = None;
                } else if row == "missing-version" {
                    readback.metadata.resource_version = None;
                }
                let state = Arc::new(Mutex::new(State {
                    current: Some(observed.clone()),
                    deletes: Vec::new(),
                    removals: 0,
                    creates: 0,
                    reads: 0,
                }));
                let service = tower::service_fn({
                    let state = state.clone();
                    let observed = observed.clone();
                    let job_path = format!("/apis/batch/v1/namespaces/awaken-system/jobs/{name}");
                    move |request: http::Request<Body>| {
                        let state = state.clone();
                        let observed = observed.clone();
                        let readback = readback.clone();
                        let successor = successor.clone();
                        let job_path = job_path.clone();
                        async move {
                            let method = request.method().clone();
                            assert_eq!(
                                request.uri().path(),
                                if method == http::Method::POST {
                                    "/apis/batch/v1/namespaces/awaken-system/jobs"
                                } else {
                                    &job_path
                                },
                                "only the original package Job namespace/name"
                            );
                            let (code, value) = if method == http::Method::POST {
                                state.lock().unwrap().creates += 1;
                                (201, serde_json::to_value(observed).unwrap())
                            } else if method == http::Method::GET {
                                if timed_out {
                                    tokio::time::advance(std::time::Duration::from_secs(
                                        super::PACKAGE_BUILD_TIMEOUT_SECS as u64 + 30,
                                    ))
                                    .await;
                                }
                                let mut state = state.lock().unwrap();
                                state.reads += 1;
                                if row == "replacement" {
                                    state.current = Some(successor);
                                } else if row == "already-gone" {
                                    state.current = None;
                                }
                                (200, serde_json::to_value(readback).unwrap())
                            } else {
                                assert_eq!(method, http::Method::DELETE);
                                let body = request.into_body().collect_bytes().await.unwrap();
                                let options: serde_json::Value =
                                    serde_json::from_slice(&body).unwrap();
                                let mut state = state.lock().unwrap();
                                state.deletes.push(options.clone());
                                let code = if row == "unavailable" {
                                    503
                                } else if let Some(current) = &state.current {
                                    let uid = options["preconditions"]["uid"].as_str();
                                    let version =
                                        options["preconditions"]["resourceVersion"].as_str();
                                    if uid.is_none_or(|uid| {
                                        current.metadata.uid.as_deref() == Some(uid)
                                    }) && version.is_none_or(|version| {
                                        current.metadata.resource_version.as_deref()
                                            == Some(version)
                                    }) {
                                        state.current = None;
                                        state.removals += 1;
                                        if row == "response-loss" {
                                            state.current = Some(successor);
                                            return Err(std::io::Error::new(
                                                std::io::ErrorKind::ConnectionReset,
                                                "injected exact DELETE response loss",
                                            ));
                                        }
                                        200
                                    } else {
                                        409
                                    }
                                } else {
                                    404
                                };
                                (
                                    code,
                                    serde_json::json!({
                                        "apiVersion":"v1", "kind":"Status", "code":code,
                                        "status":if code == 200 { "Success" } else { "Failure" },
                                        "reason":if code == 409 { "Conflict" } else { "Unknown" },
                                        "message":"exact package Job delete observation"
                                    }),
                                )
                            };
                            Ok::<_, std::io::Error>(
                                http::Response::builder()
                                    .status(code)
                                    .body(Body::from(serde_json::to_vec(&value).unwrap()))
                                    .unwrap(),
                            )
                        }
                    }
                });
                let client = kube::Client::new(service, "default");
                let provisioner = K8sPackageImageProvisioner::new(
                    client,
                    "awaken-system",
                    "registry.local:5000/environments",
                    Vec::new(),
                    true,
                )
                .unwrap();
                let error = provisioner.run_job(desired).await.unwrap_err();
                let reason = if timed_out { "timed out" } else { "failed" };
                assert_eq!(
                    error.to_string(),
                    awaken_worker_fleet_kubernetes::backend(format!(
                        "Kaniko Job `{name}` {reason}"
                    ))
                    .to_string(),
                    "{reason}/{row}: original build outcome, not cleanup success"
                );
                if row == "response-loss" {
                    let jobs = kube::Api::namespaced(provisioner.client.clone(), "awaken-system");
                    super::delete_exact_job(&jobs, &observed).await.unwrap();
                }
                let state = state.lock().unwrap();
                let expected_uid = match row {
                    "replacement" | "response-loss" => Some("job-b"),
                    "same" | "already-gone" => None,
                    _ => Some("job-a"),
                };
                assert_eq!(
                    state
                        .current
                        .as_ref()
                        .and_then(|job| job.metadata.uid.as_deref()),
                    expected_uid,
                    "{reason}/{row}: preserve every unowned successor"
                );
                assert_eq!(state.creates, 1, "{reason}/{row}: one original build");
                assert_eq!(state.reads, 1, "{reason}/{row}: no read of B as A proof");
                assert_eq!(
                    state.removals,
                    usize::from(matches!(row, "same" | "response-loss")),
                    "{reason}/{row}: only A may be removed"
                );
                assert_eq!(
                    state.deletes.len(),
                    match row {
                        "missing-uid" | "missing-version" => 0,
                        "response-loss" => 2,
                        _ => 1,
                    },
                    "{reason}/{row}: missing facts refuse DELETE"
                );
                for options in &state.deletes {
                    assert_eq!(options["preconditions"]["uid"], "job-a", "{reason}/{row}");
                    assert_eq!(
                        options["preconditions"]["resourceVersion"], "7",
                        "{reason}/{row}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn image_check_retries_zero_pod_snapshot_across_same_name_recreation() {
        /* End-to-end observation rule. Causes: C1 create/reuse returns Job A;
         * C2 GET observes A succeeded; C3 LIST races TTL and returns zero Pods;
         * C4 re-GET observes same-name Job B; C5 the next observation returns
         * B plus its exact successful Pod. Effects: E1 do not return the former
         * invalid-evidence 503 at C3; E2 never combine A with B's Pod; E3
         * return B's immutable kubelet digest. */
        let image = format!("registry.local/base@sha256:{}", "a".repeat(64));
        let builder = test_builder();
        let (_, desired) = builder.image_check_job(&image, None).unwrap();
        let mut job_a = desired.clone();
        job_a.metadata.uid = Some("job-a".into());
        job_a.metadata.resource_version = Some("1".into());
        job_a.status = Some(k8s_openapi::api::batch::v1::JobStatus {
            succeeded: Some(1),
            failed: Some(0),
            active: Some(0),
            ..Default::default()
        });
        let mut job_b = job_a.clone();
        job_b.metadata.uid = Some("job-b".into());
        job_b.metadata.resource_version = Some("2".into());
        let mut pod_b = owned_pod("job-b");
        pod_b.metadata.name = Some("shared-check-pod-b".into());
        pod_b.status = Some(k8s_openapi::api::core::v1::PodStatus {
            container_statuses: Some(vec![k8s_openapi::api::core::v1::ContainerStatus {
                name: "verify".into(),
                image: image.clone(),
                image_id: format!("containerd://{image}"),
                ready: false,
                restart_count: 0,
                started: Some(false),
                ..Default::default()
            }]),
            ..Default::default()
        });

        let calls = Arc::new(Mutex::new(0usize));
        let service = tower::service_fn({
            let calls = Arc::clone(&calls);
            move |_request: http::Request<Body>| {
                let call = {
                    let mut calls = calls.lock().unwrap();
                    *calls += 1;
                    *calls
                };
                let value = match call {
                    1 | 2 => serde_json::to_value(&job_a).unwrap(),
                    3 => {
                        serde_json::json!({"apiVersion":"v1","kind":"PodList","metadata":{},"items":[]})
                    }
                    4 | 5 | 7 => serde_json::to_value(&job_b).unwrap(),
                    6 => {
                        serde_json::json!({"apiVersion":"v1","kind":"PodList","metadata":{},"items":[pod_b]})
                    }
                    other => panic!("unexpected Kubernetes request {other}"),
                };
                async move {
                    Ok::<_, std::convert::Infallible>(
                        http::Response::builder()
                            .status(200)
                            .body(Body::from(serde_json::to_vec(&value).unwrap()))
                            .unwrap(),
                    )
                }
            }
        });
        let client = kube::Client::new(service, "default");
        let provisioner = K8sPackageImageProvisioner::new(
            client,
            "awaken-system",
            "registry.local:5000/environments",
            Vec::new(),
            true,
        )
        .unwrap();
        assert_eq!(
            provisioner
                .resolve_image_identity(&image, None)
                .await
                .unwrap(),
            Some(image),
            "C1-C5/E1-E3"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            7,
            "the incoherent snapshot must be retried once"
        );
    }

    #[tokio::test]
    async fn package_build_objects_expose_only_secret_free_release_correlation() {
        /* Release-correlation cause/effect table — R1:
         * C1 one deterministic recipe is pushed to one generated destination;
         * C2 the same Job carries private recipe, proxy, Registry auth, and base
         * image inputs; C3 package realization has already admitted only an
         * unrestricted build; C4 the executor alone reads the explicitly selected
         * Registry config. Effects: E1 Job and Pod template expose the exact
         * recipe fingerprint and destination; E2 no C2 material enters
         * annotations; E3 both objects select the canonical sandbox default-deny
         * plus open-egress policies; E4 the trusted-stage group alone gets read-only access
         * to the 0440 Secret file. Rule R1=C1+C2+C3+C4=>E1+E2+E3+E4. The termination
         * message remains the immutable
         * build result; these two fields are correlation only, not another build
         * record or completion authority.
         */
        let builder = test_builder();
        let packages = package_requirements();
        let (mut config, job, destination) = builder
            .build_objects("registry.local/base@sha256:exact", &packages)
            .unwrap();
        config.metadata.uid = Some("config-uid".into());
        let job = builder
            .bind_package_job(&config, job, PACKAGE_BUILD_JOB_KIND)
            .unwrap();
        let fingerprint = destination
            .rsplit_once(':')
            .map(|(_, fingerprint)| fingerprint)
            .unwrap();
        let job_annotations = job.metadata.annotations.as_ref().unwrap();
        let pod_annotations = job
            .spec
            .as_ref()
            .and_then(|spec| spec.template.metadata.as_ref())
            .and_then(|metadata| metadata.annotations.as_ref())
            .unwrap();
        let expected_labels = BTreeMap::from([
            ("app".to_owned(), "awaken-sandbox".to_owned()),
            ("awaken-egress".to_owned(), "open".to_owned()),
            (
                "app.kubernetes.io/managed-by".to_owned(),
                "awaken-environment-builder".to_owned(),
            ),
        ]);
        let pod_labels = job
            .spec
            .as_ref()
            .and_then(|spec| spec.template.metadata.as_ref())
            .and_then(|metadata| metadata.labels.as_ref());
        assert_eq!(
            job.metadata.labels.as_ref(),
            Some(&expected_labels),
            "R1/E3 Job"
        );
        assert_eq!(pod_labels, Some(&expected_labels), "R1/E3 Pod");
        let pod_spec = job.spec.as_ref().unwrap().template.spec.as_ref().unwrap();
        assert_eq!(
            pod_spec.security_context.as_ref().unwrap().fs_group,
            Some(10001),
            "R1/E4 trusted-stage fsGroup"
        );
        assert_eq!(
            pod_spec.containers[0]
                .security_context
                .as_ref()
                .unwrap()
                .run_as_user,
            Some(10001),
            "R1/E4"
        );
        let credential_mode = pod_spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|volume| volume.name == "registry-auth")
            .and_then(|volume| volume.secret.as_ref())
            .and_then(|secret| secret.items.as_ref())
            .and_then(|items| items.first())
            .and_then(|item| item.mode);
        assert_eq!(credential_mode, Some(0o440), "R1/E4");

        for annotations in [job_annotations, pod_annotations] {
            assert_eq!(
                annotations
                    .get(PACKAGE_RECIPE_FINGERPRINT_ANNOTATION)
                    .map(String::as_str),
                Some(fingerprint),
                "R1/E1 exact deterministic recipe identity"
            );
            assert_eq!(
                annotations
                    .get(PACKAGE_IMAGE_DESTINATION_ANNOTATION)
                    .map(String::as_str),
                Some(destination.as_str()),
                "R1/E1 exact Kaniko push target"
            );
            assert_eq!(
                annotations
                    .get(PACKAGE_CONFIG_MAP_UID_ANNOTATION)
                    .map(String::as_str),
                Some("config-uid"),
                "R1/E1 API-observed ConfigMap incarnation"
            );
            assert_eq!(
                annotations
                    .get(PACKAGE_JOB_KIND_ANNOTATION)
                    .map(String::as_str),
                Some(PACKAGE_BUILD_JOB_KIND),
                "R1/E1 exact Job role"
            );
            assert_eq!(
                annotations
                    .get(PACKAGE_REALIZATION_CONTRACT_ANNOTATION)
                    .map(String::as_str),
                Some(K8S_PACKAGE_REALIZATION_CONTRACT_VERSION),
                "R1/E1 versioned contract"
            );
            assert!(
                annotations.values().all(|value| {
                    !value.contains("@playwright/mcp")
                        && !value.contains("proxy.internal")
                        && !value.contains("registry-auth")
                        && !value.contains("registry.local/base")
                }),
                "R1/E2 recipes, proxy coordinates, auth Secret names, and base inputs stay private"
            );
        }
    }

    #[tokio::test]
    async fn package_destination_retry_probe_preserves_release_correlation_and_digest() {
        /* Release-correlation cause/effect table — R2/R3:
         * C1 the destination is missing, so the existing Kaniko Job runs;
         * C2 Kaniko pushed it but the process crashed before its durable
         * receipt, so the retry reaches the existing destination image-check;
         * C3 a base/general image is checked outside package realization; C4 a
         * pulled image can execute untrusted entrypoint code during verification.
         * Effects: E1 the Build Job/Pod owns the recipe+destination pair; E2 the
         * check Job/Pod reuses that exact pair and kubelet imageID recovers the
         * immutable digest; E3 a generic check carries no package provenance;
         * E4 every check Job/Pod selects the canonical default-deny policy and
         * no open-egress policy. Rules: R2=C1=>E1; R3=C2+C4=>E2+E4;
         * R4=C3+C4=>E3+E4.
         */
        let builder = test_builder();
        let packages = package_requirements();
        let (mut config, build_job, destination) = builder
            .build_objects("registry.local/base@sha256:exact", &packages)
            .unwrap();
        config.metadata.uid = Some("config-uid".into());
        let build_job = builder
            .bind_package_job(&config, build_job, PACKAGE_BUILD_JOB_KIND)
            .unwrap();
        let build_annotations = build_job.metadata.annotations.as_ref().unwrap();
        let (_, retry_check) = builder
            .image_check_job(&destination, Some(&config))
            .unwrap();
        let retry_annotations = retry_check.metadata.annotations.as_ref().unwrap();
        let retry_pod_annotations = retry_check
            .spec
            .as_ref()
            .and_then(|spec| spec.template.metadata.as_ref())
            .and_then(|metadata| metadata.annotations.as_ref())
            .unwrap();
        let retry_image = retry_check
            .spec
            .as_ref()
            .and_then(|spec| spec.template.spec.as_ref())
            .and_then(|spec| spec.containers.first())
            .and_then(|container| container.image.as_deref());

        for key in [
            PACKAGE_REALIZATION_CONTRACT_ANNOTATION,
            PACKAGE_RECIPE_FINGERPRINT_ANNOTATION,
            PACKAGE_IMAGE_DESTINATION_ANNOTATION,
            PACKAGE_CONFIG_MAP_UID_ANNOTATION,
        ] {
            assert_eq!(
                retry_annotations.get(key),
                build_annotations.get(key),
                "R3/E2 Job join key `{key}`"
            );
            assert_eq!(
                retry_pod_annotations.get(key),
                build_annotations.get(key),
                "R3/E2 Pod join key `{key}`"
            );
        }
        assert_eq!(
            retry_annotations
                .get(PACKAGE_JOB_KIND_ANNOTATION)
                .map(String::as_str),
            Some(PACKAGE_IMAGE_CHECK_JOB_KIND),
            "R3/E2 exact check role"
        );
        assert_eq!(retry_image, Some(destination.as_str()), "R3/E2 target");
        let deny_labels = BTreeMap::from([("app".to_owned(), "awaken-sandbox".to_owned())]);
        assert_eq!(
            retry_check.metadata.labels.as_ref(),
            Some(&deny_labels),
            "R3/E4 Job"
        );
        assert_eq!(
            retry_check
                .spec
                .as_ref()
                .and_then(|spec| spec.template.metadata.as_ref())
                .and_then(|metadata| metadata.labels.as_ref()),
            Some(&deny_labels),
            "R3/E4 Pod"
        );

        let digest = "a".repeat(64);
        let immutable = format!("registry.local:5000/environments/awaken-packages@sha256:{digest}");
        let observed = image_check_identity(vec![k8s_openapi::api::core::v1::Pod {
            status: Some(k8s_openapi::api::core::v1::PodStatus {
                container_statuses: Some(vec![k8s_openapi::api::core::v1::ContainerStatus {
                    image: destination.clone(),
                    image_id: format!("containerd://{immutable}"),
                    name: "verify".into(),
                    ready: false,
                    restart_count: 0,
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }]);
        assert_eq!(
            immutable_registry_identity(observed),
            Some(immutable),
            "R3/E2 exact kubelet digest"
        );

        let (_, generic_check) = builder
            .image_check_job("registry.local/base:mutable", None)
            .unwrap();
        assert!(
            !generic_check
                .metadata
                .annotations
                .as_ref()
                .is_some_and(|annotations| {
                    annotations.contains_key(PACKAGE_REALIZATION_CONTRACT_ANNOTATION)
                }),
            "R4/E3 Job"
        );
        assert_eq!(
            generic_check.metadata.labels.as_ref(),
            Some(&deny_labels),
            "R4/E4 Job"
        );
        let generic_pod_metadata = generic_check
            .spec
            .as_ref()
            .and_then(|spec| spec.template.metadata.as_ref())
            .expect("R4 image-check Pod metadata");
        assert!(generic_pod_metadata.annotations.is_none(), "R4/E3 Pod");
        assert_eq!(
            generic_pod_metadata.labels.as_ref(),
            Some(&deny_labels),
            "R4/E4 Pod"
        );
    }

    #[test]
    fn image_check_lifecycle_has_one_shared_success_and_bounded_retry_path() {
        // Causes: C1 a deterministic check is absent after TTL/peer cleanup; C2
        // its Job succeeds; C3 kubelet reports a terminal pull miss; C4 the Job
        // fails or exceeds its deadline. Effects: E1 recreate the same named
        // observation; E2 retain successful observation for TTL sharing; E3
        // delete and report missing so Kaniko may run; E4 delete and report a
        // bounded unavailable error. Rules: R1 C1=>E1; R2 C2=>E2; R3 C3=>E3;
        // R4 C4=>E4. No rule creates a parallel cache or durable Job authority.
        assert!(
            matches!(
                image_check_observation(None),
                ImageCheckObservation::Missing
            ),
            "R1"
        );
        assert_eq!(
            image_check_disposition(true, false, false, false),
            ImageCheckDisposition::Available,
            "R2"
        );
        assert_eq!(
            image_check_disposition(false, true, false, false),
            ImageCheckDisposition::Missing,
            "R3"
        );
        assert!(
            matches!(
                image_check_disposition(false, false, true, false),
                ImageCheckDisposition::Unavailable(_)
            ),
            "R4"
        );
    }

    #[tokio::test]
    async fn successful_image_checks_outlive_an_ordinary_session_creation_window() {
        // Causes: C1 a generic base-image check succeeds; C2 a package-image
        // check succeeds; C3 the Job is pending, failed, or has passed its TTL.
        // Effects: E1 both exact successful Job/Pod observations remain reusable
        // for an hour across Sessions; E2 the existing lifecycle still handles
        // pending, failure, and TTL expiry without another cache. Decision rules:
        // R1=C1=>E1, R2=C2=>E1, R3=C3=>E2. The retention exceeds the bounded
        // probe window, so a normal later Session does not schedule a new pull.
        let builder = test_builder();
        let base = "registry.local/base@sha256:exact";
        let (mut config, _, destination) = builder
            .build_objects(base, &package_requirements())
            .unwrap();
        config.metadata.uid = Some("config-uid".into());
        for (image, package_config) in [(base, None), (destination.as_str(), Some(&config))] {
            let (_, job) = builder.image_check_job(image, package_config).unwrap();
            let spec = job.spec.unwrap();
            assert_eq!(spec.ttl_seconds_after_finished, Some(60 * 60), "R1/R2:E1");
            assert!(
                i64::from(spec.ttl_seconds_after_finished.unwrap())
                    > spec.active_deadline_seconds.unwrap(),
                "R1/R2:E1 proof survives the bounded pull window"
            );
        }
        assert_eq!(
            image_check_disposition(false, false, false, false),
            ImageCheckDisposition::Continue,
            "R3:E2 pending check is not proof"
        );
        assert!(
            matches!(
                image_check_disposition(false, false, true, false),
                ImageCheckDisposition::Unavailable(_)
            ),
            "R3:E2 failed check is not proof"
        );
        assert!(
            matches!(
                image_check_observation(None),
                ImageCheckObservation::Missing
            ),
            "R3:E2 TTL expiry returns to the same probe path"
        );
    }

    #[test]
    fn only_an_exact_registry_digest_can_short_circuit_a_package_build() {
        // Causes: C1 an operator base or cached destination carries one exact
        // sha256 digest; C2 it is mutable or malformed. Effects: E1 reuse that
        // identity without a redundant kubelet probe; E2 fail closed and keep
        // the authoritative pull/build path. Rules: R1 C1=>E1; R2 C2=>E2.
        let digest = "a".repeat(64);
        let exact = format!("registry.local/environments/awaken-packages@sha256:{digest}");
        assert_eq!(
            immutable_registry_identity(Some(exact.clone())),
            Some(exact),
            "R1: an immutable base/destination is reusable across Coordinator restarts"
        );
        assert_eq!(
            immutable_registry_identity(Some(
                "registry.local/environments/awaken-packages:mutable".into()
            )),
            None,
            "R2: a mutable tag must still execute the authoritative probe/build path"
        );
        assert_eq!(
            immutable_registry_identity(Some(
                "registry.local/environments/awaken-packages@sha256:short".into()
            )),
            None,
            "R2: a malformed digest must fail closed"
        );
    }

    #[test]
    fn immutable_identity_uses_the_shared_strict_realization_parser() {
        // IP1 canonical digest => accepted by the existing realization owner;
        // IP2 absent repository, extra @, uppercase digest or control bytes =>
        // no reusable identity. Both image availability and node preparation
        // use this owner; no looser parallel digest recognition remains.
        let digest = "a".repeat(64);
        for reference in [
            format!("@sha256:{digest}"),
            format!("repo@other@sha256:{digest}"),
            format!("repo@sha256:{}", "A".repeat(64)),
            format!("repo\n@sha256:{digest}"),
        ] {
            assert!(immutable_registry_identity(Some(reference)).is_none());
        }
    }

    #[test]
    fn demand_aware_availability_accepts_only_the_exact_stored_digest() {
        // Cause/effect decision table for the side-effect-free availability
        // decision after the annotated destination probe: R1 exact immutable
        // kubelet imageID equals the Ready row -> available; R2 destination is
        // missing -> unavailable; R3 another digest is observed -> unavailable;
        // R4 the stored identity is mutable/malformed -> unavailable. The
        // Coordinator test owns the resulting Ready invalidation and proves no
        // build occurs outside the claim/lease worker; build_objects tests own
        // the exact recipe/destination annotations supplied to the probe.
        let digest = "a".repeat(64);
        let stored = format!("registry.local/environments/awaken-packages@sha256:{digest}");
        assert!(
            package_image_matches_stored_identity(Some(stored.clone()), &stored),
            "R1 exact destination digest"
        );
        assert!(
            !package_image_matches_stored_identity(None, &stored),
            "R2 missing destination"
        );
        let drifted = format!(
            "registry.local/environments/awaken-packages@sha256:{}",
            "b".repeat(64)
        );
        assert!(
            !package_image_matches_stored_identity(Some(drifted), &stored),
            "R3 digest drift"
        );
        assert!(
            !package_image_matches_stored_identity(
                Some("registry.local/environments/awaken-packages:mutable".into()),
                "registry.local/environments/awaken-packages:mutable",
            ),
            "R4 mutable stored identity"
        );
    }

    #[test]
    fn only_a_terminal_pull_result_means_the_registry_image_is_missing() {
        assert_eq!(
            image_check_disposition(false, true, false, false),
            ImageCheckDisposition::Missing
        );
        assert!(matches!(
            image_check_disposition(false, false, true, false),
            ImageCheckDisposition::Unavailable(_)
        ));
        assert!(matches!(
            image_check_disposition(false, false, false, true),
            ImageCheckDisposition::Unavailable(_)
        ));
        assert_eq!(
            image_check_disposition(false, false, false, false),
            ImageCheckDisposition::Continue
        );
    }

    #[test]
    fn a_terminal_kubelet_pull_failure_falls_through_to_build_without_waiting_for_job_timeout() {
        for reason in ["ErrImagePull", "ImagePullBackOff", "InvalidImageName"] {
            assert!(terminal_image_pull_reason(Some(reason)), "{reason}");
        }
        for reason in [None, Some("ContainerCreating"), Some("PodInitializing")] {
            assert!(!terminal_image_pull_reason(reason), "{reason:?}");
        }
    }

    #[test]
    fn a_large_uncached_environment_image_gets_a_bounded_multi_minute_pull_window() {
        const { assert!(IMAGE_CHECK_TIMEOUT_SECS >= 10 * 60) };
        assert!(
            image_check_client_timeout()
                > std::time::Duration::from_secs(IMAGE_CHECK_TIMEOUT_SECS as u64),
            "the observer must outlive the Kubernetes Job deadline"
        );
    }

    #[test]
    fn a_cold_desktop_package_build_outlives_the_observed_ten_minute_failure() {
        const { assert!(super::PACKAGE_BUILD_TIMEOUT_SECS >= 30 * 60) };
        const { assert!(super::PACKAGE_BUILD_TIMEOUT_SECS > IMAGE_CHECK_TIMEOUT_SECS) };
    }

    #[tokio::test]
    async fn package_builder_job_is_kaniko_bounded_and_registry_backed() {
        // C1 admitted recipe -> R1 deterministic input/destination and bounded
        // serial Job. C2 optional proxy/HTTP -> R2 host-scoped transport in all
        // stages, no global TLS bypass. C3 untrusted RUN -> R3 no credential or
        // receipt mount, RO base cache, no publish/cache push/ambient helpers.
        // C4 trusted push -> R4 non-root/RO-rootfs and regular-file-only input.
        // C5 invalid registry/image/proxy -> R5 reject before API mutation.
        // C6 base is a private OCI index instead of a single manifest. R6
        // both prefetch and credential-free RUN enable the pinned upstream
        // index cache: the warmer persists the digest-verified index and the
        // executor selects its platform locally, without registry auth. The
        // runtime decision table covers single/default => offline success,
        // index/default => refusal, index/enabled => offline success; the same
        // canonical flag must reach both stages, never a second resolver.
        use crate::package_realization::{
            KANIKO_BUILD_CONTAINER, KANIKO_PREFETCH_CONTAINER, KANIKO_PUSH_CONTAINER,
        };
        let client = awaken_outbound_http::kubernetes_control_client(kube::Config::new(
            "http://127.0.0.1:1/".parse().unwrap(),
        ))
        .unwrap();
        let builder = K8sPackageImageProvisioner::new(
            client.clone(),
            "awaken-system",
            "registry.local:5000/environments",
            vec!["registry-pull".into()],
            true,
        )
        .unwrap()
        .with_kaniko_image("registry.local/kaniko:debug")
        .unwrap()
        .with_registry_push_secret("registry-push")
        .unwrap()
        .with_forward_proxy(ForwardProxy {
            url: "http://proxy.internal:8080".into(),
        })
        .unwrap();
        let packages = package_requirements();
        let (config, job, destination) = builder
            .build_objects("registry.local/base@sha256:exact", &packages)
            .unwrap();
        let (recipe, fingerprint) = awaken_container_contract::package_image_recipe(
            "registry.local/base@sha256:exact",
            "",
            &packages,
        )
        .unwrap();
        assert_eq!(
            config.data.unwrap(),
            BTreeMap::from([("Dockerfile".into(), recipe)]),
            "R1 one recipe"
        );
        assert_eq!(
            destination,
            format!("registry.local:5000/environments/awaken-packages:{fingerprint}")
        );
        let spec = job.spec.unwrap();
        assert_eq!(spec.backoff_limit, Some(0));
        assert_eq!(spec.active_deadline_seconds, Some(1800));
        let pod = spec.template.spec.unwrap();
        assert_eq!(pod.automount_service_account_token, Some(false));
        assert_eq!(pod.share_process_namespace, Some(false));
        assert_eq!(
            pod.image_pull_secrets.as_ref().unwrap()[0].name,
            "registry-pull"
        );
        let init = pod.init_containers.as_ref().unwrap();
        assert_eq!(init.len(), 2);
        assert_eq!(init[0].name, KANIKO_PREFETCH_CONTAINER);
        assert_eq!(init[0].command.as_ref().unwrap(), &["/kaniko/warmer"]);
        assert_eq!(init[1].name, KANIKO_BUILD_CONTAINER);
        for stage in init {
            assert!(
                stage.env.as_ref().is_some_and(|values| values
                    .iter()
                    .any(|value| value.name == "FF_KANIKO_CACHE_IMAGE_INDEX"
                        && value.value.as_deref() == Some("true")
                        && value.value_from.is_none())),
                "R6 private OCI indexes resolve from the shared read-only cache"
            );
        }
        assert_eq!(pod.containers.len(), 1);
        assert_eq!(pod.containers[0].name, KANIKO_PUSH_CONTAINER);
        let build = &init[1];
        for stage in init.iter().chain(pod.containers.iter()) {
            assert_eq!(stage.image.as_deref(), Some("registry.local/kaniko:debug"));
            let resources = stage.resources.as_ref().unwrap();
            let requests = resources.requests.as_ref().unwrap();
            let limits = resources.limits.as_ref().unwrap();
            assert_eq!(requests["cpu"].0, "100m");
            assert_eq!(requests["memory"].0, "268435456");
            assert_eq!(requests["ephemeral-storage"].0, "1073741824");
            assert_eq!(limits["cpu"].0, "2");
            assert_eq!(limits["memory"].0, "2147483648");
            assert_eq!(limits["ephemeral-storage"].0, "8589934592");
            assert_eq!(
                stage.security_context.as_ref().unwrap().privileged,
                Some(false)
            );
            assert_eq!(
                stage
                    .security_context
                    .as_ref()
                    .unwrap()
                    .allow_privilege_escalation,
                Some(false)
            );
            assert_eq!(
                stage
                    .security_context
                    .as_ref()
                    .unwrap()
                    .seccomp_profile
                    .as_ref()
                    .unwrap()
                    .type_,
                "RuntimeDefault"
            );
            assert!(
                stage
                    .args
                    .as_ref()
                    .unwrap()
                    .iter()
                    .any(|a| a == "--insecure-registry=registry.local:5000"),
                "R2"
            );
            assert!(
                !stage
                    .args
                    .as_ref()
                    .unwrap()
                    .iter()
                    .any(|a| a == "--insecure" || a.contains("skip-tls")),
                "R2"
            );
            for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
                assert!(
                    stage.env.as_ref().unwrap().iter().any(|v| v.name == name
                        && v.value.as_deref() == Some("http://proxy.internal:8080")),
                    "R2"
                );
            }
        }
        assert_eq!(
            build.security_context.as_ref().unwrap().run_as_user,
            Some(0)
        );
        let mounts = build.volume_mounts.as_ref().unwrap();
        assert!(
            !mounts
                .iter()
                .any(|m| m.name == "registry-auth" || m.name == "push-receipt"),
            "R3"
        );
        assert!(
            mounts
                .iter()
                .any(|m| m.name == "base-cache" && m.read_only == Some(true)),
            "R3"
        );
        for flag in [
            "--no-push",
            "--no-push-cache",
            "--cache-run-layers=false",
            "--cache-copy-layers=false",
            "--credential-helpers=",
            "--tar-path=/output/image.tar",
            "--build-arg=HTTP_PROXY=http://proxy.internal:8080",
        ] {
            assert!(
                build.args.as_ref().unwrap().iter().any(|a| a == flag),
                "R3 {flag}"
            );
        }
        let push = &pod.containers[0];
        assert_eq!(
            push.security_context.as_ref().unwrap().run_as_user,
            Some(10001)
        );
        assert_eq!(
            push.security_context
                .as_ref()
                .unwrap()
                .read_only_root_filesystem,
            Some(true)
        );
        assert!(
            push.args.as_ref().unwrap()[0].contains("test ! -L /output/image.tar"),
            "R4 no symlink/OCI-directory traversal"
        );
        assert!(
            push.volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .any(|m| m.name == "build-output" && m.read_only == Some(true))
        );
        assert!(
            pod.volumes
                .as_ref()
                .unwrap()
                .iter()
                .all(|v| v.host_path.is_none())
        );
        assert!(
            K8sPackageImageProvisioner::new(
                client.clone(),
                "awaken-system",
                "registry.local/bad\ninput",
                Vec::new(),
                false
            )
            .is_err(),
            "R5"
        );
        assert!(
            K8sPackageImageProvisioner::new(
                client.clone(),
                "awaken-system",
                "registry.local/images",
                Vec::new(),
                false
            )
            .unwrap()
            .with_kaniko_image("bad image")
            .is_err(),
            "R5"
        );
        for url in [
            "file:///tmp/proxy",
            "http://user:password@proxy.internal:8080",
        ] {
            assert!(
                K8sPackageImageProvisioner::new(
                    client.clone(),
                    "awaken-system",
                    "registry.local/images",
                    Vec::new(),
                    false
                )
                .unwrap()
                .with_forward_proxy(ForwardProxy { url: url.into() })
                .is_err(),
                "R5 credential-free transport"
            );
        }
    }
    #[tokio::test]
    async fn kaniko_credentials_and_tls_are_explicit_independent_inputs() {
        // Complete interacting table: C1 kubelet pull Secret (absent/present),
        // C2 executor push Secret (absent/present). R00/R10 => E1 no credential
        // volume; R01/R11 => E2 mount only C2 read-only at /kaniko/.docker.
        // All rules: E3 kubelet retains C1, TLS stays verified, proxy is absent.
        // C3 invalid Secret name => E4 construction fails before any API write.
        for pull in [Vec::new(), vec!["pull-only".to_owned()]] {
            for push in [None, Some("push-only")] {
                let client = awaken_outbound_http::kubernetes_control_client(kube::Config::new(
                    "http://127.0.0.1:1/".parse().unwrap(),
                ))
                .unwrap();
                let mut builder = K8sPackageImageProvisioner::new(
                    client,
                    "awaken-system",
                    "registry.local/images",
                    pull.clone(),
                    false,
                )
                .unwrap();
                if let Some(name) = push {
                    builder = builder.with_registry_push_secret(name).unwrap();
                }
                let (_, job, _) = builder
                    .build_objects("registry.local/base@sha256:exact", &package_requirements())
                    .unwrap();
                let pod = job.spec.unwrap().template.spec.unwrap();
                assert_eq!(
                    pod.image_pull_secrets
                        .unwrap()
                        .iter()
                        .map(|r| r.name.clone())
                        .collect::<Vec<_>>(),
                    pull,
                    "E3"
                );
                let secret = pod.volumes.unwrap().into_iter().find_map(|v| v.secret);
                assert_eq!(
                    secret.as_ref().and_then(|s| s.secret_name.as_deref()),
                    push,
                    "E1/E2"
                );
                if let Some(secret) = secret {
                    assert_eq!(secret.items.unwrap()[0].mode, Some(0o440), "E2");
                }
                let executor = &pod.containers[0];
                assert_eq!(
                    executor.image.as_deref(),
                    Some(awaken_container_contract::DEFAULT_K8S_KANIKO_IMAGE),
                    "one default owner"
                );
                assert!(
                    !executor
                        .env
                        .as_ref()
                        .unwrap()
                        .iter()
                        .any(|v| v.name.contains("PROXY")),
                    "E3 no proxy"
                );
                assert!(
                    !executor
                        .args
                        .as_ref()
                        .unwrap()
                        .iter()
                        .any(|a| a.starts_with("--insecure")
                            || a.contains("skip-tls")
                            || a.starts_with("--build-arg")),
                    "E3"
                );
                assert_eq!(
                    executor
                        .volume_mounts
                        .as_ref()
                        .unwrap()
                        .iter()
                        .any(|m| m.mount_path == "/kaniko/.docker" && m.read_only == Some(true)),
                    push.is_some(),
                    "E1/E2"
                );
            }
        }
        for invalid in [
            "",
            "Uppercase",
            "bad name",
            "../secret",
            "-bad",
            "bad-",
            "a..b",
        ] {
            assert!(
                test_builder().with_registry_push_secret(invalid).is_err(),
                "E4 {invalid:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn resolve_image_identity_recreates_podless_succeeded_job_instead_of_livelocking() {
        // Cause/effect (FMECA #4a):
        // C1 existing deterministic image-check Job A is Complete (succeeded=1)
        //    but its Pod was already reaped (exact_pod_count=0);
        // C2 same incarnation persists past STALE_PODLESS_JOB_POLL_THRESHOLD;
        // C3 replacement Job B runs and completes with 1 verified Pod.
        // Effects: E1 provisioner issues UID+RV-fenced DELETE on Job A;
        // E2 provisioner creates Job B; E3 returns immutable digest without livelock.
        struct State {
            current_job: Option<Job>,
            current_pods: Vec<Pod>,
            deletes: Vec<serde_json::Value>,
            creates: usize,
        }
        let image = "registry.local:5000/environments:test";
        let digest = format!("registry.local:5000/environments@sha256:{}", "a".repeat(64));
        let probe_client = kube::Client::new(
            tower::service_fn(|_req: http::Request<Body>| async {
                Ok::<_, std::io::Error>(http::Response::new(Body::empty()))
            }),
            "default",
        );
        let template_provisioner = K8sPackageImageProvisioner::new(
            probe_client,
            "awaken-system",
            "registry.local:5000/environments",
            Vec::new(),
            true,
        )
        .unwrap();
        let (name, desired) = template_provisioner.image_check_job(image, None).unwrap();

        let mut job_a = desired.clone();
        job_a.metadata.uid = Some("job-a".into());
        job_a.metadata.resource_version = Some("7".into());
        job_a.status = Some(k8s_openapi::api::batch::v1::JobStatus {
            succeeded: Some(1),
            ..Default::default()
        });

        let mut job_b = desired.clone();
        job_b.metadata.uid = Some("job-b".into());
        job_b.metadata.resource_version = Some("8".into());
        job_b.status = Some(k8s_openapi::api::batch::v1::JobStatus {
            succeeded: Some(1),
            ..Default::default()
        });

        let mut pod_b = owned_pod("job-b");
        pod_b.metadata.name = Some(format!("{name}-pod-b"));
        pod_b.status = Some(k8s_openapi::api::core::v1::PodStatus {
            container_statuses: Some(vec![k8s_openapi::api::core::v1::ContainerStatus {
                name: "verify".into(),
                image_id: format!("docker-pullable://{digest}"),
                ..Default::default()
            }]),
            ..Default::default()
        });

        let state = Arc::new(Mutex::new(State {
            current_job: Some(job_a.clone()),
            current_pods: Vec::new(),
            deletes: Vec::new(),
            creates: 0,
        }));
        let job_path = format!("/apis/batch/v1/namespaces/awaken-system/jobs/{name}");
        let service = tower::service_fn({
            let state = state.clone();
            let job_b = job_b.clone();
            let pod_b = pod_b.clone();
            let job_path = job_path.clone();
            move |request: http::Request<Body>| {
                let state = state.clone();
                let job_b = job_b.clone();
                let pod_b = pod_b.clone();
                let job_path = job_path.clone();
                async move {
                    let method = request.method().clone();
                    let path = request.uri().path().to_owned();
                    let (code, value) = if method == http::Method::POST
                        && path == "/apis/batch/v1/namespaces/awaken-system/jobs"
                    {
                        let mut st = state.lock().unwrap();
                        st.creates += 1;
                        if let Some(existing) = st.current_job.clone() {
                            (
                                409,
                                serde_json::json!({
                                    "apiVersion": "v1", "kind": "Status", "code": 409,
                                    "status": "Failure", "reason": "AlreadyExists",
                                    "message": existing.metadata.name.unwrap_or_default()
                                }),
                            )
                        } else {
                            st.current_job = Some(job_b.clone());
                            st.current_pods = vec![pod_b.clone()];
                            (201, serde_json::to_value(job_b).unwrap())
                        }
                    } else if method == http::Method::GET && path == job_path {
                        let st = state.lock().unwrap();
                        match st.current_job.clone() {
                            Some(job) => (200, serde_json::to_value(job).unwrap()),
                            None => (
                                404,
                                serde_json::json!({
                                    "apiVersion": "v1", "kind": "Status", "code": 404,
                                    "status": "Failure", "reason": "NotFound"
                                }),
                            ),
                        }
                    } else if method == http::Method::GET
                        && path == "/api/v1/namespaces/awaken-system/pods"
                    {
                        let st = state.lock().unwrap();
                        (
                            200,
                            serde_json::json!({
                                "apiVersion": "v1",
                                "kind": "PodList",
                                "metadata": {},
                                "items": st.current_pods
                            }),
                        )
                    } else if method == http::Method::DELETE && path == job_path {
                        let body = request.into_body().collect_bytes().await.unwrap();
                        let options: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let mut st = state.lock().unwrap();
                        st.deletes.push(options.clone());
                        let matches_precond = st.current_job.as_ref().is_some_and(|cur| {
                            cur.metadata.uid.as_deref() == options["preconditions"]["uid"].as_str()
                                && cur.metadata.resource_version.as_deref()
                                    == options["preconditions"]["resourceVersion"].as_str()
                        });
                        if matches_precond {
                            st.current_job = None;
                            (
                                200,
                                serde_json::json!({
                                    "apiVersion": "v1", "kind": "Status", "code": 200,
                                    "status": "Success"
                                }),
                            )
                        } else {
                            (
                                409,
                                serde_json::json!({
                                    "apiVersion": "v1", "kind": "Status", "code": 409,
                                    "status": "Failure", "reason": "Conflict"
                                }),
                            )
                        }
                    } else {
                        panic!("unexpected K8s request: {method} {path}");
                    };
                    Ok::<_, std::io::Error>(
                        http::Response::builder()
                            .status(code)
                            .body(Body::from(serde_json::to_vec(&value).unwrap()))
                            .unwrap(),
                    )
                }
            }
        });
        let client = kube::Client::new(service, "default");
        let provisioner = K8sPackageImageProvisioner::new(
            client,
            "awaken-system",
            "registry.local:5000/environments",
            Vec::new(),
            true,
        )
        .unwrap();

        let resolved = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provisioner.resolve_image_identity(image, None),
        )
        .await
        .expect("E3: pod-less completed Job must self-heal well before timeout (no livelock)")
        .expect("E3: replacement Job resolves image identity");
        assert_eq!(resolved.as_deref(), Some(digest.as_str()));
        let st = state.lock().unwrap();
        assert_eq!(
            st.deletes.len(),
            1,
            "E1: exactly one fenced DELETE of Job A"
        );
        assert_eq!(st.deletes[0]["preconditions"]["uid"], "job-a", "E1");
        assert_eq!(st.deletes[0]["preconditions"]["resourceVersion"], "7", "E1");
        assert_eq!(st.creates, 2, "E2: initial 409 create + fresh Job B create");
    }

    #[tokio::test(start_paused = true)]
    async fn resolve_image_identity_enforces_deadline_when_completed_job_stays_podless() {
        // Cause/effect (FMECA #4a deadline bound):
        // Even if every completed Job keeps losing its Pod, resolve_image_identity
        // MUST terminate with a timeout error once `image_check_client_timeout()`
        // elapses rather than spinning in an unbounded 250ms loop.
        let image = "registry.local:5000/environments:test-timeout";
        let probe_client = kube::Client::new(
            tower::service_fn(|_req: http::Request<Body>| async {
                Ok::<_, std::io::Error>(http::Response::new(Body::empty()))
            }),
            "default",
        );
        let template_provisioner = K8sPackageImageProvisioner::new(
            probe_client,
            "awaken-system",
            "registry.local:5000/environments",
            Vec::new(),
            true,
        )
        .unwrap();
        let (name, desired) = template_provisioner.image_check_job(image, None).unwrap();
        let mut job = desired.clone();
        job.metadata.uid = Some("job-podless".into());
        job.metadata.resource_version = Some("11".into());
        job.status = Some(k8s_openapi::api::batch::v1::JobStatus {
            succeeded: Some(1),
            ..Default::default()
        });
        let job_path = format!("/apis/batch/v1/namespaces/awaken-system/jobs/{name}");
        let service = tower::service_fn({
            let job = job.clone();
            let job_path = job_path.clone();
            move |request: http::Request<Body>| {
                let job = job.clone();
                let job_path = job_path.clone();
                async move {
                    let method = request.method().clone();
                    let path = request.uri().path().to_owned();
                    let (code, value) = if method == http::Method::POST {
                        (201, serde_json::to_value(job).unwrap())
                    } else if method == http::Method::GET && path == job_path {
                        (200, serde_json::to_value(job).unwrap())
                    } else if method == http::Method::GET
                        && path == "/api/v1/namespaces/awaken-system/pods"
                    {
                        (
                            200,
                            serde_json::json!({
                                "apiVersion": "v1",
                                "kind": "PodList",
                                "metadata": {},
                                "items": []
                            }),
                        )
                    } else if method == http::Method::DELETE && path == job_path {
                        (
                            200,
                            serde_json::json!({
                                "apiVersion": "v1", "kind": "Status", "code": 200,
                                "status": "Success"
                            }),
                        )
                    } else {
                        panic!("unexpected K8s request: {method} {path}");
                    };
                    Ok::<_, std::io::Error>(
                        http::Response::builder()
                            .status(code)
                            .body(Body::from(serde_json::to_vec(&value).unwrap()))
                            .unwrap(),
                    )
                }
            }
        });
        let client = kube::Client::new(service, "default");
        let provisioner = K8sPackageImageProvisioner::new(
            client,
            "awaken-system",
            "registry.local:5000/environments",
            Vec::new(),
            true,
        )
        .unwrap();

        let err = tokio::time::timeout(
            image_check_client_timeout() + std::time::Duration::from_secs(30),
            provisioner.resolve_image_identity(image, None),
        )
        .await
        .expect("deadline must terminate resolve_image_identity instead of livelocking")
        .expect_err("persistent pod-less Job past deadline must fail with timeout");
        assert!(
            err.to_string().contains("timed out"),
            "expected timeout error, got: {err}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn resolve_image_identity_fault_matrix_never_livelocks_or_emits_unfenced_delete() {
        // Amplification matrix over K8s image-check fault modes:
        //   - pod_reaped_after_polls: Pod disappears mid-poll or from poll 0
        //   - delete_returns_409: peer already replaced Job before our DELETE
        //   - duplicate_pods: >1 exact Pod for one incarnation -> InvalidCardinality
        //   - terminal_pull_fail: ErrImagePull -> Ok(None) + fenced DELETE
        // Invariants across ALL scenarios:
        //   I1: ALWAYS terminates well within deadline + 30s (zero livelock)
        //   I2: EVERY DELETE carries both non-empty preconditions.uid & resourceVersion
        //   I3: Never returns a digest when duplicate_pods or terminal_pull_fail is active
        #[derive(Clone, Copy, Debug)]
        enum FaultCase {
            PodReapedAtStartThenHeals,
            PodReapedWithDelete409PeerRace,
            DuplicatePodCardinality,
            TerminalImagePullFailure,
        }
        let digest = format!("registry.local:5000/environments@sha256:{}", "b".repeat(64));
        for case in [
            FaultCase::PodReapedAtStartThenHeals,
            FaultCase::PodReapedWithDelete409PeerRace,
            FaultCase::DuplicatePodCardinality,
            FaultCase::TerminalImagePullFailure,
        ] {
            let image = "registry.local:5000/environments:amp-matrix";
            let probe_client = kube::Client::new(
                tower::service_fn(|_req: http::Request<Body>| async {
                    Ok::<_, std::io::Error>(http::Response::new(Body::empty()))
                }),
                "default",
            );
            let template = K8sPackageImageProvisioner::new(
                probe_client,
                "awaken-system",
                "registry.local:5000/environments",
                Vec::new(),
                true,
            )
            .unwrap();
            let (name, desired) = template.image_check_job(image, None).unwrap();

            let mut job_a = desired.clone();
            job_a.metadata.uid = Some("amp-job-a".into());
            job_a.metadata.resource_version = Some("10".into());
            job_a.status = Some(k8s_openapi::api::batch::v1::JobStatus {
                succeeded: Some(if matches!(case, FaultCase::TerminalImagePullFailure) {
                    0
                } else {
                    1
                }),
                ..Default::default()
            });
            let mut job_b = desired.clone();
            job_b.metadata.uid = Some("amp-job-b".into());
            job_b.metadata.resource_version = Some("11".into());
            job_b.status = Some(k8s_openapi::api::batch::v1::JobStatus {
                succeeded: Some(1),
                ..Default::default()
            });
            let mut pod_b = owned_pod("amp-job-b");
            pod_b.metadata.name = Some(format!("{name}-b"));
            pod_b.status = Some(k8s_openapi::api::core::v1::PodStatus {
                container_statuses: Some(vec![k8s_openapi::api::core::v1::ContainerStatus {
                    name: "verify".into(),
                    image_id: format!("docker-pullable://{digest}"),
                    ..Default::default()
                }]),
                ..Default::default()
            });
            let mut pull_fail_pod = owned_pod("amp-job-a");
            pull_fail_pod.metadata.name = Some(format!("{name}-pullfail"));
            pull_fail_pod.status = Some(k8s_openapi::api::core::v1::PodStatus {
                container_statuses: Some(vec![k8s_openapi::api::core::v1::ContainerStatus {
                    name: "verify".into(),
                    state: Some(k8s_openapi::api::core::v1::ContainerState {
                        waiting: Some(k8s_openapi::api::core::v1::ContainerStateWaiting {
                            reason: Some("ImagePullBackOff".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            });

            struct MatrixState {
                current_job: Option<Job>,
                current_pods: Vec<Pod>,
                deletes: Vec<serde_json::Value>,
            }
            let initial_pods = match case {
                FaultCase::PodReapedAtStartThenHeals
                | FaultCase::PodReapedWithDelete409PeerRace => Vec::new(),
                FaultCase::DuplicatePodCardinality => {
                    vec![owned_pod("amp-job-a"), owned_pod("amp-job-a")]
                }
                FaultCase::TerminalImagePullFailure => vec![pull_fail_pod],
            };
            let st = Arc::new(Mutex::new(MatrixState {
                current_job: Some(job_a),
                current_pods: initial_pods,
                deletes: Vec::new(),
            }));
            let job_path = format!("/apis/batch/v1/namespaces/awaken-system/jobs/{name}");
            let service = tower::service_fn({
                let st = st.clone();
                let job_b = job_b.clone();
                let pod_b = pod_b.clone();
                let job_path = job_path.clone();
                move |req: http::Request<Body>| {
                    let st = st.clone();
                    let job_b = job_b.clone();
                    let pod_b = pod_b.clone();
                    let job_path = job_path.clone();
                    async move {
                        let method = req.method().clone();
                        let path = req.uri().path().to_owned();
                        let (code, val) = if method == http::Method::POST {
                            let mut s = st.lock().unwrap();
                            if s.current_job.is_some() {
                                (
                                    409,
                                    serde_json::json!({"apiVersion":"v1","kind":"Status","code":409,"status":"Failure","reason":"AlreadyExists"}),
                                )
                            } else {
                                s.current_job = Some(job_b.clone());
                                s.current_pods = vec![pod_b.clone()];
                                (201, serde_json::to_value(job_b).unwrap())
                            }
                        } else if method == http::Method::GET && path == job_path {
                            let s = st.lock().unwrap();
                            match s.current_job.clone() {
                                Some(j) => (200, serde_json::to_value(j).unwrap()),
                                None => (
                                    404,
                                    serde_json::json!({"apiVersion":"v1","kind":"Status","code":404,"status":"Failure","reason":"NotFound"}),
                                ),
                            }
                        } else if method == http::Method::GET
                            && path == "/api/v1/namespaces/awaken-system/pods"
                        {
                            let s = st.lock().unwrap();
                            (
                                200,
                                serde_json::json!({"apiVersion":"v1","kind":"PodList","metadata":{},"items":s.current_pods}),
                            )
                        } else if method == http::Method::DELETE && path == job_path {
                            let body = req.into_body().collect_bytes().await.unwrap();
                            let opts: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            let mut s = st.lock().unwrap();
                            s.deletes.push(opts);
                            if matches!(case, FaultCase::PodReapedWithDelete409PeerRace) {
                                // Peer already replaced Job A with healthy Job B!
                                s.current_job = Some(job_b.clone());
                                s.current_pods = vec![pod_b.clone()];
                                (
                                    409,
                                    serde_json::json!({"apiVersion":"v1","kind":"Status","code":409,"status":"Failure","reason":"Conflict"}),
                                )
                            } else {
                                s.current_job = None;
                                (
                                    200,
                                    serde_json::json!({"apiVersion":"v1","kind":"Status","code":200,"status":"Success"}),
                                )
                            }
                        } else {
                            panic!("unexpected K8s request: {method} {path}");
                        };
                        Ok::<_, std::io::Error>(
                            http::Response::builder()
                                .status(code)
                                .body(Body::from(serde_json::to_vec(&val).unwrap()))
                                .unwrap(),
                        )
                    }
                }
            });
            let provisioner = K8sPackageImageProvisioner::new(
                kube::Client::new(service, "default"),
                "awaken-system",
                "registry.local:5000/environments",
                Vec::new(),
                true,
            )
            .unwrap();
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                provisioner.resolve_image_identity(image, None),
            )
            .await
            .unwrap_or_else(|_| panic!("I1 livelock in case {case:?}"));

            // I2: every DELETE emitted must be UID+RV fenced!
            for del in &st.lock().unwrap().deletes {
                assert!(
                    del["preconditions"]["uid"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty()),
                    "I2 unfenced DELETE uid in {case:?}"
                );
                assert!(
                    del["preconditions"]["resourceVersion"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty()),
                    "I2 unfenced DELETE rv in {case:?}"
                );
            }
            match case {
                FaultCase::PodReapedAtStartThenHeals
                | FaultCase::PodReapedWithDelete409PeerRace => {
                    assert_eq!(outcome.unwrap().as_deref(), Some(digest.as_str()));
                }
                FaultCase::DuplicatePodCardinality => {
                    assert!(
                        outcome
                            .unwrap_err()
                            .to_string()
                            .contains("multiple Pods for one Job incarnation")
                    );
                }
                FaultCase::TerminalImagePullFailure => {
                    assert_eq!(outcome.unwrap(), None);
                }
            }
        }
    }
}
