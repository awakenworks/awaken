// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Captures and restores the Dispatch state published by the object-backed authority.
//! Versioned materialization of the existing Dispatch transition state.
#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;

/// Persisted scheduling data only. Clock, locks and diagnostic caches are
/// injected when a document is materialized and never become durable state.
#[derive(serde::Serialize, serde::Deserialize)]
struct DispatchSnapshot {
    format: u32,
    order: Vec<RunId>,
    rows: BTreeMap<RunId, Row>,
    pending: Vec<PendingRow>,
    outbox: Vec<PendingInput>,
    completions: Vec<CompletionRecord>,
    operations: Vec<crate::dispatch::StoredDispatchEvent>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    claim_requests: BTreeMap<String, ObjectClaimReceipt>,
}
/// Format 2 carries the closed pending payload. Format 1 is the published
/// object history whose pending and Outbox inputs were flat resume deliveries;
/// it is upgraded exactly as the SQL closed-payload migration upgrades rows.
const SNAPSHOT_FORMAT: u32 = 2;
const LEGACY_FLAT_INPUT_FORMAT: u32 = 1;

#[derive(serde::Deserialize)]
struct SnapshotFormat {
    format: u32,
}

/// The published format-1 input: a resume delivery with flat fields.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyPendingInput {
    message_id: String,
    run_id: RunId,
    thread_id: ThreadId,
    correlation_id: String,
    #[serde(default)]
    available_at_ms: Option<u64>,
    result: ResumeResult,
    #[serde(default)]
    context_messages: Vec<awaken_agent_contract::agent::message::Message>,
}
impl From<LegacyPendingInput> for PendingInput {
    fn from(input: LegacyPendingInput) -> Self {
        Self {
            message_id: input.message_id,
            run_id: input.run_id,
            thread_id: input.thread_id,
            available_at_ms: input.available_at_ms,
            payload: awaken_dispatch_contract::PendingInputPayload::delivery(
                input.correlation_id,
                input.result,
                input.context_messages,
            ),
        }
    }
}
#[derive(serde::Deserialize)]
struct LegacyPendingRow {
    input: LegacyPendingInput,
    revision: u64,
}
#[derive(serde::Deserialize)]
struct LegacyDispatchSnapshot {
    format: u32,
    order: Vec<RunId>,
    rows: BTreeMap<RunId, Row>,
    pending: Vec<LegacyPendingRow>,
    outbox: Vec<LegacyPendingInput>,
    completions: Vec<CompletionRecord>,
    operations: Vec<crate::dispatch::StoredDispatchEvent>,
    #[serde(default, deserialize_with = "legacy_claim_requests::deserialize")]
    claim_requests: BTreeMap<String, ObjectClaimReceipt>,
}

/// Adapt only `claimed.pending` while the original receipt and Claimed
/// deserializers consume the original stream. A whole-receipt JSON Value would
/// erase duplicate fields before those DTOs can reject them. No other field,
/// default, or receipt identity is redefined by this format adapter.
mod legacy_claim_requests {
    use super::{BTreeMap, LegacyPendingInput, ObjectClaimReceipt, PendingInput};
    use serde::de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
    use serde::{Deserialize, Deserializer};
    use std::fmt;

