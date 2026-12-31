//! In-process replay of the two real Battle files. Labels allocated here only
//! distinguish test records during one replay. None are production ACKs, storage
//! identities, proof of provenance, or evidence of database durability.

use std::collections::HashMap;
use std::sync::Mutex;

use super::*;
use crate::domain::phase_one_evidence::{
    AdmissionRef, AuditedSeal, BattleDecision, BattleSeal, BattleWrapUp, ClosePayload,
    HandoffPort, LimitedClosure, Observation, PendingSettlement, Received, ReleaseAction,
    ReleaseMatch, ReleasePort, Retained, TestEvidenceAdapter, VerifiedPersonalProgress,
};

pub(super) struct ReplayResult {
    pub history: CommittedClearReadback,
    pub pending: PendingSettlement,
}

pub(super) struct NextStage {
    pub runtime: RuntimeInputs,
    pub opening: IsolatedOpening,
    first: ReplayResult,
    registry: Registry,
}

// A single serial lane for this character. Admission reads committed history,
// never the candidate, pending settlement, Battle result, or limited close.
#[derive(Default)]
struct State {
    sequence: u64,
    owner: Option<ReleaseMatch>,
    closed: HashMap<OriginalRunKey, LimitedClosure>,
    released: HashMap<OriginalRunKey, PriorRelease>,
    history: HashMap<OriginalRunKey, (VerifiedPersonalProgress, CommittedClearReadback)>,
}

impl State {
    fn label(&mut self) -> NonZeroU64 {
        self.sequence += 1;
        nz(self.sequence)
    }
}

pub(super) struct Registry(Mutex<State>);

impl Registry {
    pub(super) fn new(first: &FrozenRun) -> Self {
        let owner = first.release_match(CharacterId(CHARACTER)).unwrap();
        Self(Mutex::new(State { owner: Some(owner), ..State::default() }))
    }

    fn owner(&self) -> Option<ReleaseMatch> { self.0.lock().unwrap().owner }

    pub(super) fn release_pair(&self, key: OriginalRunKey) -> (LimitedClosure, PriorRelease) {
        let state = self.0.lock().unwrap();
        (state.closed[&key], state.released[&key])
    }

    pub(super) fn committed(&self, key: OriginalRunKey) -> Option<CommittedClearReadback> {
        self.0.lock().unwrap().history.get(&key).map(|(_, clear)| *clear)
    }

    // Game sees only a controller-delivered, independently checked limited
    // projection. No retained terminal or Game receipt is imported with it.
    pub(super) async fn reopen(&self, initial: &FrozenRun, proof: LimitedClosure,
        tables: &GameTables, opening: OpeningRequest, runtime: RuntimeInputs) -> IsolatedOpening
    {
        let authority = NextAdmission { registry: self, previous: initial, runtime };
        let rules = tables.phase_one_pve();
        let denied = request_isolated(rules, opening.clone(), Some(&authority), || true).await;
        assert!(matches!(denied, AdmissionDecision::Denied(AdmissionDenial::Authority(AuthorityDenial::Occupied))));
        assert_eq!(self.release_or_read(proof).await, Err(ReconcileError::MissingClosure));
        assert_eq!(self.owner(), initial.release_match(CharacterId(CHARACTER)));
        assert!(self.0.lock().unwrap().closed.insert(initial.binding().key, proof).is_none());
        let prior = self.release_or_read(proof).await.unwrap();
        let result = request_isolated(rules, opening, Some(&authority), || true).await;
        let AdmissionDecision::Isolated(next) = result else { panic!("repeat admission denied: {result:?}") };
        assert_eq!(next.frozen.opening().unwrap().history, AdmissionHistory::AfterRelease(prior));
        assert_eq!(self.release_or_read(proof).await, Ok(prior));
        assert_eq!(self.owner(), next.frozen.release_match(CharacterId(CHARACTER)));
        assert!(self.0.lock().unwrap().history.is_empty());
        next
    }

    fn commit(&self, progress: &VerifiedPersonalProgress) -> CommittedClearReadback {
        let (binding, seat, _) = progress.parts();
        assert_eq!(seat.character, CharacterId(CHARACTER));
        let mut state = self.0.lock().unwrap();
        if let Some((previous, clear)) = state.history.get(&binding.key) {
            assert_eq!(previous, progress, "conflicting progress for original run");
            return *clear;
        }
        let clear = CommittedClearReadback {
            character: seat.character, target: binding.target, release: binding.release,
            original: binding.key, commit_record: state.label(),
        };
        state.history.insert(binding.key, (progress.clone(), clear));
        clear
    }
}

