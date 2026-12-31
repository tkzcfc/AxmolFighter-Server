//! The SQL connection is not a publication credential. There is deliberately
//! no production implementation or runtime switch for this trust boundary.
use super::*;
use crate::account::SelectedCharacter;
use protocol::types::CharacterSnapshot;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Original {
    pub player_id: i64,
    pub character: CharacterId,
    pub receipt: StoredReceipt,
}

impl Original {
    pub(super) fn new(owner: SelectionRef, receipt: StoredReceipt) -> Self {
        Self { player_id: owner.player_id, character: CharacterId(owner.character_id), receipt }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OriginalKey {
    pub player_id: i64,
    pub character: CharacterId,
    pub operation: OperationId,
    pub version: RuleVersion,
}

impl OriginalKey {
    pub(super) fn new(owner: SelectionRef, operation: OperationId, version: RuleVersion) -> Self {
        Self { player_id: owner.player_id, character: CharacterId(owner.character_id), operation, version }
    }
}

/// Absence alone grants neither a new write nor a retry. The key returned
/// by the independent source must match, including owner and rule version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AbsentProof {
    Unproven,
    /// Never admitted or reserved, including under any other version.
    Fresh(OriginalKey),
    /// No version ever accepted this operation or registered ANY payload.
    /// Earlier deliveries cannot take effect, and the exact key already has
    /// renewed first-write authority under the durable admission fence.
    UnseenRenewed(OriginalKey),
    /// Permanently fenced across versions; no delayed request can commit.
    Closed(OriginalKey),
    /// No commit or live attempt. Renewed permission binds the exact payload.
    Retry(OriginalKey, Request),
}

impl AbsentProof {
    fn checked(self, key: OriginalKey) -> Result<Self, Failure> {
        match self {
            Self::Unproven => Ok(self),
            Self::Fresh(found) | Self::UnseenRenewed(found) | Self::Closed(found) if found == key => Ok(self),
            Self::Retry(found, request) if found == key && request.operation == key.operation
                && request.version == key.version => Ok(self),
            _ => Err(unknown()),
        }
    }

    pub(super) fn admission(self, request: Request) -> Result<(), Failure> {
        match self {
            Self::Fresh(key) | Self::UnseenRenewed(key) if request.operation == key.operation
                && request.version == key.version => Ok(()),
            Self::Fresh(_) | Self::UnseenRenewed(_) => Err(conflict()),
            Self::Retry(_, original) if original == request => Ok(()),
            Self::Retry(..) | Self::Closed(_) => Err(conflict()),
            Self::Unproven => Err(unknown()),
        }
    }
}

/// A trusted implementation must bind the actual database, release and
/// transaction. No evidence may be derived from SQL visibility, COMMIT, a
/// prior ACK or current cluster health alone. Every positive verification
/// covers the transaction and its dependencies under loss of any one durable
/// node and its media. Missing evidence is an error, never certified absence.
#[async_trait::async_trait]
pub(crate) trait Authority: Send + Sync {
    /// Observation only. Never use this row as the independent readback.
    async fn visible(&self, pool: &PgPool, owner: SelectionRef, operation: OperationId, version: RuleVersion)
        -> Result<Option<StoredReceipt>>
    {
        let mut db = pool.acquire().await?;
        let receipt = store::read_receipt(&mut db, owner.player_id, CharacterId(owner.character_id), operation, version).await?;
        if receipt.is_none() {
            // A version-filtered miss could be a different payload/version or
            // a missing owner. Neither qualifies for non-commit resolution.
            let absent: bool = sqlx::query_scalar(
                "SELECT NOT EXISTS (SELECT 1 FROM character_mainline_receipts r
                   WHERE r.character_id = c.id AND r.operation_id = $3)
                 FROM characters c WHERE c.player_id = $1 AND c.id = $2",
            ).bind(owner.player_id).bind(owner.character_id).bind(i64::try_from(operation.0.get())?)
                .fetch_one(&mut *db).await?;
            ensure!(absent, "conflicting mainline original observation");
        }
        Ok(receipt)
    }