    pub(super) fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<BTreeMap<String, ObjectClaimReceipt>, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Validate every value before the map's ordinary insertion, including
        // an earlier malformed value under a repeated dynamic identity key.
        BTreeMap::<String, LegacyReceipt>::deserialize(deserializer).map(|requests| {
            requests
                .into_iter()
                .map(|(identity, receipt)| (identity, receipt.0))
                .collect()
        })
    }

    struct LegacyReceipt(ObjectClaimReceipt);

    impl<'de> Deserialize<'de> for LegacyReceipt {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            ObjectClaimReceipt::deserialize(FieldPath {
                inner: deserializer,
                path: &["claimed", "pending"],
            })
            .map(Self)
        }
    }

    struct FieldPath<D> {
        inner: D,
        path: &'static [&'static str],
    }

    impl<'de, D: Deserializer<'de>> Deserializer<'de> for FieldPath<D> {
        type Error = D::Error;

        fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.inner.deserialize_any(visitor)
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            name: &'static str,
            fields: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.inner.deserialize_struct(
                name,
                fields,
                Fields {
                    inner: visitor,
                    path: self.path,
                    fields,
                },
            )
        }

        fn is_human_readable(&self) -> bool {
            self.inner.is_human_readable()
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }

    struct Fields<V> {
        inner: V,
        path: &'static [&'static str],
        fields: &'static [&'static str],
    }

    impl<'de, V: Visitor<'de>> Visitor<'de> for Fields<V> {
        type Value = V::Value;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.inner.expecting(formatter)
        }

        fn visit_map<M: MapAccess<'de>>(self, inner: M) -> Result<Self::Value, M::Error> {
            self.inner.visit_map(FieldMap {
                inner,
                path: self.path,
                selected: false,
            })
        }

        fn visit_seq<S: SeqAccess<'de>>(self, inner: S) -> Result<Self::Value, S::Error> {
            self.inner.visit_seq(FieldSequence {
                inner,
                path: self.path,
                selected: self
                    .fields
                    .iter()
                    .position(|field| Some(field) == self.path.first()),
                index: 0,
            })
        }
    }

    struct FieldMap<M> {
        inner: M,
        path: &'static [&'static str],
        selected: bool,
    }

    impl<'de, M: MapAccess<'de>> MapAccess<'de> for FieldMap<M> {
        type Error = M::Error;

        fn next_key_seed<S: DeserializeSeed<'de>>(
            &mut self,
            seed: S,
        ) -> Result<Option<S::Value>, Self::Error> {
            let Some(key) = self.inner.next_key::<String>()? else {
                return Ok(None);
            };
            self.selected = self.path.first().is_some_and(|field| key == *field);
            // Forward every occurrence to the original derived field visitor.
            seed.deserialize(serde::de::value::StringDeserializer::new(key))
                .map(Some)
        }

        fn next_value_seed<S: DeserializeSeed<'de>>(
            &mut self,
            seed: S,
        ) -> Result<S::Value, Self::Error> {
            if self.selected {
                self.inner.next_value_seed(InputPath {
                    inner: seed,
                    path: &self.path[1..],
                })
            } else {
                self.inner.next_value_seed(seed)
            }
        }

        fn size_hint(&self) -> Option<usize> {
            self.inner.size_hint()
        }
    }

    struct FieldSequence<S> {
        inner: S,
        path: &'static [&'static str],
        selected: Option<usize>,
        index: usize,
    }

    impl<'de, S: SeqAccess<'de>> SeqAccess<'de> for FieldSequence<S> {
        type Error = S::Error;

        fn next_element_seed<T: DeserializeSeed<'de>>(
            &mut self,
            seed: T,
        ) -> Result<Option<T::Value>, Self::Error> {
            let selected = self.selected == Some(self.index);
            self.index += 1;
            if selected {
                self.inner.next_element_seed(InputPath {
                    inner: seed,
                    path: &self.path[1..],
                })
            } else {
                self.inner.next_element_seed(seed)
            }
        }

        fn size_hint(&self) -> Option<usize> {
            self.inner.size_hint()
        }
    }

    struct InputPath<S> {
        inner: S,
        path: &'static [&'static str],
    }

    impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for InputPath<S> {
        type Value = S::Value;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            if self.path.is_empty() {
                let legacy = Vec::<LegacyPendingInput>::deserialize(deserializer)?;
                let inputs: Vec<PendingInput> = legacy.into_iter().map(Into::into).collect();
                // Only already-validated legacy inputs are materialized; the
                // surrounding DTOs and their duplicate-key checks stay live.
                let current = serde_json::to_value(inputs).map_err(D::Error::custom)?;
                self.inner.deserialize(current).map_err(D::Error::custom)
            } else {
                self.inner.deserialize(FieldPath {
                    inner: deserializer,
                    path: self.path,
                })
            }
        }
    }
}

/// Decode either published format into the current closed snapshot. An
/// unknown format is refused; nothing is inferred from partial JSON.
fn decode_snapshot(snapshot: &str) -> Result<DispatchSnapshot, DispatchError> {
    let SnapshotFormat { format } =
        serde_json::from_str(snapshot).map_err(DispatchError::unavailable)?;
    match format {
        SNAPSHOT_FORMAT => serde_json::from_str(snapshot).map_err(DispatchError::unavailable),
        LEGACY_FLAT_INPUT_FORMAT => {
            let legacy: LegacyDispatchSnapshot =
                serde_json::from_str(snapshot).map_err(DispatchError::unavailable)?;
            Ok(DispatchSnapshot {
                format: legacy.format,
                order: legacy.order,
                rows: legacy.rows,
                pending: legacy
                    .pending
                    .into_iter()
                    .map(|row| PendingRow {
                        input: row.input.into(),
                        revision: row.revision,
                    })
                    .collect(),
                outbox: legacy.outbox.into_iter().map(Into::into).collect(),
                completions: legacy.completions,
                operations: legacy.operations,
                claim_requests: legacy.claim_requests,
            })
        }
        _ => Err(DispatchError::Rejected(
            "unsupported Dispatch snapshot".into(),
        )),
    }
}