impl TestEvidenceAdapter for Registry {}

#[async_trait::async_trait]
impl ReleasePort for Registry {
    async fn release_or_read(&self, proof: LimitedClosure) -> Result<PriorRelease, ReconcileError> {
        let mut state = self.0.lock().unwrap();
        let key = proof.admission.binding.key;
        if state.closed.get(&key) != Some(&proof) {
            return Err(ReconcileError::MissingClosure);
        }
        match proof.release_action(state.released.get(&key).copied(), state.owner)? {
            ReleaseAction::ReadOnly(prior) => Ok(prior),
            ReleaseAction::CompareAndRemove(expected) => {
                let prior = PriorRelease {
                    run: key, character: expected.seat.identity.character,
                    release: expected.binding.release, occupancy_generation: expected.seat.occupancy_generation,
                    close_record: proof.close_record, release_record: state.label(),
                };
                assert_eq!(state.owner.take(), Some(expected));
                assert!(state.released.insert(key, prior).is_none());
                Ok(prior)
            }
        }
    }
}

struct NextAdmission<'a> {
    registry: &'a Registry,
    previous: &'a FrozenRun,
    runtime: RuntimeInputs,
}

#[async_trait::async_trait]
impl IsolatedAdmissionAuthority for NextAdmission<'_> {
    async fn authorize_and_read_back(&self, opening: &OpeningRequest)
        -> Result<AdmissionReadback, AuthorityDenial>
    {
        let mut state = self.registry.0.lock().unwrap();
        if state.owner.is_some() { return Err(AuthorityDenial::Occupied); }
        let previous = self.previous.binding();
        let [player] = opening.create.players.as_slice() else { return Err(AuthorityDenial::Conflict) };
        if opening.seat != self.previous.seats()[0].identity || opening.observed_inputs != self.runtime
            || opening.key() == previous.key || opening.source != previous.battle_source
            || player.encode_to_vec() != self.previous.opening().unwrap().player_spec_bytes()
        {
            return Err(AuthorityDenial::Conflict);
        }
        let prior = *state.released.get(&previous.key).ok_or(AuthorityDenial::NotProven)?;
        let clear = opening.required_clear.map(|required| {
            state.history.values().map(|(_, read)| *read).find(|read| {
                read.character == opening.seat.character && read.target == required
                    && read.release == self.runtime.release
            }).ok_or(AuthorityDenial::MissingClear)
        }).transpose()?;
        let binding = RunBinding {
            key: opening.key(), battle_source: opening.source, target: opening.target,
            release: self.runtime.release, run_generation: state.label(),
        };
        let seat = AdmissionSeat { identity: opening.seat, occupancy_generation: state.label() };
        state.owner = Some(ReleaseMatch { binding, seat });
        Ok(AdmissionReadback {
            opening: opening.clone(), confirmed_inputs: self.runtime,
            admission_record: state.label(), run_generation: binding.run_generation,
            occupancy: Some(OccupancyReadback {
                original: binding.key, character: seat.identity.character, generation: seat.occupancy_generation,
            }),
            history: Some(AdmissionHistory::AfterRelease(prior)), clear,
        })
    }
}

// Immutable snapshot of the checked file. No read fabricates missing originals.
struct FileOriginals<'a> {
    registry: &'a Registry,
    admission: AdmissionRef,
    terminal: Retained<BattleDecision>,
    data: wire::DecodedOriginals,
}

impl<'a> FileOriginals<'a> {
    fn retain(registry: &'a Registry, data: wire::DecodedOriginals) -> Self {
        let fact = data.decision().expect("missing Battle terminal").clone();
        let initial = fact.run.opening().unwrap();
        let admission = AdmissionRef {
            binding: fact.run.binding(), admission_record: initial.admission_record,
            inputs_digest: initial.inputs_digest,
        };
        let record = registry.0.lock().unwrap().label();
        Self { registry, admission, terminal: Retained { admission, record, fact }, data }
    }

    fn check(&self, key: OriginalRunKey) -> Result<(), ReconcileError> {
        if self.admission.binding.key != key { return Err(ReconcileError::Conflict); }
        Ok(())
    }
}

impl TestEvidenceAdapter for FileOriginals<'_> {}

