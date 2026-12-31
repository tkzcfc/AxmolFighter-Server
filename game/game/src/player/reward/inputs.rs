//! Unpublished input contract, not a Game startup table. The trusted adapter
//! supplies independently authenticated Lua sources from the original release,
//! never paths, prices or descriptors selected by a client or Battle result.
//! The external manifest binds the release fingerprint and input digest (not
//! self-referential hashes embedded in the Lua). Each chunk returns one table:
//! - `{releaseVersion, thresholds = {{level, requiredExp}, ...}}`
//! - `{releaseVersion, copyId, difficulty, rewardId,
//!     lines = {{lineId, kind = "CharacterExp", characterExp}}}` per target.
//! No approved maximum level or item source exists in this contract.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::num::NonZeroU32;

use anyhow::{Context, Result, bail, ensure};
use mlua::{ChunkMode, Lua, Table, Value};

use super::ExperienceOrder;
use crate::domain::phase_one_evidence::{PendingSettlement, ReleaseVersion};
use crate::player::experience::{Level, LevelCap, LevelThreshold, ThresholdCurve};
use crate::tables::{CopyTarget, Difficulty, PhaseOnePve};

#[derive(Debug, Clone, Copy)]
struct FixedLine {
    reward: NonZeroU32,
    line: NonZeroU32,
    amount: NonZeroU32,
}

/// Keep failures per source. An invalid or duplicate target cannot fall back to
/// the first parsed price, or prevent an unrelated order from being resolved.
pub(crate) struct RewardInputs {
    release: ReleaseVersion,
    digest: [u8; 32],
    thresholds: Result<ThresholdCurve>,
    fixed: HashMap<CopyTarget, Result<FixedLine>>,
}

impl RewardInputs {
    pub(crate) fn load<'a>(
        release: ReleaseVersion,
        digest: [u8; 32],
        rules: &PhaseOnePve,
        thresholds: Option<&str>,
        sources: impl IntoIterator<Item = (CopyTarget, &'a str)>,
    ) -> Result<Self> {
        ensure!(release.fingerprint != [0; 32] && digest != [0; 32], "missing XP input binding");
        i64::try_from(release.version.get()).context("XP release exceeds BIGINT")?;
        let thresholds = thresholds.context("missing character XP thresholds")
            .and_then(|source| parse_curve(source, release));
        let mut fixed = HashMap::new();
        for (target, source) in sources {
            match fixed.entry(target) {
                Entry::Vacant(slot) => {
                    slot.insert(parse_fixed(source, release, rules, target));
                }
                Entry::Occupied(mut slot) => {
                    *slot.get_mut() = Err(anyhow::anyhow!("duplicate fixed XP source for {target:?}"));
                }
            }
        }
        // A shared catalog ID may be referenced twice, but not with two definitions.
        let mut definitions = HashMap::new();
        let mut conflicts = std::collections::HashSet::new();
        for line in fixed.values().filter_map(|result| result.as_ref().ok()) {
            let content = (line.line, line.amount);
            if definitions.insert(line.reward, content).is_some_and(|old| old != content) {
                conflicts.insert(line.reward);
            }
        }
        for entry in fixed.values_mut() {
            if entry.as_ref().is_ok_and(|line| conflicts.contains(&line.reward)) {
                *entry = Err(anyhow::anyhow!("conflicting fixed XP catalog definitions"));
            }
        }
        Ok(Self { release, digest, thresholds, fixed })
    }

    pub(crate) fn curve(&self, release: ReleaseVersion, digest: [u8; 32]) -> Result<&ThresholdCurve> {
        ensure!(self.release == release && self.digest == digest, "wrong XP curve binding");
        self.thresholds.as_ref().map_err(|error| anyhow::anyhow!("invalid XP curve: {error:#}"))
    }

    pub(crate) fn fixed_order(&self, pending: &PendingSettlement) -> Result<ExperienceOrder> {
        let progress = pending.progress();
        let (run, seat, frame) = progress.parts();
        let admission = progress.admission();
        let seal = pending.seal().original();
        ensure!(admission.binding == run && run.release == self.release
            && admission.inputs_digest == self.digest && seal.binding == run
            && seal.fact.seat == seat && seal.fact.frame >= frame,
            "fixed XP inputs do not match original admission and seal");
        let line = self.fixed.get(&run.target).context("missing original fixed XP source")?
            .as_ref().map_err(|error| anyhow::anyhow!("invalid fixed XP source: {error:#}"))?;
        Ok(ExperienceOrder::dungeon_fixed(
            seat.character, run.key, run.release.version, line.reward, line.line, line.amount,
        )?)
    }
}

