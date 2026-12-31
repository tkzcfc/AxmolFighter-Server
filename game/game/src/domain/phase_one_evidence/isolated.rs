//! A single admitted run's reconciliation cursor, NOT a store. All operations
//! read authenticated records or request an original-key transaction. Dropping
//! this cursor loses no authority: rebuild by reading the same originals. Never
//! restore a Battle writer from these records. No adapter is enabled here.

use std::collections::BTreeSet;

use protocol::battle_internal::{BattleCreateReq, BattleMode};

use super::*;
use crate::repository::pve_result::ReleaseStore;

mod published;

mod trust {
    // Deliberately no blanket impl. Only an audited adapter inside this boundary
    // may implement the ports. Arbitrary application DTOs, 60002, memory caches
    // and even independently checked ReceiptPayload values confer no authority.
    pub trait Authenticated {}
}

#[cfg(test)]
pub(crate) use trust::Authenticated as TestEvidenceAdapter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReconcileError {
    Evidence(EvidenceError),
    MissingTerminal,
    MissingWrapUp,
    MissingClosure,
    MissingHandoff,
    MissingZeroProof,
    WrongOccupancy,
    Conflict,
    NotCommitted,
    Unknown,
    DependencyUnproven,
}

impl From<EvidenceError> for ReconcileError {
    fn from(error: EvidenceError) -> Self {
        Self::Evidence(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Observation {
    FirstRead,
    SameOriginal,
}

/// Common admission reference for all original facts, never a lookup capability
/// for Game's occupancy role. The actual producer comes from the authenticated
/// Battle record, not the network relay's sender field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdmissionRef {
    pub binding: RunBinding,
    pub admission_record: NonZeroU64,
    pub inputs_digest: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Retained<T> {
    pub admission: AdmissionRef,
    pub record: NonZeroU64,
    pub fact: T,
}

/// Structural counterparts of the isolated C++ originals. Do not construct
/// these by recovering omitted fields from a result notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BattleDecision {
    pub run: FrozenRun,
    pub terminal: Terminal,
}

impl FrozenRun {
    pub(crate) fn check_create(&self, create: &BattleCreateReq)
        -> Result<(&FrozenOpening, AdmissionSeat), EvidenceError>
    {
        let binding = self.binding();
        let initial = self.opening().ok_or(EvidenceError::WrongOpening)?;
        let ([seat], [spec]) = (self.seats(), create.players.as_slice()) else {
            return Err(EvidenceError::WrongOriginalSeats);
        };
        if create.battle_id != binding.key.battle_id
            || create.party_dungeon_id != binding.key.party_dungeon_id
            || create.copy_id != binding.target.copy.0 || create.room_id != initial.room.0
            || create.random_seed != initial.seed.get() || create.pvp
            || create.mode != BattleMode::PartyDungeon as i32
            || spec.camp != 2 || spec.encode_to_vec() != initial.player_spec_bytes()
        {
            return Err(EvidenceError::WrongOpening);
        }
        Ok((initial, *seat))
    }
}

impl BattleDecision {
    pub(crate) fn verify(&self, expected: &FrozenRun) -> Result<ReceiptPayload, EvidenceError> {
        if &self.run != expected {
            return Err(EvidenceError::WrongOpening);
        }
        verify_terminal(expected, Original { binding: self.run.binding(), fact: self.terminal.clone() })
    }
}

impl ReceiptPayload {
    /// Pre-commit content check only. The transport cannot manufacture the
    /// distinct authenticated Battle record and durable Game receipt keys.
    pub(crate) fn check_handoff(&self, delivery: &Self) -> Result<(), ReconcileError> {
        if delivery.compare(self) != ReceiptComparison::SameContent {
            return Err(ReconcileError::Conflict);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ZeroReadback {
    pub decision: BattleDecision,
    pub frame: u64,
    pub rooms: BTreeSet<i32>,
    pub goods: BTreeSet<i32>,
    pub generation_audit_record: NonZeroU64,
    pub pickup_audit_record: NonZeroU64,
    pub authority_record: NonZeroU64,
    pub economic_generated: Option<u64>,
    pub economic_in_flight: Option<u64>,
    pub final_entry: Option<u64>,
    pub verified_local_goods: BTreeSet<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BattleSeal {
    pub binding: RunBinding,
    pub seat: AdmissionSeat,
    pub frame: u64,
    pub final_entry: u64,
    pub authority_record: NonZeroU64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuditedSeal {
    pub seal: BattleSeal,
    pub zero: ZeroReadback,
}

impl BattleSeal {
    // Only after independent Z verification, either here for the isolated
    // Battle-side replay or at the sealed Game publication boundary.
    fn verify_after_audit(&self, receipt: &ReceiptPayload) -> Result<VerifiedSeal, ReconcileError> {
        let raw = *self;
        let frozen = receipt.frozen();
        frozen.check_binding(raw.binding)?;
        if frozen.seats() != [raw.seat] {
            return Err(ReconcileError::WrongOccupancy);
        }
        // Battle seals in decide(), not stop(). A later exceptional seal needs
        // separately authorized handling, not this path.
        if raw.frame != receipt.terminal().decision_frame {
            return Err(EvidenceError::WrongFrameOrder.into());
        }
        if raw.final_entry != 0 { return Err(ReconcileError::MissingZeroProof); }
        Ok(verify_seal(receipt, Original {
            binding: raw.binding,
            fact: SeatSeal {
                seat: raw.seat.identity, frame: raw.frame,
                final_entry: FinalLedgerEntry::AuthorizedZero { authority_record: raw.authority_record },
            },
        })?)
    }
}

impl AuditedSeal {
    pub(super) fn verify(&self, receipt: &ReceiptPayload) -> Result<VerifiedSeal, ReconcileError> {
        let raw = self.seal;
        let zero = &self.zero;
        let frozen = receipt.frozen();
        if zero.authority_record != raw.authority_record || &zero.decision.run != frozen
            || &zero.decision.terminal != receipt.terminal() || zero.frame != raw.frame
        {
            return Err(ReconcileError::Conflict);
        }
        if zero.final_entry != Some(0)
            || zero.generation_audit_record == zero.pickup_audit_record
            || zero.economic_generated != Some(0) || zero.economic_in_flight != Some(0)
            || zero.goods != zero.verified_local_goods || zero.goods.is_empty()
            || !zero.rooms.contains(&frozen.opening().ok_or(EvidenceError::WrongOpening)?.room.0)
            || zero.rooms.iter().any(|id| *id <= 0)
            || zero.verified_local_goods.iter().any(|id| *id <= 0)
        {
            return Err(ReconcileError::MissingZeroProof);
        }
        raw.verify_after_audit(receipt)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BattleWrapUp {
    pub seal: BattleSeal,
    pub group: GroupWrapUp,
}

/// Limited proof: contains no outcome, frame, presence or original payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LimitedClosure {
    pub admission: AdmissionRef,
    pub seat: AdmissionSeat,
    pub close_record: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleaseAction {
    CompareAndRemove(ReleaseMatch),
    ReadOnly(PriorRelease),
}

impl LimitedClosure {
    fn matches(&self, prior: PriorRelease) -> bool {
        prior.run == self.admission.binding.key && prior.release == self.admission.binding.release
            && prior.character == self.seat.identity.character
            && prior.occupancy_generation == self.seat.occupancy_generation
            && prior.close_record == self.close_record
    }

    /// Apply inside the port's serialized compare-and-release transaction only.
    /// `None` here means confirmed absence, never lookup failure. A late retry
    /// of an already released run skips the current occupancy entirely.
    pub(crate) fn release_action(
        &self,
        previous: Option<PriorRelease>,
        current: Option<ReleaseMatch>,
    ) -> Result<ReleaseAction, ReconcileError> {
        if let Some(previous) = previous {
            return if self.matches(previous) {
                Ok(ReleaseAction::ReadOnly(previous))
            } else {
                Err(ReconcileError::Conflict)
            };
        }
        let expected = ReleaseMatch { binding: self.admission.binding, seat: self.seat };
        if current != Some(expected) {
            return Err(ReconcileError::WrongOccupancy);
        }
        Ok(ReleaseAction::CompareAndRemove(expected))
    }
}

/// All ports must authenticate the role, verify this transaction AND dependency
/// durability, and re-read by the original business key. Unknown is not absent.
/// These read methods must only expose originals retained atomically with their
/// outbox entry under the active generation. In particular seal() must verify
/// the explicit final zero against reachable paths and in-flight pickup facts.
#[async_trait::async_trait]
pub(crate) trait OriginalPort: trust::Authenticated + Sync {
    async fn admission(&self, key: OriginalRunKey) -> Result<FrozenRun, ReconcileError>;
    async fn terminal(&self, key: OriginalRunKey) -> Result<Retained<BattleDecision>, ReconcileError>;
    async fn seal(&self, key: OriginalRunKey, character: CharacterId)
        -> Result<Retained<AuditedSeal>, ReconcileError>;
    async fn wrap_up(&self, key: OriginalRunKey) -> Result<Retained<BattleWrapUp>, ReconcileError>;

    /// The narrow service must recheck all retained originals and outbox records
    /// under the SAME persistent generation fence as every new Battle write.
    /// Atomically close and bind the limited proof, or re-read a matching close.
    async fn close_or_read(
        &self,
        originals: &ClosePayload,
        terminal_record: NonZeroU64,
    ) -> Result<LimitedClosure, ReconcileError>;
}

/// Occupancy role only. Recheck the limited proof and durability at the CAS.
/// Compare character/run/occupancy generation in that transaction. If a newer
/// owner exists, only a read of the identical prior release is permissible.
#[async_trait::async_trait]
pub(crate) trait ReleasePort: trust::Authenticated + Sync {
    async fn release_or_read(&self, proof: LimitedClosure) -> Result<PriorRelease, ReconcileError>;
}

// Only this concrete store requires the sealed ReleaseAuthority at construction
// and authenticates both the limited closure and the committed release readback.
impl trust::Authenticated for ReleaseStore<'_> {}

#[async_trait::async_trait]
impl ReleasePort for ReleaseStore<'_> {
    async fn release_or_read(&self, proof: LimitedClosure) -> Result<PriorRelease, ReconcileError> {
        ReleaseStore::release_or_read(self, proof).await
    }
}

/// The Game idempotent receipt and Battle original use distinct record spaces.
pub(crate) struct Received<T> {
    pub original: Retained<T>,
    pub receipt_record: NonZeroU64,
}

/// Game's separate formal receipt path, not an alternate read of Battle storage.
/// Read only formally delivered, durably committed originals with their receipt
/// keys. Receipt of the terminal cannot depend on seal/closure or vice versa.
#[async_trait::async_trait]
pub(crate) trait HandoffPort: trust::Authenticated + Sync {
    async fn received_terminal(&self, key: OriginalRunKey)
        -> Result<Received<BattleDecision>, ReconcileError>;
    async fn received_seal(&self, key: OriginalRunKey, character: CharacterId)
        -> Result<Received<BattleSeal>, ReconcileError>;
}

/// Eligibility for the player transaction, NOT a committed PersonalClear. Its
/// constructor is private; the caller cannot promote a ClearCandidate directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedPersonalProgress {
    candidate: ClearCandidate,
    admission: AdmissionRef,
    terminal_record: NonZeroU64,
    receipt_record: NonZeroU64,
}

impl VerifiedPersonalProgress {
    fn from_receipt(receipt: &ReceiptPayload, character: CharacterId, admission: AdmissionRef,
        terminal_record: NonZeroU64, receipt_record: NonZeroU64) -> Option<Self>
    {
        receipt.clear_candidate(character).map(|candidate| Self {
            candidate, admission, terminal_record, receipt_record,
        })
    }

    pub(crate) fn parts(&self) -> (RunBinding, SeatIdentity, u64) {
        self.candidate.parts()
    }

    pub(crate) fn admission(&self) -> AdmissionRef {
        self.admission
    }

    pub(crate) fn terminal_record(&self) -> NonZeroU64 {
        self.terminal_record
    }

    pub(crate) fn receipt_record(&self) -> NonZeroU64 {
        self.receipt_record
    }
}

/// Only eligible, individually sealed originals; no amounts, FirstClear, asset
/// commitment or capacity decision. The ledger must recheck its own dependencies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingSettlement {
    progress: VerifiedPersonalProgress,
    seal: VerifiedSeal,
    seal_receipt: NonZeroU64,
}

impl PendingSettlement {
    pub(crate) fn progress(&self) -> &VerifiedPersonalProgress {
        &self.progress
    }

    pub(crate) fn seal(&self) -> &VerifiedSeal {
        &self.seal
    }

    pub(crate) fn seal_receipt(&self) -> NonZeroU64 {
        self.seal_receipt
    }
}

/// Internal isolated coordinator, not exposed to either Game application role.
/// There is exactly one seat in this release; removed seats still require seal.
pub(crate) struct IsolatedRun {
    frozen: FrozenRun,
    admission: AdmissionRef,
    seat: AdmissionSeat,
    terminal: Option<(NonZeroU64, ReceiptPayload)>,
    seal: Option<(AuditedSeal, VerifiedSeal)>,
    wrap: Option<Original<GroupWrapUp>>,
    closure: Option<LimitedClosure>,
    release: Option<PriorRelease>,
    received: Option<(NonZeroU64, ReceiptPayload)>,
    received_seal: Option<(NonZeroU64, VerifiedSeal)>,
    // Stops this cursor only. Durable isolation and recovery are port duties.
    conflict: Option<ReconcileError>,
}

impl std::fmt::Debug for IsolatedRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IsolatedRun")
            .field("key", &self.admission.binding.key)
            .finish_non_exhaustive()
    }
}

fn remember<T: Eq>(slot: &mut Option<T>, value: T, conflict: &mut Option<ReconcileError>)
    -> Result<Observation, ReconcileError>
{
    match slot {
        Some(previous) if *previous == value => Ok(Observation::SameOriginal),
        Some(_) => Err(*conflict.insert(ReconcileError::Conflict)),
        None => {
            *slot = Some(value);
            Ok(Observation::FirstRead)
        }
    }
}

fn read_result<T>(result: Result<T, ReconcileError>, conflict: &mut Option<ReconcileError>)
    -> Result<T, ReconcileError>
{
    if matches!(result, Err(ReconcileError::Conflict)) {
        *conflict = Some(ReconcileError::Conflict);
    }
    result
}

impl IsolatedRun {
    /// The authenticated frozen admission is independently read back, including
    /// the exact selection projection, serial history, seat and runtime inputs.
    pub(crate) async fn resume(
        original: &FrozenRun,
        create: &BattleCreateReq,
        port: &dyn OriginalPort,
    ) -> Result<Self, ReconcileError> {
        let binding = original.binding();
        let frozen = port.admission(binding.key).await?;
        if &frozen != original {
            return Err(ReconcileError::Conflict);
        }
        let (initial, seat) = frozen.check_create(create)?;
        let admission = AdmissionRef {
            binding, admission_record: initial.admission_record, inputs_digest: initial.inputs_digest,
        };
        Ok(Self {
            admission, seat, frozen, terminal: None, seal: None, wrap: None,
            closure: None, release: None, received: None, received_seal: None, conflict: None,
        })
    }

    pub(crate) fn admission(&self) -> AdmissionRef {
        self.admission
    }

    fn ensure_consistent(&self) -> Result<(), ReconcileError> {
        self.conflict.map_or(Ok(()), Err)
    }

    fn check(&self, reference: AdmissionRef) -> Result<(), ReconcileError> {
        self.frozen.check_binding(reference.binding)?;
        if reference != self.admission {
            return Err(EvidenceError::WrongOpening.into());
        }
        Ok(())
    }

    fn check_terminal(&self, fact: Retained<BattleDecision>)
        -> Result<(NonZeroU64, ReceiptPayload), ReconcileError>
    {
        self.check(fact.admission)?;
        let receipt = fact.fact.verify(&self.frozen)?;
        Ok((fact.record, receipt))
    }

    pub(crate) async fn read_terminal(&mut self, port: &dyn OriginalPort)
        -> Result<Observation, ReconcileError>
    {
        self.ensure_consistent()?;
        let fact = read_result(port.terminal(self.admission.binding.key).await, &mut self.conflict)?;
        let terminal = self.check_terminal(fact)?;
        remember(&mut self.terminal, terminal, &mut self.conflict)
    }

    pub(crate) async fn read_seal(&mut self, port: &dyn OriginalPort)
        -> Result<Observation, ReconcileError>
    {
        self.ensure_consistent()?;
        let (_, receipt) = self.terminal.as_ref().ok_or(ReconcileError::MissingTerminal)?;
        let fact = read_result(port.seal(receipt.key(), self.seat.identity.character).await, &mut self.conflict)?;
        self.check(fact.admission)?;
        if fact.fact.seal.authority_record != fact.record {
            return Err(*self.conflict.insert(ReconcileError::Conflict));
        }
        let seal = read_result(fact.fact.verify(receipt), &mut self.conflict)?;
        remember(&mut self.seal, (fact.fact, seal), &mut self.conflict)
    }

    pub(crate) async fn read_wrap_up(&mut self, port: &dyn OriginalPort)
        -> Result<Observation, ReconcileError>
    {
        self.ensure_consistent()?;
        let (_, receipt) = self.terminal.as_ref().ok_or(ReconcileError::MissingTerminal)?;
        let (audited, seal) = self.seal.as_ref().ok_or(EvidenceError::MissingSeal)?;
        let fact = read_result(port.wrap_up(receipt.key()).await, &mut self.conflict)?;
        self.check(fact.admission)?;
        if fact.record != fact.fact.group.authority_record || fact.fact.seal != audited.seal {
            return Err(*self.conflict.insert(ReconcileError::Conflict));
        }
        let wrap = Original { binding: fact.admission.binding, fact: fact.fact.group };
        prepare_close(receipt, std::slice::from_ref(seal), wrap.clone())?;
        remember(&mut self.wrap, wrap, &mut self.conflict)
    }

    pub(crate) async fn close(&mut self, port: &dyn OriginalPort)
        -> Result<Observation, ReconcileError>
    {
        self.ensure_consistent()?;
        let (record, receipt) = self.terminal.as_ref().ok_or(ReconcileError::MissingTerminal)?;
        let (_, seal) = self.seal.as_ref().ok_or(EvidenceError::MissingSeal)?;
        let wrap = self.wrap.clone().ok_or(ReconcileError::MissingWrapUp)?;
        let originals = prepare_close(receipt, std::slice::from_ref(seal), wrap)?;
        let closure = read_result(port.close_or_read(&originals, *record).await, &mut self.conflict)?;
        self.check(closure.admission)?;
        if closure.seat != self.seat {
            return Err(ReconcileError::WrongOccupancy);
        }
        remember(&mut self.closure, closure, &mut self.conflict)
    }

    pub(crate) async fn release(&mut self, port: &dyn ReleasePort)
        -> Result<Observation, ReconcileError>
    {
        self.ensure_consistent()?;
        let proof = self.closure.ok_or(ReconcileError::MissingClosure)?;
        let prior = read_result(port.release_or_read(proof).await, &mut self.conflict)?;
        if !proof.matches(prior) {
            return Err(ReconcileError::WrongOccupancy);
        }
        remember(&mut self.release, prior, &mut self.conflict)
    }

    pub(crate) fn prior_release(&self) -> Option<PriorRelease> {
        self.release
    }

    pub(crate) async fn receive_terminal(&mut self, port: &dyn HandoffPort)
        -> Result<Observation, ReconcileError>
    {
        self.ensure_consistent()?;
        let (record, original) = self.terminal.as_ref().ok_or(ReconcileError::MissingTerminal)?;
        let delivered = read_result(port.received_terminal(original.key()).await, &mut self.conflict)?;
        let (delivered_record, receipt) = self.check_terminal(delivered.original)?;
        if delivered_record != *record || original.check_handoff(&receipt).is_err() {
            return Err(*self.conflict.insert(ReconcileError::Conflict));
        }
        remember(&mut self.received, (delivered.receipt_record, receipt), &mut self.conflict)
    }

    pub(crate) async fn receive_seal(&mut self, port: &dyn HandoffPort)
        -> Result<Observation, ReconcileError>
    {
        self.ensure_consistent()?;
        let (audited, seal) = self.seal.as_ref().ok_or(EvidenceError::MissingSeal)?;
        let delivered = read_result(
            port.received_seal(self.admission.binding.key, self.seat.identity.character).await,
            &mut self.conflict,
        )?;
        self.check(delivered.original.admission)?;
        if delivered.original.record != audited.seal.authority_record || delivered.original.fact != audited.seal {
            return Err(*self.conflict.insert(ReconcileError::Conflict));
        }
        remember(&mut self.received_seal, (delivered.receipt_record, seal.clone()), &mut self.conflict)
    }

    pub(crate) fn personal_progress(&self) -> Result<Option<VerifiedPersonalProgress>, ReconcileError> {
        self.ensure_consistent()?;
        let (receipt_record, receipt) = self.received.as_ref().ok_or(ReconcileError::MissingHandoff)?;
        let terminal_record = self.terminal.as_ref().ok_or(ReconcileError::MissingTerminal)?.0;
        Ok(VerifiedPersonalProgress::from_receipt(receipt, self.seat.identity.character,
            self.admission, terminal_record, *receipt_record))
    }

    pub(crate) fn pending_settlement(&self) -> Result<Option<PendingSettlement>, ReconcileError> {
        let Some(progress) = self.personal_progress()? else { return Ok(None) };
        let (seal_receipt, seal) = self.received_seal.clone().ok_or(EvidenceError::MissingSeal)?;
        Ok(Some(PendingSettlement { progress, seal, seal_receipt }))
    }
}
