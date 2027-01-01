// @formal surface obligation=resource_reclamation.continuation_claim_deletion_requires_exact_incarnation_fence
// @formal reason: Exact Pod replacement and removal under the UID/resourceVersion fence and the
// @formal reason: retained-claim gate; delegates claim deletion to the continuation owner.
//! Exact Sandbox Pod replacement and removal: delete only the observed
//! incarnation, await its absence, then release the retained claim and the
//! original projected objects.

use super::{
    ContinuationObservationDisposition, K8sRuntime, SANDBOX_ATTEMPT_ANNOTATION, api_not_found,
    backend, continuation, continuation_claim_for_pod, lifecycle, observed_pod_incarnation,
    participants,
};
use awaken_container_contract::{
    ISOLATION_ID_ANNOTATION, ORIGINAL_GUARD_FINALIZER, REQUEST_DIGEST_ANNOTATION, RequestJoin,
    RuntimeError, original_request_stamped_identity_matches,
};
use awaken_provisioning_contract as pc;
use awaken_provisioning_contract::SandboxObservationPurpose;
use awaken_sandbox_container::ContainerRealizationContext;
use awaken_sandbox_container::engine::ExistingRealization;
use awaken_worker_fleet_kubernetes::pod_metadata::{
    ExactFinalizerAdmission, update_exact_pod_finalizer,
};
use k8s_openapi::api::core::v1::Pod;

pub(super) async fn replace_exact_realization(
    runtime: &K8sRuntime,
    context: &ContainerRealizationContext<'_>,
    observed: &ExistingRealization,
) -> Result<(), RuntimeError> {
    let pod = match runtime.pods().get(&observed.locator).await {
        Ok(pod) => pod,
        Err(error) if api_not_found(&error) => return Ok(()),
        Err(error) => return Err(backend(error)),
    };
    if awaken_worker_fleet_kubernetes::original_guard_release_required(Some(&pod), true)? {
        return release_guarded_rebuild_source(runtime, context, observed, &pod).await;
    }
    let resource_version = observed
        .incarnation
        .version
        .as_deref()
        .ok_or_else(|| backend("Kubernetes Sandbox observation has no resourceVersion"))?;
    lifecycle::delete_exact_pod(
        runtime,
        &pod,
        &observed.incarnation.identity,
        resource_version,
        observed.attempt_id.as_deref(),
    )
    .await
}