    /// Independent narrow-service read, including the complete original
    /// payload and result. For a staged key this must certify the exact
    /// transaction fenced by authorize_commit, including all dependencies.
    /// None requires a definitive original-key absence.
    /// Neither current write admission nor an XP curve may be required here.
    async fn durable_original(&self, player_id: i64, character: CharacterId, operation: OperationId,
        version: RuleVersion) -> Result<Option<Original>>;

    /// Read only; never close, reserve, grant or retry as a side effect.
    /// Independently certify non-commit and exclusion of all earlier attempts
    /// under the same durable operation fence as authorize_commit. Retry also
    /// requires an existing renewed write grant, not just recovered health.
    /// UnseenRenewed additionally rules out any historical payload binding
    /// across versions, sessions and restarts. It must fence delayed deliveries
    /// before granting first admission; if that cannot be proven, omit it.
    /// SQL absence and durable_original(None) establish none of these facts.
    async fn absent_proof(&self, _key: OriginalKey) -> Result<AbsentProof> {
        Ok(AbsentProof::Unproven)
    }

    /// Independently resolve the complete durable history by account and
    /// actual character, across sessions and restarts. None means unresolved
    /// commit(s); missing evidence is an error. Some certifies both absence
    /// of outstanding operations and the exact current snapshot, including
    /// for a character with no writes. Recovery must also cover that original.
    /// Never derive this from the candidate SQL snapshot or local pending slot.
    async fn verified_snapshot(&self, player_id: i64, character: CharacterId,
        recovering: Option<Original>) -> Result<Option<CharacterSnapshot>>;

    /// Verify exactly this read and its entire history while the owner is locked.
    async fn verify_view(&self, db: &mut sqlx::PgConnection, owner: SelectionRef,
        state: &MainlineState, level: NonZeroU32, clears: &HashSet<PersonalClear>) -> Result<()>;

    /// Independently authenticate every published receipt and the complete
    /// aggregate for this owner. SQL visibility is not evidence. On missing
    /// proof the caller must omit the ledger, not suppress verified progress.
    async fn verify_ledger(&self, _db: &mut sqlx::PgConnection, _owner: SelectionRef,
        _ledger: &pb::MainlineLedger) -> Result<()>
    {
        anyhow::bail!("mainline ledger verification authority is not installed")
    }

    /// Read-only evidence for current views. No write admission or growth
    /// curve is implied. Original-key recovery needs neither credential.
    fn history(&self) -> Option<&dyn store::phase_one::Publication>;

    /// Read-only recovery remains available when new writes are disabled.
    fn writes(&self) -> Option<&dyn store::phase_one::Publication>;

    /// Check the staged request/result, ownership, health, dependency chain
    /// and exclusive write authority under a fence lasting through COMMIT.
    /// Atomically recheck admission on the same operation fence as absent_proof:
    /// reject closed, in-flight, committed or conflicting keys across versions;
    /// consume a retry grant only for its exact original payload. For an
    /// unseen renewal, recheck exclusive first admission and atomically bind
    /// this full payload to the key while consuming the grant. Never use an
    /// unseen grant for a previously bound request or a delayed attempt. Earlier
    /// read-only checks do not authorize commit. Before returning, register
    /// the original in the durable character-wide
    /// unresolved history used by verified_snapshot until independently settled.
    async fn authorize_commit(&self, db: &mut sqlx::PgConnection, original: Original) -> Result<()>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Pending {
    pub owner: SelectionRef,
    pub receipt: StoredReceipt,
}

struct Frozen {
    pending: Pending,
    prior: Arc<SelectedCharacter>,
    // A previously observed receipt cannot be erased by a later missing row.
    observed: bool,
}

// Negative guard only. The independent service, not this session, must retain
// cross-version bindings and fences across restart. No cached fact grants a write.
#[derive(Clone, Copy)]
enum KnownOperation {
    Renewed(RuleVersion),
    Bound(Request),
    Closed(RuleVersion),
    Published,
}

type OperationScope = (i64, i64, NonZeroU64);

#[derive(Default)]
pub(in crate::player) struct Dispatch {
    authority: Option<Arc<dyn Authority>>,
    // Tied to a selection generation, not merely a session or character ID.
    pending: Mutex<Option<Frozen>>,
    known: Mutex<HashMap<OperationScope, KnownOperation>>,
}

impl Dispatch {
    pub(in crate::player) fn for_host(shared: &crate::game_shared::GameShared) -> Self {
        Self { authority: shared.mainline_authority().cloned(), ..Self::default() }
    }

