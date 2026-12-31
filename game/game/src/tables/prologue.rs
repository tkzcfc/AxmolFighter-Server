use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use mlua::{Lua, Table, Value};
use serde::Deserialize;

use super::selection::SkillId;
use super::{
    CharacterClassId, GameTables, ProfessionId, RoomId, SkillLeafId, dense_len, eval_rows,
    eval_table, integer, number, read_rows,
};
use crate::player::character::prologue::{CreationPolicy, ProloguePresetId};

/// 仅由操作侧指定一对职业和预设。没有此配置段时，候选表本身不构成开放许可。
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrologueConfig {
    enabled: bool,
    base_class: i32,
    preset_id: i32,
}

impl PrologueConfig {
    pub(super) fn resolve(
        self,
        lua: &Lua,
        dir: &Path,
        tables: &GameTables,
        skills: &[Table],
        leaves: &[Table],
    ) -> Result<CreationPolicy> {
        let presets = eval_rows(lua, dir, "prologue_preset")?;
        let policy = self.select(tables, &presets)?;
        let refs = References::load(lua, dir, skills, leaves)?;
        let mut clones = HashSet::new();
        for preset in presets {
            let class = CharacterClassId(number(&preset, "baseClass")?);
            let root = tables.base_profession(class).context("missing base profession")?;
            refs.validate_preset(lua, tables, root, &preset, &mut clones)
                .with_context(|| format!("invalid prologue for class {}", class.0))?;
        }
        Ok(policy)
    }

    fn select(self, tables: &GameTables, presets: &[Table]) -> Result<CreationPolicy> {
        let class = CharacterClassId(self.base_class);
        let preset_id = ProloguePresetId::new(self.preset_id).context("invalid prologue preset_id")?;
        let mut ids = HashSet::new();
        let mut candidates = HashMap::new();
        for row in presets {
            fields(row, &["id", "baseClass", "basicSkills", "stages", "ultimate"])?;
            let id = positive(row, "id")?;
            let base = CharacterClassId(positive(row, "baseClass")?);
            ensure!(ids.insert(id), "duplicate prologue preset {id}");
            ensure!(tables.creation_enabled(base), "unavailable creation class {}", base.0);
            ensure!(candidates.insert(base, id).is_none(), "ambiguous prologue class {}", base.0);
        }
        ensure!(candidates.get(&class) == Some(&self.preset_id), "unmatched prologue class and preset");
        Ok(if self.enabled {
            CreationPolicy::EnabledFor { class, preset_id }
        } else {
            CreationPolicy::Disabled
        })
    }
}

// 仅用于启动校验。运行时只保留已确认的策略，不携带 Lua 或地图数据。
struct References {
    map_dir: std::path::PathBuf,
    maps: HashSet<String>,
    rooms: HashMap<i32, Table>,
    portals: HashSet<i32>,
    roles: HashSet<i32>,
    skills: HashMap<SkillId, Table>,
    base_leaves: HashSet<SkillLeafId>,
    formal_skills: HashSet<SkillId>,
}

impl References {
    fn load(lua: &Lua, dir: &Path, skills: &[Table], leaves: &[Table]) -> Result<Self> {
        let map_dir = dir.join("../map_source");
        let mut maps = HashSet::new();
        for row in eval_rows(lua, &map_dir, "maps")? {
            let key = text(row.raw_get("mapKey")?)?;
            ensure!(maps.insert(key.clone()), "duplicate map key {key}");
        }
        let roles: HashSet<_> = index(lua, dir, "role")?.into_keys().collect();
        let mut players = HashSet::new();
        for row in eval_rows(lua, dir, "create_role")? {
            if matches!(row.raw_get::<Value>("enabled")?, Value::Boolean(true)) {
                let role = positive(&row, "roleId")?;
                ensure!(roles.contains(&role) && players.insert(role), "missing or ambiguous player role {role}");
            }
        }
        let mut base_leaves = HashSet::new();
        let mut formal_skills = HashSet::new();
        for row in leaves {
            formal_skills.insert(SkillId(number(row, "skillId")?));
            if matches!(row.raw_get::<Value>("baseSkill")?, Value::Boolean(true)) {
                base_leaves.insert(SkillLeafId(positive(row, "id")?));
            }
        }
        Ok(Self {
            map_dir,
            maps,
            rooms: index(lua, dir, "room")?,
            portals: index(lua, dir, "portal")?.into_keys().collect(),
            roles,
            skills: skills.iter().map(|row| Ok((SkillId(positive(row, "id")?), row.clone())))
                .collect::<Result<_>>()?,
            base_leaves,
            formal_skills,
        })
    }