#[async_trait::async_trait]
impl OriginalPort for FileOriginals<'_> {
    async fn admission(&self, key: OriginalRunKey) -> Result<FrozenRun, ReconcileError> {
        self.check(key)?;
        Ok(self.terminal.fact.run.clone())
    }

    async fn terminal(&self, key: OriginalRunKey) -> Result<Retained<BattleDecision>, ReconcileError> {
        self.check(key)?;
        Ok(self.terminal.clone())
    }

    async fn seal(&self, key: OriginalRunKey, character: CharacterId)
        -> Result<Retained<AuditedSeal>, ReconcileError>
    {
        self.check(key)?;
        let fact = self.data.audited_seal().map_err(|_| ReconcileError::MissingZeroProof)?;
        if character != fact.seal.seat.identity.character { return Err(ReconcileError::WrongOccupancy); }
        Ok(Retained { admission: self.admission, record: fact.seal.authority_record, fact })
    }

    async fn wrap_up(&self, key: OriginalRunKey) -> Result<Retained<BattleWrapUp>, ReconcileError> {
        self.check(key)?;
        let group = self.data.wrap_up().ok_or(ReconcileError::MissingWrapUp)?;
        let seal = self.data.seal().ok_or(EvidenceError::MissingSeal)?;
        Ok(Retained {
            admission: self.admission, record: group.authority_record, fact: BattleWrapUp { seal, group },
        })
    }

    async fn close_or_read(&self, payload: &ClosePayload, terminal_record: NonZeroU64)
        -> Result<LimitedClosure, ReconcileError>
    {
        if terminal_record != self.terminal.record || self.data.close_payload().as_ref() != Ok(payload) {
            return Err(ReconcileError::Conflict);
        }
        let mut state = self.registry.0.lock().unwrap();
        let binding = self.admission.binding;
        let seat = self.terminal.fact.run.seats()[0];
        if let Some(previous) = state.closed.get(&binding.key) {
            if previous.admission != self.admission || previous.seat != seat {
                return Err(ReconcileError::Conflict);
            }
            return Ok(*previous);
        }
        if state.owner != Some(ReleaseMatch { binding, seat }) {
            return Err(ReconcileError::WrongOccupancy);
        }
        let proof = LimitedClosure { admission: self.admission, seat, close_record: state.label() };
        state.closed.insert(binding.key, proof);
        Ok(proof)
    }
}

// A separate receipt snapshot, deliberately not a forwarding OriginalPort.
// Only the terminal and personal seal cross this test handoff boundary.
struct Inbox {
    terminal: Received<BattleDecision>,
    seal: Received<BattleSeal>,
}

impl Inbox {
    fn deliver(source: &FileOriginals<'_>) -> Self {
        let seal = source.data.seal().unwrap();
        let mut state = source.registry.0.lock().unwrap();
        Self {
            terminal: Received { original: source.terminal.clone(), receipt_record: state.label() },
            seal: Received {
                original: Retained { admission: source.admission, record: seal.authority_record, fact: seal },
                receipt_record: state.label(),
            },
        }
    }
}

impl TestEvidenceAdapter for Inbox {}

#[async_trait::async_trait]
impl HandoffPort for Inbox {
    async fn received_terminal(&self, key: OriginalRunKey) -> Result<Received<BattleDecision>, ReconcileError> {
        let entry = &self.terminal;
        if entry.original.admission.binding.key != key { return Err(ReconcileError::MissingHandoff); }
        Ok(Received { original: entry.original.clone(), receipt_record: entry.receipt_record })
    }

    async fn received_seal(&self, key: OriginalRunKey, character: CharacterId)
        -> Result<Received<BattleSeal>, ReconcileError>
    {
        let entry = &self.seal;
        if entry.original.admission.binding.key != key || entry.original.fact.seat.identity.character != character {
            return Err(ReconcileError::MissingHandoff);
        }
        Ok(Received { original: entry.original.clone(), receipt_record: entry.receipt_record })
    }
}

struct Replayed<'a> {
    source: FileOriginals<'a>,
    run: IsolatedRun,
    inbox: Inbox,
    progress: VerifiedPersonalProgress,
}