    pub(in crate::player) fn matches_host(&self, shared: &crate::game_shared::GameShared) -> bool {
        matches!((&self.authority, shared.mainline_authority()),
            (Some(local), Some(host)) if Arc::ptr_eq(local, host))
    }

    pub(super) fn authority(&self) -> Option<&dyn Authority> {
        self.authority.as_deref()
    }

    pub(super) fn pending(&self, owner: SelectionRef) -> Option<Pending> {
        self.pending.lock().unwrap().as_ref().map(|f| f.pending).filter(|p| p.owner == owner)
    }

    fn remember(&self, owner: SelectionRef, operation: OperationId, fact: KnownOperation) {
        self.known.lock().unwrap().insert((owner.player_id, owner.character_id, operation.0), fact);
    }

    fn guard_absence(&self, key: OriginalKey, proof: AbsentProof) -> Result<(), Failure> {
        use KnownOperation::{Bound, Closed, Renewed};
        let mut known = self.known.lock().unwrap();
        let scope = (key.player_id, key.character.0, key.operation.0);
        let previous = known.get(&scope).copied();
        let fact = match (proof, previous) {
            (AbsentProof::Unproven, _) | (AbsentProof::Fresh(_), None) => return Ok(()),
            (AbsentProof::UnseenRenewed(_), None) => Renewed(key.version),
            (AbsentProof::UnseenRenewed(_), Some(Renewed(version))) if version == key.version => return Ok(()),
            (AbsentProof::Retry(_, request), None) => Bound(request),
            (AbsentProof::Retry(_, request), Some(Renewed(version))) if version == key.version => Bound(request),
            (AbsentProof::Retry(_, request), Some(Bound(original))) if request == original => return Ok(()),
            (AbsentProof::Closed(_), None) => Closed(key.version),
            (AbsentProof::Closed(_), Some(Renewed(version) | Closed(version)))
                if version == key.version => Closed(version),
            (AbsentProof::Closed(_), Some(Bound(request))) if request.version == key.version => Closed(key.version),
            _ => return Err(unknown()),
        };
        known.insert(scope, fact);
        Ok(())
    }

    fn mark_observed(&self, pending: Pending) {
        if let Some(frozen) = self.pending.lock().unwrap().as_mut()
            && frozen.pending == pending
        {
            frozen.observed = true;
        }
    }
}

impl PlayerSessionDelegate {
    /// The default deployment cannot write mainline growth. Once installed,
    /// even a read-only authority must certify every newly loaded candidate.
    pub(in crate::player) async fn mainline_snapshot_publishable(
        &self, player_id: i64, character_id: i64, candidate: &CharacterSnapshot,
    ) -> bool {
        let Some(authority) = self.mainline_dispatch.authority() else { return true };
        let character = CharacterId(character_id);
        candidate.player_id == player_id
            && candidate.character.as_ref().is_some_and(|c| c.character_id == character_id)
            && matches!(authority.verified_snapshot(player_id, character, None).await,
                Ok(Some(verified)) if &verified == candidate)
    }