    fn validate_preset(
        &self,
        lua: &Lua,
        tables: &GameTables,
        root: ProfessionId,
        preset: &Table,
        clones: &mut HashSet<SkillId>,
    ) -> Result<()> {
        let slots = tables.default_hotbar_full(root).context("missing default hotbar")?;
        let mut basics = HashSet::new();
        for row in read_rows(&preset.raw_get("basicSkills")?)? {
            let (key, skill) = binding(&row)?;
            let slot = slots.get(hotbar_index(&key)?).context("missing basic slot")?;
            let leaf = SkillLeafId(slot.leaf_id);
            ensure!(self.base_leaves.contains(&leaf) && tables.equippable_skill_id(leaf) == Some(skill),
                "basic skill does not match default hotbar {key}");
            ensure!(basics.insert(key), "duplicate basic skill key");
        }
        let ultimate: Table = preset.raw_get("ultimate")?;
        fields(&ultimate, &["key", "skillId", "sourceSkillId"])?;
        let clone = SkillId(positive(&ultimate, "skillId")?);
        ensure!(text(ultimate.raw_get("key")?)? == "Awaken" && !self.skills.contains_key(&clone)
            && !self.formal_skills.contains(&clone) && clones.insert(clone), "invalid ultimate binding");
        let source = SkillId(positive(&ultimate, "sourceSkillId")?);
        let original = self.skills.get(&source).context("unknown ultimate source")?;
        ensure!(number(original, "ep")? > 0 && number(original, "mp")? == 0
            && number(original, "crystal")? == 0, "invalid ultimate cost");

        let stages = read_rows(&preset.raw_get("stages")?)?;
        ensure!(stages.len() >= 2, "prologue requires at least two rooms");
        let mut visited = HashSet::new();
        let mut used = HashSet::new();
        let mut temporary = None;
        for (i, stage) in stages.iter().enumerate() {
            fields(stage, &["roomId", "ordinaryKeys", "weaponId", "trials"])?;
            let id = positive(stage, "roomId")?;
            ensure!(visited.insert(id), "repeated prologue room {id}");
            let next = stages.get(i + 1).map(|row| positive(row, "roomId").map(RoomId)).transpose()?;
            self.validate_room(lua, RoomId(id), next).with_context(|| format!("room {id}"))?;
            let keys: Table = stage.raw_get("ordinaryKeys")?;
            let mut occupied = HashSet::new();
            for n in 1..=dense_len(&keys)? {
                let key = text(keys.raw_get(n)?)?;
                if basics.contains(&key) {
                    used.insert(key.clone());
                } else {
                    ensure!(matches!(key.as_str(), "Attack" | "Jump" | "Crazy" | "Dodge" | "WeaponSkill"),
                        "unknown or undeclared ordinary key {key}");
                }
                ensure!(occupied.insert(key), "duplicate ordinary key");
            }
            let weapon = number(stage, "weaponId")?;
            ensure!(occupied.contains("WeaponSkill") == (weapon != 0), "weapon key mismatch");
            tables.validate_weapon_selection(root.0, weapon)?;
            if weapon != 0 {
                ensure!(*temporary.get_or_insert(weapon) == weapon, "conflicting temporary weapons");
            }
            let mut trials = HashSet::new();
            for row in read_rows(&stage.raw_get("trials")?)? {
                let (key, skill) = binding(&row)?;
                ensure!(hotbar_index(&key)? < slots.len() && occupied.insert(key)
                    && trials.insert(skill) && !self.formal_skills.contains(&skill), "conflicting trial binding");
                let trial = self.skills.get(&skill).context("unknown trial skill")?;
                ensure!(number(trial, "ep")? == 0 && number(trial, "mp")? == 0
                    && number(trial, "crystal")? == 0, "invalid trial cost");
            }
        }
        ensure!(used == basics, "unused prologue basic skill");
        Ok(())
    }

    fn validate_room(&self, lua: &Lua, id: RoomId, next: Option<RoomId>) -> Result<()> {
        let room = self.rooms.get(&id.0).context("unknown prologue room")?;
        let key = text(room.raw_get("mapKey")?)?;
        ensure!(!key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            && self.maps.contains(&key), "invalid map key {key}");
        let scene = eval_table(lua, &self.map_dir.join("scenes"), &key)?;
        ensure!(text(scene.raw_get("mapKey")?)? == key, "scene map key mismatch");
        let monsters: Table = room.raw_get("monsterIds")?;
        for i in 1..=dense_len(&monsters)? {
            let role = integer(monsters.raw_get(i)?)?;
            ensure!(matches!(role, -1 | 0) || self.roles.contains(&role), "unknown monster {role}");
        }
        validate_route(room, &self.portals, next)
    }
}