impl MemoryDispatchStore {
    pub(crate) fn from_snapshot(
        snapshot: Option<&str>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Self, DispatchError> {
        let store = Self::new(clock.clone());
        if let Some(snapshot) = snapshot {
            let snapshot = decode_snapshot(snapshot)?;
            let mut state = lock(&store.state)?;
            state.order = snapshot.order;
            state.rows = snapshot.rows;
            state.pending = snapshot.pending;
            state.outbox = snapshot.outbox;
            state.completions = snapshot.completions;
            state.operations = snapshot.operations;
            state.claim_requests = snapshot.claim_requests;
        }
        Ok(store)
    }
    pub(crate) fn snapshot(&self) -> Result<String, DispatchError> {
        let state = lock(&self.state)?;
        serde_json::to_string(&DispatchSnapshot {
            format: SNAPSHOT_FORMAT,
            order: state.order.clone(),
            rows: state.rows.clone(),
            pending: state.pending.clone(),
            outbox: state.outbox.clone(),
            completions: state.completions.clone(),
            operations: state.operations.clone(),
            claim_requests: state.claim_requests.clone(),
        })
        .map_err(DispatchError::unavailable)
    }
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(super) struct ObjectClaimReceipt {
    requested_run: Option<RunId>,
    claimed: Claimed,
    #[serde(default)]
    expires_at_ms: u64,
}

impl MemoryDispatchStore {
    /// A conservative lower bound. Exact eligibility (peer runs, cancellation,
    /// Worker eligibility and physical ownership) remains at the claim kernel.
    pub(crate) fn next_claim_at(&self) -> Result<Option<u64>, DispatchError> {
        let state = lock(&self.state)?;
        Ok(state
            .rows
            .iter()
            .filter_map(|(id, row)| {
                let due = match row.state {
                    DispatchState::Reserved | DispatchState::ReservationLeased => {
                        row.exact_claim_deadline()?
                    }
                    DispatchState::Leased => row.lease.as_ref()?.expires_ms(),
                    DispatchState::Pending => 0,
                    DispatchState::Awaiting if row.cancellation_requested => 0,
                    DispatchState::Awaiting => state
                        .pending
                        .iter()
                        // Only a Delivery wakes an awaiting Run; queued
                        // Operator input is read by its boundary owner.
                        .filter(|pending| {
                            pending.input.run_id == *id && pending.input.delivery().is_ok()
                        })
                        .map(|pending| pending.input.available_at_ms.unwrap_or(0))
                        .min()?,
                    DispatchState::DeadLetter | DispatchState::Superseded => return None,
                };
                // Retry-exhausted claims may have a different due condition;
                // advertising an early date is safe for both claim modes.
                Some(due)
            })
            .min())
    }

    pub(crate) fn requested_claim(
        &self,
        identity: &str,
        request: &awaken_dispatch_contract::ClaimRequest,
    ) -> Result<Option<Option<Claimed>>, DispatchError> {
        let state = lock(&self.state)?;
        let Some(receipt) = state.claim_requests.get(identity) else {
            return Ok(None);
        };
        if request.run_id != receipt.requested_run {
            return Err(DispatchError::Conflict(
                "claim request already targets different work".into(),
            ));
        }
        let claim = RunClaim::from(&receipt.claimed.lease);
        let live = state.rows.get(&claim.run_id).is_some_and(|row| {
            matches!(
                row.state,
                DispatchState::Leased | DispatchState::ReservationLeased
            ) && row.lease_epoch == claim.epoch
                && row.lease.as_ref().is_some_and(|lease| {
                    lease.owner() == claim.owner && lease.expires_ms() > self.clock.now_ms()
                })
        });
        Ok(Some(live.then(|| receipt.claimed.clone())))
    }

    pub(crate) fn record_claim_request(
        &self,
        identity: String,
        request: awaken_dispatch_contract::ClaimRequest,
        claimed: Claimed,
        expires_at_ms: u64,
        cutoff: u64,
    ) -> Result<(), DispatchError> {
        let mut state = lock(&self.state)?;
        state
            .claim_requests
            .retain(|_, receipt| receipt.expires_at_ms == 0 || receipt.expires_at_ms > cutoff);
        let old = state.claim_requests.insert(
            identity,
            ObjectClaimReceipt {
                requested_run: request.run_id,
                claimed,
                expires_at_ms,
            },
        );
        debug_assert!(old.is_none());
        Ok(())
    }
}

pub(super) mod state_codec {
    use super::DispatchState;
    pub(crate) fn serialize<S: serde::Serializer>(
        state: &DispatchState,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match state {
            DispatchState::Reserved => "reserved",
            DispatchState::ReservationLeased => "reservation_leased",
            DispatchState::Pending => "pending",
            DispatchState::Leased => "leased",
            DispatchState::Awaiting => "awaiting",
            DispatchState::DeadLetter => "dead_letter",
            DispatchState::Superseded => "superseded",
        })
    }
    pub(crate) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<DispatchState, D::Error> {
        let value = <String as serde::Deserialize>::deserialize(deserializer)?;
        match value.as_str() {
            "reserved" => Ok(DispatchState::Reserved),
            "reservation_leased" => Ok(DispatchState::ReservationLeased),
            "pending" => Ok(DispatchState::Pending),
            "leased" => Ok(DispatchState::Leased),
            "awaiting" => Ok(DispatchState::Awaiting),
            "dead_letter" => Ok(DispatchState::DeadLetter),
            "superseded" => Ok(DispatchState::Superseded),
            _ => Err(serde::de::Error::custom("unknown Dispatch state")),
        }
    }
}

impl MemoryDispatchStore {
    pub(crate) fn accepted_since(&self, before: &str) -> Result<Vec<RunDispatch>, DispatchError> {
        let before: DispatchSnapshot =
            serde_json::from_str(before).map_err(DispatchError::unavailable)?;
        let mut known = before
            .rows
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        known.extend(
            before
                .completions
                .iter()
                .map(|record| record.receipt.run_id.clone()),
        );
        let state = lock(&self.state)?;
        Ok(state
            .order
            .iter()
            .filter(|id| !known.contains(*id))
            .filter_map(|id| state.rows.get(id))
            .map(|row| row.request.clone())
            .collect())
    }
}

impl MemoryDispatchStore {
    pub(crate) fn publication_markers(
        &self,
    ) -> Result<BTreeMap<String, awaken_object_storage::PublicationMarker>, DispatchError> {
        let state = lock(&self.state)?;
        let mut markers = BTreeMap::new();
        for row in state.rows.values() {
            if row.lease.is_some() || row.physical_attempt()?.is_some() {
                markers.insert(
                    format!("history-blocked:{}", row.request.thread_id().0),
                    awaken_object_storage::PublicationMarker {
                        value: "active_writer".into(),
                        expires_ms: u64::MAX,
                    },
                );
            }
        }
        for (id, row) in &state.rows {
            let prefix = match row.state {
                DispatchState::Leased => "commit",
                DispatchState::ReservationLeased => "reservation",
                _ => continue,
            };
            let Some(lease) = &row.lease else { continue };
            let mut authority = row.clone();
            authority.lease = Some(lease.with_deadline(0));
            authority.credential_receipts.clear();
            markers.insert(
                format!(
                    "{prefix}:{}:{}:{}:{}",
                    id.0,
                    lease.owner(),
                    row.lease_epoch,
                    if row.cancellation_requested {
                        "cancelled"
                    } else {
                        "active"
                    }
                ),
                awaken_object_storage::PublicationMarker {
                    value: serde_json::to_string(&authority).map_err(DispatchError::unavailable)?,
                    expires_ms: lease.expires_ms(),
                },
            );
        }
        Ok(markers)
    }
}

impl MemoryDispatchStore {
    pub(crate) fn conditional_claim_authority(
        &self,
        claim: &RunClaim,
        reservation: bool,
        condition: awaken_session_types::SessionPublicationCondition,
    ) -> Result<Option<awaken_dispatch_contract::ConditionalClaimAuthority>, DispatchError> {
        let state = lock(&self.state)?;
        Ok(guarded_claim_row(
            &state,
            claim,
            if reservation {
                DispatchState::ReservationLeased
            } else {
                DispatchState::Leased
            },
        )?
        .map(|observation| {
            awaken_dispatch_contract::ConditionalClaimAuthority::new(observation, condition)
        }))
    }

