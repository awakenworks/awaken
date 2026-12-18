//! Authenticated Worker ownership projection for transport/artifact boundaries.

use awaken_lease_contract::fence::Epoch;

use super::SessionRealizationLease;

/// Authenticated Worker identity projection of an issued
/// [`SessionRealizationLease`] that deliberately omits `expires_at_unix_ms`.
///
/// Transport/HTTP and Artifact authentication boundaries verify only that the
/// claimed `(owner, runtime_incarnation)` matches the authenticated Worker
/// incarnation and that the grant was actually issued (`epoch > 0` and
/// `expires_at_unix_ms > 0`). Wall-clock liveness and monotonic renewal
/// (`current.expires_at_unix_ms >= asserted.expires_at_unix_ms &&
/// current.expires_at_unix_ms > now_unix_ms`) belong exclusively to the
/// repository-backed Session Root via
/// [`super::realization_lease_authorizes`].
///
/// Accepting `RealizationOwnershipClaim<'_>` instead of
/// `&SessionRealizationLease` makes it a compile error for a transport boundary
/// to read `expires_at_unix_ms` or invent a second wall-clock expiry check:
///
/// ```compile_fail,E0609
/// use awaken_session_configuration_contract::resource::SessionRealizationLease;
///
/// fn boundary_cannot_read_expiry(lease: &SessionRealizationLease) -> u64 {
///     let claim = lease.issued_ownership_claim().unwrap();
///     claim.expires_at_unix_ms
/// }
/// ```
///
/// ```compile_fail,E0451
/// use awaken_lease_contract::fence::Epoch;
/// use awaken_session_configuration_contract::resource::RealizationOwnershipClaim;
///
/// fn cannot_forge_claim<'a>(owner: &'a str, incarnation: &'a str) -> RealizationOwnershipClaim<'a> {
///     RealizationOwnershipClaim {
///         owner,
///         runtime_incarnation: incarnation,
///         epoch: Epoch::FIRST,
///     }
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RealizationOwnershipClaim<'a> {
    owner: &'a str,
    runtime_incarnation: &'a str,
    epoch: Epoch,
}

impl<'a> RealizationOwnershipClaim<'a> {
    /// Project only the authenticated identity coordinates of an issued grant
    /// (`epoch > 0 && expires_at_unix_ms > 0`), withholding wall-clock expiry
    /// so transport boundaries cannot re-implement Session Root liveness.
    #[must_use]
    pub fn from_issued(lease: &'a SessionRealizationLease) -> Option<Self> {
        if lease.expires_at_unix_ms == 0 {
            return None;
        }
        let epoch = Epoch::from_persisted(lease.epoch)?;
        Some(Self {
            owner: &lease.owner,
            runtime_incarnation: &lease.runtime_incarnation,
            epoch,
        })
    }

    #[must_use]
    pub const fn owner(&self) -> &'a str {
        self.owner
    }

    #[must_use]
    pub const fn runtime_incarnation(&self) -> &'a str {
        self.runtime_incarnation
    }

    #[must_use]
    pub const fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// Whether this issued claim matches the authenticated Worker identity.
    #[must_use]
    pub fn matches_worker(&self, worker_id: &str, runtime_incarnation: &str) -> bool {
        self.owner == worker_id && self.runtime_incarnation == runtime_incarnation
    }
}

impl SessionRealizationLease {
    /// Project only the authenticated identity coordinates of an issued grant
    /// (`epoch > 0 && expires_at_unix_ms > 0`), withholding wall-clock expiry.
    #[must_use]
    pub fn issued_ownership_claim(&self) -> Option<RealizationOwnershipClaim<'_>> {
        RealizationOwnershipClaim::from_issued(self)
    }
}
