//! Real Lua rules. The standalone rule test isolates task XP; `verified` also
//! exercises the two separate settlement orders from the offline exchange.
use super::*;
use crate::player::experience::{
    CharacterExp, ExperienceProgress, Level, LevelCap, LevelThreshold, ThresholdCurve,
};
use crate::tables::tests::repository_profession_tables;

mod verified;
pub(crate) use verified::{ScenarioOrder, run_verified_scenario};

fn restore_and_compare(
    rules: &MainlineRules,
    state: &MainlineState,
    facts: &CharacterFacts<'_>,
) -> MainlineState {
    let (owner, version, records, tracked) = state.snapshot();
    let restored = rules.restore(owner, version, records.to_vec(), tracked).unwrap();
    assert_eq!(&restored, state);
    assert_eq!(rules.view(&restored, facts).unwrap(), rules.view(state, facts).unwrap());
    restored
}

#[test]
fn repository_mainline_early_and_late_clears_converge_after_restore_and_xp_carry() {
    let tables = repository_profession_tables();
    let rules = tables.mainline();
    let pve = tables.phase_one_pve();
    let character = CharacterId(31);
    let initial = rules.start(character);
    let initial_growth = ExperienceProgress {
        level: Level::new(1).unwrap(),
        exp: CharacterExp::new(17).unwrap(),
    };
    // Test-only thresholds, independent of the task's configured award.
    const FIRST_THRESHOLD: i64 = 750;
    let curve = ThresholdCurve::new(
        [
            (initial_growth.level, LevelThreshold::new(FIRST_THRESHOLD).unwrap()),
            (Level::new(2).unwrap(), LevelThreshold::new(2000).unwrap()),
        ],
        LevelCap::Uncapped,
    ).unwrap();

    let report = TaskId(NonZeroU32::new(1).unwrap());
    let scout = TaskId(NonZeroU32::new(2).unwrap());
    let report_id = AcceptanceId(NonZeroU64::new(71).unwrap());
    let scout_id = AcceptanceId(NonZeroU64::new(72).unwrap());
    let town = TownPresence {
        character,
        town_id: NonZeroU32::new(41).unwrap(),
        instance_id: 2,
        scene_id: 3,
        enter_id: NonZeroU64::new(5).unwrap(),
    };
    let contact = NpcPlacement {
        town_id: town.town_id,
        slot: NonZeroU32::new(1).unwrap(),
        npc_id: NpcId(NonZeroU32::new(4).unwrap()),
    };
    let proof = || NpcEligibility::from_town(contact, town).unwrap();
    let normal = |id| CopyTarget { copy: CopyId(id), difficulty: Difficulty::Normal };
    let first = normal(101);
    let second = normal(102);
    assert!(pve.contains(first) && pve.contains(second));
    let no_history = HashSet::new();
    let first_clear = PersonalClear { character, target: first };
    let first_only = HashSet::from([first_clear]);
    let both = HashSet::from([first_clear, PersonalClear { character, target: second }]);

    let run = |early: bool| {
        let mut state = initial.clone();
        let mut facts = CharacterFacts {
            character,
            level: NonZeroU32::new(initial_growth.level.get().try_into().unwrap()).unwrap(),
            clears: if early { &both } else { &no_history },
            town: Some(town),
        };
        rules.accept(&mut state, &facts, report, report_id, None).unwrap();
        let reported = rules.submit(&state, &facts, report, report_id, proof()).unwrap();
        assert_eq!(reported.reward, Reward::None);
        state = restore_and_compare(rules, &reported.next, &facts);
        assert!(matches!(rules.view(&state, &facts).unwrap(),
            MainlineView::Current(TaskView {
                task, acceptance: None, step: Step::Accept(AcceptAt::Npc(npc), _), ..
            }) if task == scout && npc == contact
        ));
        rules.accept(&mut state, &facts, scout, scout_id, Some(proof())).unwrap();
        rules.track(&mut state, &facts, Some(scout)).unwrap();
        if !early {
            facts.clears = &first_only;
            state = restore_and_compare(rules, &state, &facts);
            assert!(matches!(rules.view(&state, &facts).unwrap(),
                MainlineView::Current(TaskView { step: Step::Clear(target), tracked: true, .. })
                    if target == second
            ));
            assert_eq!(
                rules.submit(&state, &facts, scout, scout_id, proof()).unwrap_err(),
                RuleError::GoalIncomplete
            );
            facts.clears = &both;
        }

        // Early history changes the destination, never the acceptance or submission.
        let ready = restore_and_compare(rules, &state, &facts);
        let MainlineView::Current(view) = rules.view(&ready, &facts).unwrap() else {
            panic!("the scout still requires explicit submission");
        };
        assert_eq!((view.task, view.acceptance, view.tracked), (scout, Some(scout_id), true));
        assert!(matches!(view.step, Step::Submit(npc, _) if npc == contact));
        let Reward::CharacterExp(amount) = view.reward else {
            panic!("expected a character experience reward");
        };
        // Compare independent branches from the same snapshot, not two grants
        // applied to the same character. Only the restored branch continues.
        let finish = |candidate: &MainlineState| {
            let proposed = rules.submit(candidate, &facts, scout, scout_id, proof()).unwrap();
            assert_eq!(proposed.reward, view.reward);
            let Reward::CharacterExp(grant) = proposed.reward else {
                panic!("missing submission experience");
            };
            let outcome = curve.apply_grants(initial_growth, [CharacterExp::from(grant)]).unwrap();
            (proposed.next, outcome)
        };
        let uninterrupted = finish(&state);
        let restored = finish(&ready);
        assert_eq!(uninterrupted, restored);
        let (submitted, outcome) = restored;
        assert_eq!(ready, state);
        assert_eq!(outcome.unapplied_exp.get(), 0);
        assert_eq!(outcome.progress.level.get(), 2);
        assert_eq!(
            outcome.progress.exp.get(),
            initial_growth.exp.get() + i64::from(amount.get()) - FIRST_THRESHOLD
        );

        facts.level = NonZeroU32::new(outcome.progress.level.get().try_into().unwrap()).unwrap();
        let done = restore_and_compare(rules, &submitted, &facts);
        let (_, _, records, tracked) = done.snapshot();
        assert_eq!(tracked, None);
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|record| record.submitted));
        assert_eq!(rules.view(&done, &facts).unwrap(), MainlineView::EndOfRelease);
        assert_eq!(
            rules.submit(&done, &facts, scout, scout_id, proof()).unwrap_err(),
            RuleError::AlreadySubmitted
        );
        (done, outcome.progress, facts.clears.clone())
    };

    let tasks_first = run(false);
    let clears_first = run(true);
    assert_eq!(tasks_first, clears_first);
}
