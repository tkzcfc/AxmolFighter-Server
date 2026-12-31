//! The route uses the already verified personal history. Optional accounting is
//! a separate read: neither an unpaid clear nor an unavailable ledger blocks it.
use super::*;
use crate::tables::{CopyId, CopyTarget, PhaseOneAccess, PhaseOnePve};
use anyhow::{Context, bail};
use sqlx::{Acquire, PgConnection};
use std::collections::BTreeMap;

pub(super) async fn enrich(
    tx: &mut Transaction<'_, Postgres>,
    authority: &dyn publication::Authority,
    owner: SelectionRef,
    rules: &PhaseOnePve,
    clears: &HashSet<PersonalClear>,
    view: &mut pb::MainlineView,
) -> Result<()> {
    view.ledger = None;
    view.next_clear = next_clear(rules, CharacterId(owner.character_id), clears, view)?;

    // Keep the outer character lock. A missing optional relation or a failed
    // verification query must not leave the parent transaction aborted.
    let mut read = tx.begin().await?;
    let result = verified_ledger(&mut read, authority, owner, rules, clears, view).await;
    read.rollback().await?;
    match result {
        Ok(ledger) => view.ledger = Some(ledger),
        Err(error) => warn!("mainline XP ledger unavailable: {error}"),
    }
    Ok(())
}

fn wire_target(copy_id: i32) -> pb::MainlineCopyTarget {
    pb::MainlineCopyTarget { copy_id, difficulty: pb::MainlineDifficulty::Normal as i32 }
}

fn next_clear(
    rules: &PhaseOnePve,
    character: CharacterId,
    clears: &HashSet<PersonalClear>,
    view: &pb::MainlineView,
) -> Result<Option<pb::MainlineCopyTarget>> {
    let Some(pb::mainline_view::State::Current(current)) = &view.state else { return Ok(None) };
    let Some(pb::mainline_task_view::Step::Clear(goal)) = &current.step else { return Ok(None) };
    ensure!(goal.difficulty == pb::MainlineDifficulty::Normal as i32, "invalid clear difficulty");
    let mut target = CopyTarget { copy: CopyId(goal.copy_id), difficulty: Difficulty::Normal };
    let mut visited = HashSet::new();
    loop {
        ensure!(visited.insert(target), "cyclic mainline guidance dependency");
        ensure!(!clears.contains(&PersonalClear { character, target }), "clear step already met");
        match rules.access(character.0, target, |id, required| {
            clears.contains(&PersonalClear { character: CharacterId(id), target: required })
        }) {
            PhaseOneAccess::Open(_) => return Ok(Some(wire_target(target.copy.0))),
            PhaseOneAccess::NeedsClear(required) => target = required,
            PhaseOneAccess::NotConfigured => bail!("unconfigured mainline guidance target"),
        }
    }
}

#[derive(sqlx::FromRow, Debug, Clone)]
struct StageRow {
    character_id: i64,
    player_id: i64,
    battle_id: i64,
    party_dungeon_id: i64,
    copy_id: i32,
    difficulty: String,
    sealed: bool,
    amount: i64,
}

#[derive(sqlx::FromRow, Debug, Clone)]
struct TaskRow {
    character_id: i64,
    rule_version: i64,
    task_id: i64,
    acceptance_id: i64,
    operation_id: i64,
    submitted: bool,
    result: String,
    amount: Option<i64>,
    level_after: Option<i32>,
    exp_after: Option<i64>,
}

