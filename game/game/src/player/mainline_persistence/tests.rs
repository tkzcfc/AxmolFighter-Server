use super::*;
use crate::player::account_pg_tests::Fixture;
use crate::player::experience::{LevelCap, LevelThreshold};
use crate::player::mainline::NpcId;
use crate::tables::{CopyId, CopyTarget, Difficulty};

fn nz(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).unwrap()
}

fn id(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}

fn curve(rows: &[(i32, i64)], cap: LevelCap) -> ThresholdCurve {
    ThresholdCurve::new(
        rows.iter().map(|&(level, threshold)| {
            (Level::new(level).unwrap(), LevelThreshold::new(threshold).unwrap())
        }),
        cap,
    ).unwrap()
}

#[test]
fn bigint_boundaries_are_checked_in_both_directions() {
    assert_eq!(encode_id(id(i64::MAX as u64)).unwrap(), i64::MAX);
    assert_eq!(decode_id(i64::MAX).unwrap(), id(i64::MAX as u64));
    assert!(encode_id(id(i64::MAX as u64 + 1)).is_err());
    assert!(decode_id(0).is_err());
    assert!(decode_id(-1).is_err());
    let exhausted = [TaskRecord {
        task: TaskId(nz(1)), acceptance: AcceptanceId(id(i64::MAX as u64)), submitted: true,
    }];
    assert!(next_acceptance(&exhausted).is_err());
    let placement = NpcPlacement { town_id: nz(5), slot: nz(6), npc_id: NpcId(nz(7)) };
    let at = NpcConfirmation { placement, accepted_enter_id: id(1) };
    let request = Request {
        operation: OperationId(id(2)), version: RuleVersion(nz(3)),
        action: Action::Submit { task: TaskId(nz(4)), acceptance: AcceptanceId(id(5)), at },
    };
    assert_eq!(RequestFields::encode(request).unwrap().decode(request.operation).unwrap(), request);
    assert!(RequestFields::encode(Request { action: Action::Submit {
        task: TaskId(nz(4)), acceptance: AcceptanceId(id(i64::MAX as u64 + 1)), at,
    }, ..request }).is_err());
    assert!(RequestFields::encode(Request { action: Action::Accept {
        task: TaskId(nz(4)), at: Some(NpcConfirmation { accepted_enter_id: id(i64::MAX as u64 + 1), ..at }),
    }, ..request }).is_err());
}

#[test]
fn history_uses_predecessors_and_rejects_invalid_chains() {
    let records = ordered_records(vec![(3, Some(42), 2, None), (42, None, 1, Some(53))]).unwrap();
    assert_eq!((records[0].task, records[1].task), (TaskId(nz(42)), TaskId(nz(3))));
    assert!(records[0].submitted);
    assert!(!records[1].submitted);
    assert!(ordered_records(vec![(3, Some(42), 1, None)]).is_err());
    assert!(ordered_records(vec![(3, None, 1, None), (42, None, 2, None)]).is_err());
}

#[test]
fn carry_requires_every_reached_threshold_and_keeps_no_unapplied_exp() {
    let incomplete = curve(&[(1, 4), (2, 8)], LevelCap::Uncapped);
    assert_eq!(plan_grant(1, 3, Some(&incomplete), nz(11)), Err(Rejection::ExperienceUnavailable));
    assert_eq!(plan_grant(1, 3, None, nz(11)), Err(Rejection::ExperienceUnavailable));
    let capped = curve(&[(1, 4)], LevelCap::Capped(Level::new(2).unwrap()));
    assert_eq!(plan_grant(1, 3, Some(&capped), nz(11)), Err(Rejection::ExperienceCarryFailed));
    let complete = curve(&[(1, 4), (2, 8), (3, 12)], LevelCap::Uncapped);
    let grant = plan_grant(1, 3, Some(&complete), nz(11)).unwrap();
    assert_eq!(grant.after, progression(3, 2).unwrap());
}