    /// Operator reads for a conditional engine: each read re-observes the
    /// same exact claim in this materialized state before reading, exactly
    /// as a held guard reads its locked row. A superseded claim is refused.
    fn exact_operator_claim<'a>(
        state: &'a State,
        claim: &RunClaim,
        reservation: bool,
    ) -> Result<&'a Row, DispatchError> {
        let required = if reservation {
            DispatchState::ReservationLeased
        } else {
            DispatchState::Leased
        };
        guarded_claim_row(state, claim, required)?.ok_or_else(|| {
            DispatchError::Conflict("operator read claim is no longer current".into())
        })?;
        state.rows.get(&claim.run_id).ok_or_else(|| {
            DispatchError::Conflict("operator read claim is no longer current".into())
        })
    }

    pub(crate) fn exact_claim_operator_physical(
        &self,
        claim: &RunClaim,
        reservation: bool,
    ) -> Result<Option<PhysicalAttempt>, DispatchError> {
        let state = lock(&self.state)?;
        Self::exact_operator_claim(&state, claim, reservation)?.physical_attempt()
    }

    pub(crate) fn exact_claim_operator_input(
        &self,
        claim: &RunClaim,
        reservation: bool,
        message_id: &str,
    ) -> Result<awaken_dispatch_contract::SessionOperatorInputObservation, DispatchError> {
        let state = lock(&self.state)?;
        Self::exact_operator_claim(&state, claim, reservation)?;
        admission_reads::observe_operator_in_state(&state, &claim.run_id, message_id)
    }
}