    pub(in crate::player) async fn mainline_roster_publishable(
        &self, player_id: i64, roster: &protocol::types::CharacterRoster,
    ) -> bool {
        let Some(authority) = self.mainline_dispatch.authority() else { return true };
        if roster.player_id != player_id { return false; }
        for row in &roster.characters {
            let Ok(Some(verified)) = authority.verified_snapshot(player_id, CharacterId(row.character_id), None).await
            else { return false };
            if verified.player_id != player_id || verified.character.as_ref().is_none_or(|c|
                c.character_id != row.character_id || c.level != row.level)
            {
                return false;
            }
        }
        true
    }

    /// Only legacy publication tests install an authority on one delegate.
    #[cfg(test)]
    pub(in crate::player) fn with_mainline_authority(mut self, authority: Arc<dyn Authority>) -> Self {
        assert!(self.shared.mainline_authority().is_none());
        self.mainline_dispatch.authority = Some(authority);
        self
    }

    pub(super) fn recovery_owner(&self, character_id: i64) -> Result<SelectionRef, Failure> {
        let Some(owner) = self.captured_selection() else { return self.mainline_owner(character_id) };
        if owner.character_id != character_id || self.mainline_dispatch.pending(owner).is_none() {
            return self.mainline_owner(character_id);
        }
        self.with_live_selection(owner, |s| s.identity(owner.session_id) == Some(owner))
            .then_some(owner).ok_or_else(stale)
    }

    /// Fence before polling COMMIT so cancellation cannot leave a ready cache.
    pub(super) fn freeze_mainline(&self, pending: Pending) -> Result<(), Failure> {
        let owner = pending.owner;
        self.with_live_selection(owner, |selections| {
            let Some((live, current)) = selections.ready(owner.session_id) else { return false };
            if live != owner { return false; }
            let prior = Arc::clone(current);
            if !selections.require_reload(owner) { return false; }
            self.mainline_dispatch.remember(owner, pending.receipt.request.operation,
                KnownOperation::Bound(pending.receipt.request));
            *self.mainline_dispatch.pending.lock().unwrap() = Some(Frozen {
                pending, prior, observed: false,
            });
            true
        }).then_some(()).ok_or_else(stale)
    }

    pub(super) fn restore_mainline(&self, pending: Pending, snapshot: CharacterSnapshot) -> bool {
        self.with_live_selection(pending.owner, |selections| {
            let mut slot = self.mainline_dispatch.pending.lock().unwrap();
            if slot.as_ref().map(|f| f.pending) != Some(pending) || !selections.restore(pending.owner, snapshot) { return false; }
            *slot = None;
            true
        })
    }

