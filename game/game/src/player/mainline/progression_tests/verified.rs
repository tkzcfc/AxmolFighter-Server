//! Offline assertions over the exchange's already reconciled pair. The caller
//! checks its history readbacks against these same originals before dispatch.
//! Neither these local observations nor a Town fixture attest to persistence.

use super::*;
use crate::domain::phase_one_evidence::{FinalLedgerEntry, PendingSettlement};
use crate::player::reward::{ExperienceOrder, GrantError, GrantPlan, OrderState};
use crate::tables::PhaseOnePve;
use backend_framework::service_id::SERVICE_ID_BATTLE;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScenarioOrder {
    TasksFirst,
    ClearsFirst,
}

/// Only project facts from the verified seat and target. The expected targets
/// here constrain the sequence; they are never substituted for a missing fact.
fn checked_history(
    pve: &PhaseOnePve,
    owner: CharacterId,
    pair: [&PendingSettlement; 2],
) -> Result<[PersonalClear; 2]> {
    let check = |pending: &PendingSettlement, expected: CopyId| -> Result<PersonalClear> {
        let progress = pending.progress();
        let (binding, seat, frame) = progress.parts();
        let admission = progress.admission();
        ensure!(
            owner.0 > 0 && seat.character == owner && seat.player_id > 0 && seat.slot == 0,
            "wrong original character or seat"
        );
        ensure!(
            binding.target.copy == expected && binding.target.difficulty == Difficulty::Normal
                && pve.contains(binding.target),
            "unexpected original dungeon target"
        );
        ensure!(
            admission.binding == binding && binding.key.battle_id != 0
                && binding.key.party_dungeon_id != 0 && binding.release.fingerprint != [0; 32]
                && admission.inputs_digest != [0; 32] && frame > 0
                && binding.battle_source.service_id == SERVICE_ID_BATTLE
                && binding.battle_source.instance_id >= 0,
            "incomplete original admission or terminal"
        );
        let seal = pending.seal().original();
        ensure!(
            seal.binding == binding && seal.fact.seat == seat && seal.fact.frame >= frame
                && matches!(seal.fact.final_entry, FinalLedgerEntry::AuthorizedZero { .. }),
            "personal seal does not close the original seat"
        );
        Ok(PersonalClear { character: seat.character, target: binding.target })
    };
    let [first, second] = pair;
    let history = [check(first, CopyId(101))?, check(second, CopyId(102))?];
    let (a, b) = (first.progress(), second.progress());
    let (left, first_seat, _) = a.parts();
    let (right, second_seat, _) = b.parts();
    ensure!(
        first_seat == second_seat && left.key != right.key && left.release == right.release
            && left.battle_source == right.battle_source
            && a.admission().inputs_digest == b.admission().inputs_digest
            && a.admission().admission_record != b.admission().admission_record
            && a.receipt_record() != b.receipt_record() && first.seal_receipt() != second.seal_receipt(),
        "mismatched exchange pair or reused original receipt"
    );
    Ok(history)
}

