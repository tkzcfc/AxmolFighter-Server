use super::*;
use std::path::Path;

use backend_framework::server_source::ServerSource;
use protocol::battle_internal::{BattleCreateReq, BattleMode};
use protocol::types::BattlePlayerSpec;

use crate::domain::phase_one_evidence::*;
use crate::player::account_pg_tests::Fixture;
use crate::player::reward::{GrantError, plan_grant};
use crate::player::mainline::{AcceptanceId, RuleVersion, TaskId};
use crate::tables::{CopyId, CopyTarget, GameTables, RoomId};

fn id(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}

fn nz(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).unwrap()
}

fn release() -> ReleaseVersion {
    ReleaseVersion { version: id(4), fingerprint: [9; 32] }
}

fn key() -> OriginalRunKey {
    OriginalRunKey { battle_id: 7, party_dungeon_id: 13 }
}

fn fixed(character: CharacterId, line: u32) -> ExperienceOrder {
    ExperienceOrder::dungeon_fixed(character, key(), release().version, nz(8), nz(line), nz(11)).unwrap()
}

#[test]
fn stage_line_cannot_use_task_order_other_character_run_or_release() {
    let owner = CharacterId(17);
    let order = fixed(owner, 2);
    assert_eq!(configured_line(order, owner, key(), release()).unwrap(), (nz(8), nz(2)));
    let task = ExperienceOrder::mainline(owner, TaskId(nz(7)), AcceptanceId(id(13)),
        RuleVersion(nz(4)), nz(11)).unwrap();
    assert!(configured_line(task, owner, key(), release()).is_err());
    assert!(configured_line(order, CharacterId(18), key(), release()).is_err());
    assert!(configured_line(order, owner, OriginalRunKey { battle_id: 8, ..key() }, release()).is_err());
    assert!(configured_line(order, owner, key(), ReleaseVersion { version: id(5), ..release() }).is_err());
}

#[test]
fn persisted_line_replays_the_original_transition_without_recalculating() {
    let owner = CharacterId(17);
    let mut posted = PostedLine {
        reward_id: 8, line_id: 2, order_version: 4, amount: 11,
        level_before: 1, exp_before: 0, level_after: 2, exp_after: 4,
    };
    let original = posted.original(owner, key()).unwrap();
    let plan = fixed(owner, 2).plan(original, owner, 99, 71, None).unwrap();
    assert_eq!(plan, GrantPlan::Replay(ExperienceGrant {
        amount: nz(11), before: progression(1, 0).unwrap(), after: progression(2, 4).unwrap(),
    }));
    assert!(fixed(owner, 3).plan(original, owner, 1, 0, None).is_err());
    posted.order_version = -1;
    assert!(posted.original(owner, key()).is_err());
}

// The domain verifier is the only entry to its private progress and pending
// types. Feed explicit synthetic originals through both of its separate ports.
struct Originals {
    create: BattleCreateReq,
    terminal: Retained<BattleDecision>,
    seal: Retained<AuditedSeal>,
    terminal_receipt: NonZeroU64,
    seal_receipt: NonZeroU64,
}

impl Originals {
    fn new(rules: &PhaseOnePve, player_id: i64, character: CharacterId) -> Self {
        Self::with_counters(rules, player_id, character, id(6), u64::MAX - 1)
    }