    /// Called only after local absence. A frozen transaction can be reconciled
    /// by a read, never by resending the write that may still be in flight.
    pub(super) async fn verified_absence(
        &self, authority: &dyn Authority, owner: SelectionRef, operation: OperationId, version: RuleVersion,
    ) -> Result<AbsentProof, Failure> {
        let key = OriginalKey::new(owner, operation, version);
        let pending = self.mainline_dispatch.pending(owner);
        if let Some(pending) = pending && (pending.receipt.request.operation != operation
            || pending.receipt.request.version != version) { return Err(unknown()); }
        if let Some(original) = authority.durable_original(key.player_id, key.character, operation, version)
            .await.map_err(storage_error)?
        {
            if original.player_id == key.player_id && original.character == key.character
                && original.receipt.request.operation == operation {
                self.mainline_dispatch.remember(owner, operation, KnownOperation::Published);
            }
            if let Some(pending) = pending { self.mainline_dispatch.mark_observed(pending); }
            return Err(unknown());
        }
        let proof = authority.absent_proof(key).await.map_err(storage_error)?.checked(key)?;
        self.mainline_dispatch.guard_absence(key, proof)?;
        if let Some(pending) = pending {
            match proof {
                AbsentProof::Closed(_) => {}
                AbsentProof::Retry(_, request) if request == pending.receipt.request => {}
                _ => return Err(unknown()),
            }
            let snapshot = authority.verified_snapshot(key.player_id, key.character, None)
                .await.map_err(storage_error)?.ok_or_else(unknown)?;
            // Non-commit excludes this operation, not independently settled
            // growth. Preserve wire identity and reject any lossy conversion.
            if snapshot.player_id != owner.player_id || snapshot.character.as_ref()
                .is_none_or(|c| c.character_id != owner.character_id) { return Err(unknown()); }
            let next = SelectedCharacter::from_snapshot(snapshot.clone()).ok_or_else(unknown)?;
            if next.clone().into_snapshot(owner.player_id) != snapshot { return Err(unknown()); }
            let prior = {
                let slot = self.mainline_dispatch.pending.lock().unwrap();
                let frozen = slot.as_ref().filter(|f| f.pending == pending && !f.observed).ok_or_else(unknown)?;
                Arc::clone(&frozen.prior)
            };
            if !self.is_growth_only(&prior, &next) { return Err(unknown()); }
            // Recheck the exact freeze and generation after projection validation.
            let restored = self.with_live_selection(owner, |selections| {
                let mut slot = self.mainline_dispatch.pending.lock().unwrap();
                let Some(frozen) = slot.as_ref() else { return false };
                if frozen.pending != pending || frozen.observed || !Arc::ptr_eq(&prior, &frozen.prior)
                    || !selections.restore(owner, snapshot) { return false; }
                *slot = None;
                true
            });
            if !restored { return Err(unknown()); }
        }
        self.require_mainline_owner(owner)?;
        Ok(proof)
    }

    /// A SQL replay, a 1520 recovery and a fresh commit all pass through here.
    /// The independent service is queried by key, not given a result to echo.
    pub(super) async fn verified_original(
        &self, authority: &dyn Authority, owner: SelectionRef, operation: OperationId,
        version: RuleVersion, receipt: StoredReceipt,
    ) -> Result<Projection, Failure> {
        let pending = self.mainline_dispatch.pending(owner);
        if let Some(pending) = pending {
            if pending.receipt.request.operation != operation || pending.receipt.request.version != version {
                return Err(unknown());
            }
            self.mainline_dispatch.mark_observed(pending);
            if receipt != pending.receipt { return Err(unknown()); }
        }
        let durable = authority.durable_original(owner.player_id, CharacterId(owner.character_id), operation, version)
            .await.map_err(storage_error);
        let original = Original::new(owner, receipt);
        if receipt.request.operation != operation || receipt.request.version != version {
            return Err(unknown());
        }
        if !matches!(durable, Ok(Some(proof)) if proof == original) {
            // An observed operation may already have changed growth. Do not
            // let a different key or unrelated reload unblock this selection.
            if pending.is_none() {
                let observed = Pending { owner, receipt };
                self.freeze_mainline(observed)?;
                self.mainline_dispatch.mark_observed(observed);
            }
            return Err(unknown());
        }
        let projection = project_receipt(receipt.request, receipt.outcome).map_err(storage_error)?;
        self.mainline_dispatch.remember(owner, operation, KnownOperation::Published);
        if let Some(pending) = pending {
            if !self.with_live_selection(owner, |s| s.identity(owner.session_id) == Some(owner)) {
                return Err(stale());
            }
            let snapshot = authority.verified_snapshot(original.player_id, original.character, Some(original))
                .await.map_err(storage_error)?.ok_or_else(unknown)?;
            if snapshot.player_id != original.player_id || snapshot.character.as_ref()
                .is_none_or(|c| c.character_id != original.character.0) { return Err(unknown()); }
            if !self.restore_mainline(pending, snapshot) { return Err(stale()); }
        }
        self.require_mainline_owner(owner)?;
        Ok(projection)
    }
}

#[cfg(test)]
mod tests;