fn rules() -> MainlineRules {
    let lua = mlua::Lua::new();
    MainlineRules::parse(lua.load(r#"
        return {ruleVersion=11, minLevel=1, interaction={maxDeltaX=3,maxDeltaZ=2}, tasks={
            {id=42,title="Report",accept={kind="List",text="Report",confirm="Accept"},
             objective={kind="None"},
             submit={townId=5,placementSlot=6,npcId=7,text="Report",confirm="Submit"},
             reward={kind="None"}},
            {id=3,previousTaskId=42,title="Scout",
             accept={kind="Npc",townId=5,placementSlot=6,npcId=7,text="Scout",confirm="Accept"},
             objective={kind="Cleared",copyId=102,difficulty="Normal"},
             submit={townId=5,placementSlot=6,npcId=7,text="Return",confirm="Submit"},
             reward={kind="CharacterExp",amount=11}},
        }}
    "#).eval().unwrap()).unwrap()
}

async fn committed(
    fixture: &Fixture, rules: &MainlineRules, request: Request, known: KnownFacts<'_>,
) -> WriteResult {
    let mut outer = fixture.pool.begin().await.unwrap();
    let result = LockedRequest::lock(&mut outer, fixture.account, CharacterId(fixture.character), request)
        .await.unwrap().unwrap().apply(rules, known).await.unwrap();
    outer.commit().await.unwrap();
    result
}

#[tokio::test]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn locked_storage_replays_rejections_and_applies_one_grant_after_outer_commit() {
    let fixture = Fixture::new().await;
    let character = CharacterId(fixture.character);
    sqlx::query("UPDATE characters SET level = 1, exp = 3 WHERE id = $1")
        .bind(character.0).execute(&fixture.pool).await.unwrap();
    let rules = rules();
    let first = TaskId(nz(42));
    let second = TaskId(nz(3));
    let placement = NpcPlacement { town_id: nz(5), slot: nz(6), npc_id: NpcId(nz(7)) };
    let town = TownPresence { character, town_id: placement.town_id, instance_id: 8, scene_id: 9, enter_id: id(10) };
    let at = NpcConfirmation { placement, accepted_enter_id: town.enter_id };
    let clears = HashSet::from([PersonalClear {
        character, target: CopyTarget { copy: CopyId(102), difficulty: Difficulty::Normal },
    }]);
    let no_clears = HashSet::new();
    let complete = curve(&[(1, 4), (2, 8), (3, 12)], LevelCap::Uncapped);
    let no_facts = || KnownFacts { clears: &no_clears, town: None, npc: None, curve: None };
    let facts = |has_curve: bool| KnownFacts {
        clears: &clears, town: Some(town), npc: NpcEligibility::from_town(placement, town),
        curve: has_curve.then_some(&complete),
    };
    let req = |number, action| Request { operation: OperationId(id(number)), version: RuleVersion(nz(11)), action };
    let accept_first = req(71, Action::Accept { task: first, at: None });
    let mut outer = fixture.pool.begin().await.unwrap();
    assert!(LockedRequest::lock(&mut outer, fixture.account + 1, character, accept_first)
        .await.unwrap().is_none());
    outer.rollback().await.unwrap();
    let first_id = AcceptanceId(id(1));
    assert_eq!(committed(&fixture, &rules, accept_first, no_facts()).await,
        WriteResult::Staged(Outcome::Accepted(first_id)));
    let track = req(72, Action::Track { task: Some(first) });
    assert_eq!(committed(&fixture, &rules, track, no_facts()).await, WriteResult::Staged(Outcome::Tracked));
    let submit_first = req(73, Action::Submit { task: first, acceptance: first_id, at });
    let out_of_range = KnownFacts { town: Some(town), ..no_facts() };
    assert_eq!(committed(&fixture, &rules, submit_first, out_of_range).await,
        WriteResult::Staged(Outcome::Rejected(Rejection::WrongNpc)));
    assert_eq!(committed(&fixture, &rules, submit_first, facts(true)).await,
        WriteResult::Replay(Outcome::Rejected(Rejection::WrongNpc)));
    let submit_first = Request { operation: OperationId(id(74)), ..submit_first };
    assert_eq!(committed(&fixture, &rules, submit_first, facts(false)).await,
        WriteResult::Staged(Outcome::Submitted(None)));
    let accept_second = req(75, Action::Accept { task: second, at: Some(at) });
    let second_id = AcceptanceId(id(2));
    assert_eq!(committed(&fixture, &rules, accept_second, facts(false)).await,
        WriteResult::Staged(Outcome::Accepted(second_id)));
    let submit_second = req(76, Action::Submit { task: second, acceptance: second_id, at });
    let mut outer = fixture.pool.begin().await.unwrap();
    let locked = LockedRequest::lock(&mut outer, fixture.account, character, submit_second).await.unwrap().unwrap();
    let failure = locked.apply(&rules, facts(false)).await.unwrap_err();
    assert!(failure.to_string().contains("experience settlement unavailable"));
    outer.rollback().await.unwrap();
    let mut connection = fixture.pool.acquire().await.unwrap();
    assert!(read_receipt(&mut connection, fixture.account, character, submit_second.operation,
        submit_second.version).await.unwrap().is_none());
    drop(connection);
    let good = submit_second;
    let success = Outcome::Submitted(Some(plan_grant(1, 3, Some(&complete), nz(11)).unwrap()));
    let mut outer = fixture.pool.begin().await.unwrap();
    let mut locked = LockedRequest::lock(&mut outer, fixture.account, character, good).await.unwrap().unwrap();
    let state = locked.load_state(&rules).await.unwrap();
    assert_eq!(state.snapshot().3, None);
    assert!(!state.snapshot().2[1].submitted);
    assert_eq!(locked.apply(&rules, facts(true)).await.unwrap(), WriteResult::Staged(success));
    outer.rollback().await.unwrap();

    let duplicate = Request { operation: OperationId(id(78)), ..good };
    let (a, b) = tokio::join!(
        committed(&fixture, &rules, good, facts(true)),
        committed(&fixture, &rules, duplicate, facts(true)),
    );
    let rejected = Outcome::Rejected(Rejection::AlreadySubmitted);
    let (winner, loser) = match (a, b) {
        (WriteResult::Staged(actual), WriteResult::Staged(reason)) if (actual, reason) == (success, rejected) => (good, duplicate),
        (WriteResult::Staged(reason), WriteResult::Staged(actual)) if (actual, reason) == (success, rejected) => (duplicate, good),
        other => panic!("expected exactly one mainline grant: {other:?}"),
    };
    assert_eq!(committed(&fixture, &rules, winner, no_facts()).await, WriteResult::Replay(success));
    assert_eq!(committed(&fixture, &rules, loser, no_facts()).await, WriteResult::Replay(rejected));
    let altered = Request { action: Action::Submit { task: second, acceptance: second_id,
        at: NpcConfirmation { accepted_enter_id: id(11), ..at } }, ..winner };
    assert_eq!(committed(&fixture, &rules, altered, no_facts()).await, WriteResult::PayloadMismatch);
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM character_mainline_exp_grants")
        .fetch_one(&fixture.pool).await.unwrap();
    let actual: (i32, i64) = sqlx::query_as("SELECT level, exp FROM characters WHERE id = $1")
        .bind(character.0).fetch_one(&fixture.pool).await.unwrap();
    assert_eq!((total, actual), (1, (3, 2)));
    let mut connection = fixture.pool.acquire().await.unwrap();
    assert_eq!(read_receipt(&mut connection, fixture.account, character, winner.operation, winner.version)
        .await.unwrap(), Some(StoredReceipt { request: winner, outcome: success }));
    assert_eq!(read_receipt(&mut connection, fixture.account, character, winner.operation, RuleVersion(nz(12)))
        .await.unwrap(), None);
    drop(connection);
    fixture.clean().await;
}