fn root(lua: &Lua, source: &str, name: &str, release: ReleaseVersion) -> Result<Table> {
    let values = lua.load(source).set_name(name).set_mode(ChunkMode::Text)
        .set_environment(lua.create_table()?).eval::<mlua::MultiValue>()?;
    ensure!(values.len() == 1, "expected one XP source table");
    let Some(Value::Table(table)) = values.into_iter().next() else { bail!("invalid XP source") };
    ensure!(positive(&table, "releaseVersion")? == i64::try_from(release.version.get())?,
        "wrong XP source release");
    Ok(table)
}

fn fields(table: &Table, names: &[&str]) -> Result<()> {
    ensure!(table.metatable().is_none(), "unexpected XP table metatable");
    for pair in table.pairs::<Value, Value>() {
        let (Value::String(key), _) = pair? else { bail!("invalid XP field key") };
        let name = key.to_str()?;
        ensure!(names.contains(&name.as_ref()), "unknown XP field {key:?}");
    }
    Ok(())
}

fn positive(table: &Table, key: &str) -> Result<i64> {
    let Value::Integer(value) = table.raw_get::<Value>(key)? else { bail!("expected integer {key}") };
    ensure!(value > 0, "expected positive {key}");
    Ok(value)
}

fn token(table: &Table, key: &str, expected: &str) -> Result<()> {
    let Value::String(value) = table.raw_get::<Value>(key)? else { bail!("expected string {key}") };
    ensure!(&*value.to_str()? == expected, "unexpected {key}");
    Ok(())
}

fn rows(root: &Table, key: &str) -> Result<Vec<Table>> {
    let list = root.raw_get::<Table>(key)?;
    let count = list.raw_len();
    ensure!(list.metatable().is_none() && count > 0, "invalid or empty {key}");
    for pair in list.pairs::<Value, Value>() {
        let (index, _) = pair?;
        ensure!(matches!(index, Value::Integer(n) if usize::try_from(n).is_ok_and(|i| (1..=count).contains(&i))),
            "non-array {key} input");
    }
    (1..=count).map(|i| list.raw_get::<Table>(i).context("missing XP row")).collect()
}

fn parse_curve(source: &str, release: ReleaseVersion) -> Result<ThresholdCurve> {
    let lua = Lua::new();
    let table = root(&lua, source, "character XP inputs", release)?;
    fields(&table, &["releaseVersion", "thresholds"])?;
    let mut thresholds = Vec::new();
    for row in rows(&table, "thresholds")? {
        fields(&row, &["level", "requiredExp"])?;
        thresholds.push((
            Level::new(i32::try_from(positive(&row, "level")?)?)?,
            LevelThreshold::new(positive(&row, "requiredExp")?)?,
        ));
    }
    Ok(ThresholdCurve::new(thresholds, LevelCap::Uncapped)?)
}

fn parse_fixed(
    source: &str,
    release: ReleaseVersion,
    rules: &PhaseOnePve,
    expected: CopyTarget,
) -> Result<FixedLine> {
    ensure!(expected.difficulty == Difficulty::Normal && rules.contains(expected),
        "unpublished fixed XP target");
    let lua = Lua::new();
    let table = root(&lua, source, "fixed dungeon XP inputs", release)?;
    fields(&table, &["releaseVersion", "copyId", "difficulty", "rewardId", "lines"])?;
    ensure!(positive(&table, "copyId")? == i64::from(expected.copy.0), "wrong fixed XP target");
    token(&table, "difficulty", "Normal")?;
    let lines = rows(&table, "lines")?;
    let [line] = lines.as_slice() else { bail!("expected exactly one fixed XP line") };
    fields(line, &["lineId", "kind", "characterExp"])?;
    token(line, "kind", "CharacterExp")?;
    Ok(FixedLine {
        reward: NonZeroU32::try_from(u32::try_from(positive(&table, "rewardId")?)?)?,
        line: NonZeroU32::try_from(u32::try_from(positive(line, "lineId")?)?)?,
        amount: NonZeroU32::try_from(u32::try_from(positive(line, "characterExp")?)?)?,
    })
}