    fn with_counters(
        rules: &PhaseOnePve,
        player_id: i64,
        character: CharacterId,
        run_generation: NonZeroU64,
        frame: u64,
    ) -> Self {
        let binding = RunBinding {
            key: key(), battle_source: ServerSource::new(SERVICE_ID_BATTLE, 3),
            target: CopyTarget { copy: CopyId(101), difficulty: Difficulty::Normal },
            release: release(), run_generation,
        };
        let identity = SeatIdentity { player_id, character, slot: 0 };
        let seat = AdmissionSeat { identity, occupancy_generation: id(11) };
        let player = BattlePlayerSpec {
            session_id: 41, player_id, character_id: character.0, slot: 0, camp: 2,
            name: "Isolated".into(), class_id: 1, profession_id: 1, level: 1,
            current_weapon_id: Some(0), appearance: Some(Default::default()), ..Default::default()
        };
        let opening = FrozenOpening::new(RoomId(2010101), id(33), [3; 32], id(8),
            AdmissionHistory::FirstAdmission { record: id(16) }, &player);
        let create = BattleCreateReq {
            battle_id: key().battle_id, party_dungeon_id: key().party_dungeon_id,
            copy_id: binding.target.copy.0, room_id: opening.room.0, random_seed: opening.seed.get(),
            players: vec![player], mode: BattleMode::PartyDungeon as i32, ..Default::default()
        };
        let admission = AdmissionRef {
            binding, admission_record: opening.admission_record, inputs_digest: opening.inputs_digest,
        };
        let run = FrozenRun::freeze_opening(binding, seat, opening, rules).unwrap();
        let decision = BattleDecision { run, terminal: Terminal {
            decision_frame: frame, outcome: Outcome::Victory(VictoryEvidence {
                lock_frame: frame, seats: vec![VictorySeat { identity, present_at_lock: true }],
            }),
        }};
        let seal = BattleSeal { binding, seat, frame, final_entry: 0, authority_record: id(28) };
        let zero = ZeroReadback {
            decision: decision.clone(), frame, rooms: [create.room_id].into(), goods: [43].into(),
            generation_audit_record: id(25), pickup_audit_record: id(26), authority_record: id(28),
            economic_generated: Some(0), economic_in_flight: Some(0), final_entry: Some(0),
            verified_local_goods: [43].into(),
        };
        Self {
            create,
            terminal: Retained { admission, record: id(19), fact: decision },
            seal: Retained { admission, record: id(28), fact: AuditedSeal { seal, zero } },
            terminal_receipt: id(53),
            seal_receipt: id(54),
        }
    }

    async fn received(&self) -> IsolatedRun {
        let mut run = IsolatedRun::resume(&self.terminal.fact.run, &self.create, self).await.unwrap();
        run.read_terminal(self).await.unwrap();
        assert!(run.personal_progress().is_err());
        run.receive_terminal(self).await.unwrap();
        assert!(run.pending_settlement().is_err());
        run
    }
}

impl TestEvidenceAdapter for Originals {}

#[async_trait::async_trait]
impl OriginalPort for Originals {
    async fn admission(&self, run: OriginalRunKey) -> Result<FrozenRun, ReconcileError> {
        assert_eq!(run, key());
        Ok(self.terminal.fact.run.clone())
    }
    async fn terminal(&self, run: OriginalRunKey) -> Result<Retained<BattleDecision>, ReconcileError> {
        assert_eq!(run, key());
        Ok(self.terminal.clone())
    }
    async fn seal(&self, run: OriginalRunKey, character: CharacterId) -> Result<Retained<AuditedSeal>, ReconcileError> {
        assert_eq!((run, character), (key(), self.seal.fact.seal.seat.identity.character));
        Ok(self.seal.clone())
    }
    async fn wrap_up(&self, _: OriginalRunKey) -> Result<Retained<BattleWrapUp>, ReconcileError> {
        panic!("progress must not request closure")
    }
    async fn close_or_read(&self, _: &ClosePayload, _: NonZeroU64) -> Result<LimitedClosure, ReconcileError> {
        panic!("progress must not release occupancy")
    }
}

#[async_trait::async_trait]
impl HandoffPort for Originals {
    async fn received_terminal(&self, run: OriginalRunKey) -> Result<Received<BattleDecision>, ReconcileError> {
        Ok(Received { original: self.terminal(run).await?, receipt_record: self.terminal_receipt })
    }
    async fn received_seal(&self, run: OriginalRunKey, character: CharacterId) -> Result<Received<BattleSeal>, ReconcileError> {
        let original = self.seal(run, character).await?;
        Ok(Received { original: Retained {
            admission: original.admission, record: original.record, fact: original.fact.seal,
        }, receipt_record: self.seal_receipt })
    }
}