async fn release_guarded_rebuild_source(
    runtime: &K8sRuntime,
    context: &ContainerRealizationContext<'_>,
    observed: &ExistingRealization,
    pod: &Pod,
) -> Result<(), RuntimeError> {
    let admit = || {
        context
            .admit_current_effect()
            .map_err(|_| RuntimeError::EffectFenceExpired)
    };
    admit()?;
    let claim_uid = super::existing_realization::guarded_rebuild_claim(runtime, context, pod)?
        .ok_or_else(|| backend("brokered Pod replacement has no exact retained Rebuild source"))?;
    let predecessor = observed
        .fence
        .as_ref()
        .ok_or_else(|| backend("retained Rebuild source has no original effect"))?;
    let pod_name = &observed.locator;
    let pod_uid = observed.incarnation.identity.as_str();
    if pod.metadata.uid.as_deref() != Some(pod_uid)
        || !super::pod_effect_fence(pod.metadata.annotations.as_ref())?
            .is_some_and(|fence| fence.same_effect_identity(predecessor))
    {
        return Err(backend(
            "retained Rebuild source changed before sealing its Create",
        ));
    }
    let claim_name = continuation_claim_for_pod(pod_name)?;
    let transport = runtime
        .create_transport
        .as_ref()
        .ok_or_else(|| backend("retained Rebuild cannot seal the original Create ledger"))?;
    let joined = transport
        .seal_predecessor(context.scope, predecessor, pod_name)
        .await?;
    admit()?;
    let RequestJoin::Complete(tickets) = joined else {
        return Err(backend(
            "retained Rebuild original Create requests remain unjoined",
        ));
    };
    let joined = super::terminal_evidence::joined_original_tickets(
        tickets,
        &runtime.namespace,
        pod_name,
        &claim_name,
        true,
    )
    .ok_or_else(|| backend("retained Rebuild original Create evidence is incomplete"))?;
    let ticket = joined
        .exact_retained_pair(pod_uid, claim_uid)
        .ok_or_else(|| {
            backend("retained Rebuild source is not the sealed original Pod/PVC pair")
        })?;
    let claim = runtime
        .persistent_volume_claims()
        .get(&claim_name)
        .await
        .map_err(backend)?;
    super::rebuild_claim_admission(&claim, claim_uid)?;
    if claim
        .metadata
        .owner_references
        .as_ref()
        .is_some_and(|owners| !owners.is_empty())
        || claim
            .status
            .as_ref()
            .and_then(|status| status.phase.as_deref())
            != Some("Bound")
    {
        return Err(backend("retained Rebuild PVC is not independently Bound"));
    }
    update_exact_pod_finalizer(
        &runtime.pods(),
        pod_name,
        ORIGINAL_GUARD_FINALIZER,
        false,
        &admit,
        &|pod| {
            let annotations = pod.metadata.annotations.as_ref();
            let stamp = |key| {
                annotations
                    .and_then(|values| values.get(key))
                    .map(String::as_str)
            };
            if pod.metadata.uid.as_deref() != Some(pod_uid)
                || !original_request_stamped_identity_matches(
                    &ticket.request,
                    &ticket.isolation_id,
                    pod.metadata.name.as_deref(),
                    pod.metadata.namespace.as_deref(),
                    stamp(ISOLATION_ID_ANNOTATION),
                    stamp(REQUEST_DIGEST_ANNOTATION),
                )
                || !super::pod_effect_fence(annotations)?
                    .is_some_and(|fence| fence.same_effect_identity(predecessor))
            {
                return Err(backend(
                    "retained Rebuild Pod no longer matches its sealed Create",
                ));
            }
            if !awaken_worker_fleet_kubernetes::original_guard_release_required(Some(pod), true)? {
                return Ok(ExactFinalizerAdmission::Complete);
            }
            if super::existing_realization::guarded_rebuild_claim(runtime, context, pod)?
                != Some(claim_uid)
            {
                // A terminal disposal can acquire the same guard by CAS.
                // If it won, never remove its guard or touch the PVC.
                return Err(backend(
                    "retained Rebuild source changed before guard release",
                ));
            }
            Ok(ExactFinalizerAdmission::Remove)
        },
        &|_| {},
    )
    .await?;
    lifecycle::await_exact_pod_deleted(runtime, pod_name, pod_uid, &admit).await
}

