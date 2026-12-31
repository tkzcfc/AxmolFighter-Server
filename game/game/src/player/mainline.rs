//! Stage-one mainline rules. The caller supplies authoritative facts and commits
//! task changes and growth together; this module neither loads files nor awards XP.

use anyhow::{Context, Result, bail, ensure};
use mlua::{Table, Value};
use std::collections::HashSet;
use std::num::{NonZeroU32, NonZeroU64};

use crate::tables::{CopyId, CopyTarget, Difficulty};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TaskId(pub NonZeroU32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CharacterId(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct AcceptanceId(pub NonZeroU64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RuleVersion(pub NonZeroU32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct NpcPlacement {
    pub town_id: NonZeroU32,
    pub slot: NonZeroU32,
    pub npc_id: NpcId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct NpcId(pub NonZeroU32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TownPresence {
    pub character: CharacterId,
    pub town_id: NonZeroU32,
    pub instance_id: u32,
    pub scene_id: u64,
    pub enter_id: NonZeroU64,
}

#[derive(Debug)]
pub(crate) struct NpcEligibility {
    placement: NpcPlacement,
    presence: TownPresence,
}

impl NpcEligibility {
    pub(crate) fn placement(&self) -> NpcPlacement {
        self.placement
    }

    /// Only construct from Town's successful current-position check for this
    /// confirmation. `placement` must be Town's observed NPC/slot, not the
    /// requested placement echoed by the caller.
    pub(crate) fn from_town(placement: NpcPlacement, presence: TownPresence) -> Option<Self> {
        (placement.town_id == presence.town_id).then_some(Self {
            placement,
            presence,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InteractionRange {
    /// Inclusive bounds in ground coordinates. Town owns the position check.
    pub max_delta_x: NonZeroU32,
    pub max_delta_z: NonZeroU32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Goal {
    None,
    Cleared(CopyTarget),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reward {
    None,
    CharacterExp(NonZeroU32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcceptAt {
    List,
    Npc(NpcPlacement),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Dialogue {
    pub text: String,
    pub confirm: String,
}

#[derive(Debug)]
struct TaskRule {
    id: TaskId,
    previous: Option<TaskId>,
    title: String,
    accept_at: AcceptAt,
    accept_dialogue: Dialogue,
    goal: Goal,
    submit_at: NpcPlacement,
    submit_dialogue: Dialogue,
    reward: Reward,
}

#[derive(Debug)]
pub(crate) struct MainlineRules {
    version: RuleVersion,
    min_level: NonZeroU32,
    interaction: InteractionRange,
    tasks: Vec<TaskRule>,
}

impl MainlineRules {
    /// Parse the returned value of the trusted Lua source. Rows form one ordered
    /// segment; check Copy/difficulty and NPC references against the authoritative
    /// catalogs with `validate_references` before making it available at startup.
    pub(crate) fn parse(root: Table) -> Result<Self> {
        fields(&root, &["ruleVersion", "minLevel", "interaction", "tasks"])?;
        let interaction = subtable(&root, "interaction")?;
        fields(&interaction, &["maxDeltaX", "maxDeltaZ"])?;
        let tasks = subtable(&root, "tasks")?;
        let mut rows = Vec::new();
        let mut ids = HashSet::new();
        let count = tasks.raw_len();
        ensure!(count > 0, "mainline tasks must not be empty");
        for entry in tasks.pairs::<Value, Value>() {
            let (key, _) = entry?;
            ensure!(
                matches!(key, Value::Integer(i) if usize::try_from(i).is_ok_and(|i| (1..=count).contains(&i))),
                "mainline tasks must be a dense array"
            );
        }
        for index in 1..=count {
            let rule = TaskRule::parse(tasks.raw_get::<Table>(index)?)
                .with_context(|| format!("mainline task row {index}"))?;
            ensure!(ids.insert(rule.id), "duplicate mainline task {:?}", rule.id);
            ensure!(
                rule.previous == rows.last().map(|previous: &TaskRule| previous.id),
                "mainline task row {index} must reference its immediate predecessor"
            );
            ensure!(
                index != 1 || rule.accept_at == AcceptAt::List,
                "mainline segment must start at the task list"
            );
            rows.push(rule);
        }
        Ok(Self {
            version: RuleVersion(positive(&root, "ruleVersion")?),
            min_level: positive(&root, "minLevel")?,
            interaction: InteractionRange {
                max_delta_x: positive(&interaction, "maxDeltaX")?,
                max_delta_z: positive(&interaction, "maxDeltaZ")?,
            },
            tasks: rows,
        })
    }

    pub(crate) fn validate_references(
        &self,
        has_copy: impl Fn(CopyTarget) -> bool,
        has_npc: impl Fn(NpcPlacement) -> bool,
    ) -> Result<()> {
        for rule in &self.tasks {
            ensure!(
                has_npc(rule.submit_at),
                "unknown submit placement {:?} for {:?}",
                rule.submit_at,
                rule.id
            );
            if let AcceptAt::Npc(npc) = rule.accept_at {
                ensure!(has_npc(npc), "unknown accept placement {npc:?} for {:?}", rule.id);
            }
            if let Goal::Cleared(target) = rule.goal {
                ensure!(has_copy(target), "unknown clear target {target:?} for {:?}", rule.id);
            }
        }
        Ok(())
    }

    pub(crate) fn interaction(&self) -> InteractionRange {
        self.interaction
    }

    pub(crate) fn uses_npc_town(&self, town_id: NonZeroU32) -> bool {
        self.tasks.iter().any(|rule| {
            rule.submit_at.town_id == town_id
                || matches!(rule.accept_at, AcceptAt::Npc(npc) if npc.town_id == town_id)
        })
    }

    pub(crate) fn rule_version(&self) -> RuleVersion {
        self.version
    }

    pub(crate) fn start(&self, character: CharacterId) -> MainlineState {
        MainlineState {
            character,
            version: self.version,
            records: Vec::new(),
            tracked: None,
        }
    }

    pub(crate) fn restore(
        &self,
        character: CharacterId,
        version: RuleVersion,
        records: Vec<TaskRecord>,
        tracked: Option<TaskId>,
    ) -> Result<MainlineState, RuleError> {
        ensure_version(self.version, version)?;
        if records.len() > self.tasks.len() {
            return Err(RuleError::InvalidState);
        }
        let mut acceptance_ids = HashSet::new();
        for (index, record) in records.iter().enumerate() {
            if record.task != self.tasks[index].id
                || !acceptance_ids.insert(record.acceptance)
                || (!record.submitted && index + 1 != records.len())
            {
                return Err(RuleError::InvalidState);
            }
        }
        let state = MainlineState { character, version, records, tracked };
        if tracked.is_some() && tracked != self.current_rule(&state).map(|rule| rule.id) {
            return Err(RuleError::InvalidState);
        }
        Ok(state)
    }

    /// Reads never accept, submit, or change manual tracking. Dungeon access is
    /// separate: resolve prerequisites for a dungeon guide via the entry rules.
    pub(crate) fn view<'a>(
        &'a self,
        state: &MainlineState,
        facts: &CharacterFacts<'_>,
    ) -> Result<MainlineView<'a>, RuleError> {
        self.check_context(state, facts)?;
        let Some(rule) = self.current_rule(state) else {
            return Ok(MainlineView::EndOfRelease);
        };
        let step = if state.active().is_some() {
            match rule.goal {
                Goal::Cleared(target) if !facts.has_clear(target) => Step::Clear(target),
                Goal::None | Goal::Cleared(_) => Step::Submit(rule.submit_at, &rule.submit_dialogue),
            }
        } else if facts.level < self.min_level {
            Step::LevelRequired(self.min_level)
        } else {
            Step::Accept(rule.accept_at, &rule.accept_dialogue)
        };
        Ok(MainlineView::Current(TaskView {
            task: rule.id,
            title: &rule.title,
            step,
            reward: rule.reward,
            tracked: state.tracked == Some(rule.id),
            rule_version: self.version,
            acceptance: state.active().map(|record| record.acceptance),
        }))
    }

    pub(crate) fn track(
        &self,
        state: &mut MainlineState,
        facts: &CharacterFacts<'_>,
        task: Option<TaskId>,
    ) -> Result<(), RuleError> {
        let view = self.view(state, facts)?;
        if let Some(task) = task
            && !matches!(view, MainlineView::Current(current) if current.task == task && !matches!(current.step, Step::LevelRequired(_)))
        {
            return Err(RuleError::TaskUnavailable);
        }
        state.tracked = task;
        Ok(())
    }

    /// Apply only to the caller's working state. The adapter owns allocation and
    /// persistence of acceptance IDs and any request replay handling.
    pub(crate) fn accept(
        &self,
        state: &mut MainlineState,
        facts: &CharacterFacts<'_>,
        task: TaskId,
        acceptance: AcceptanceId,
        npc: Option<NpcEligibility>,
    ) -> Result<(), RuleError> {
        let view = self.view(state, facts)?;
        if state.records.iter().any(|record| record.task == task) {
            return Err(RuleError::AlreadyAccepted);
        }
        let MainlineView::Current(current) = view else {
            return Err(RuleError::TaskUnavailable);
        };
        if current.task != task {
            return Err(RuleError::TaskUnavailable);
        }
        match current.step {
            Step::Accept(AcceptAt::List, _) if npc.is_none() => {}
            Step::Accept(AcceptAt::Npc(placement), _) => facts.check_npc(placement, npc)?,
            Step::Accept(AcceptAt::List, _) => return Err(RuleError::WrongNpc),
            Step::LevelRequired(_) => return Err(RuleError::LevelRequired),
            Step::Clear(_) | Step::Submit(..) => return Err(RuleError::TaskUnavailable),
        }
        if state.records.iter().any(|record| record.acceptance == acceptance) {
            return Err(RuleError::DuplicateAcceptance);
        }
        state.records.push(TaskRecord { task, acceptance, submitted: false });
        Ok(())
    }

    /// Returns a proposed write, not an acknowledgement. Commit its next state,
    /// reward and success record atomically against the original state; only
    /// publish the next state once that commit has succeeded.
    pub(crate) fn submit(
        &self,
        state: &MainlineState,
        facts: &CharacterFacts<'_>,
        task: TaskId,
        acceptance: AcceptanceId,
        npc: NpcEligibility,
    ) -> Result<Submission, RuleError> {
        let view = self.view(state, facts)?;
        let record = state.records.iter().find(|record| record.task == task)
            .ok_or(RuleError::NotAccepted)?;
        if record.acceptance != acceptance {
            return Err(RuleError::WrongAcceptance);
        }
        if record.submitted {
            return Err(RuleError::AlreadySubmitted);
        }
        let MainlineView::Current(current) = view else {
            return Err(RuleError::TaskUnavailable);
        };
        let Step::Submit(placement, _) = current.step else {
            return Err(RuleError::GoalIncomplete);
        };
        facts.check_npc(placement, Some(npc))?;
        let mut next = state.clone();
        // A restored or created state contains at most one unsubmitted record, at its tail.
        next.records.last_mut().expect("active mainline record").submitted = true;
        next.tracked = None;
        Ok(Submission { next, reward: current.reward })
    }

    fn current_rule(&self, state: &MainlineState) -> Option<&TaskRule> {
        let index = if state.active().is_some() {
            state.records.len() - 1
        } else {
            state.records.len()
        };
        self.tasks.get(index)
    }

    fn check_context(
        &self,
        state: &MainlineState,
        facts: &CharacterFacts<'_>,
    ) -> Result<(), RuleError> {
        ensure_version(self.version, state.version)?;
        if state.character != facts.character {
            return Err(RuleError::WrongCharacter);
        }
        Ok(())
    }
}

fn ensure_version(expected: RuleVersion, actual: RuleVersion) -> Result<(), RuleError> {
    if expected != actual {
        return Err(RuleError::RuleVersionMismatch);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MainlineState {
    character: CharacterId,
    version: RuleVersion,
    records: Vec<TaskRecord>,
    tracked: Option<TaskId>,
}

impl MainlineState {
    fn active(&self) -> Option<&TaskRecord> {
        self.records.last().filter(|record| !record.submitted)
    }

    pub(crate) fn snapshot(&self) -> (CharacterId, RuleVersion, &[TaskRecord], Option<TaskId>) {
        (self.character, self.version, &self.records, self.tracked)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TaskRecord {
    pub task: TaskId,
    pub acceptance: AcceptanceId,
    pub submitted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PersonalClear {
    pub character: CharacterId,
    pub target: CopyTarget,
}

pub(crate) struct CharacterFacts<'a> {
    pub character: CharacterId,
    pub level: NonZeroU32,
    /// Only durable, effective personal clears. No party result or practice evidence.
    pub clears: &'a HashSet<PersonalClear>,
    /// Current authoritative presence, not a client-selected scene or stale binding.
    pub town: Option<TownPresence>,
}

impl CharacterFacts<'_> {
    fn has_clear(&self, target: CopyTarget) -> bool {
        self.clears.contains(&PersonalClear { character: self.character, target })
    }

    fn check_npc(
        &self,
        placement: NpcPlacement,
        proof: Option<NpcEligibility>,
    ) -> Result<(), RuleError> {
        let Some(proof) = proof else {
            return Err(RuleError::WrongNpc);
        };
        if proof.placement != placement
            || proof.presence.character != self.character
            || self.town != Some(proof.presence)
        {
            return Err(RuleError::WrongNpc);
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MainlineView<'a> {
    Current(TaskView<'a>),
    EndOfRelease,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TaskView<'a> {
    pub task: TaskId,
    pub title: &'a str,
    pub step: Step<'a>,
    pub reward: Reward,
    pub tracked: bool,
    pub rule_version: RuleVersion,
    pub acceptance: Option<AcceptanceId>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step<'a> {
    LevelRequired(NonZeroU32),
    Accept(AcceptAt, &'a Dialogue),
    Clear(CopyTarget),
    Submit(NpcPlacement, &'a Dialogue),
}

#[derive(Debug)]
pub(crate) struct Submission {
    pub next: MainlineState,
    pub reward: Reward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuleError {
    WrongCharacter,
    WrongNpc,
    RuleVersionMismatch,
    InvalidState,
    LevelRequired,
    TaskUnavailable,
    AlreadyAccepted,
    DuplicateAcceptance,
    NotAccepted,
    WrongAcceptance,
    AlreadySubmitted,
    GoalIncomplete,
}

impl TaskRule {
    fn parse(row: Table) -> Result<Self> {
        fields(&row, &["id", "previousTaskId", "title", "accept", "objective", "submit", "reward"])?;
        let previous = match row.raw_get::<Value>("previousTaskId")? {
            Value::Nil => None,
            value => Some(TaskId(positive_value(value, "previousTaskId")?)),
        };
        let accept = subtable(&row, "accept")?;
        let accept_at = match text(&accept, "kind")?.as_str() {
            "List" => {
                fields(&accept, &["kind", "text", "confirm"])?;
                AcceptAt::List
            }
            "Npc" => {
                fields(&accept, &["kind", "townId", "placementSlot", "npcId", "text", "confirm"])?;
                AcceptAt::Npc(placement(&accept)?)
            }
            kind => bail!("unknown mainline accept kind {kind}"),
        };
        let objective = subtable(&row, "objective")?;
        let goal = match text(&objective, "kind")?.as_str() {
            "None" => {
                fields(&objective, &["kind"])?;
                Goal::None
            }
            "Cleared" => {
                fields(&objective, &["kind", "copyId", "difficulty"])?;
                ensure!(text(&objective, "difficulty")? == "Normal", "mainline clear target must use Normal difficulty");
                let copy = i32::try_from(positive(&objective, "copyId")?.get())
                    .context("mainline copyId is outside int32")?;
                Goal::Cleared(CopyTarget { copy: CopyId(copy), difficulty: Difficulty::Normal })
            }
            kind => bail!("unknown mainline objective kind {kind}"),
        };
        let submit = subtable(&row, "submit")?;
        fields(&submit, &["townId", "placementSlot", "npcId", "text", "confirm"])?;
        let reward = subtable(&row, "reward")?;
        let reward = match text(&reward, "kind")?.as_str() {
            "None" => {
                fields(&reward, &["kind"])?;
                Reward::None
            }
            "CharacterExp" => {
                fields(&reward, &["kind", "amount"])?;
                Reward::CharacterExp(positive(&reward, "amount")?)
            }
            kind => bail!("unknown mainline reward kind {kind}"),
        };
        Ok(Self {
            id: TaskId(positive(&row, "id")?),
            previous,
            title: text(&row, "title")?,
            accept_at,
            accept_dialogue: dialogue(&accept)?,
            goal,
            submit_at: placement(&submit)?,
            submit_dialogue: dialogue(&submit)?,
            reward,
        })
    }
}

fn fields(table: &Table, allowed: &[&str]) -> Result<()> {
    for pair in table.pairs::<Value, Value>() {
        let (key, _) = pair?;
        let Value::String(key) = key else {
            bail!("expected a string mainline field name");
        };
        let key = key.to_str()?;
        ensure!(allowed.contains(&&*key), "unknown mainline field {key}");
    }
    Ok(())
}

fn subtable(row: &Table, field: &str) -> Result<Table> {
    row.raw_get::<Table>(field).with_context(|| format!("expected table in {field}"))
}

fn text(row: &Table, field: &str) -> Result<String> {
    let Value::String(value) = row.raw_get::<Value>(field)? else {
        bail!("expected string in {field}");
    };
    let value = value.to_str()?;
    ensure!(!value.trim().is_empty(), "empty mainline field {field}");
    Ok(value.to_string())
}

fn positive(row: &Table, field: &str) -> Result<NonZeroU32> {
    positive_value(row.raw_get::<Value>(field)?, field)
}

fn positive_value(value: Value, field: &str) -> Result<NonZeroU32> {
    let Value::Integer(value) = value else {
        bail!("expected positive integer in {field}");
    };
    u32::try_from(value).ok().and_then(NonZeroU32::new)
        .with_context(|| format!("expected positive uint32 in {field}"))
}

fn placement(row: &Table) -> Result<NpcPlacement> {
    Ok(NpcPlacement {
        town_id: positive(row, "townId")?,
        slot: positive(row, "placementSlot")?,
        npc_id: NpcId(positive(row, "npcId")?),
    })
}

fn dialogue(row: &Table) -> Result<Dialogue> {
    Ok(Dialogue { text: text(row, "text")?, confirm: text(row, "confirm")? })
}

#[cfg(test)]
pub(crate) mod progression_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: &str = r#"
        return {
            ruleVersion=1, minLevel=1, interaction={maxDeltaX=100,maxDeltaZ=40},
            tasks={
                {id=7, title="Report", accept={kind="List",text="Report",confirm="Accept"},
                 objective={kind="None"},
                 submit={townId=41,placementSlot=1,npcId=4,text="Report",confirm="Submit"},
                 reward={kind="None"}},
                {id=3, previousTaskId=7, title="Scout",
                 accept={kind="Npc",townId=41,placementSlot=1,npcId=4,text="Scout",confirm="Accept"},
                 objective={kind="Cleared",copyId=102,difficulty="Normal"},
                 submit={townId=41,placementSlot=1,npcId=4,text="Return",confirm="Submit"},
                 reward={kind="CharacterExp",amount=1000}},
            },
        }
    "#;

    fn nz(value: u32) -> NonZeroU32 {
        NonZeroU32::new(value).unwrap()
    }

    fn acceptance(value: u64) -> AcceptanceId {
        AcceptanceId(NonZeroU64::new(value).unwrap())
    }

    fn parse(source: &str) -> Result<MainlineRules> {
        let lua = mlua::Lua::new();
        MainlineRules::parse(lua.load(source).eval()?)
    }

    #[test]
    fn rejects_missing_mixed_and_broken_rules() {
        assert!(parse(RULES).is_ok());
        for (from, to) in [
            ("amount=1000", "amount='1000'"),
            ("amount=1000", "amount=0"),
            ("previousTaskId=7", "previousTaskId=3"),
            ("id=3", "id=7"),
            ("kind=\"None\"", "kind=\"None\",amount=1"),
            ("difficulty=\"Normal\"", "difficulty=\"Hard\""),
            ("npcId=4,", ""),
        ] {
            assert!(parse(&RULES.replace(from, to)).is_err(), "accepted {to}");
        }
    }

    #[test]
    fn tutorial_and_early_clear_require_separate_confirmations() {
        let rules = parse(RULES).unwrap();
        let character = CharacterId(31);
        let town = TownPresence {
            character,
            town_id: nz(41),
            instance_id: 2,
            scene_id: 3,
            enter_id: NonZeroU64::new(5).unwrap(),
        };
        let placement = NpcPlacement { town_id: town.town_id, slot: nz(1), npc_id: NpcId(nz(4)) };
        let proof = || NpcEligibility::from_town(placement, town).unwrap();
        let target = CopyTarget { copy: CopyId(102), difficulty: Difficulty::Normal };
        let report = TaskId(nz(7));
        let scout = TaskId(nz(3));
        let clears = HashSet::from([PersonalClear { character, target }]);
        let wrong_clears = HashSet::from([
            PersonalClear { character: CharacterId(32), target },
            PersonalClear { character, target: CopyTarget { difficulty: Difficulty::Hard, ..target } },
            PersonalClear { character, target: CopyTarget { copy: CopyId(101), ..target } },
        ]);
        let mut facts = CharacterFacts { character, level: nz(1), clears: &clears, town: None };
        let mut state = rules.start(character);
        assert_eq!(rules.accept(&mut state, &facts, scout, acceptance(2), Some(proof())), Err(RuleError::TaskUnavailable));
        rules.accept(&mut state, &facts, report, acceptance(1), None).unwrap();
        rules.track(&mut state, &facts, Some(report)).unwrap();
        assert!(matches!(rules.view(&state, &facts), Ok(MainlineView::Current(TaskView { step: Step::Submit(..), tracked: true, .. }))));
        assert_eq!(rules.submit(&state, &facts, report, acceptance(1), proof()).unwrap_err(), RuleError::WrongNpc);
        facts.town = Some(town);
        let replacement = NpcEligibility::from_town(
            NpcPlacement { npc_id: NpcId(nz(5)), ..placement }, town,
        ).unwrap();
        assert_eq!(rules.submit(&state, &facts, report, acceptance(1), replacement).unwrap_err(), RuleError::WrongNpc);
        let submitted = rules.submit(&state, &facts, report, acceptance(1), proof()).unwrap();
        assert_eq!(submitted.reward, Reward::None);
        state = submitted.next;
        assert!(matches!(rules.view(&state, &facts), Ok(MainlineView::Current(TaskView { step: Step::Accept(AcceptAt::Npc(_), _), tracked: false, .. }))));
        let stale = NpcEligibility::from_town(placement, TownPresence {
            enter_id: NonZeroU64::new(4).unwrap(), ..town
        });
        assert_eq!(rules.accept(&mut state, &facts, scout, acceptance(2), stale), Err(RuleError::WrongNpc));
        rules.accept(&mut state, &facts, scout, acceptance(2), Some(proof())).unwrap();
        facts.clears = &wrong_clears;
        assert_eq!(rules.submit(&state, &facts, scout, acceptance(2), proof()).unwrap_err(), RuleError::GoalIncomplete);
        facts.clears = &clears;
        let submitted = rules.submit(&state, &facts, scout, acceptance(2), proof()).unwrap();
        assert_eq!(submitted.reward, Reward::CharacterExp(nz(1000)));
        assert_eq!(rules.view(&submitted.next, &facts).unwrap(), MainlineView::EndOfRelease);
        assert_eq!(rules.submit(&submitted.next, &facts, scout, acceptance(2), proof()).unwrap_err(), RuleError::AlreadySubmitted);
    }

    #[test]
    fn interaction_bounds_are_passed_to_town_without_position_calculation() {
        let range = parse(RULES).unwrap().interaction();
        assert_eq!((range.max_delta_x, range.max_delta_z), (nz(100), nz(40)));
    }
}