fn tables() -> GameTables {
    GameTables::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table")).unwrap()
}

#[tokio::test]
async fn absent_last_entry_is_not_zero_or_a_settlement() {
    let tables = tables();
    let mut originals = Originals::new(tables.phase_one_pve(), 5, CharacterId(17));
    originals.seal.fact.zero.final_entry = None;
    let mut run = originals.received().await;
    assert!(run.personal_progress().unwrap().is_some());
    assert!(run.read_seal(&originals).await.is_err());
    assert!(run.pending_settlement().is_err());
}

// Private, fixture-bound synthetic publication. No production implementation.
const CURVE: &str = "return {releaseVersion=4, thresholds={
    {level=100, requiredExp=7}, {level=101, requiredExp=9}}}";
const FIXED: &str = "return {releaseVersion=4, copyId=101, difficulty='Normal', rewardId=8,
    lines={{lineId=2, kind='CharacterExp', characterExp=11}}}";

struct Sample<'a> {
    schema: String,
    pve: &'a PhaseOnePve,
    version: ReleaseVersion,
    digest: [u8; 32],
    archived: Option<&'a dyn Publication>,
    published: bool,
    clear: Option<VerifiedPersonalProgress>,
    seal: Option<PendingSettlement>,
    inputs: Option<RewardInputs>,
    posted: Option<PublishedExperience>,
}

impl<'a> Sample<'a> {
    fn isolated(pve: &'a PhaseOnePve) -> Self {
        Self {
            schema: String::new(), pve, version: release(), digest: [3; 32], archived: None,
            published: true, clear: None, seal: None, inputs: None, posted: None,
        }
    }
}

impl authority::Sealed for Sample<'_> {}

#[async_trait::async_trait]
impl Publication for Sample<'_> {
    fn release(&self) -> ReleaseVersion { self.version }
    fn rules(&self) -> &PhaseOnePve { self.pve }
    fn inputs_digest(&self) -> [u8; 32] { self.digest }
    fn reward_inputs(&self) -> Option<&RewardInputs> { self.inputs.as_ref() }
    fn original_publication(&self, run: OriginalRunKey) -> Result<&dyn Publication> {
        ensure!(self.published && run == key(), "unresolved sample admission");
        match self.archived {
            Some(original) => Ok(original),
            None => Ok(self),
        }
    }
    async fn lookup_clear(
        &self, _: &mut PgConnection, run: OriginalRunKey,
    ) -> Result<Option<VerifiedPersonalProgress>> {
        ensure!(self.published && run == key(), "unverified clear lookup");
        Ok(self.clear.clone())
    }
    async fn lookup_seal(
        &self, _: &mut PgConnection, run: OriginalRunKey, character: CharacterId,
    ) -> Result<Option<PendingSettlement>> {
        ensure!(self.published && run == key()
            && self.clear.as_ref().is_some_and(|p| p.parts().1.character == character),
            "unverified seal lookup");
        Ok(self.seal.clone())
    }
    async fn published_experience(
        &self, _: &mut PgConnection, pending: &PendingSettlement,
    ) -> Result<Option<PublishedExperience>> {
        ensure!(self.published && self.seal.as_ref() == Some(pending), "unverified XP lookup");
        Ok(self.posted.clone())
    }
    async fn authorize(&self, db: &mut PgConnection, action: Dependency<'_>) -> Result<()> {
        match action {
            Dependency::Clear(_) => ensure!(self.clear.is_none(), "sample clear already published"),
            Dependency::Seal(pending) => ensure!(self.seal.is_none()
                && self.clear.as_ref() == Some(pending.progress()), "sample seal write denied"),
            Dependency::StageExperience { pending, .. } => ensure!(self.inputs.is_some()
                && self.seal.as_ref() == Some(pending) && self.posted.is_none(), "sample writes disabled"),
            Dependency::History { .. } => {}
        }
        let schema: String = sqlx::query_scalar("SELECT current_schema()::text").fetch_one(db).await?;
        ensure!(schema == self.schema && self.published, "sample not authorized");
        Ok(())
    }
}