pub(super) async fn remove_bound(
    runtime: &K8sRuntime,
    container_id: &str,
    persisted_pod_uid: Option<&str>,
    persisted_claim_uid: Option<&str>,
    projected: Option<&awaken_sandbox_container::KubernetesProjectedParticipants>,
    release_original_guard: bool,
    authorization: Option<(
        &pc::SandboxDisposalAuthorization,
        &dyn pc::CurrentExecutionAuthority,
    )>,
) -> Result<(), RuntimeError> {
    // One borrowed admission callback threads the existing operation-bound
    // authority through all cleanup writes. It owns no lease or retry state.
    // Unfenced legacy removal retains its existing UID/continuation gates;
    // aggregate cleanup cannot supply provenance without current authority.
    let admit = || {
        if let Some((authorization, authority)) = authorization {
            pc::with_current_sandbox_effect(authorization.effect_fence(), authority, |_| Ok(()))
                .map_err(backend)?;
        }
        Ok(())
    };
    admit()?;
    participants::validate_bound(
        runtime,
        projected,
        persisted_pod_uid,
        None,
        authorization.is_some(),
    )?;
    let cleanup_authorization = authorization.map(|(authorization, _)| {
        continuation::PodCleanupAuthorization::Aggregate(authorization.clone())
    });
    let authorization = cleanup_authorization.as_ref();
    let effect_fenced = authorization.is_some();
    let pods = runtime.pods();
    let observed_pod = match pods.get(container_id).await {
        Ok(pod) => Some(pod),
        Err(error) if api_not_found(&error) => None,
        Err(error) => return Err(backend(error)),
    };
    admit()?;
    participants::validate_bound(
        runtime,
        projected,
        persisted_pod_uid,
        observed_pod.as_ref(),
        effect_fenced,
    )?;
    let guarded_original = awaken_worker_fleet_kubernetes::original_guard_release_required(
        observed_pod.as_ref(),
        release_original_guard,
    )?;
    let pod_claim_uid = continuation::validated_bound_pod_claim_uid(
        observed_pod.as_ref(),
        persisted_pod_uid,
        persisted_claim_uid,
    )?;
    let expected_claim_uid = persisted_claim_uid.or(pod_claim_uid.as_deref());
    if runtime.continuation_volume.is_some() && expected_claim_uid.is_none() {
        let claim_name = continuation_claim_for_pod(container_id)?;
        match runtime.persistent_volume_claims().get(&claim_name).await {
            Err(error) if api_not_found(&error) => {}
            Err(error) => return Err(backend(error)),
            Ok(_) => {
                return Err(backend(
                    "continuation PVC exists without persisted incarnation evidence",
                ));
            }
        }
    }

    let continuation = super::existing_realization::observed_continuation_disposition_for_claim(
        runtime,
        container_id,
        observed_pod.as_ref(),
        expected_claim_uid,
        SandboxObservationPurpose::TerminalCleanup,
        effect_fenced,
        effect_fenced && persisted_claim_uid.is_some(),
    )
    .await?;
    admit()?;
    if continuation == ContinuationObservationDisposition::Incompatible {
        return Err(backend(
            "Kubernetes Sandbox continuation state differs from its durable handle",
        ));
    }

    let Some(observed_pod) = observed_pod else {
        return continuation::finish_after_absent_pod(
            runtime,
            container_id,
            expected_claim_uid,
            projected,
            &admit,
        )
        .await;
    };

    if continuation == ContinuationObservationDisposition::Disposing
        && observed_pod.metadata.deletion_timestamp.is_some()
        && continuation::observed_pod_cleanup_authorization(&observed_pod)?.is_none()
    {
        // Cause/effect row KCO1/K3: PVC termination plus exact deleting Pod
        // without our finalizer can only be reached after this cleanup
        // owner released the gate (the replace response may have been
        // lost). No mutation remains authorized: await exact A, then
        // re-read and await exact P. A foreign replacement UID ends only
        // the A wait and still cannot redirect the claim fence.
        //
        // Ephemeral Pods (`expected_claim_uid.is_none()`) bind no continuation
        // PVC and hold no cleanup gate; once `deletionTimestamp` is set, finish
        // any remaining projected objects, release the original Create guard if
        // held, and converge on exact Pod absence without issuing a redundant
        // Pod DELETE.
        let pod_uid = persisted_pod_uid.expect("disposing Pod has persisted UID");
        if expected_claim_uid.is_none()
            && let Some(projected) = projected
        {
            participants::finish_projected(runtime, projected, container_id, true, &admit).await?;
        }
        return continuation::finish_released_bound_disposal(
            runtime,
            container_id,
            pod_uid,
            expected_claim_uid,
            projected,
            guarded_original,
            &admit,
        )
        .await;
    }

    // Cause/effect order for a retained source is fixed: exact Pod A first
    // acquires the durable cleanup finalizer by UID/resourceVersion CAS;
    // only that winner may establish P's deletion intent. Rebuild DELETE
    // winning the CAS leaves P untouched. Once P is terminating, begin A's
    // exact deletion, remove only our finalizer, then await both objects.
    let (pending_pod_cleanup, pending_claim_deletion) = continuation::begin_bound_disposal(
        runtime,
        container_id,
        &observed_pod,
        persisted_pod_uid,
        expected_claim_uid,
        authorization,
        &admit,
    )
    .await?;
    let pod = pending_pod_cleanup
        .as_ref()
        .map_or(&observed_pod, |pending| &pending.pod);
    let incarnation = observed_pod_incarnation(pod)?;
    let resource_version = incarnation
        .version
        .as_deref()
        .expect("Kubernetes Pod observations always include resourceVersion");
    let attempt_id = pod
        .metadata
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get(SANDBOX_ATTEMPT_ANNOTATION))
        .map(String::as_str);
    if let Some(projected) = projected {
        participants::finish_projected(runtime, projected, container_id, true, &admit).await?;
    }
    if let Some(pending) = pending_pod_cleanup.as_ref() {
        begin_guarded_terminal_pod_delete(
            runtime,
            pending,
            projected.is_some(),
            attempt_id,
            &admit,
        )
        .await?;
    } else {
        lifecycle::begin_exact_pod_delete(
            runtime,
            pod,
            &incarnation.identity,
            resource_version,
            if projected.is_some() {
                None
            } else {
                attempt_id
            },
            &admit,
        )
        .await?;
    }
    continuation::release_bound_guards(
        &pods,
        container_id,
        &incarnation.identity,
        pending_pod_cleanup.as_ref(),
        guarded_original,
        &admit,
    )
    .await?;
    lifecycle::await_exact_pod_deleted(runtime, container_id, &incarnation.identity, &admit)
        .await?;
    if let Some(pending) = pending_claim_deletion.as_ref() {
        admit()?;
        continuation::await_claim_deletion(&runtime.persistent_volume_claims(), pending, &admit)
            .await?;
    }
    participants::finish_cleanup(runtime, projected, container_id, &admit).await
}