impl MemoryDispatchStore {
    pub(crate) fn identity_records_since(
        &self,
        before: &str,
        session: &str,
    ) -> Result<Vec<awaken_object_storage::ImmutableSessionRecord>, DispatchError> {
        use awaken_object_storage::ImmutableSessionRecord;
        let accepted = self.accepted_since(before)?;
        let before: DispatchSnapshot =
            serde_json::from_str(before).map_err(DispatchError::unavailable)?;
        let prior_inputs = before
            .pending
            .iter()
            .map(|row| row.input.message_id.as_str())
            .chain(before.outbox.iter().map(|input| input.message_id.as_str()))
            .collect::<std::collections::BTreeSet<_>>();
        let mut records = BTreeMap::new();
        for request in accepted {
            records.insert(
                format!("run:{}", request.run_id().0),
                ImmutableSessionRecord {
                    id: format!("run:{}", request.run_id().0),
                    kind: "run_accepted".into(),
                    payload: serde_json::to_string(&request).map_err(DispatchError::unavailable)?,
                },
            );
            let id = format!("thread:{}", request.thread_id().0);
            records.insert(
                id.clone(),
                ImmutableSessionRecord {
                    id,
                    kind: "thread_binding".into(),
                    payload: serde_json::to_string(
                        &serde_json::json!({"session":session,"thread":request.thread_id().0}),
                    )
                    .map_err(DispatchError::unavailable)?,
                },
            );
        }
        let state = lock(&self.state)?;
        for input in state
            .pending
            .iter()
            .map(|row| &row.input)
            .chain(state.outbox.iter())
        {
            if !prior_inputs.contains(input.message_id.as_str()) {
                let id = format!("input:{}", input.message_id);
                records.insert(
                    id.clone(),
                    ImmutableSessionRecord {
                        id,
                        kind: "input_binding".into(),
                        payload: serde_json::to_string(
                            &serde_json::json!({"session":session,"thread":input.thread_id.0}),
                        )
                        .map_err(DispatchError::unavailable)?,
                    },
                );
                let id = format!("thread:{}", input.thread_id.0);
                records.insert(
                    id.clone(),
                    ImmutableSessionRecord {
                        id,
                        kind: "thread_binding".into(),
                        payload: serde_json::to_string(
                            &serde_json::json!({"session":session,"thread":input.thread_id.0}),
                        )
                        .map_err(DispatchError::unavailable)?,
                    },
                );
            }
        }
        Ok(records.into_values().collect())
    }
}

impl MemoryDispatchStore {
    /// Read-only cross-Session discovery through the same selection kernel.
    /// The resulting transient leases are discarded; only the target Session's
    /// subsequent CAS can issue a durable claim.
    pub(crate) fn discovery_snapshot(
        snapshots: &[awaken_object_storage::SessionObject],
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Self, DispatchError> {
        let store = Self::new(clock);
        {
            let mut state = lock(&store.state)?;
            for object in snapshots {
                let snapshot = decode_snapshot(object.payload.as_deref().ok_or_else(|| {
                    DispatchError::Rejected("discovery component is absent".into())
                })?)?;
                state.order.extend(snapshot.order);
                for (id, row) in snapshot.rows {
                    if state.rows.insert(id, row).is_some() {
                        return Err(DispatchError::Rejected(
                            "Run exists in multiple Session partitions".into(),
                        ));
                    }
                }
                state.pending.extend(snapshot.pending);
            }
        }
        Ok(store)
    }
}

#[cfg(test)]
mod legacy_snapshot_tests {
    use super::*;
    use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
    use awaken_dispatch_contract::{DispatchClaims as _, DispatchEnqueue as _, Inbox as _};

    #[tokio::test]
    async fn published_flat_input_snapshot_upgrades_to_closed_payload_and_unknown_format_is_refused()
     {
        // F1 a published format-1 document whose pending and Outbox inputs are
        // flat resume deliveries decodes to the same closed Delivery payloads;
        // F2 the store republishes format 2 and reopens it unchanged;
        // F3 an unknown format is refused, never decoded from partial JSON.
        let clock = awaken_time::system_clock();
        let store = MemoryDispatchStore::new(clock.clone());
        let input = PendingInput {
            message_id: "m".into(),
            run_id: RunId("r".into()),
            thread_id: ThreadId("t".into()),
            available_at_ms: Some(7),
            payload: awaken_dispatch_contract::PendingInputPayload::delivery(
                "c".into(),
                ResumeResult::Input("hello".into()),
                Vec::new(),
            ),
        };
        assert!(store.append(input.clone()).await.unwrap());
        lock(&store.state).unwrap().outbox.push(input.clone());
        let mut legacy: serde_json::Value =
            serde_json::from_str(&store.snapshot().unwrap()).unwrap();
        assert_eq!(legacy["format"], SNAPSHOT_FORMAT, "F2");
        let flat = serde_json::json!({
            "message_id": "m", "run_id": "r", "thread_id": "t",
            "correlation_id": "c", "available_at_ms": 7, "result": {"Input": "hello"},
        });
        legacy["format"] = LEGACY_FLAT_INPUT_FORMAT.into();
        legacy["pending"][0]["input"] = flat.clone();
        legacy["outbox"][0] = flat;
        let upgraded =
            MemoryDispatchStore::from_snapshot(Some(&legacy.to_string()), clock.clone()).unwrap();
        {
            let state = lock(&upgraded.state).unwrap();
            assert_eq!(state.pending.len(), 1);
            assert_eq!(state.pending[0].input, input, "F1 pending");
            assert_eq!(state.outbox, vec![input.clone()], "F1 Outbox");
        }
        let republished = upgraded.snapshot().unwrap();
        let reopened =
            MemoryDispatchStore::from_snapshot(Some(&republished), clock.clone()).unwrap();
        assert_eq!(reopened.snapshot().unwrap(), republished, "F2 reopen");
        legacy["format"] = 99.into();
        assert!(
            MemoryDispatchStore::from_snapshot(Some(&legacy.to_string()), clock).is_err(),
            "F3"
        );
    }