fn validate_route(room: &Table, portals: &HashSet<i32>, next: Option<RoomId>) -> Result<()> {
    const NORMAL: i32 = 0;
    const FINAL_BOSS: i32 = 2;
    const TO_ROOM: i32 = 2;
    let kind = number(room, "roomType")?;
    ensure!(kind == if next.is_some() { NORMAL } else { FINAL_BOSS }, "invalid room type");
    let ids: Table = room.raw_get("portalIds")?;
    let slots: Table = room.raw_get("portalSlots")?;
    let types: Table = room.raw_get("portalDestType")?;
    let limits: Table = room.raw_get("portalLimitType")?;
    let targets: Table = room.raw_get("portalDestRoomIds")?;
    let count = dense_len(&ids)?;
    for array in [&slots, &types, &limits, &targets] {
        ensure!(dense_len(array)? == count, "misaligned portal arrays");
    }
    // 多扇门可指向同一后继，但不能分叉、跳房或依赖尚未持有的钥匙等条件。
    let mut occupied = HashSet::new();
    for i in 1..=count {
        let id = integer(ids.raw_get(i)?)?;
        let slot = integer(slots.raw_get(i)?)?;
        let destinations: Table = targets.raw_get(i)?;
        ensure!(dense_len(&destinations)? == 1, "ambiguous portal destinations");
        let dest = integer(destinations.raw_get(1)?)?;
        if id == 0 {
            ensure!(slot == 0 && dest == 0, "unbound portal destination");
            continue;
        }
        ensure!(portals.contains(&id) && integer(types.raw_get(i)?)? == TO_ROOM
            && matches!(integer(limits.raw_get(i)?)?, 0..=2) && next == Some(RoomId(dest)),
            "invalid prologue portal {id} to {dest}");
        ensure!(slot > 0 && occupied.insert(slot), "invalid or duplicate portal slot {slot}");
    }
    ensure!(occupied.is_empty() == next.is_none(), "missing prologue room link");
    Ok(())
}

fn index(lua: &Lua, dir: &Path, name: &str) -> Result<HashMap<i32, Table>> {
    let mut rows = HashMap::new();
    for row in eval_rows(lua, dir, name)? {
        let id = positive(&row, "id")?;
        ensure!(rows.insert(id, row).is_none(), "duplicate {name} id {id}");
    }
    Ok(rows)
}

fn fields(row: &Table, names: &[&str]) -> Result<()> {
    for pair in row.pairs::<Value, Value>() {
        let key = text(pair?.0)?;
        ensure!(names.contains(&key.as_str()), "unexpected prologue field {key}");
    }
    for name in names {
        ensure!(!matches!(row.raw_get::<Value>(*name)?, Value::Nil), "missing prologue field {name}");
    }
    Ok(())
}

fn text(value: Value) -> Result<String> {
    let Value::String(value) = value else { bail!("expected string") };
    Ok(value.to_str()?.to_string())
}

fn positive(row: &Table, name: &str) -> Result<i32> {
    let id = number(row, name)?;
    ensure!(id > 0, "invalid {name}: {id}");
    Ok(id)
}

fn binding(row: &Table) -> Result<(String, SkillId)> {
    fields(row, &["key", "skillId"])?;
    Ok((text(row.raw_get("key")?)?, SkillId(positive(row, "skillId")?)))
}