#[tokio::test]
async fn unsigned_originals_survive_projection_history_and_read_only_reconciliation() -> Result<()> {
    let tables = tables();
    let rules = tables.phase_one_pve();
    let owner = CharacterId(17);
    let publication = Sample::isolated(rules);
    let max = i64::MAX as u64;
    // Rotate the values so that swapping any of the three identities is visible.
    for (terminal, seal, generation) in [
        (max, max + 1, u64::MAX),
        (max + 1, u64::MAX, max),
        (u64::MAX, max, max + 1),
    ] {
        let mut source = Originals::with_counters(rules, 5, owner, id(generation), terminal);
        source.terminal.record = id(terminal);
        source.seal.record = id(seal);
        source.seal.fact.seal.authority_record = id(seal);
        source.seal.fact.zero.authority_record = id(seal);
        let mut cursor = source.received().await;
        cursor.read_seal(&source).await.unwrap();
        cursor.receive_seal(&source).await.unwrap();
        let pending = cursor.pending_settlement().unwrap().unwrap();
        let progress = pending.progress();
        let clear = ClearRow::checked(progress, &publication)?;
        let closed = SealRow::checked(&pending)?;
        assert_eq!(clear.terminal_record, terminal.to_be_bytes());
        assert_eq!(clear.run_generation, generation.to_be_bytes());
        assert_eq!(closed.seal_record, seal.to_be_bytes());
        assert_eq!(clear.lock_frame, terminal.to_be_bytes());
        assert_eq!(closed.seal_frame, terminal.to_be_bytes());
        assert_eq!((clear.receipt_record, closed.seal_receipt), (53, 54));

        let mut local = ClearRow::original(progress)?;
        let mut local_seal = SealRow::checked(&pending)?;
        assert_eq!(local.history_entry(5, owner, progress, &publication)?.target, progress.parts().0.target);
        assert!(reconcile_projection(&clear, Some(&local), progress, Some(progress))?);
        assert!(reconcile_projection(&closed, Some(&local_seal), &pending, Some(&pending))?);
        assert!(reconcile_projection(&clear, None, progress, Some(progress)).is_err());
        assert!(reconcile_projection(&closed, None, &pending, Some(&pending)).is_err());
        let invalid_values = |value: u64| [
            vec![], vec![0; 8], vec![1; 7], vec![1; 9], (value ^ 1).to_be_bytes().to_vec(),
        ];
        for invalid in invalid_values(terminal) {
            local.terminal_record = invalid;
            assert!(local.history_entry(5, owner, progress, &publication).is_err());
            assert!(reconcile_projection(&clear, Some(&local), progress, Some(progress)).is_err());
        }
        local.terminal_record = clear.terminal_record.clone();
        for invalid in invalid_values(generation) {
            local.run_generation = invalid;
            assert!(local.history_entry(5, owner, progress, &publication).is_err());
            assert!(reconcile_projection(&clear, Some(&local), progress, Some(progress)).is_err());
        }
        for invalid in invalid_values(seal) {
            local_seal.seal_record = invalid;
            assert!(reconcile_projection(&closed, Some(&local_seal), &pending, Some(&pending)).is_err());
        }
    }
    Ok(())
}

#[tokio::test]
async fn game_receipt_ids_still_require_positive_bigint_range() -> Result<()> {
    let tables = tables();
    let max = i64::MAX as u64;
    assert!(decode_id(0).is_err());
    assert!(decode_id(-1).is_err());
    for value in [max, max + 1, u64::MAX] {
        let mut source = Originals::new(tables.phase_one_pve(), 5, CharacterId(17));
        source.terminal_receipt = id(value);
        source.seal_receipt = id(value);
        let mut cursor = source.received().await;
        cursor.read_seal(&source).await.unwrap();
        cursor.receive_seal(&source).await.unwrap();
        let pending = cursor.pending_settlement().unwrap().unwrap();
        let clear = ClearRow::original(pending.progress());
        let seal = SealRow::checked(&pending);
        if value == max {
            assert_eq!(clear?.receipt_record, i64::MAX);
            assert_eq!(seal?.seal_receipt, i64::MAX);
        } else {
            assert!(clear.is_err() && seal.is_err());
        }
    }
    Ok(())
}