/// Issue exact terminal Pod DELETE while holding the durable cleanup gate
/// (`CONTINUATION_CLEANUP_FINALIZER` / `ORIGINAL_GUARD_FINALIZER`). Kubelet
/// status updates between `begin_bound_disposal` and `DELETE` can bump
/// `resourceVersion` on the same Pod UID, causing Kubernetes apiserver to
/// return `409 Conflict`. Re-read the Pod, re-verify exact UID, authority, and
/// held cleanup gate, and retry up to `POD_CLEANUP_GATE_CAS_ATTEMPTS`.
pub(super) async fn begin_guarded_terminal_pod_delete(
    runtime: &K8sRuntime,
    pending: &continuation::PendingPodCleanup,
    projected_present: bool,
    attempt_id: Option<&str>,
    admit: &(dyn Fn() -> Result<(), RuntimeError> + Sync),
) -> Result<(), RuntimeError> {
    let mut current = pending.pod.clone();
    let delete_attempt_id = if projected_present { None } else { attempt_id };
    for attempt in 0..continuation::POD_CLEANUP_GATE_CAS_ATTEMPTS {
        let resource_version = current
            .metadata
            .resource_version
            .as_deref()
            .ok_or_else(|| backend("Kubernetes Sandbox Pod has no resourceVersion"))?;
        match lifecycle::begin_exact_pod_delete(
            runtime,
            &current,
            &pending.uid,
            resource_version,
            delete_attempt_id,
            admit,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(RuntimeError::Conflict(_))
                if attempt + 1 < continuation::POD_CLEANUP_GATE_CAS_ATTEMPTS =>
            {
                admit()?;
                let observed = match runtime.pods().get(&pending.name).await {
                    Ok(pod) => pod,
                    Err(error) if api_not_found(&error) => return Ok(()),
                    Err(error) => return Err(backend(error)),
                };
                admit()?;
                if observed.metadata.uid.as_deref() != Some(pending.uid.as_str()) {
                    return Err(backend(
                        "Kubernetes Sandbox Pod incarnation changed before terminal deletion",
                    ));
                }
                if observed.metadata.resource_version.is_none() {
                    return Err(backend("Kubernetes Sandbox Pod has no resourceVersion"));
                }
                let observed_authorization =
                    continuation::observed_pod_cleanup_authorization(&observed)?;
                if observed_authorization
                    .as_ref()
                    .is_none_or(|value| value.retainer() != pending.authorization.retainer())
                    || continuation::pod_cleanup_authorization_admission(
                        observed_authorization.as_ref(),
                        &pending.authorization,
                    )? != continuation::PodCleanupAuthorizationAdmission::Resume
                {
                    return Err(backend(
                        "Kubernetes continuation cleanup gate changed before terminal deletion",
                    ));
                }
                if observed.metadata.deletion_timestamp.is_some() {
                    return Ok(());
                }
                current = observed;
            }
            Err(error) => return Err(error),
        }
    }
    Err(RuntimeError::Conflict(
        "Kubernetes Sandbox Pod terminal DELETE CAS retries exhausted".into(),
    ))
}