async fn verified_ledger(
    db: &mut PgConnection,
    authority: &dyn publication::Authority,
    owner: SelectionRef,
    rules: &PhaseOnePve,
    clears: &HashSet<PersonalClear>,
    view: &pb::MainlineView,
) -> Result<pb::MainlineLedger> {
    // Start at actual postings, not clears. A missing seal on a posted order
    // must invalidate the candidate rather than quietly dropping that order.
    let rows = sqlx::query_as::<_, StageRow>(
        "SELECT g.character_id, c.player_id, g.battle_id, g.party_dungeon_id,
                c.copy_id, c.difficulty, g.amount,
                (octet_length(c.run_generation) = 8 AND c.run_generation <> decode('0000000000000000', 'hex')
                 AND octet_length(c.terminal_record) = 8 AND c.terminal_record <> decode('0000000000000000', 'hex')
                 AND octet_length(s.seal_record) = 8 AND s.seal_record <> decode('0000000000000000', 'hex')
                 AND s.seal_receipt > 0 AND s.final_entry = 0
                 AND s.seal_frame >= c.lock_frame AND c.receipt_record > 0
                 AND g.order_version = c.release_version AND g.order_version > 0
                 AND g.reward_id BETWEEN 1 AND 4294967295
                 AND g.line_id BETWEEN 1 AND 4294967295) IS TRUE AS sealed
           FROM phase_one_stage_exp_grants g
           LEFT JOIN phase_one_personal_clears c USING (battle_id, party_dungeon_id, character_id)
           LEFT JOIN phase_one_personal_seals s USING (battle_id, party_dungeon_id, character_id)
          WHERE g.character_id = $1",
    )
    .bind(owner.character_id)
    .fetch_all(&mut *db).await?;
    let stages = stage_credits(owner.player_id, owner.character_id, rules, clears, rows)?;

    // Include no-reward successes and grants tied to a non-success receipt so
    // neither a missing grant nor a contradictory one can look like absence.
    let rows = sqlx::query_as::<_, TaskRow>(
        "SELECT r.character_id, r.rule_version, r.task_id, r.operation_id,
                r.requested_acceptance_id AS acceptance_id, r.result,
                g.amount, g.level_after, g.exp_after,
                (r.kind = 'submit' AND r.operation_id = t.submitted_operation_id
                 AND r.rule_version = t.rule_version AND r.task_id = t.task_id
                 AND a.kind = 'accept' AND a.result = 'accepted' AND a.operation_id > 0
                 AND a.accepted_id = t.acceptance_id AND a.task_id = t.task_id
                 AND a.rule_version = t.rule_version
                 AND (g.operation_id IS NULL OR g.acceptance_id = t.acceptance_id)) IS TRUE AS submitted
           FROM character_mainline_receipts r
           LEFT JOIN character_mainline_tasks t
             ON t.character_id = r.character_id AND t.acceptance_id = r.requested_acceptance_id
           LEFT JOIN character_mainline_receipts a
             ON a.character_id = t.character_id AND a.operation_id = t.accepted_operation_id
           LEFT JOIN character_mainline_exp_grants g
             ON g.character_id = r.character_id AND g.operation_id = r.operation_id
          WHERE r.character_id = $1
            AND (r.result IN ('submitted_exp', 'submitted_no_reward') OR g.operation_id IS NOT NULL)
          ORDER BY r.task_id, r.requested_acceptance_id",
    )
    .bind(owner.character_id)
    .fetch_all(&mut *db).await?;
    let tasks = task_credits(owner.character_id, view, rows)?;
    let ledger = pb::MainlineLedger { stages, tasks };
    authority.verify_ledger(db, owner, &ledger).await?;
    Ok(ledger)
}

fn positive(value: i64) -> Result<u32> {
    NonZeroU32::new(u32::try_from(value)?).map(NonZeroU32::get).context("zero XP ledger field")
}