#[tokio::test]
async fn history_resolves_the_original_manifest_after_a_release_change() -> Result<()> {
    let tables = tables();
    let rules = tables.phase_one_pve();
    let character = CharacterId(17);
    let originals = Originals::new(rules, 5, character);
    let progress = originals.received().await.personal_progress().unwrap().unwrap();
    let row = ClearRow::original(&progress)?;
    let archived = Sample { clear: Some(progress.clone()), ..Sample::isolated(rules) };
    let mut current = Sample {
        version: ReleaseVersion { version: id(5), fingerprint: [8; 32] },
        digest: [7; 32], archived: Some(&archived), ..Sample::isolated(rules)
    };
    let original = current.original_publication(progress.parts().0.key)?;
    assert_eq!(row.history_entry(5, character, &progress, original)?,
        PersonalClear { character, target: progress.parts().0.target });
    assert!(row.history_entry(6, character, &progress, original).is_err());
    assert!(row.history_entry(5, CharacterId(18), &progress, original).is_err());
    let mut wrong = ClearRow::original(&progress)?;
    wrong.inputs_digest[0] ^= 1;
    assert!(wrong.history_entry(5, character, &progress, original).is_err());
    assert!(ClearRow::checked(&progress, &current).is_err());
    current.version = release();
    assert!(ClearRow::checked(&progress, &current).is_err(), "digest mismatch accepted");
    current.digest = archived.digest;
    current.version.fingerprint = [8; 32];
    assert!(ClearRow::checked(&progress, &current).is_err(), "fingerprint mismatch accepted");
    assert!(current.original_publication(OriginalRunKey { battle_id: 8, ..key() }).is_err());
    current.published = false;
    assert!(current.original_publication(key()).is_err(), "unknown treated as absence");
    Ok(())
}

#[tokio::test]
async fn projection_readback_requires_both_sources_and_the_complete_original() -> Result<()> {
    let tables = tables();
    let mut originals = Originals::new(tables.phase_one_pve(), 5, CharacterId(17));
    let mut run = originals.received().await;
    run.read_seal(&originals).await.unwrap();
    run.receive_seal(&originals).await.unwrap();
    let pending = run.pending_settlement().unwrap().unwrap();
    let progress = pending.progress();
    let row = ClearRow::original(progress)?;
    let seal = SealRow::checked(&pending)?;

    assert!(!reconcile_projection(&row, None, progress, None)?);
    assert!(reconcile_projection(&row, Some(&row), progress, Some(progress))?);
    assert!(reconcile_projection(&row, None, progress, Some(progress)).is_err());
    assert!(reconcile_projection(&row, Some(&row), progress, None).is_err());
    let mut wrong = ClearRow::original(progress)?;
    wrong.receipt_record += 1;
    assert!(reconcile_projection(&row, Some(&wrong), progress, Some(progress)).is_err());

    assert!(!reconcile_projection(&seal, None, &pending, None)?);
    assert!(reconcile_projection(&seal, Some(&seal), &pending, Some(&pending))?);
    assert!(reconcile_projection(&seal, None, &pending, Some(&pending)).is_err());
    assert!(reconcile_projection(&seal, Some(&seal), &pending, None).is_err());
    let mut wrong = SealRow::checked(&pending)?;
    wrong.seal_receipt += 1;
    assert!(reconcile_projection(&seal, Some(&wrong), &pending, Some(&pending)).is_err());

    // Even identical seal columns cannot substitute for a different terminal.
    originals.terminal.record = id(20);
    let mut changed = originals.received().await;
    changed.read_seal(&originals).await.unwrap();
    changed.receive_seal(&originals).await.unwrap();
    let changed = changed.pending_settlement().unwrap().unwrap();
    assert_eq!(SealRow::checked(&changed)?, seal);
    assert!(reconcile_projection(&row, Some(&row), progress, Some(changed.progress())).is_err());
    assert!(reconcile_projection(&seal, Some(&seal), &pending, Some(&changed)).is_err());
    Ok(())
}