impl Replayed<'_> {
    async fn commit_and_receive_seal(&mut self) -> ReplayResult {
        // The personal clear is based on the terminal receipt alone. The seal
        // receipt gates a separate pending item, not the history transaction.
        let history = self.source.registry.commit(&self.progress);
        self.run.receive_seal(&self.inbox).await.unwrap();
        let pending = self.run.pending_settlement().unwrap().unwrap();
        assert_eq!(pending.progress(), &self.progress);
        let (binding, seat, _) = self.progress.parts();
        assert_eq!(pending.seal().original().binding, binding);
        assert_eq!(pending.seal().original().fact.seat, seat);
        ReplayResult { history, pending }
    }

    async fn replay_late(&mut self, next: &FrozenRun, first: &ReplayResult) {
        let registry = self.source.registry;
        let owner = next.release_match(CharacterId(CHARACTER)).unwrap();
        assert_eq!(registry.owner(), Some(owner));
        let prior = self.run.prior_release().unwrap();
        assert_ne!(prior.occupancy_generation, owner.seat.occupancy_generation);
        assert_eq!(self.run.read_terminal(&self.source).await, Ok(Observation::SameOriginal));
        assert_eq!(self.run.read_seal(&self.source).await, Ok(Observation::SameOriginal));
        assert_eq!(self.run.read_wrap_up(&self.source).await, Ok(Observation::SameOriginal));
        assert_eq!(self.run.close(&self.source).await, Ok(Observation::SameOriginal));
        assert_eq!(self.run.release(registry).await, Ok(Observation::SameOriginal));
        assert_eq!(self.run.prior_release(), Some(prior));
        assert_eq!(self.run.receive_terminal(&self.inbox).await, Ok(Observation::SameOriginal));
        assert_eq!(self.run.receive_seal(&self.inbox).await, Ok(Observation::SameOriginal));
        let pending = self.run.pending_settlement().unwrap().unwrap();
        assert_eq!(pending, first.pending);
        assert_eq!(registry.commit(&self.run.personal_progress().unwrap().unwrap()), first.history);
        assert_eq!(registry.owner(), Some(owner));
        assert_eq!(registry.0.lock().unwrap().history.len(), 1);
    }
}

async fn read_evidence<'a>(registry: &'a Registry, data: wire::DecodedOriginals, opening: &IsolatedOpening)
    -> (FileOriginals<'a>, IsolatedRun)
{
    let source = FileOriginals::retain(registry, data);
    let mut run = IsolatedRun::resume(&opening.frozen, &opening.create, &source).await.unwrap();
    run.read_terminal(&source).await.unwrap();
    run.read_seal(&source).await.unwrap();
    run.read_wrap_up(&source).await.unwrap();
    (source, run)
}

pub(super) async fn close_only(dir: &Path, opening: &IsolatedOpening) -> LimitedClosure {
    let registry = Registry::new(&opening.frozen);
    let (source, mut run) = read_evidence(&registry, read_originals(dir, opening), opening).await;
    run.close(&source).await.unwrap();
    assert_eq!(run.personal_progress(), Err(ReconcileError::MissingHandoff));
    assert!(run.prior_release().is_none());
    let state = registry.0.lock().unwrap();
    assert!(state.history.is_empty() && state.released.is_empty());
    state.closed[&opening.frozen.binding().key]
}

pub(super) async fn deliver_current(registry: &Registry, dir: &Path, opening: &IsolatedOpening)
    -> Received<BattleDecision>
{
    commit_delivery(replay(registry, dir, opening).await).await
}

pub(super) async fn deliver_released(registry: &Registry, dir: &Path, opening: &IsolatedOpening)
    -> Received<BattleDecision>
{
    // Late handoff cannot become a new close or release operation.
    let (proof, prior) = registry.release_pair(opening.frozen.binding().key);
    let (source, run) = read_evidence(registry, read_originals(dir, opening), opening).await;
    assert_eq!(proof.admission, source.admission);
    assert_eq!(proof.release_action(Some(prior), None), Ok(ReleaseAction::ReadOnly(prior)));
    source.data.close_payload().unwrap();
    commit_delivery(receive(source, run).await).await
}

async fn commit_delivery(mut replayed: Replayed<'_>) -> Received<BattleDecision> {
    let registry = replayed.source.registry;
    let key = replayed.source.admission.binding.key;
    let result = replayed.commit_and_receive_seal().await;
    assert_eq!(registry.committed(key), Some(result.history));
    assert_eq!(replayed.run.receive_terminal(&replayed.inbox).await, Ok(Observation::SameOriginal));
    assert_eq!(registry.commit(&replayed.run.personal_progress().unwrap().unwrap()), result.history);
    replayed.inbox.terminal
}

async fn replay<'a>(registry: &'a Registry, dir: &Path, opening: &IsolatedOpening) -> Replayed<'a> {
    let data = read_originals(dir, opening);
    let owner = opening.frozen.release_match(CharacterId(CHARACTER)).unwrap();
    assert_eq!(registry.owner(), Some(owner));

    // A withheld audit must fail even with a real seal and wrap-up in hand.
    // Keep the negative branch out of the positive replay's record sequence.
    let isolated = Registry::new(&opening.frozen);
    let missing = FileOriginals::retain(&isolated, data.without_zero());
    let mut blocked = IsolatedRun::resume(&opening.frozen, &opening.create, &missing).await.unwrap();
    blocked.read_terminal(&missing).await.unwrap();
    assert_eq!(blocked.read_seal(&missing).await, Err(ReconcileError::MissingZeroProof));
    assert_eq!(blocked.close(&missing).await, Err(ReconcileError::Evidence(EvidenceError::MissingSeal)));
    assert_eq!(blocked.release(&isolated).await, Err(ReconcileError::MissingClosure));
    assert_eq!(isolated.owner(), Some(owner));

    let (source, mut run) = read_evidence(registry, data, opening).await;
    run.close(&source).await.unwrap();
    assert_eq!(registry.owner(), Some(owner));
    run.release(registry).await.unwrap();
    assert_eq!(registry.owner(), None);
    receive(source, run).await
}

