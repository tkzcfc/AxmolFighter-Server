//! Early PvE admission and progress depend on the validated dungeon route and
//! durable personal clears, not legacy Stage rewards or volatile battle results.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail, ensure};
use mlua::{Table, Value};

use super::{CopyId, DungeonCatalog, RoomId, StageId, number};

/// Domain identity only; no wire or storage discriminant is defined here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Difficulty {
    Normal,
    Hard,
    Hell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CopyTarget {
    pub copy: CopyId,
    pub difficulty: Difficulty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PhaseOneEntry {
    pub stage: StageId,
    pub first_room: RoomId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PhaseOneAccess {
    /// Outside this rule set, not a verdict about ordinary dungeon entry.
    NotConfigured,
    NeedsClear(CopyTarget),
    Open(PhaseOneEntry),
}

#[derive(Debug)]
struct Rule {
    entry: PhaseOneEntry,
    prerequisite: Option<CopyTarget>,
}

#[derive(Debug)]
pub(crate) struct PhaseOnePve(HashMap<CopyTarget, Rule>);

impl PhaseOnePve {
    pub(in crate::tables) fn parse(rows: &[Table], catalog: &DungeonCatalog) -> Result<Self> {
        ensure!(!rows.is_empty(), "pve_first_steps must not be empty");
        let mut rules = HashMap::new();
        for (index, row) in rows.iter().enumerate() {
            let (target, rule) = parse_rule(row, catalog)
                .with_context(|| format!("pve_first_steps row {}", index + 1))?;
            ensure!(
                rules.insert(target, rule).is_none(),
                "duplicate phase-one target {target:?}"
            );
        }
        validate_prerequisites(&rules)?;
        Ok(Self(rules))
    }

    /// Shared reference check for features such as mainline clear objectives.
    pub(crate) fn contains(&self, target: CopyTarget) -> bool {
        self.0.contains_key(&target)
    }

    /// The supplied predicate must query effective, durable personal clears for
    /// the exact original character and target. This neither records a clear nor
    /// grants a reward, and is not a replacement for legacy entry validation.
    pub(crate) fn access(
        &self,
        original_character: i64,
        target: CopyTarget,
        has_effective_clear: impl FnOnce(i64, CopyTarget) -> bool,
    ) -> PhaseOneAccess {
        let Some(rule) = self.0.get(&target) else {
            return PhaseOneAccess::NotConfigured;
        };
        if let Some(required) = rule.prerequisite
            && !has_effective_clear(original_character, required)
        {
            return PhaseOneAccess::NeedsClear(required);
        }
        PhaseOneAccess::Open(rule.entry)
    }
}

fn parse_rule(row: &Table, catalog: &DungeonCatalog) -> Result<(CopyTarget, Rule)> {
    fields(row, &["copyId", "difficulty", "stageId", "firstRoomId", "prerequisite"])?;
    let target = CopyTarget {
        copy: CopyId(positive(row, "copyId")?),
        difficulty: Difficulty::parse_source(row)?,
    };
    ensure!(target.difficulty == Difficulty::Normal, "phase-one only supports Normal difficulty");

    let stage = StageId(positive(row, "stageId")?);
    let first_room = RoomId(positive(row, "firstRoomId")?);
    let catalog_entry = catalog
        .entry(target.copy)
        .with_context(|| format!("phase-one target {target:?} is not a visible dungeon"))?;
    ensure!(
        (stage, first_room) == (catalog_entry.stage, catalog_entry.first_room),
        "phase-one target {target:?} does not match its catalog stage and first room"
    );

    let prerequisite: Table = row.raw_get("prerequisite").context("expected prerequisite table")?;
    let kind = text(&prerequisite, "kind")?;
    let prerequisite = match &*kind.to_str()? {
        "None" => {
            fields(&prerequisite, &["kind"])?;
            None
        }
        "SameDifficultyClear" => {
            fields(&prerequisite, &["kind", "copyId"])?;
            Some(CopyTarget {
                copy: CopyId(positive(&prerequisite, "copyId")?),
                difficulty: target.difficulty,
            })
        }
        kind => bail!("unknown phase-one prerequisite kind {kind}"),
    };
    Ok((target, Rule { entry: PhaseOneEntry { stage, first_room }, prerequisite }))
}

fn validate_prerequisites(rules: &HashMap<CopyTarget, Rule>) -> Result<()> {
    let mut validated = HashSet::new();
    for &target in rules.keys() {
        let mut path = HashSet::new();
        let mut next = Some(target);
        while let Some(current) = next {
            if validated.contains(&current) {
                break;
            }
            ensure!(path.insert(current), "cyclic phase-one prerequisite at {current:?}");
            next = rules
                .get(&current)
                .with_context(|| format!("unconfigured phase-one prerequisite {current:?}"))?
                .prerequisite;
        }
        validated.extend(path);
    }
    Ok(())
}

impl Difficulty {
    fn parse_source(row: &Table) -> Result<Self> {
        let value = text(row, "difficulty")?;
        match &*value.to_str()? {
            "Normal" => Ok(Self::Normal),
            "Hard" => Ok(Self::Hard),
            "Hell" => Ok(Self::Hell),
            value => bail!("unknown dungeon difficulty {value}"),
        }
    }
}

fn fields(row: &Table, allowed: &[&str]) -> Result<()> {
    for pair in row.pairs::<Value, Value>() {
        let (Value::String(key), _) = pair? else {
            bail!("expected a string phase-one field name");
        };
        let name = key.to_str()?;
        ensure!(allowed.contains(&&*name), "unknown phase-one field {name}");
    }
    Ok(())
}

fn text(row: &Table, name: &str) -> Result<mlua::String> {
    let Value::String(text) = row.raw_get(name)? else {
        bail!("expected string in {name}");
    };
    Ok(text)
}

fn positive(row: &Table, name: &str) -> Result<i32> {
    let value = number(row, name)?;
    ensure!(value > 0, "expected positive {name}");
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use mlua::Lua;

    use super::*;
    use crate::tables::{eval_rows, read_rows};

    const RULES: &str = r#"{
        {copyId=101,difficulty="Normal",stageId=7,firstRoomId=3,prerequisite={kind="None"}},
        {copyId=102,difficulty="Normal",stageId=8,firstRoomId=3,
         prerequisite={kind="SameDifficultyClear",copyId=101}},
    }"#;
    const STAGES: &str = "{{id=7,roomId=3},{id=8,roomId=3}}";

    fn normal(copy: i32) -> CopyTarget {
        CopyTarget { copy: CopyId(copy), difficulty: Difficulty::Normal }
    }

    fn parse(rules: &str, stages: &str) -> Result<PhaseOnePve> {
        let lua = Lua::new();
        let rows = |source: &str| read_rows(&lua.load(source).eval()?);
        let chapters = rows("{{id=1,isHide=0,mainCopys={101,102,205}},{id=2,isHide=1,mainCopys={103}}}")?;
        let copies = rows("{{id=101,stageId=7},{id=102,stageId=8},{id=103,stageId=7},{id=205,stageId=7}}")?;
        let stages = rows(stages)?;
        let catalog = DungeonCatalog::parse(&chapters, &copies, &stages)?;
        PhaseOnePve::parse(&rows(rules)?, &catalog)
    }

    #[test]
    fn requires_effective_clear_for_original_character_and_exact_difficulty() {
        let pve = parse(RULES, STAGES).unwrap();
        let first = normal(101);
        let second = normal(102);
        let hard_first = CopyTarget { difficulty: Difficulty::Hard, ..first };
        let facts = HashSet::from([(71, first), (72, hard_first), (72, second)]);
        let has_clear = |character, target| facts.contains(&(character, target));
        assert_eq!(
            pve.access(72, first, |_, _| panic!("first target must not query clears")),
            PhaseOneAccess::Open(PhaseOneEntry { stage: StageId(7), first_room: RoomId(3) })
        );
        assert_eq!(pve.access(72, second, has_clear), PhaseOneAccess::NeedsClear(first));
        assert_eq!(
            pve.access(71, second, has_clear),
            PhaseOneAccess::Open(PhaseOneEntry { stage: StageId(8), first_room: RoomId(3) })
        );
        for target in [hard_first, normal(205)] {
            assert!(!pve.contains(target));
            assert_eq!(
                pve.access(71, target, |_, _| panic!("unconfigured target must not query clears")),
                PhaseOneAccess::NotConfigured
            );
        }
    }

    #[test]
    fn missing_or_changed_legacy_stage_rewards_do_not_affect_progression() {
        for stages in [
            STAGES,
            "{{id=7,roomId=3,exp=11,coin=2},{id=8,roomId=3,exp=15,coin=8}}",
            "{{id=7,roomId=3,coin=9},{id=8,roomId=3,exp=1}}",
        ] {
            let pve = parse(RULES, stages).unwrap();
            let first = normal(101);
            let second = normal(102);
            assert!(pve.contains(first) && pve.contains(second));
            assert_eq!(
                pve.access(71, first, |_, _| false),
                PhaseOneAccess::Open(PhaseOneEntry { stage: StageId(7), first_room: RoomId(3) })
            );
            assert_eq!(pve.access(71, second, |_, _| false), PhaseOneAccess::NeedsClear(first));
            assert_eq!(
                pve.access(71, second, |owner, target| owner == 71 && target == first),
                PhaseOneAccess::Open(PhaseOneEntry { stage: StageId(8), first_room: RoomId(3) })
            );
        }
    }

    #[test]
    fn rejects_malformed_rows_and_invalid_references() {
        assert!(parse(RULES, STAGES).is_ok());
        for (from, to) in [
            ("difficulty=\"Normal\",", ""),
            ("difficulty=\"Normal\"", "difficulty=1"),
            ("difficulty=\"Normal\"", "difficulty=\"Hard\""),
            ("copyId=101,difficulty", "copyId='101',difficulty"),
            ("copyId=101,difficulty", "copyId=103,difficulty"),
            ("stageId=8", "stageId=7"), // Shared first room cannot hide the wrong Stage.
            ("firstRoomId=3", "firstRoomId=4"),
            ("stageId=7,", "stageId=7,exp=11,"),
            ("stageId=7,", "stageId=7,coin=2,"),
            ("kind=\"None\"", "kind=\"None\",copyId=101"),
            ("kind=\"None\"", "kind=\"SameDifficultyClear\",copyId=102"),
            ("kind=\"SameDifficultyClear\",copyId=101", "kind=\"SameDifficultyClear\",copyId=205"),
            ("kind=\"SameDifficultyClear\",copyId=101", "kind=\"SameDifficultyClear\",copyId=102"),
            ("copyId=102,difficulty=\"Normal\",stageId=8", "copyId=101,difficulty=\"Normal\",stageId=7"),
        ] {
            assert!(parse(&RULES.replace(from, to), STAGES).is_err(), "accepted {to}");
        }
        for invalid_stages in [
            "{{id=7,roomId=3}}",
            "{{id=7,roomId=3},{id=8,roomId=4}}",
            "{{id=7,roomId=3},{id=8,roomId=0}}",
        ] {
            assert!(parse(RULES, invalid_stages).is_err());
        }
        assert!(parse("{}", STAGES).is_err());
    }

    #[test]
    fn repository_starts_with_only_normal_101_and_102_and_validated_routes() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
        let lua = Lua::new();
        let rows = |name| eval_rows(&lua, &dir, name).unwrap();
        let catalog = DungeonCatalog::parse(&rows("chapter"), &rows("copy"), &rows("stage")).unwrap();
        let pve = PhaseOnePve::parse(&rows("pve_first_steps"), &catalog).unwrap();
        assert_eq!(pve.0.len(), 2);
        assert_eq!(
            pve.access(71, normal(102), |_, _| false),
            PhaseOneAccess::NeedsClear(normal(101))
        );
        for (copy, stage, first_room) in [(101, 40101, 2010101), (102, 40102, 2010201)] {
            let has_clear = |character, target| character == 71 && target == normal(101);
            assert_eq!(
                pve.access(71, normal(copy), has_clear),
                PhaseOneAccess::Open(PhaseOneEntry {
                    stage: StageId(stage), first_room: RoomId(first_room),
                })
            );
        }
    }
}