#[tokio::test]
async fn strict_lua_inputs_are_independent_and_bound_to_original_target() -> Result<()> {
    let tables = tables();
    let rules = tables.phase_one_pve();
    let character = CharacterId(17);
    let originals = Originals::new(rules, 5, character);
    let mut cursor = originals.received().await;
    cursor.read_seal(&originals).await.unwrap();
    cursor.receive_seal(&originals).await.unwrap();
    let pending = cursor.pending_settlement().unwrap().unwrap();
    let target = pending.progress().parts().0.target;
    let other = CopyTarget { copy: CopyId(102), ..target };
    let digest = pending.progress().admission().inputs_digest;
    let mut sample = Sample {
        inputs: Some(RewardInputs::load(release(), digest, rules, Some(CURVE), [(target, FIXED)])?),
        ..Sample::isolated(rules)
    };
    let publication: &dyn Publication = &sample;
    let (order, curve) = publication.fixed_order(&pending)?;
    assert_eq!(order, fixed(character, 2));
    let grant = plan_grant(100, 0, Some(curve), order.amount())?;
    assert_eq!(grant.after, progression(101, 4)?);
    assert_eq!(plan_grant(101, 0, publication.curve(), order.amount()),
        Err(GrantError::ExperienceUnavailable));

    // The other source is absent, invalid, or duplicated; the first and task
    // curve remain usable. Conversely a missing first source cannot use 102.
    let second = FIXED.replace("copyId=101", "copyId=102").replace("rewardId=8", "rewardId=9");
    let inputs = RewardInputs::load(release(), digest, rules, Some(CURVE), [
        (target, FIXED), (other, second.as_str()), (other, second.as_str()),
    ])?;
    assert_eq!(inputs.fixed_order(&pending)?, order);
    assert!(inputs.curve(release(), digest).is_ok());
    for sources in [vec![], vec![(other, second.as_str())], vec![(target, FIXED), (target, FIXED)]] {
        let inputs = RewardInputs::load(release(), digest, rules, Some(CURVE), sources)?;
        assert!(inputs.fixed_order(&pending).is_err());
        assert!(inputs.curve(release(), digest).is_ok());
    }
    for invalid in [
        String::new(), "return {}".into(), second,
        FIXED.replace("Normal", "Hard"), FIXED.replace("releaseVersion=4", "releaseVersion=5"),
        FIXED.replace("rewardId=8", "rewardId=0"), FIXED.replace("lineId=2", "lineId=4294967296"),
        FIXED.replace("characterExp=11", "characterExp='11'"),
        FIXED.replace("characterExp=11", "characterExp=11.0"),
        FIXED.replace("characterExp=11", "characterExp=0"),
        FIXED.replace("characterExp=11", "characterExp=11,coin=1"),
        FIXED.replace("CharacterExp", "Item"), FIXED.replace("lines={{", "lines={[2]={"),
        FIXED.replace("lines={{", "lines={{lineId=2,kind='CharacterExp',characterExp=11},{"),
    ] {
        let inputs = RewardInputs::load(release(), digest, rules, Some(CURVE), [(target, invalid.as_str())])?;
        assert!(inputs.fixed_order(&pending).is_err(), "accepted source: {invalid}");
        assert!(inputs.curve(release(), digest).is_ok());
    }
    let wrong_release = ReleaseVersion { fingerprint: [7; 32], ..release() };
    for (release_id, input_id) in [(wrong_release, digest), (release(), [1; 32])] {
        let inputs = RewardInputs::load(release_id, input_id, rules, Some(CURVE), [(target, FIXED)])?;
        assert!(inputs.fixed_order(&pending).is_err());
        assert!(inputs.curve(release(), digest).is_err());
    }
    for invalid in [
        String::new(), "return {releaseVersion=4, thresholds={}}".into(),
        CURVE.replace("level=101", "level=100"), CURVE.replace("level=101", "level=102"),
        CURVE.replace("requiredExp=7", "requiredExp=-1"), CURVE.replace("requiredExp=7", "requiredExp='7'"),
        CURVE.replace("releaseVersion=4", "releaseVersion=5"), CURVE.replace("level=100", "level=0"),
        CURVE.replace("thresholds={", "cap=101,thresholds={"),
    ] {
        let inputs = RewardInputs::load(release(), digest, rules, Some(&invalid), [(target, FIXED)])?;
        assert!(inputs.curve(release(), digest).is_err(), "accepted curve: {invalid}");
    }
    sample.inputs = Some(RewardInputs::load(release(), digest, rules, None, [(target, FIXED)])?);
    let publication: &dyn Publication = &sample;
    assert!(publication.curve().is_none());
    assert!(publication.fixed_order(&pending).is_err());
    assert_eq!(plan_grant(100, 0, publication.curve(), order.amount()), Err(GrantError::ExperienceUnavailable));
    Ok(())
}