async fn receive<'a>(source: FileOriginals<'a>, mut run: IsolatedRun) -> Replayed<'a> {
    let owner = source.terminal.fact.run.release_match(CharacterId(CHARACTER)).unwrap();
    assert_eq!(run.personal_progress(), Err(ReconcileError::MissingHandoff));

    let inbox = Inbox::deliver(&source);
    run.receive_terminal(&inbox).await.unwrap();
    let progress = run.personal_progress().unwrap().expect("original seat not eligible");
    let (binding, seat, frame) = progress.parts();
    assert_eq!((binding, seat), (owner.binding, owner.seat.identity));
    assert_eq!(frame, source.terminal.fact.terminal.decision_frame);
    assert_eq!(run.pending_settlement(), Err(ReconcileError::Evidence(EvidenceError::MissingSeal)));
    Replayed { source, run, inbox, progress }
}

pub(super) async fn advance(root: &Path) -> NextStage {
    let runtime = runtime_inputs(root);
    let initial = expected_101(runtime);
    let registry = Registry::new(&initial.frozen);
    let mut replayed = replay(&registry, root, &initial).await;
    let tables = tables();
    let next = request_102(&tables, runtime);
    let authority = NextAdmission { registry: &registry, previous: &initial.frozen, runtime };
    let rules = tables.phase_one_pve();
    // Release, terminal receipt and eligibility are still not a history row.
    let denied = request_isolated(rules, next.clone(), Some(&authority), || true).await;
    assert!(matches!(denied, AdmissionDecision::Denied(AdmissionDenial::Authority(AuthorityDenial::MissingClear))));
    assert_eq!(registry.owner(), None);
    let first = replayed.commit_and_receive_seal().await;
    let result = request_isolated(rules, next, Some(&authority), || true).await;
    let AdmissionDecision::Isolated(opening) = result else { panic!("102 admission failed: {result:?}") };
    assert_eq!(opening.frozen.opening().unwrap().history,
        AdmissionHistory::AfterRelease(replayed.run.prior_release().unwrap()));
    replayed.replay_late(&opening.frozen, &first).await;
    NextStage { runtime, opening, first, registry }
}

/// Shared input for subsequent isolated consumers. Reconstruct both histories
/// from scratch; no receipt file, cached pass flag, or pre-seeded player state.
pub(super) async fn replay_pair(root: &Path) -> [ReplayResult; 2] {
    let NextStage { runtime, opening, first, registry } = advance(root).await;
    let next = root.join("next");
    assert_eq!(runtime_inputs(&next), runtime);
    let mut replayed = replay(&registry, &next, &opening).await;
    let second = replayed.commit_and_receive_seal().await;
    assert_eq!(registry.owner(), None);
    let state = registry.0.lock().unwrap();
    assert_eq!((state.closed.len(), state.released.len(), state.history.len()), (2, 2, 2));
    for (result, target) in [(&first, normal(101)), (&second, normal(102))] {
        let clear = result.history;
        assert_eq!((clear.character, clear.target, clear.release), (CharacterId(CHARACTER), target, runtime.release));
        let (progress, committed) = &state.history[&clear.original];
        assert_eq!(*committed, clear);
        assert_eq!(progress, result.pending.progress());
        assert_eq!(result.pending.seal().original().binding.key, clear.original);
    }
    assert_ne!(first.history.original, second.history.original);
    assert_ne!(first.history.commit_record, second.history.commit_record);
    assert_ne!(first.pending.progress().receipt_record(), second.pending.progress().receipt_record());
    assert_ne!(first.pending.seal_receipt(), second.pending.seal_receipt());
    [first, second]
}