    #[tokio::test]
    async fn legacy_claim_receipt_pending_upgrades_without_replacing_the_claim_or_expiry() {
        // H1 format1 + nonempty retained Claimed.pending => convert each old
        // Delivery through the existing legacy codec; preserve the original
        // request/lease (owner, epoch, expiry), context order, scheduling time,
        // logical acquisition key and >2^53 receipt expiry. Top-level-only F1
        // cannot cover this nested occurrence. The claim is produced by the
        // ordinary queue kernel, not a copied Claimed DTO or another decoder.
        // H2 missing historical expiry => the original DTO's zero, not now.
        // H3 wrong/null/missing nested shape or format2+flat => refuse, never
        // infer a format from partial JSON. H4 repeated exact acquisition is a
        // read-only replay; another target remains a conflict. H5 duplicate
        // known receipt/Claimed/lease/input fields => the original typed error;
        // Insert duplicate keys into raw JSON, without a Value roundtrip.
        // H6 each dynamic identity value must validate before ordinary map
        // replacement; two valid repeats still retain the last receipt.
        // H7 empty/missing maps and empty pending retain published defaults;
        // unknown surrounding fields remain tolerated by their original DTOs.
        // H8 original receipt/Claimed struct sequence forms => preserve the
        // original positional contract, with a direct current-DTO control for
        // each map/sequence combination before testing the legacy adaptation.
        // These are local retained-data tests, not mixed-binary release qualification.
        let clock = awaken_time::system_clock();
        let store = MemoryDispatchStore::new(clock.clone());
        let context = vec![
            Message::text(MessageId("context-first".into()), Role::System, "first"),
            Message::text(MessageId("context-second".into()), Role::System, "second"),
        ];
        let first = PendingInput {
            message_id: "old-message-first".into(),
            run_id: RunId("old-run".into()),
            thread_id: ThreadId("old-thread".into()),
            available_at_ms: Some(7),
            payload: awaken_dispatch_contract::PendingInputPayload::delivery(
                "old-correlation".into(),
                ResumeResult::Input("old answer".into()),
                context.clone(),
            ),
        };
        let mut second = first.clone();
        second.message_id = "old-message-second".into();
        second.available_at_ms = Some(8);
        second.delivery_mut().unwrap().result = ResumeResult::Input("second answer".into());
        let activation = awaken_runtime_contract::RunActivation::new(
            first.run_id.clone(),
            first.thread_id.clone(),
            awaken_runtime_contract::ExecutableAgentSnapshot::builder("test-agent")
                .model(
                    awaken_runtime_contract::ModelBinding::parse("test", "model", "native")
                        .unwrap(),
                )
                .build(),
            vec![Message::text(MessageId("task".into()), Role::User, "task")],
        );
        store.enqueue(RunDispatch::new(activation)).await.unwrap();
        store.append(first.clone()).await.unwrap();
        store.append(second.clone()).await.unwrap();
        let claimed = store
            .claim("original-owner", 600_000, &Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            claimed.pending,
            vec![first, second],
            "H1 actual claim inputs"
        );
        let request = awaken_dispatch_contract::ClaimRequest {
            request_id: "019b0000-0000-7000-8000-000000000001".into(),
            run_id: Some(RunId("old-run".into())),
        };
        let identity = "original-owner:original-request";
        let expiry = 9_007_199_254_740_993_u64;
        store
            .record_claim_request(identity.into(), request.clone(), claimed.clone(), expiry, 0)
            .unwrap();
        let current: serde_json::Value = serde_json::from_str(&store.snapshot().unwrap()).unwrap();
        assert!(
            MemoryDispatchStore::from_snapshot(Some(&current.to_string()), clock.clone()).is_ok(),
            "H1 format2 control"
        );
        let flat_first = serde_json::json!({
            "message_id":"old-message-first","run_id":"old-run","thread_id":"old-thread",
            "correlation_id":"old-correlation","available_at_ms":7,
            "result":{"Input":"old answer"},"context_messages":context
        });
        let mut flat_second = flat_first.clone();
        flat_second["message_id"] = "old-message-second".into();
        flat_second["available_at_ms"] = 8.into();
        flat_second["result"] = serde_json::json!({"Input":"second answer"});
        let mut legacy = current.clone();
        legacy["format"] = LEGACY_FLAT_INPUT_FORMAT.into();
        for (index, flat) in [flat_first.clone(), flat_second].into_iter().enumerate() {
            legacy["pending"][index]["input"] = flat.clone();
            legacy["claim_requests"][identity]["claimed"]["pending"][index] = flat;
        }
        let upgraded =
            MemoryDispatchStore::from_snapshot(Some(&legacy.to_string()), clock.clone()).unwrap();
        let before = upgraded.snapshot().unwrap();
        for _ in 0..2 {
            assert_eq!(
                upgraded.requested_claim(identity, &request).unwrap(),
                Some(Some(claimed.clone())),
                "H1/H4 original exact claim"
            );
        }
        let mut other = request.clone();
        other.run_id = Some(RunId("another-run".into()));
        assert!(
            matches!(
                upgraded.requested_claim(identity, &other),
                Err(DispatchError::Conflict(_))
            ),
            "H4 target remains fenced"
        );
        assert_eq!(
            upgraded.snapshot().unwrap(),
            before,
            "H4 no new lease or mutation"
        );
        {
            let state = lock(&upgraded.state).unwrap();
            let receipt = &state.claim_requests[identity];
            assert_eq!(receipt.expires_at_ms, expiry, "H1 exact large expiry");
            assert_eq!(receipt.requested_run, request.run_id, "H1 original target");
        }
        let reopened = MemoryDispatchStore::from_snapshot(Some(&before), clock.clone()).unwrap();
        assert_eq!(
            reopened.snapshot().unwrap(),
            before,
            "H1 format2 cold reopen"
        );
        let mut no_expiry = legacy.clone();
        no_expiry["claim_requests"][identity]
            .as_object_mut()
            .unwrap()
            .remove("expires_at_ms");
        let historical =
            MemoryDispatchStore::from_snapshot(Some(&no_expiry.to_string()), clock.clone())
                .unwrap();
        assert_eq!(
            lock(&historical.state).unwrap().claim_requests[identity].expires_at_ms,
            0,
            "H2 historical default"
        );
        let mut invalid = Vec::new();
        let mut wrong_format = current.clone();
        wrong_format["claim_requests"][identity]["claimed"]["pending"][0] = flat_first.clone();
        invalid.push(wrong_format);
        let mut wrong_shape = legacy.clone();
        wrong_shape["claim_requests"][identity]["claimed"]["pending"][0] =
            current["claim_requests"][identity]["claimed"]["pending"][0].clone();
        invalid.push(wrong_shape);
        let mut null_pending = legacy.clone();
        null_pending["claim_requests"][identity]["claimed"]["pending"] = serde_json::Value::Null;
        invalid.push(null_pending);
        let mut missing_pending = legacy.clone();
        missing_pending["claim_requests"][identity]["claimed"]
            .as_object_mut()
            .unwrap()
            .remove("pending");
        invalid.push(missing_pending);
        let mut missing_result = legacy.clone();
        missing_result["claim_requests"][identity]["claimed"]["pending"][0]
            .as_object_mut()
            .unwrap()
            .remove("result");
        invalid.push(missing_result);
        for value in invalid {
            assert!(
                MemoryDispatchStore::from_snapshot(Some(&value.to_string()), clock.clone())
                    .is_err(),
                "H3 explicit format/shape boundary"
            );
        }

        let raw = legacy.to_string();
        let receipt = &legacy["claim_requests"][identity];
        let receipt_json = receipt.to_string();
        let claimed_json = receipt["claimed"].to_string();
        let lease_json = receipt["claimed"]["lease"].to_string();
        let replace_unique = |source: &str, original: &str, replacement: &str| {
            assert_eq!(
                source.matches(original).count(),
                1,
                "one fixture coordinate"
            );
            source.replacen(original, replacement, 1)
        };
        let duplicate = |object: &serde_json::Value, field: &str| {
            assert!(object.as_object().unwrap().contains_key(field));
            let original = object.to_string();
            format!(
                "{{{}:{},{}",
                serde_json::to_string(field).unwrap(),
                object[field],
                &original[1..]
            )
        };
        let duplicates = [
            duplicate(receipt, "claimed"),
            duplicate(receipt, "expires_at_ms"),
            replace_unique(
                &receipt_json,
                &claimed_json,
                &duplicate(&receipt["claimed"], "pending"),
            ),
            replace_unique(
                &receipt_json,
                &claimed_json,
                &duplicate(&receipt["claimed"], "lease"),
            ),
            replace_unique(
                &receipt_json,
                &lease_json,
                &duplicate(&receipt["claimed"]["lease"], "owner"),
            ),
            replace_unique(
                &receipt_json,
                &flat_first.to_string(),
                &duplicate(&flat_first, "correlation_id"),
            ),
        ];
        for duplicate in duplicates {
            let snapshot = replace_unique(&raw, &receipt_json, &duplicate);
            let Err(error) = MemoryDispatchStore::from_snapshot(Some(&snapshot), clock.clone())
            else {
                panic!("H5 duplicate known field must fail");
            };
            assert!(error.to_string().contains("duplicate field"), "H5: {error}");
        }

        let mut malformed = receipt.clone();
        malformed["claimed"]
            .as_object_mut()
            .unwrap()
            .remove("pending");
        let key = serde_json::to_string(identity).unwrap();
        let map_json = legacy["claim_requests"].to_string();
        let repeated = format!("{{{key}:{malformed},{key}:{receipt_json}}}");
        let snapshot = replace_unique(&raw, &map_json, &repeated);
        assert!(
            MemoryDispatchStore::from_snapshot(Some(&snapshot), clock.clone()).is_err(),
            "H6 a later valid value cannot hide the malformed first receipt"
        );
        let mut earlier = receipt.clone();
        earlier["expires_at_ms"] = 7.into();
        let repeated = format!("{{{key}:{earlier},{key}:{receipt_json}}}");
        let snapshot = replace_unique(&raw, &map_json, &repeated);
        let replayed = MemoryDispatchStore::from_snapshot(Some(&snapshot), clock.clone()).unwrap();
        assert_eq!(replayed.snapshot().unwrap(), before, "H6 valid map repeats");

        for map in [None, Some(serde_json::json!({}))] {
            let mut empty_map = legacy.clone();
            empty_map.as_object_mut().unwrap().remove("claim_requests");
            if let Some(map) = map {
                empty_map["claim_requests"] = map;
            }
            let decoded =
                MemoryDispatchStore::from_snapshot(Some(&empty_map.to_string()), clock.clone())
                    .unwrap();
            assert!(
                lock(&decoded.state).unwrap().claim_requests.is_empty(),
                "H7"
            );
        }
        let mut empty_pending = legacy.clone();
        empty_pending["claim_requests"][identity]["claimed"]["pending"] = serde_json::json!([]);
        let decoded =
            MemoryDispatchStore::from_snapshot(Some(&empty_pending.to_string()), clock.clone())
                .unwrap();
        assert!(
            lock(&decoded.state).unwrap().claim_requests[identity]
                .claimed
                .pending
                .is_empty(),
            "H7 an actual empty array stays valid"
        );

        for (receipt_sequence, claimed_sequence) in [(true, false), (false, true), (true, true)] {
            let sequence_form = |receipt: &serde_json::Value| {
                let mut receipt = receipt.clone();
                if claimed_sequence {
                    let claimed = &receipt["claimed"];
                    // The published derived struct's positional representation.
                    // Explicit null/default slots keep omitted optional fields
                    // from shifting later fields; no production DTO is copied.
                    receipt["claimed"] = serde_json::json!([
                        claimed["request"],
                        claimed["lease"],
                        claimed["session_work_authority"],
                        claimed["credential_bindings"],
                        claimed
                            .get("credential_deliveries")
                            .cloned()
                            .unwrap_or(serde_json::json!([])),
                        claimed["cancellation_requested"],
                        claimed["pending"],
                        claimed["recovered"],
                        claimed["session_activity_admission_required"],
                        claimed["sandbox"],
                        claimed["assignment"],
                    ]);
                }
                if receipt_sequence {
                    serde_json::json!([
                        receipt["requested_run"],
                        receipt["claimed"],
                        receipt["expires_at_ms"]
                    ])
                } else {
                    receipt
                }
            };
            let control: ObjectClaimReceipt =
                serde_json::from_value(sequence_form(&current["claim_requests"][identity]))
                    .expect("H8 original DTO accepts this positional representation");
            assert_eq!(
                serde_json::to_value(control).unwrap(),
                current["claim_requests"][identity],
                "H8 current DTO control preserves every field"
            );
            let mut legacy_sequence = legacy.clone();
            legacy_sequence["claim_requests"][identity] = sequence_form(receipt);
            let decoded = MemoryDispatchStore::from_snapshot(
                Some(&legacy_sequence.to_string()),
                clock.clone(),
            )
            .unwrap();
            assert_eq!(decoded.snapshot().unwrap(), before, "H8 legacy sequence");
        }
        let mut extended = legacy;
        extended["claim_requests"][identity]["future_receipt"] = serde_json::json!({"v":1});
        extended["claim_requests"][identity]["claimed"]["future_claim"] = serde_json::json!([1, 2]);
        extended["claim_requests"][identity]["claimed"]["lease"]["future_lease"] = true.into();
        let decoded =
            MemoryDispatchStore::from_snapshot(Some(&extended.to_string()), clock).unwrap();
        assert_eq!(
            decoded.snapshot().unwrap(),
            before,
            "H7 original unknown-field policy"
        );
    }
}