/// Values for both fixed lines and every threshold are isolated caller inputs.
/// No fallback to Stage amounts or implicit last-level policy is permitted.
pub(crate) fn run_verified_scenario(
    sequence: ScenarioOrder,
    owner: CharacterId,
    pair: [&PendingSettlement; 2],
    stage_exp: [u32; 2],
    thresholds: &[(i32, i64)],
) -> Result<()> {
    let tables = repository_profession_tables();
    let rules = tables.mainline();
    let [first, second] = checked_history(tables.phase_one_pve(), owner, pair)?;
    let rows = thresholds.iter().map(|&(level, required)| {
        Ok((Level::new(level)?, LevelThreshold::new(required)?))
    }).collect::<Result<Vec<_>>>()?;
    let curve = ThresholdCurve::new(rows, LevelCap::Uncapped)?;
    let nz = |value| NonZeroU32::new(value).unwrap();
    // Named test catalog rows, independent of original run IDs and array order.
    let fixed = |pending: &PendingSettlement, reward_id, line_id, amount| {
        let (run, seat, _) = pending.progress().parts();
        Ok::<_, anyhow::Error>(ExperienceOrder::dungeon_fixed(
            seat.character, run.key, run.release.version, nz(reward_id), nz(line_id),
            NonZeroU32::new(amount).context("missing isolated fixed XP award")?,
        )?)
    };
    let dungeon_orders = [
        fixed(pair[0], 41, 7, stage_exp[0])?,
        fixed(pair[1], 53, 9, stage_exp[1])?,
    ];
    let initial = ExperienceProgress { level: Level::new(1)?, exp: CharacterExp::new(0)? };
    let mut growth = initial;
    let mut receipts = HashMap::new();
    let empty = HashSet::new();
    let first_only = HashSet::from([first]);
    let complete = HashSet::from([first, second]);
    let report = TaskId(nz(1));
    let scout = TaskId(nz(2));
    let report_id = AcceptanceId(NonZeroU64::new(71).unwrap());
    let scout_id = AcceptanceId(NonZeroU64::new(72).unwrap());
    // Synthetic presence for rule invocation only; no Town RPC or distance proof.
    let town = TownPresence {
        character: owner, town_id: nz(41), instance_id: 2, scene_id: 3,
        enter_id: NonZeroU64::new(5).unwrap(),
    };
    let contact = NpcPlacement { town_id: town.town_id, slot: nz(1), npc_id: NpcId(nz(4)) };
    let proof = || NpcEligibility::from_town(contact, town).unwrap();
    let mut facts = CharacterFacts {
        character: owner,
        level: nz(initial.level.get().try_into()?),
        clears: &empty,
        town: Some(town),
    };
    let mut state = rules.start(owner);
    let accept_through_scout = |state: &mut MainlineState, facts: &CharacterFacts<'_>| {
        rules.accept(state, facts, report, report_id, None).unwrap();
        let submission = rules.submit(state, facts, report, report_id, proof()).unwrap();
        assert_eq!(submission.reward, Reward::None);
        *state = restore_and_compare(rules, &submission.next, facts);
        assert!(matches!(rules.view(state, facts).unwrap(),
            MainlineView::Current(TaskView { task, acceptance: None, .. }) if task == scout
        ));
        rules.accept(state, facts, scout, scout_id, Some(proof())).unwrap();
        rules.track(state, facts, Some(scout)).unwrap();
    };
    if sequence == ScenarioOrder::TasksFirst {
        accept_through_scout(&mut state, &facts);
    }
    facts.clears = &first_only;
    state = restore_and_compare(rules, &state, &facts);
    let denied = rules.submit(&state, &facts, scout, scout_id, proof()).unwrap_err();
    match sequence {
        ScenarioOrder::TasksFirst => {
            assert_eq!(denied, RuleError::GoalIncomplete);
            assert!(matches!(rules.view(&state, &facts).unwrap(),
                MainlineView::Current(TaskView { step: Step::Clear(target), .. })
                    if target == second.target
            ));
        }
        ScenarioOrder::ClearsFirst => assert_eq!(denied, RuleError::NotAccepted),
    }
    facts.clears = &complete;
    if sequence == ScenarioOrder::ClearsFirst {
        assert!(state.snapshot().2.is_empty());
        assert_eq!(rules.submit(&state, &facts, scout, scout_id, proof()).unwrap_err(),
            RuleError::NotAccepted);
        accept_through_scout(&mut state, &facts);
    }
    // Clear eligibility does not wait for the pending fixed orders, post any XP
    // or submit the task. Both dungeon orders still use their own original keys.
    state = restore_and_compare(rules, &state, &facts);
    assert!(matches!(rules.view(&state, &facts).unwrap(),
        MainlineView::Current(TaskView {
            task, acceptance: Some(id), step: Step::Submit(at, _), tracked: true, ..
        }) if task == scout && id == scout_id && at == contact
    ));
    assert!(receipts.is_empty());
    for order in dungeon_orders {
        let GrantPlan::Post(grant) = order.plan(
            OrderState::Pending(order), owner, growth.level.get(), growth.exp.get(), Some(&curve),
        )? else { bail!("new dungeon order unexpectedly replayed") };
        assert_eq!(grant.before, growth);
        assert_eq!(grant.amount, order.amount());
        assert!(receipts.insert(order.key(), OrderState::Committed(order, grant)).is_none());
        growth = grant.after;
    }
    facts.level = nz(growth.level.get().try_into()?);
    let ready = restore_and_compare(rules, &state, &facts);
    let other = CharacterId(if owner.0 == 1 { 2 } else { 1 });
    let switched = CharacterFacts { character: other, level: facts.level, clears: &empty, town: None };
    assert_eq!(rules.submit(&ready, &switched, scout, scout_id, proof()).unwrap_err(),
        RuleError::WrongCharacter);
    let proposal = rules.submit(&ready, &facts, scout, scout_id, proof()).unwrap();
    let Reward::CharacterExp(amount) = proposal.reward else { bail!("missing scout XP") };
    assert_eq!(amount.get(), 1000);
    let task_order = ExperienceOrder::mainline(owner, scout, scout_id, rules.rule_version(), amount)?;
    let pending = OrderState::Pending(task_order);
    assert_eq!(task_order.plan(pending, owner, growth.level.get(), growth.exp.get(), None),
        Err(GrantError::ExperienceUnavailable));
    assert_eq!(ready, state);
    assert_eq!(receipts.len(), 2);
    // A failed carry leaves the accepted task available for a fresh confirmation.
    let retry = restore_and_compare(rules, &state, &facts);
    let proposal = rules.submit(&retry, &facts, scout, scout_id, proof()).unwrap();
    assert_eq!(proposal.reward, Reward::CharacterExp(amount));
    let GrantPlan::Post(grant) = task_order.plan(
        pending, owner, growth.level.get(), growth.exp.get(), Some(&curve),
    )? else { bail!("first task submission unexpectedly replayed") };
    assert_eq!(grant.before, growth);
    assert_eq!(grant.amount, amount);
    assert!(receipts.insert(task_order.key(), OrderState::Committed(task_order, grant)).is_none());
    growth = grant.after;
    facts.level = nz(growth.level.get().try_into()?);

    // Drop the response, not the observations. Reconstruct the task and use the
    // original-key receipt rather than applying a new line to current progress.
    let reread_history = HashSet::from(checked_history(tables.phase_one_pve(), owner, pair)?);
    assert_eq!(reread_history, complete);
    facts.clears = &reread_history;
    let done = restore_and_compare(rules, &proposal.next, &facts);
    assert_eq!(rules.view(&done, &facts).unwrap(), MainlineView::EndOfRelease);
    assert_eq!(done.snapshot().3, None);
    assert_eq!(rules.submit(&done, &facts, scout, scout_id, proof()).unwrap_err(),
        RuleError::AlreadySubmitted);
    let (character, version, records, _) = done.snapshot();
    let [reported, submitted] = records else { bail!("incomplete task history") };
    assert!(reported.submitted && submitted.submitted);
    let replay_task = ExperienceOrder::mainline(
        character, submitted.task, submitted.acceptance, version, amount,
    )?;
    assert_eq!(replay_task, task_order);
    for order in [replay_task, dungeon_orders[0], dungeon_orders[1]] {
        let level = growth.level.get();
        let exp = growth.exp.get();
        assert_eq!(order.plan(OrderState::Unknown, owner, level, exp, None),
            Err(GrantError::OrderUnknown));
        let stored = receipts[&order.key()];
        let OrderState::Committed(_, original) = stored else { bail!("missing XP receipt") };
        assert_eq!(order.plan(stored, other, level, exp, None), Err(GrantError::OrderConflict));
        assert_eq!(order.plan(stored, owner, level, exp, None), Ok(GrantPlan::Replay(original)));
    }
    assert_eq!(receipts.len(), 3);
    let expected = curve.apply_grants(initial, [
        CharacterExp::new(i64::from(stage_exp[0]))?,
        CharacterExp::new(i64::from(stage_exp[1]))?,
        CharacterExp::from(amount),
    ])?;
    assert_eq!(expected.unapplied_exp.get(), 0);
    assert_eq!(growth, expected.progress);
    Ok(())
}