fn stage_credits(
    player_id: i64,
    character_id: i64,
    rules: &PhaseOnePve,
    clears: &HashSet<PersonalClear>,
    rows: Vec<StageRow>,
) -> Result<Vec<pb::MainlineStageCredit>> {
    ensure!(player_id > 0 && character_id > 0, "invalid ledger owner");
    let mut originals = HashSet::new();
    // Normal is the only published difficulty; emit a deterministic target order.
    let mut credits = BTreeMap::new();
    for row in rows {
        ensure!(row.player_id == player_id && row.character_id == character_id && row.sealed,
            "unbound dungeon credit");
        let original = (positive(row.battle_id)?, row.party_dungeon_id);
        ensure!(row.party_dungeon_id > 0 && originals.insert(original), "invalid or repeated run");
        let target = CopyTarget { copy: CopyId(row.copy_id), difficulty: Difficulty::Normal };
        ensure!(row.difficulty == "normal" && rules.contains(target)
            && clears.contains(&PersonalClear { character: CharacterId(character_id), target }),
            "dungeon credit without effective personal clear");
        let credit = credits.entry(row.copy_id).or_insert_with(|| pb::MainlineStageCredit {
            target: Some(wire_target(row.copy_id)), posted_count: 0, granted_exp: 0,
        });
        credit.posted_count = credit.posted_count.checked_add(1).context("run count overflow")?;
        credit.granted_exp = credit.granted_exp.checked_add(i64::from(positive(row.amount)?))
            .context("dungeon XP overflow")?;
    }
    Ok(credits.into_values().collect())
}