#[tokio::test]
async fn recovery_compares_complete_independent_original_without_new_prices() -> Result<()> {
    let tables = tables();
    let character = CharacterId(17);
    let originals = Originals::new(tables.phase_one_pve(), 5, character);
    let mut cursor = originals.received().await;
    cursor.read_seal(&originals).await.unwrap();
    cursor.receive_seal(&originals).await.unwrap();
    let pending = cursor.pending_settlement().unwrap().unwrap();
    let grant = ExperienceGrant {
        amount: nz(11), before: progression(100, 0)?, after: progression(101, 4)?,
    };
    let mut original = PublishedExperience { pending: pending.clone(), order: fixed(character, 2), grant };
    let mut line = PostedLine {
        reward_id: 8, line_id: 2, order_version: 4, amount: 11,
        level_before: 100, exp_before: 0, level_after: 101, exp_after: 4,
    };
    assert_eq!(reconcile_experience(&pending, None, None)?, None);
    assert!(reconcile_experience(&pending, None, Some(&original)).is_err());
    assert!(reconcile_experience(&pending, Some(&line), None).is_err());
    assert_eq!(reconcile_experience(&pending, Some(&line), Some(&original))?, Some(grant));
    original.order = fixed(character, 3);
    assert!(reconcile_experience(&pending, Some(&line), Some(&original)).is_err());
    original.order = fixed(character, 2);
    line.exp_after = 5;
    assert!(reconcile_experience(&pending, Some(&line), Some(&original)).is_err());
    line.exp_after = 11;
    original.grant.after = progression(101, 11)?;
    assert!(reconcile_experience(&pending, Some(&line), Some(&original)).is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn separate_clear_seal_and_single_atomic_stage_grant() -> Result<()> {
    let tables = tables();
    let fixture = Fixture::new().await;
    let owner = CharacterId(fixture.character);
    let pve = tables.phase_one_pve();
    let mut originals = Originals::new(pve, fixture.account, owner);
    let mut run = originals.received().await;
    let progress = run.personal_progress().unwrap().unwrap();
    let mut sample = Sample {
        schema: sqlx::query_scalar("SELECT current_schema()::text").fetch_one(&fixture.pool).await?,
        published: false,
        ..Sample::isolated(pve)
    };
    let mut tx = fixture.pool.begin().await?;
    // Even an empty history requires authorized, owned evidence.
    assert!(effective_history(&mut tx, &sample, fixture.account, owner).await.is_err());
    let unowned = effective_history(&mut tx, &sample, fixture.account + 1, owner).await.unwrap_err();
    assert!(matches!(unowned.downcast_ref::<sqlx::Error>(), Some(sqlx::Error::RowNotFound)));
    assert!(stage_clear(&mut tx, &sample, &progress).await.is_err());
    sample.published = true;
    assert!(effective_history(&mut tx, &sample, fixture.account, owner).await?.is_empty());
    assert_eq!(stage_clear(&mut tx, &sample, &progress).await?, Projection::Staged(()));
    tx.commit().await?;
    sample.clear = Some(progress.clone());
    let mut tx = fixture.pool.begin().await?;
    assert_eq!(stage_clear(&mut tx, &sample, &progress).await?, Projection::Replay(()));
    let history = effective_history(&mut tx, &sample, fixture.account, owner).await?;
    assert_eq!(history, HashSet::from([PersonalClear { character: owner, target: progress.parts().0.target }]));
    // A committed projection alone is insufficient if the authority is lost.
    sample.published = false;
    assert!(effective_history(&mut tx, &sample, fixture.account, owner).await.is_err());
    sample.published = true;
    run.read_seal(&originals).await.unwrap();
    run.receive_seal(&originals).await.unwrap();
    let pending = run.pending_settlement().unwrap().unwrap();
    assert!(stage_experience(&mut tx, &sample, &pending).await.is_err());
    assert_eq!(stage_seal(&mut tx, &sample, &pending).await?, Projection::Staged(()));
    tx.commit().await?;
    sample.seal = Some(pending.clone());
    let mut tx = fixture.pool.begin().await?;
    assert_eq!(stage_seal(&mut tx, &sample, &pending).await?, Projection::Replay(()));
    originals.seal.record = id(29);
    originals.seal.fact.seal.authority_record = id(29);
    originals.seal.fact.zero.authority_record = id(29);
    let mut other = originals.received().await;
    other.read_seal(&originals).await.unwrap();
    other.receive_seal(&originals).await.unwrap();
    let conflicting = other.pending_settlement().unwrap().unwrap();
    assert!(stage_seal(&mut tx, &sample, &conflicting).await.is_err());
    assert!(stage_experience(&mut tx, &sample, &conflicting).await.is_err());
    originals.terminal.record = id(20);
    let changed = originals.received().await.personal_progress().unwrap().unwrap();
    assert!(stage_clear(&mut tx, &sample, &changed).await.is_err());
    assert!(stage_experience(&mut tx, &sample, &pending).await.is_err());
    tx.commit().await?;
    sample.inputs = Some(RewardInputs::load(release(), sample.inputs_digest(), pve, Some(CURVE),
        [(progress.parts().0.target, FIXED)])?);
    let mut tx = fixture.pool.begin().await?;
    let Projection::Staged(grant) = stage_experience(&mut tx, &sample, &pending).await? else {
        panic!("unexpected original grant")
    };
    assert_eq!(grant.after, progression(101, 4)?);
    tx.rollback().await?;
    let mut tx = fixture.pool.begin().await?;
    assert_eq!(stage_experience(&mut tx, &sample, &pending).await?, Projection::Staged(grant));
    tx.commit().await?;
    sample.inputs = None;
    sample.posted = Some(PublishedExperience { pending: pending.clone(), order: fixed(owner, 2), grant });
    let mut tx = fixture.pool.begin().await?;
    assert_eq!(stage_experience(&mut tx, &sample, &pending).await?, Projection::Replay(grant));
    sample.posted.as_mut().unwrap().order = fixed(owner, 3);
    assert!(stage_experience(&mut tx, &sample, &pending).await.is_err());
    tx.commit().await?;
    let actual: (i32, i64, i64, i64) = sqlx::query_as(
        "SELECT level, exp, (SELECT count(*) FROM phase_one_stage_exp_grants),
         (SELECT count(*) FROM character_mainline_exp_grants) FROM characters WHERE id = $1",
    ).bind(owner.0).fetch_one(&fixture.pool).await?;
    assert_eq!(actual, (101, 4, 1, 0));
    fixture.clean().await;
    Ok(())
}