fn hotbar_index(key: &str) -> Result<usize> {
    const KEYS: [&str; super::HOTBAR_KEY_COUNT as usize] = [
        "Hotbar1", "Hotbar2", "Hotbar3", "Hotbar4", "Hotbar5", "Hotbar6", "Hotbar7", "Hotbar8",
        "Hotbar9", "Hotbar10", "Hotbar11", "Hotbar12", "Hotbar13", "Hotbar14", "Hotbar15", "Hotbar16",
    ];
    KEYS.iter().position(|&name| name == key).context("invalid prologue hotbar key")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_section_requires_exact_fields_and_a_unique_matching_pair() {
        let config: PrologueConfig = toml::from_str("enabled=true\nbase_class=2\npreset_id=73").unwrap();
        for invalid in [
            "base_class=2\npreset_id=73",
            "enabled=true\npreset_id=73",
            "enabled=true\nbase_class=2",
            "enabled=1\nbase_class=2\npreset_id=73",
            "enabled=true\nbase_class='2'\npreset_id=73",
            "enabled=true\nbase_class=2\npreset_id=73\nfallback=true",
            "enabled=true\nbase_class=2\npreset_id=2147483648",
        ] {
            assert!(toml::from_str::<PrologueConfig>(invalid).is_err(), "{invalid}");
        }
        let tables = super::super::tests::sample_tables();
        let lua = Lua::new();
        let row = |id: i32, class: i32| -> Table {
            lua.load(format!("{{id={id},baseClass={class},basicSkills={{}},stages={{}},ultimate={{}}}}"))
                .eval().unwrap()
        };
        let valid = [row(73, 2), row(91, 1)];
        assert_eq!(config.select(&tables, &valid).unwrap(), CreationPolicy::EnabledFor {
            class: CharacterClassId(2), preset_id: ProloguePresetId::new(73).unwrap(),
        });
        let off = PrologueConfig { enabled: false, ..config };
        assert_eq!(off.select(&tables, &valid).unwrap(), CreationPolicy::Disabled);
        for candidates in [
            vec![], vec![row(73, 1)], vec![row(91, 2)], vec![row(73, 2), row(91, 2)],
            vec![row(73, 2), row(73, 1)], vec![row(73, 2), row(92, 99)], vec![row(0, 2)],
        ] {
            assert!(config.select(&tables, &candidates).is_err());
            assert!(off.select(&tables, &candidates).is_err());
        }
    }

    #[test]
    fn room_flow_rejects_skips_ambiguous_destinations_and_nonterminal_endings() {
        let lua = Lua::new();
        let portals = HashSet::from([17, 19]);
        let room: Table = lua.load("{roomType=0,portalIds={17,19},portalSlots={1,2},portalDestType={2,2},portalLimitType={1,1},portalDestRoomIds={{42},{42}}}").eval().unwrap();
        let next = Some(RoomId(42));
        validate_route(&room, &portals, next).unwrap();
        assert!(validate_route(&room, &portals, None).is_err());
        assert!(validate_route(&room, &portals, Some(RoomId(43))).is_err());
        for (field, value) in [
            ("portalIds", "{17,20}"), ("portalDestType", "{2,3}"), ("portalSlots", "{1,1}"),
            ("portalLimitType", "{7,1}"), ("portalDestRoomIds", "{{42},{43}}"),
            ("portalDestRoomIds", "{{42,43},{42}}"), ("portalDestRoomIds", "{{42}}"),
            ("portalIds", "{[1]=17,[3]=19}"), ("roomType", "2"),
        ] {
            let old: Value = room.raw_get(field).unwrap();
            room.raw_set(field, lua.load(value).eval::<Value>().unwrap()).unwrap();
            assert!(validate_route(&room, &portals, next).is_err(), "{field}: {value}");
            room.raw_set(field, old).unwrap();
        }
    }

    #[test]
    fn real_prologue_requires_opt_in_and_validates_the_authored_flow() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
        assert_eq!(GameTables::load(&dir).unwrap().prologue_creation_policy(), CreationPolicy::Disabled);
        let config = PrologueConfig { enabled: true, base_class: 1, preset_id: 1 };
        let tables = GameTables::load_with_prologue(&dir, Some(config)).unwrap();
        assert_eq!(tables.prologue_creation_policy(), CreationPolicy::EnabledFor {
            class: CharacterClassId(1), preset_id: ProloguePresetId::new(1).unwrap(),
        });
        let lua = Lua::new();
        let skills = eval_rows(&lua, &dir, "skill").unwrap();
        let leaves = eval_rows(&lua, &dir, "skill_leaf").unwrap();
        let mut refs = References::load(&lua, &dir, &skills, &leaves).unwrap();
        let preset = eval_rows(&lua, &dir, "prologue_preset").unwrap().remove(0);
        let root = tables.base_profession(CharacterClassId(1)).unwrap();
        let check = |refs: &References| refs.validate_preset(&lua, &tables, root, &preset, &mut HashSet::new());
        let stages = read_rows(&preset.raw_get("stages").unwrap()).unwrap();
        let first = number(&stages[0], "roomId").unwrap();
        let room = refs.rooms[&first].clone();
        let key = text(room.raw_get("mapKey").unwrap()).unwrap();
        refs.maps.remove(&key);
        assert!(check(&refs).is_err());
        refs.maps.insert(key.clone());
        room.raw_set("mapKey", "../invalid").unwrap();
        assert!(check(&refs).is_err());
        room.raw_set("mapKey", key).unwrap();
        check(&refs).unwrap();
        let basics = read_rows(&preset.raw_get("basicSkills").unwrap()).unwrap();
        let skill = number(&basics[0], "skillId").unwrap();
        basics[0].raw_set("skillId", i32::MAX).unwrap();
        assert!(check(&refs).is_err());
        basics[0].raw_set("skillId", skill).unwrap();
        let ultimate: Table = preset.raw_get("ultimate").unwrap();
        ultimate.raw_set("key", "Attack").unwrap();
        assert!(check(&refs).is_err());
        ultimate.raw_set("key", "Awaken").unwrap();
        check(&refs).unwrap();
        stages[1].raw_set("roomId", first).unwrap();
        assert!(check(&refs).is_err());
        stages[1].raw_set("roomId", i32::MAX).unwrap();
        assert!(check(&refs).is_err());
    }
}