fn task_credits(
    character_id: i64,
    view: &pb::MainlineView,
    rows: Vec<TaskRow>,
) -> Result<Vec<pb::MainlineTaskCredit>> {
    let mut expected = BTreeMap::new();
    let mut acceptances = HashSet::new();
    for entry in &view.submitted {
        ensure!(entry.task_id > 0 && id(entry.acceptance_id).is_some()
            && expected.insert(entry.task_id, entry.acceptance_id).is_none()
            && acceptances.insert(entry.acceptance_id), "invalid submitted task identity");
    }
    let mut operations = HashSet::new();
    let mut credits = Vec::new();
    for row in rows {
        let task_id = positive(row.task_id)?;
        let acceptance_id = u64::try_from(row.acceptance_id)?;
        ensure!(row.character_id == character_id && character_id > 0 && row.submitted
            && positive(row.rule_version)? == view.rule_version
            && row.operation_id > 0 && operations.insert(row.operation_id)
            && expected.remove(&task_id) == Some(acceptance_id), "unbound task credit");
        match (row.result.as_str(), row.amount, row.level_after, row.exp_after) {
            ("submitted_no_reward", None, None, None) => {}
            ("submitted_exp", Some(amount), Some(level_after), Some(exp_after)) => {
                ensure!(level_after > 0 && exp_after >= 0, "invalid credited progression");
                credits.push(pb::MainlineTaskCredit {
                    task_id, acceptance_id,
                    experience: Some(pb::MainlineExperienceReceipt {
                        granted_exp: i64::from(positive(amount)?), level_after, exp_after,
                    }),
                });
            }
            _ => bail!("inconsistent mainline submission and XP receipt"),
        }
    }
    ensure!(expected.is_empty(), "missing task submission receipt");
    Ok(credits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::tests::repository_profession_tables;

    fn clear(copy: i32) -> PersonalClear {
        PersonalClear {
            character: CharacterId(9),
            target: CopyTarget { copy: CopyId(copy), difficulty: Difficulty::Normal },
        }
    }

    #[test]
    fn guidance_follows_personal_prerequisites_without_replacing_the_goal() {
        let tables = repository_profession_tables();
        let rules = tables.phase_one_pve();
        let mut view = pb::MainlineView::default();
        let route = |view: &pb::MainlineView, clears: &HashSet<PersonalClear>| {
            next_clear(rules, CharacterId(9), clears, view).unwrap()
        };
        let empty = HashSet::new();
        assert_eq!(route(&view, &empty), None);
        view.state = Some(pb::mainline_view::State::Current(pb::MainlineTaskView {
            step: Some(pb::mainline_task_view::Step::Clear(wire_target(102))),
            ..Default::default()
        }));
        let goal = view.clone();
        assert_eq!(route(&view, &empty), Some(wire_target(101)));
        let foreign = PersonalClear { character: CharacterId(8), ..clear(101) };
        assert_eq!(route(&view, &HashSet::from([foreign])), Some(wire_target(101)));
        assert_eq!(route(&view, &HashSet::from([clear(101)])), Some(wire_target(102)));
        assert_eq!(view, goal);
        view.state = Some(pb::mainline_view::State::Current(pb::MainlineTaskView {
            step: Some(pb::mainline_task_view::Step::Submit(Default::default())),
            ..Default::default()
        }));
        assert_eq!(route(&view, &empty), None);
    }

    #[test]
    fn counts_postings_not_clears_and_rejects_duplicate_or_foreign_runs() {
        let tables = repository_profession_tables();
        let history = HashSet::from([clear(101), clear(102)]);
        let project = |rows| stage_credits(7, 9, tables.phase_one_pve(), &history, rows);
        let row = StageRow {
            character_id: 9, player_id: 7, battle_id: 1, party_dungeon_id: 4,
            copy_id: 101, difficulty: "normal".into(), sealed: true, amount: 12,
        };
        assert!(project(vec![]).unwrap().is_empty());
        let next = StageRow { party_dungeon_id: 5, amount: 17, ..row.clone() };
        assert_eq!(project(vec![row.clone(), next]).unwrap(), vec![pb::MainlineStageCredit {
            target: Some(wire_target(101)), posted_count: 2, granted_exp: 29,
        }]);
        assert!(project(vec![row.clone(), StageRow { copy_id: 102, ..row.clone() }]).is_err());
        for bad in [
            StageRow { character_id: 8, ..row.clone() },
            StageRow { player_id: 8, ..row.clone() },
            StageRow { sealed: false, ..row.clone() },
            StageRow { amount: 0, ..row.clone() },
            StageRow { amount: i64::from(u32::MAX) + 1, ..row.clone() },
            StageRow { battle_id: -1, ..row.clone() },
            StageRow { difficulty: "hard".into(), ..row.clone() },
        ] {
            assert!(project(vec![bad]).is_err());
        }
        assert!(stage_credits(7, 9, tables.phase_one_pve(), &HashSet::new(), vec![row]).is_err());
    }

    #[test]
    fn only_matching_submitted_receipts_contribute_task_experience() {
        let mut view = pb::MainlineView {
            rule_version: 3,
            submitted: vec![pb::MainlineSubmittedTask { task_id: 4, acceptance_id: 23 }],
            ..Default::default()
        };
        let row = TaskRow {
            character_id: 9, rule_version: 3, task_id: 4, acceptance_id: 23, operation_id: 97,
            submitted: true, result: "submitted_exp".into(), amount: Some(19),
            level_after: Some(2), exp_after: Some(0),
        };
        let credits = task_credits(9, &view, vec![row.clone()]).unwrap();
        assert_eq!(credits.len(), 1);
        assert_eq!(credits[0].experience.as_ref().unwrap().granted_exp, 19);
        assert!(task_credits(9, &view, vec![]).is_err());
        assert!(task_credits(9, &view, vec![row.clone(), row.clone()]).is_err());
        for bad in [
            TaskRow { character_id: 8, ..row.clone() },
            TaskRow { acceptance_id: 24, ..row.clone() },
            TaskRow { submitted: false, ..row.clone() },
            TaskRow { rule_version: 4, ..row.clone() },
            TaskRow { amount: None, ..row.clone() },
            TaskRow { amount: Some(-1), ..row.clone() },
            TaskRow { level_after: Some(0), ..row.clone() },
            TaskRow { exp_after: Some(-1), ..row.clone() },
            TaskRow { result: "submitted_no_reward".into(), ..row.clone() },
        ] {
            assert!(task_credits(9, &view, vec![bad]).is_err());
        }
        let free = TaskRow {
            result: "submitted_no_reward".into(), amount: None, level_after: None, exp_after: None,
            ..row.clone()
        };
        assert!(task_credits(9, &view, vec![free]).unwrap().is_empty());
        view.submitted.clear();
        assert!(task_credits(9, &view, vec![row]).is_err());
    }
}
