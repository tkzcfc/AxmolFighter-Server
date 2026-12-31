use super::{creation::CreationLooks, ResFashionId};
use super::{CharacterClassId, GameTables, ProfessionId, SkillLeafId, eval_rows, number};
use anyhow::{Context, bail, ensure};
use mlua::{Lua, Table, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct WeaponId(i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct SpineId(pub(super) i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SkillId(pub(crate) i32);

/// 只索引已核对技能和外观的可选项，不以养成表或职业树作为装配白名单。
#[derive(Debug, Default)]
pub(super) struct SelectionRules {
    pub(super) looks: HashMap<CharacterClassId, CreationLooks>,
    active: HashMap<SkillLeafId, SkillId>,
    weapons: HashMap<(WeaponId, CharacterClassId), SkillLeafId>,
}

impl GameTables {
    pub(crate) fn creation_enabled(&self, class: CharacterClassId) -> bool {
        self.selection.looks.contains_key(&class)
    }

    pub fn validate_weapon_selection(
        &self,
        profession_id: i32,
        current_weapon_id: i32,
    ) -> anyhow::Result<()> {
        if let Some(leaf) = self.weapon_active_leaf(ProfessionId(profession_id), current_weapon_id)? {
            self.validate_hotbar_leaf(leaf.0)?;
        }
        Ok(())
    }

    pub(super) fn weapon_active_leaf(
        &self,
        profession: ProfessionId,
        current_weapon_id: i32,
    ) -> anyhow::Result<Option<SkillLeafId>> {
        let class = self
            .profession(profession)
            .with_context(|| format!("unknown profession {}", profession.0))?
            .base_class_id;
        ensure!(
            self.creation_enabled(class),
            "class {} is not enabled",
            class.0
        );
        if current_weapon_id == 0 {
            return Ok(None);
        }
        let leaf = self
            .selection
            .weapons
            .get(&(WeaponId(current_weapon_id), class))
            .with_context(|| {
                format!(
                    "weapon {current_weapon_id} is unavailable for class {}",
                    class.0
                )
            })?;
        Ok(Some(*leaf))
    }

    pub fn validate_hotbar_leaf(&self, leaf_id: i32) -> anyhow::Result<()> {
        ensure!(
            self.selection.active.contains_key(&SkillLeafId(leaf_id)),
            "skill leaf {leaf_id} is not an equippable active leaf"
        );
        Ok(())
    }

    pub(crate) fn equippable_skill_id(&self, leaf_id: SkillLeafId) -> Option<SkillId> {
        self.selection.active.get(&leaf_id).copied()
    }
}

// mlua 的 bool 转换沿用 Lua 真值规则，缺字段和数字不得被当成有效开关。
fn flag(row: &Table, name: &str) -> anyhow::Result<bool> {
    let Value::Boolean(value) = row.raw_get(name)? else {
        bail!("expected boolean {name}")
    };
    Ok(value)
}

impl SelectionRules {
    pub(super) fn hotbar_skills(&self) -> impl Iterator<Item = SkillId> + '_ {
        self.active.values().copied()
    }

    pub(super) fn load(
        lua: &Lua,
        dir: &Path,
        skills: &[Table],
        leaves: &[Table],
        resources: &HashSet<ResFashionId>,
        tables: &GameTables,
    ) -> anyhow::Result<(Self, HashSet<SpineId>)> {
        Self::build(|name| eval_rows(lua, dir, name), skills, leaves, resources, tables)
    }

    fn build(
        rows: impl Fn(&str) -> anyhow::Result<Vec<Table>>,
        skill_rows: &[Table],
        leaves: &[Table],
        resources: &HashSet<ResFashionId>,
        tables: &GameTables,
    ) -> anyhow::Result<(Self, HashSet<SpineId>)> {
        let mut rules = Self::default();
        let mut skills = HashSet::new();
        for row in skill_rows {
            let id = SkillId(number(row, "id")?);
            ensure!(
                id.0 > 0 && skills.insert(id),
                "invalid or duplicate skill {}",
                id.0
            );
        }
        // 叶 id 是全表主键，不能只在可装配的主动叶索引中判重。
        let mut leaf_ids = HashSet::with_capacity(leaves.len());
        for row in leaves {
            let id = SkillLeafId(number(row, "id")?);
            ensure!(leaf_ids.insert(id), "duplicate skill_leaf id {}", id.0);
            let activation = number(row, "activation")?;
            let basic = number(row, "basicAction")?;
            let skill = SkillId(number(row, "skillId")?);
            // 仍校验源字段，但禁用只由战斗端在施放时按共享实例判定。
            flag(row, "pvpForbidden")?;
            ensure!(
                id.0 >= 0 && matches!(activation, 1 | 2) && (0..=4).contains(&basic),
                "invalid skill_leaf {} id, activation or basicAction",
                id.0
            );
            // 0 是空槽，即使源表保留同号资料也不是一个可绑定的入口。
            if id.0 == 0 || activation != 1 || basic != 0 {
                continue;
            }
            ensure!(
                skills.contains(&skill),
                "skill_leaf {} has unknown skill {}",
                id.0,
                skill.0
            );
            rules.active.insert(id, skill);
        }

        let mut spines = HashSet::new();
        for row in rows("res_spine")? {
            let id = SpineId(number(&row, "id")?);
            let Value::String(file_name) = row.raw_get("fileName")? else {
                bail!("expected string fileName for res_spine {}", id.0);
            };
            ensure!(
                id.0 > 0 && spines.insert(id) && !file_name.to_str()?.trim().is_empty(),
                "invalid or duplicate res_spine {}",
                id.0
            );
        }
        let mut avatars = HashMap::new();
        for row in rows("avatar_class")? {
            let class = CharacterClassId(number(&row, "id")?);
            let default = SpineId(number(&row, "defaultWeapon")?);
            ensure!(
                class.0 > 0 && avatars.insert(class, default).is_none(),
                "invalid or duplicate avatar_class {}",
                class.0
            );
        }
        let mut classes = HashSet::new();
        for row in rows("create_role")? {
            let class = CharacterClassId(number(&row, "id")?);
            ensure!(
                class.0 > 0 && classes.insert(class),
                "invalid or duplicate create_role {}",
                class.0
            );
            let role_id = number(&row, "roleId")?;
            if flag(&row, "enabled")? {
                ensure!(
                    tables.base_profession(class).is_some() && role_id > 0,
                    "invalid enabled create_role {}",
                    class.0
                );
                ensure!(
                    avatars.get(&class).is_some_and(|id| spines.contains(id)),
                    "class {} has no valid default weapon appearance",
                    class.0
                );
                let looks = CreationLooks::parse(&row, resources).with_context(|| format!("create_role {}", class.0))?;
                rules.looks.insert(class, looks);
            }
        }

        let mut keys = HashSet::new();
        let mut mapped = HashSet::new();
        let mut available = HashSet::new();
        for row in rows("weapon")? {
            let weapon = WeaponId(number(&row, "id")?);
            let class = CharacterClassId(number(&row, "baseClassId")?);
            let leaf = SkillLeafId(number(&row, "activeLeafId")?);
            let spine = SpineId(number(&row, "spineId")?);
            let key = (weapon, class);
            ensure!(
                weapon.0 > 0 && avatars.contains_key(&class) && keys.insert(key),
                "invalid or duplicate weapon ({}, {})",
                weapon.0,
                class.0
            );
            // 资料职业只豁免资源表命中，挂件资料和主动叶仍须完整。零仅表示玩家默认选择。
            ensure!(
                spine.0 > 0
                    && matches!(row.raw_get::<Value>("spineAnim")?, Value::String(anim) if !anim.as_bytes().is_empty()),
                "weapon ({}, {}) requires positive spineId and nonempty spineAnim",
                weapon.0,
                class.0
            );
            let skill = *rules.active.get(&leaf).with_context(|| {
                format!(
                    "weapon ({}, {}) has invalid active leaf {}",
                    weapon.0, class.0, leaf.0
                )
            })?;
            mapped.insert(skill);
            if !rules.looks.contains_key(&class) {
                continue;
            }
            ensure!(
                spines.contains(&spine),
                "weapon ({}, {}) has invalid spine {}",
                weapon.0,
                class.0,
                spine.0
            );
            available.insert(skill);
            rules.weapons.insert(key, leaf);
        }
        // 普通栏不要求持有武器；仅未开放职业使用的技能连同全部别名一起排除。
        rules
            .active
            .retain(|_, skill| !mapped.contains(skill) || available.contains(skill));
        Ok((rules, spines))
    }

    #[cfg(test)]
    pub(super) fn sample() -> Self {
        Self {
            looks: HashMap::from([
                (CharacterClassId(1), CreationLooks::sample(101004, 101002, 101007)),
                (CharacterClassId(2), CreationLooks::sample(102004, 102002, 102007)),
                (CharacterClassId(4), CreationLooks::sample(104004, 104002, 104007)),
            ]),
            active: (1..=16)
                .map(|n| n * 100)
                .chain([401, 402])
                .map(|id| (SkillLeafId(id), SkillId(id)))
                .collect(),
            weapons: HashMap::from([((WeaponId(3001), CharacterClassId(1)), SkillLeafId(100))]),
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::sample_tables;
    use super::*;

    const SOURCE: &str = r#"
        return {
            skill = {{id=90}, {id=91}, {id=92}, {id=93}},
            skill_leaf = {
                {id=0, activation=1, basicAction=0, skillId=90, pvpForbidden=false},
                {id=200, activation=1, basicAction=0, skillId=90, pvpForbidden=false},
                {id=201, activation=1, basicAction=0, skillId=91, pvpForbidden=true},
                {id=202, activation=2, basicAction=0, skillId=0, pvpForbidden=false},
                {id=203, activation=1, basicAction=1, skillId=90, pvpForbidden=false},
                {id=204, activation=1, basicAction=0, skillId=92, pvpForbidden=false},
                {id=205, activation=1, basicAction=0, skillId=92, pvpForbidden=false},
                {id=206, activation=1, basicAction=0, skillId=91, pvpForbidden=false},
                {id=207, activation=1, basicAction=0, skillId=93, pvpForbidden=false},
            },
            res_spine = {{id=70, fileName='/a'}, {id=71, fileName='/b'}, {id=72, fileName='/pet'}},
            pet = {
                {id=10, levelMax=100, starMax=25, spineId=72},
                {id=20, levelMax=100, starMax=25, spineId=70},
                {id=30, levelMax=7, starMax=2, spineId=0},
            },
            avatar_class = {{id=1, defaultWeapon=70}, {id=2, defaultWeapon=71},
                            {id=3, defaultWeapon=0}, {id=4, defaultWeapon=0}},
            create_role = {{id=1, roleId=10, enabled=true,canSelectFashion=true,hairLooks={{id=1}},clothLooks={{id=2,skinId=3}}}, {id=2, roleId=20, enabled=true,canSelectFashion=true,hairLooks={{id=1}},clothLooks={{id=2,skinId=3}}},
                           {id=4, roleId=40, enabled=false}},
            weapon = {
                {id=8, baseClassId=1, activeLeafId=200, spineId=71, spineAnim='idle'},
                {id=8, baseClassId=2, activeLeafId=201, spineId=70, spineAnim='idle'},
                {id=9, baseClassId=2, activeLeafId=200, spineId=71, spineAnim='idle'},
                {id=10, baseClassId=3, activeLeafId=206, spineId=999, spineAnim='stand'},
                {id=11, baseClassId=4, activeLeafId=200, spineId=71, spineAnim='idle'},
                {id=12, baseClassId=4, activeLeafId=204, spineId=999, spineAnim='stand'},
            },
        }
    "#;

    fn fixture(source: &str) -> anyhow::Result<GameTables> {
        let lua = Lua::new();
        let data: Table = lua.load(source).eval()?;
        let rows = |name: &str| super::super::read_rows(&data.raw_get(name)?);
        let mut tables = sample_tables();
        let resources = [1, 2, 3].map(ResFashionId).into_iter().collect();
        let (selection, spines) =
            SelectionRules::build(&rows, &rows("skill")?, &rows("skill_leaf")?, &resources, &tables)?;
        tables.pets = super::super::pets::PetCatalog::parse(&rows("pet")?, &spines)?;
        tables.selection = selection;
        Ok(tables)
    }

    pub(crate) fn selection_tables() -> GameTables {
        fixture(SOURCE).unwrap()
    }

    fn assert_duplicate_leaf(source: &str, id: i32) {
        let err = fixture(source).expect_err(&format!("accepted duplicate skill_leaf id {id}"));
        assert_eq!(err.to_string(), format!("duplicate skill_leaf id {id}"));
    }

    #[test]
    fn leaf_identity_rejects_identical_active_rows() {
        let row = "{id=200, activation=1, basicAction=0, skillId=90, pvpForbidden=false},";
        assert_duplicate_leaf(&SOURCE.replace(row, &row.repeat(2)), 200);
    }

    #[test]
    fn leaf_identity_rejects_active_rows_with_different_skills() {
        assert_duplicate_leaf(&SOURCE.replace("id=207,", "id=200,"), 200);
    }

    #[test]
    fn leaf_identity_rejects_filtered_rows_before_active() {
        for filtered in [202, 203] {
            assert_duplicate_leaf(&SOURCE.replace(&format!("id={filtered},"), "id=207,"), 207);
        }
    }

    #[test]
    fn leaf_identity_rejects_filtered_rows_after_active() {
        for filtered in [202, 203] {
            assert_duplicate_leaf(&SOURCE.replace(&format!("id={filtered},"), "id=200,"), 200);
        }
    }

    #[test]
    fn leaf_identity_rejects_duplicates_between_passive_and_basic() {
        assert_duplicate_leaf(&SOURCE.replace("id=203,", "id=202,"), 202);
    }

    #[test]
    fn leaf_identity_rejects_duplicate_zero() {
        assert_duplicate_leaf(&SOURCE.replace("id=207,", "id=0,"), 0);
    }

    #[test]
    fn leaf_identity_allows_distinct_leaves_for_one_skill() {
        let tables = fixture(SOURCE).unwrap();
        for id in [201, 206] {
            assert_eq!(tables.selection.active[&SkillLeafId(id)], SkillId(91));
            tables.validate_hotbar_leaf(id).unwrap();
        }
    }

    #[test]
    fn exact_weapon_variant_and_default_require_enabled_class() {
        let t = fixture(SOURCE).unwrap();
        for profession in [1, 11, 12] {
            t.validate_weapon_selection(profession, 0).unwrap();
            t.validate_weapon_selection(profession, 8).unwrap();
        }
        // 职业 2 的变体引用 PvP 禁用叶，仍可装配。
        t.validate_weapon_selection(2, 8).unwrap();
        t.validate_weapon_selection(2, 9).unwrap();
        for (profession, weapon) in [
            (0, 0),
            (3, 0),
            (3, 10),
            (4, 0),
            (4, 11),
            (1, -1),
            (1, 9),
            (1, 10),
            (1, 70),
            (2, 11),
        ] {
            assert!(t.validate_weapon_selection(profession, weapon).is_err());
        }
    }

    #[test]
    fn ordinary_leaves_ignore_learning_and_cast_mode_restrictions() {
        let t = fixture(SOURCE).unwrap();
        t.validate_hotbar_leaf(200).unwrap();
        t.validate_hotbar_leaf(201).unwrap();
        for leaf in [-1, 0, 202, 203, 999] {
            assert!(t.validate_hotbar_leaf(leaf).is_err());
        }
    }

    #[test]
    fn hotbar_access_is_by_skill_across_all_sources() {
        let t = selection_tables();
        // 未开放独占的映射及未直接映射的同技别名。
        for leaf in [204, 205] {
            assert!(t.validate_hotbar_leaf(leaf).is_err());
        }
        // 同叶混合来源、异叶混合来源、非武器主动。
        for leaf in [200, 201, 206, 207] {
            t.validate_hotbar_leaf(leaf).unwrap();
        }
        let mixed = fixture(&SOURCE.replace(
            "weapon = {",
            "weapon = {{id=13, baseClassId=2, activeLeafId=205, spineId=70, spineAnim='idle'},",
        ))
        .unwrap();
        for leaf in [204, 205] {
            mixed.validate_hotbar_leaf(leaf).unwrap();
        }
        mixed.validate_weapon_selection(2, 13).unwrap();
        assert!(mixed.validate_weapon_selection(1, 13).is_err());
    }

    #[test]
    fn startup_selection_from_repository_lua() {
        let tables = super::super::tests::repository_profession_tables();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
        let lua = Lua::new();
        let enabled: HashSet<_> = eval_rows(&lua, &dir, "create_role")
            .unwrap()
            .iter()
            .filter(|row| flag(row, "enabled").unwrap())
            .map(|row| CharacterClassId(number(row, "id").unwrap()))
            .collect();
        assert_eq!(tables.selection.looks.keys().copied().collect::<HashSet<_>>(), enabled);
        let leaves: HashMap<_, _> = eval_rows(&lua, &dir, "skill_leaf")
            .unwrap()
            .iter()
            .filter(|row| {
                number(row, "activation").unwrap() == 1 && number(row, "basicAction").unwrap() == 0
            })
            .map(|row| (number(row, "id").unwrap(), number(row, "skillId").unwrap()))
            .collect();
        let rows = eval_rows(&lua, &dir, "weapon").unwrap();
        let mut all = HashSet::new();
        let mut open = HashSet::new();
        let mut variants = 0;
        for row in &rows {
            let class = CharacterClassId(number(row, "baseClassId").unwrap());
            let leaf = number(row, "activeLeafId").unwrap();
            let skill = leaves[&leaf];
            all.insert(skill);
            let weapon = number(row, "id").unwrap();
            if enabled.contains(&class) {
                let profession = tables.base_profession(class).unwrap();
                tables
                    .validate_weapon_selection(profession.0, weapon)
                    .unwrap();
                assert_eq!(
                    tables.selection.weapons[&(WeaponId(weapon), class)],
                    SkillLeafId(leaf)
                );
                open.insert(skill);
                variants += 1;
            } else {
                assert!(
                    !tables
                        .selection
                        .weapons
                        .contains_key(&(WeaponId(weapon), class))
                );
            }
        }
        for (leaf, skill) in leaves {
            if all.contains(&skill) && leaf > 0 {
                assert_eq!(
                    tables.validate_hotbar_leaf(leaf).is_ok(),
                    open.contains(&skill),
                    "leaf {leaf}, skill {skill}"
                );
            }
        }
        assert_eq!(
            (rows.len(), variants, all.len(), open.len()),
            (244, 183, 61, 60)
        );
    }

    #[test]
    fn pets_share_the_validated_spine_registry_with_selection() {
        let tables = selection_tables();
        let pets = tables.initial_pets();
        // 独占资源和与武器共用的资源都以注册表为准，不从武器集合反推。
        assert!(tables.valid_follower(&pets, 10));
        assert!(tables.valid_follower(&pets, 20));
        assert!(tables.known_pet(30));
        assert!(!tables.valid_follower(&pets, 30));
        for replacement in ["", ", {id=72, fileName=' '}", ", {id=70, fileName='/pet'}"] {
            assert!(fixture(&SOURCE.replace(", {id=72, fileName='/pet'}", replacement)).is_err());
        }
    }

    #[test]
    fn malformed_lua_selection_fails_at_load() {
        for (field, replacement) in [
            ("{id=93}", "{id=93}, [6]={id=94}"),
            ("skill_leaf = {", "skill_leaf = {hidden={},"),
            ("id=202,", "id='202',"),
            ("id=203,", "id=203.5,"),
            ("skillId=0", "skillId=nil"),
            ("basicAction=1", "basicAction=99"),
            ("roleId=40", "roleId=nil"),
            ("fileName='/a'", "fileName=123"),
            ("defaultWeapon=0", "defaultWeapon='0'"),
            ("id=8, baseClassId=1", "id=8, baseClassId=1.5"),
            ("id=9, baseClassId=2", "id=8, baseClassId=2"),
            ("id=8, baseClassId=1", "id=0, baseClassId=1"),
            ("activeLeafId=200", "activeLeafId=999"),
            ("activeLeafId=200", "activeLeafId=202"),
            ("activeLeafId=200", "activeLeafId=203"),
            ("activeLeafId=200", "activeLeafId=-1"),
            ("activeLeafId=200", "activeLeafId=0"),
            ("activeLeafId=206", "activeLeafId=0"),
            ("activeLeafId=204", "activeLeafId=999"),
            ("spineId=71", "spineId=999"),
            ("spineId=71", "spineId=0"),
            ("spineId=999", "spineId=0"),
            ("spineAnim='idle'", "spineAnim=nil"),
            ("spineAnim='idle'", "spineAnim=''"),
            ("spineAnim='idle'", "spineAnim=1"),
            ("spineAnim='stand'", "spineAnim=nil"),
            ("spineAnim='stand'", "spineAnim=''"),
            ("defaultWeapon=70", "defaultWeapon=0"),
            ("skillId=91", "skillId=999"),
            ("pvpForbidden=true", "pvpForbidden=nil"),
            ("pvpForbidden=true", "pvpForbidden=1"),
            ("enabled=true", "enabled=1"),
        ] {
            assert!(
                fixture(&SOURCE.replacen(field, replacement, 1)).is_err(),
                "accepted {replacement}"
            );
        }
    }
}
