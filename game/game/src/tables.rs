//! 游戏服读取的配置表（`AxmolFighter-Config/table/*.lua` 源表）。
//!
//! 加载职业、武器、普通装配及技能树/叶子的养成规则，启动时一次性校验。
//! battle 服独立复核装配并负责施放；这里不读取技能伤害或消耗公式。

mod selection;
use selection::SelectionRules;
#[cfg(test)]
pub(crate) use selection::tests::selection_tables;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, bail, ensure};
use mlua::{Lua, Table};
use protocol::types::{SkillLevelInfo, SkillSlotInfo};

/// 装配栏位 id（hotbar_slot 表 id）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HotbarSlotId(pub i32);

/// 职业 id（profession 表 id），与创角职业 class_id 是不同的概念。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProfessionId(pub i32);

/// 创角职业 id（characters.class_id）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CharacterClassId(pub i32);

/// res_fashion 表资源 id；0 表示保留创建角色时选择的资源。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResFashionId(pub i32);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProfessionBaseSkins {
    pub hair: ResFashionId,
    pub clothes: ResFashionId,
    pub skin: ResFashionId,
}

impl ProfessionBaseSkins {
    pub fn entries(self) -> [(i32, ResFashionId); 3] {
        [(4, self.hair), (2, self.clothes), (7, self.skin)]
    }
}

/// skill_leaf 表的条目 id，与 skillId 不同。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SkillLeafId(pub i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SkillTreeId(pub i32);

#[derive(Debug, Clone)]
pub struct SkillTreeRow {
    pub id: SkillTreeId,
    pub profession_id: ProfessionId,
    pub leaf_ids: Vec<SkillLeafId>,
}

#[derive(Debug, Clone, Copy)]
pub struct SkillUpgradeRow {
    pub id: SkillLeafId,
    pub upgrade_level_limit: i32,
    pub unlock_role_level: i32,
    pub upgrade_level_step: i32,
}

/// profession 表的一行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfessionRow {
    pub id: ProfessionId,
    pub base_class_id: CharacterClassId,
    /// 上一级职业；基础职业为 None（表中写 0）。
    pub parent: Option<ProfessionId>,
    pub base_skins: ProfessionBaseSkins,
}

/// default_loadout 表的一行；`hotbar_leaf_ids` 按 hotbar_slot id 升序对齐，0 表示空栏位。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultLoadoutRow {
    pub profession_id: ProfessionId,
    pub hotbar_leaf_ids: Vec<i32>,
}

#[derive(Debug)]
pub struct GameTables {
    selection: SelectionRules,
    hotbar_slots: Vec<HotbarSlotId>,
    professions: HashMap<ProfessionId, ProfessionRow>,
    base_professions: HashMap<CharacterClassId, ProfessionId>,
    /// 职业 → 默认装配（只含非空栏位，按栏位顺序）。
    default_loadouts: HashMap<ProfessionId, Vec<SkillSlotInfo>>,
    skill_leaves: HashMap<SkillLeafId, SkillUpgradeRow>,
    profession_leaves: HashMap<ProfessionId, Vec<SkillLeafId>>,
}

impl GameTables {
    /// 从源表加载装配与养成必需字段；保留门槛及上限的有符号原值。
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let lua = Lua::new();

        let hotbar_slots = eval_rows(&lua, dir, "hotbar_slot")?
            .iter()
            .map(|row| Ok(HotbarSlotId(row.get::<i32>("id")?)))
            .collect::<anyhow::Result<Vec<_>>>()
            .context("hotbar_slot")?;

        let professions = load_professions(&lua, dir)?;

        let loadouts = eval_rows(&lua, dir, "default_loadout")?
            .iter()
            .map(|row| {
                let leaf_ids: Table = row.get("hotbarLeafIds")?;
                Ok(DefaultLoadoutRow {
                    profession_id: ProfessionId(row.get::<i32>("id")?),
                    hotbar_leaf_ids: leaf_ids
                        .sequence_values::<i32>()
                        .collect::<mlua::Result<Vec<_>>>()?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()
            .context("default_loadout")?;

        let skill_trees = eval_rows(&lua, dir, "skill_tree")?
            .iter()
            .map(|row| {
                let leaves: Table = row.get("leafIds")?;
                Ok(SkillTreeRow {
                    id: SkillTreeId(row.get("id")?),
                    profession_id: ProfessionId(row.get("professionId")?),
                    leaf_ids: leaves
                        .sequence_values::<i32>()
                        .map(|id| id.map(SkillLeafId))
                        .collect::<mlua::Result<Vec<_>>>()?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()
            .context("skill_tree")?;
        let leaf_rows = eval_rows(&lua, dir, "skill_leaf")?;
        let skill_leaves = leaf_rows
            .iter()
            .map(|row| {
                Ok(SkillUpgradeRow {
                    id: SkillLeafId(row.get("id")?),
                    upgrade_level_limit: row.get("upgradeLevelLimit")?,
                    unlock_role_level: row.get("unlockRoleLevel")?,
                    upgrade_level_step: row.get("upgradeLevelStep")?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()
            .context("skill_leaf")?;

        let mut tables = Self::from_rows(
            hotbar_slots,
            professions,
            loadouts,
            skill_trees,
            skill_leaves,
        )
        .with_context(|| format!("invalid config tables in {}", dir.display()))?;
        tables.validate_appearance_resources(&load_appearance_resources(&lua, dir)?)?;
        tables.selection = SelectionRules::load(&lua, dir, &leaf_rows, &tables)
            .with_context(|| format!("invalid selection tables in {}", dir.display()))?;
        for (profession, entries) in &tables.default_loadouts {
            for entry in entries {
                tables
                    .validate_hotbar_leaf(entry.leaf_id)
                    .with_context(|| {
                        format!("default_loadout {} slot {}", profession.0, entry.slot)
                    })?;
            }
        }
        Ok(tables)
    }

    /// 由已解析的表行构建并校验。
    fn from_rows(
        hotbar_slots: Vec<HotbarSlotId>,
        professions: Vec<ProfessionRow>,
        loadouts: Vec<DefaultLoadoutRow>,
        skill_trees: Vec<SkillTreeRow>,
        skill_leaves: Vec<SkillUpgradeRow>,
    ) -> anyhow::Result<Self> {
        ensure!(!hotbar_slots.is_empty(), "hotbar_slot table is empty");
        let mut hotbar_slots = hotbar_slots;
        hotbar_slots.sort_by_key(|slot| slot.0);
        let mut seen_slots = HashSet::new();
        for slot in &hotbar_slots {
            ensure!(slot.0 > 0, "hotbar_slot id {} must be positive", slot.0);
            ensure!(
                seen_slots.insert(*slot),
                "duplicate hotbar_slot id {}",
                slot.0
            );
        }

        let by_id: HashMap<ProfessionId, ProfessionRow> =
            professions.iter().map(|p| (p.id, *p)).collect();
        ensure!(by_id.len() == professions.len(), "duplicate profession id");
        let mut base_professions = HashMap::new();
        for p in &professions {
            ensure!(p.id.0 > 0, "profession id {} must be positive", p.id.0);
            for (position, resource) in p.base_skins.entries() {
                ensure!(
                    resource.0 >= 0,
                    "profession {} has negative appearance resource at position {position}",
                    p.id.0
                );
                ensure!(
                    p.parent.is_some() || resource.0 == 0,
                    "base profession {} must preserve creation appearance",
                    p.id.0
                );
            }
            ensure!(
                p.base_class_id.0 > 0,
                "profession {} has invalid baseClassId",
                p.id.0
            );
            match p.parent {
                None => {
                    if base_professions.insert(p.base_class_id, p.id).is_some() {
                        bail!(
                            "class {} has more than one base profession",
                            p.base_class_id.0
                        );
                    }
                }
                Some(parent) => {
                    let Some(parent_row) = by_id.get(&parent) else {
                        bail!("profession {} has unknown parent {}", p.id.0, parent.0);
                    };
                    ensure!(
                        parent_row.base_class_id == p.base_class_id,
                        "profession {} and its parent {} have different baseClassId",
                        p.id.0,
                        parent.0
                    );
                }
            }
        }

        for p in &professions {
            let mut ancestors = HashSet::new();
            let mut current = p;
            while let Some(parent) = current.parent {
                ensure!(
                    ancestors.insert(current.id),
                    "profession {} has a parent cycle",
                    p.id.0
                );
                current = &by_id[&parent];
            }
        }

        let mut default_loadouts = HashMap::new();
        for row in loadouts {
            let id = row.profession_id.0;
            ensure!(
                by_id.contains_key(&row.profession_id),
                "default_loadout {id} has no profession"
            );
            ensure!(
                row.hotbar_leaf_ids.len() == hotbar_slots.len(),
                "default_loadout {id} has {} entries, expected {}",
                row.hotbar_leaf_ids.len(),
                hotbar_slots.len()
            );
            let hotbar: Vec<SkillSlotInfo> = hotbar_slots
                .iter()
                .zip(&row.hotbar_leaf_ids)
                .filter(|(_, leaf_id)| **leaf_id != 0)
                .map(|(slot, leaf_id)| SkillSlotInfo {
                    slot: slot.0,
                    leaf_id: *leaf_id,
                })
                .collect();
            validate_hotbar_entries(&hotbar_slots, &hotbar)
                .map_err(|e| anyhow::anyhow!("default_loadout {id}: {}", e.message()))?;
            if default_loadouts.insert(row.profession_id, hotbar).is_some() {
                bail!("duplicate default_loadout {id}");
            }
        }

        let leaves_by_id: HashMap<_, _> = skill_leaves.iter().map(|row| (row.id, *row)).collect();
        ensure!(
            leaves_by_id.len() == skill_leaves.len(),
            "duplicate skill_leaf id"
        );
        let mut trees_by_profession: HashMap<ProfessionId, Vec<SkillLeafId>> = HashMap::new();
        let mut tree_ids = HashSet::new();
        for tree in skill_trees {
            ensure!(
                tree_ids.insert(tree.id),
                "duplicate skill_tree id {}",
                tree.id.0
            );
            ensure!(
                by_id.contains_key(&tree.profession_id),
                "skill_tree {} has unknown profession",
                tree.id.0
            );
            let entries = trees_by_profession.entry(tree.profession_id).or_default();
            for leaf in tree.leaf_ids {
                ensure!(
                    leaf.0 > 0 && leaves_by_id.contains_key(&leaf),
                    "skill_tree {} has invalid leaf {}",
                    tree.id.0,
                    leaf.0
                );
                ensure!(
                    !entries.contains(&leaf),
                    "profession {} has duplicate leaf {}",
                    tree.profession_id.0,
                    leaf.0
                );
                entries.push(leaf);
            }
        }
        let mut profession_leaves = HashMap::new();
        for p in &professions {
            let mut chain = Vec::new();
            let mut current = Some(p.id);
            while let Some(id) = current {
                chain.push(id);
                current = by_id[&id].parent;
            }
            let mut leaves = Vec::new();
            for id in chain.into_iter().rev() {
                for &leaf in trees_by_profession.get(&id).into_iter().flatten() {
                    ensure!(
                        !leaves.contains(&leaf),
                        "profession {} has repeated chain leaf {}",
                        p.id.0,
                        leaf.0
                    );
                    leaves.push(leaf);
                }
            }
            profession_leaves.insert(p.id, leaves);
        }

        Ok(Self {
            selection: SelectionRules::default(),
            hotbar_slots,
            professions: by_id,
            base_professions,
            default_loadouts,
            skill_leaves: leaves_by_id,
            profession_leaves,
        })
    }

    pub fn hotbar_slots(&self) -> &[HotbarSlotId] {
        &self.hotbar_slots
    }

    fn validate_appearance_resources(&self, resources: &[ResFashionId]) -> anyhow::Result<()> {
        let known: HashSet<_> = resources.iter().copied().collect();
        ensure!(known.len() == resources.len(), "duplicate res_fashion id");
        ensure!(
            known.iter().all(|id| id.0 > 0),
            "res_fashion ids must be positive"
        );
        for row in self.professions.values() {
            for (position, resource) in row.base_skins.entries() {
                ensure!(
                    resource.0 == 0 || known.contains(&resource),
                    "profession {} has unknown res_fashion {} at position {position}",
                    row.id.0,
                    resource.0
                );
            }
        }
        Ok(())
    }

    /// 创角职业对应的基础职业（parentProfessionId 为 0 的那一行）。
    pub fn base_profession(&self, class_id: CharacterClassId) -> Option<ProfessionId> {
        self.base_professions.get(&class_id).copied()
    }

    pub fn profession(&self, profession_id: ProfessionId) -> Option<&ProfessionRow> {
        self.professions.get(&profession_id)
    }

    /// 开发态：当前职业及祖先职业树中的全部叶子已学 Lv1；保留跨职业已有存档。
    pub fn confirmed_skill_levels(
        &self,
        profession_id: ProfessionId,
        saved: &[SkillLevelInfo],
    ) -> Vec<SkillLevelInfo> {
        let mut levels: BTreeMap<i32, i32> = saved.iter().map(|s| (s.leaf_id, s.level)).collect();
        for leaf in self
            .profession_leaves
            .get(&profession_id)
            .into_iter()
            .flatten()
        {
            levels.entry(leaf.0).or_insert(1);
        }
        levels
            .into_iter()
            .map(|(leaf_id, level)| SkillLevelInfo { leaf_id, level })
            .collect()
    }

    /// 每次只升一级；step 是角色等级门槛间隔，-1 等负值按配置原值参与计算。
    pub fn skill_upgrade(
        &self,
        class_id: CharacterClassId,
        current_profession: ProfessionId,
        expected_profession: ProfessionId,
        leaf_id: SkillLeafId,
        role_level: i32,
        current_level: i32,
        expected_level: i32,
    ) -> Result<i32, SkillUpgradeError> {
        if current_profession != expected_profession
            || self
                .validate_profession(class_id, current_profession)
                .is_err()
        {
            return Err(SkillUpgradeError::ProfessionMismatch);
        }
        let leaf = self
            .skill_leaves
            .get(&leaf_id)
            .ok_or(SkillUpgradeError::UnknownLeaf)?;
        if !self.profession_leaves[&current_profession].contains(&leaf_id) {
            return Err(SkillUpgradeError::NotLearned);
        }
        if current_level != expected_level || current_level < 1 {
            return Err(SkillUpgradeError::ExpectedLevelMismatch);
        }
        if current_level >= leaf.upgrade_level_limit {
            return Err(SkillUpgradeError::LevelLimit);
        }
        let required = i64::from(leaf.unlock_role_level)
            + i64::from(current_level) * i64::from(leaf.upgrade_level_step);
        if i64::from(role_level) < required {
            return Err(SkillUpgradeError::RoleLevel);
        }
        // current_level 小于 i32 配置上限，故加一不会溢出。
        Ok(current_level + 1)
    }

    pub fn validate_profession(
        &self,
        class_id: CharacterClassId,
        profession_id: ProfessionId,
    ) -> Result<&ProfessionRow, ProfessionError> {
        let row = self
            .profession(profession_id)
            .ok_or(ProfessionError::Unknown)?;
        if row.base_class_id != class_id {
            return Err(ProfessionError::DifferentClass);
        }
        Ok(row)
    }

    /// 幂等请求不生成替换装配，避免重置玩家的自定义栏位。
    pub fn profession_change(
        &self,
        class_id: CharacterClassId,
        current: ProfessionId,
        target: ProfessionId,
    ) -> Result<ProfessionChange, ProfessionError> {
        self.validate_profession(class_id, current)
            .map_err(|_| ProfessionError::InvalidCurrent)?;
        let row = self.validate_profession(class_id, target)?;
        if row.parent.is_none() {
            return Err(ProfessionError::BaseTarget);
        }
        if current == target {
            return Ok(ProfessionChange::Unchanged);
        }
        self.default_hotbar_full(target)
            .map(ProfessionChange::Replace)
            .ok_or(ProfessionError::MissingLoadout)
    }

    /// 职业的默认装配（只含非空栏位）；该职业没有默认装配时返回 None。
    pub fn default_hotbar(&self, profession_id: ProfessionId) -> Option<&[SkillSlotInfo]> {
        self.default_loadouts.get(&profession_id).map(Vec::as_slice)
    }

    /// 持久化和客户端响应必须包括空栏位，不能把空装配误认为从未保存。
    pub fn default_hotbar_full(&self, profession_id: ProfessionId) -> Option<Vec<SkillSlotInfo>> {
        self.default_hotbar(profession_id)
            .map(|sparse| self.complete_hotbar(sparse))
    }

    pub fn complete_hotbar(&self, sparse: &[SkillSlotInfo]) -> Vec<SkillSlotInfo> {
        self.hotbar_slots
            .iter()
            .map(|slot| SkillSlotInfo {
                slot: slot.0,
                leaf_id: sparse
                    .iter()
                    .find(|entry| entry.slot == slot.0)
                    .map_or(0, |entry| entry.leaf_id),
            })
            .collect()
    }

    /// 校验栏位结构和重复叶；保存与进房通过 validate_slots 一并检查非空叶资格。
    pub fn validate_hotbar(&self, entries: &[SkillSlotInfo]) -> Result<(), HotbarError> {
        validate_hotbar_entries(&self.hotbar_slots, entries)?;
        if entries.len() != self.hotbar_slots.len() {
            return Err(HotbarError::IncompleteCoverage);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillUpgradeError {
    UnknownLeaf,
    NotLearned,
    LevelLimit,
    RoleLevel,
    ExpectedLevelMismatch,
    ProfessionMismatch,
}

impl SkillUpgradeError {
    pub const fn code(self) -> i32 {
        match self {
            Self::UnknownLeaf => 3,
            Self::NotLearned => 4,
            Self::LevelLimit => 5,
            Self::RoleLevel => 6,
            Self::ExpectedLevelMismatch => 7,
            Self::ProfessionMismatch => 8,
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::UnknownLeaf => "unknown skill leaf",
            Self::NotLearned => "skill is not learned in current profession chain",
            Self::LevelLimit => "skill level limit reached",
            Self::RoleLevel => "character level is too low",
            Self::ExpectedLevelMismatch => "skill level changed; retry with confirmed level",
            Self::ProfessionMismatch => "profession changed; reload character",
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum ProfessionChange {
    Unchanged,
    Replace(Vec<SkillSlotInfo>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfessionError {
    Unknown,
    DifferentClass,
    BaseTarget,
    MissingLoadout,
    InvalidCurrent,
}

impl ProfessionError {
    pub const fn code(self) -> i32 {
        match self {
            Self::Unknown => 3,
            Self::DifferentClass => 4,
            Self::BaseTarget => 5,
            Self::MissingLoadout => 6,
            Self::InvalidCurrent => 8,
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::Unknown => "unknown profession",
            Self::DifferentClass => "profession belongs to a different character class",
            Self::BaseTarget => "target profession must be advanced",
            Self::MissingLoadout => "profession has no default loadout",
            Self::InvalidCurrent => "invalid current profession",
        }
    }
}

/// 装配栏绑定不合法的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotbarError {
    /// 栏位不是 hotbar_slot 表中的 id。
    UnknownSlot,
    /// 同一栏位出现多次。
    DuplicateSlot,
    /// 条目 id 为负数。
    InvalidLeafId,
    /// 同一非空条目装在多个栏位。
    DuplicateLeaf,
    /// 未覆盖 hotbar_slot 表的全部栏位。
    IncompleteCoverage,
}

impl HotbarError {
    /// 对客户端的错误码，与 progress 同步接口的其它错误码（-1/2/401）不冲突。
    pub const fn code(self) -> i32 {
        match self {
            Self::UnknownSlot => 3,
            Self::DuplicateSlot => 4,
            Self::InvalidLeafId => 5,
            Self::DuplicateLeaf => 6,
            Self::IncompleteCoverage => 7,
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::UnknownSlot => "unknown hotbar slot",
            Self::DuplicateSlot => "duplicate hotbar slot",
            Self::InvalidLeafId => "invalid skill leaf id",
            Self::DuplicateLeaf => "duplicate skill leaf in hotbar",
            Self::IncompleteCoverage => "hotbar must cover every slot",
        }
    }
}

fn validate_hotbar_entries(
    slots: &[HotbarSlotId],
    entries: &[SkillSlotInfo],
) -> Result<(), HotbarError> {
    let mut seen_slots = HashSet::new();
    let mut seen_leaves = HashSet::new();
    for entry in entries {
        let slot = HotbarSlotId(entry.slot);
        if !slots.contains(&slot) {
            return Err(HotbarError::UnknownSlot);
        }
        if !seen_slots.insert(slot) {
            return Err(HotbarError::DuplicateSlot);
        }
        if entry.leaf_id < 0 {
            return Err(HotbarError::InvalidLeafId);
        }
        if entry.leaf_id != 0 && !seen_leaves.insert(entry.leaf_id) {
            return Err(HotbarError::DuplicateLeaf);
        }
    }
    Ok(())
}

fn load_professions(lua: &Lua, dir: &Path) -> anyhow::Result<Vec<ProfessionRow>> {
    eval_rows(lua, dir, "profession")?
        .iter()
        .map(|row| {
            let parent = row.get::<i32>("parentProfessionId")?;
            Ok(ProfessionRow {
                id: ProfessionId(row.get::<i32>("id")?),
                base_class_id: CharacterClassId(row.get::<i32>("baseClassId")?),
                parent: (parent != 0).then_some(ProfessionId(parent)),
                base_skins: ProfessionBaseSkins {
                    hair: ResFashionId(row.get("defaultHair")?),
                    clothes: ResFashionId(row.get("defaultClothes")?),
                    skin: ResFashionId(row.get("defaultSkin")?),
                },
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()
        .context("profession")
}

fn load_appearance_resources(lua: &Lua, dir: &Path) -> anyhow::Result<Vec<ResFashionId>> {
    eval_rows(lua, dir, "res_fashion")?
        .iter()
        .map(|row| Ok(ResFashionId(row.get("id")?)))
        .collect::<anyhow::Result<Vec<_>>>()
        .context("res_fashion")
}

fn eval_rows(lua: &Lua, dir: &Path, name: &str) -> anyhow::Result<Vec<Table>> {
    let path = dir.join(format!("{name}.lua"));
    let source = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let table: Table = lua
        .load(source)
        .set_name(format!("@{}", path.display()))
        .eval()
        .with_context(|| format!("failed to evaluate {}", path.display()))?;
    table
        .sequence_values::<Table>()
        .collect::<mlua::Result<Vec<_>>>()
        .with_context(|| format!("{} must return an array of rows", path.display()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn repository_profession_tables() -> GameTables {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
        GameTables::load(&dir).unwrap()
    }

    /// 测试用的小表：3 个栏位；基础职业 1/2/4，职业 11 缺少默认装配。
    pub(crate) fn sample_tables() -> GameTables {
        let mut tables = GameTables::from_rows(
            vec![HotbarSlotId(1), HotbarSlotId(2), HotbarSlotId(3)],
            vec![
                ProfessionRow {
                    id: ProfessionId(1),
                    base_class_id: CharacterClassId(1),
                    parent: None,
                    base_skins: ProfessionBaseSkins::default(),
                },
                ProfessionRow {
                    id: ProfessionId(11),
                    base_class_id: CharacterClassId(1),
                    parent: Some(ProfessionId(1)),
                    base_skins: ProfessionBaseSkins {
                        hair: ResFashionId(1104),
                        clothes: ResFashionId(1102),
                        skin: ResFashionId(1107),
                    },
                },
                ProfessionRow {
                    id: ProfessionId(12),
                    base_class_id: CharacterClassId(1),
                    parent: Some(ProfessionId(1)),
                    base_skins: ProfessionBaseSkins {
                        hair: ResFashionId(1204),
                        clothes: ResFashionId(1202),
                        skin: ResFashionId(0),
                    },
                },
                ProfessionRow {
                    id: ProfessionId(2),
                    base_class_id: CharacterClassId(2),
                    parent: None,
                    base_skins: ProfessionBaseSkins::default(),
                },
                ProfessionRow {
                    id: ProfessionId(4),
                    base_class_id: CharacterClassId(4),
                    parent: None,
                    base_skins: ProfessionBaseSkins::default(),
                },
            ],
            vec![
                DefaultLoadoutRow {
                    profession_id: ProfessionId(1),
                    hotbar_leaf_ids: vec![100, 0, 300],
                },
                DefaultLoadoutRow {
                    profession_id: ProfessionId(12),
                    hotbar_leaf_ids: vec![0, 1200, 0],
                },
                DefaultLoadoutRow {
                    profession_id: ProfessionId(2),
                    hotbar_leaf_ids: vec![0, 200, 0],
                },
                DefaultLoadoutRow {
                    profession_id: ProfessionId(4),
                    hotbar_leaf_ids: vec![400, 401, 402],
                },
            ],
            vec![
                SkillTreeRow {
                    id: SkillTreeId(70),
                    profession_id: ProfessionId(1),
                    leaf_ids: vec![SkillLeafId(100), SkillLeafId(300)],
                },
                SkillTreeRow {
                    id: SkillTreeId(80),
                    profession_id: ProfessionId(12),
                    leaf_ids: vec![SkillLeafId(1200)],
                },
                SkillTreeRow {
                    id: SkillTreeId(90),
                    profession_id: ProfessionId(2),
                    leaf_ids: vec![SkillLeafId(200)],
                },
            ],
            vec![
                SkillUpgradeRow {
                    id: SkillLeafId(100),
                    upgrade_level_limit: 3,
                    unlock_role_level: 5,
                    upgrade_level_step: 2,
                },
                SkillUpgradeRow {
                    id: SkillLeafId(300),
                    upgrade_level_limit: 1,
                    unlock_role_level: 1,
                    upgrade_level_step: -1,
                },
                SkillUpgradeRow {
                    id: SkillLeafId(1200),
                    upgrade_level_limit: 4,
                    unlock_role_level: -1,
                    upgrade_level_step: -1,
                },
                SkillUpgradeRow {
                    id: SkillLeafId(200),
                    upgrade_level_limit: -1,
                    unlock_role_level: 1,
                    upgrade_level_step: 1,
                },
            ],
        )
        .unwrap();
        tables.selection = SelectionRules::sample();
        tables
    }

    fn slot(slot: i32, leaf_id: i32) -> SkillSlotInfo {
        SkillSlotInfo { slot, leaf_id }
    }

    pub(crate) fn sixteen_slot_tables() -> GameTables {
        let mut tables = sample_tables();
        tables.hotbar_slots = (1..=16).map(HotbarSlotId).collect();
        tables
    }

    #[test]
    fn hotbar_sixteen_slots_load_defaults_validate_full_save_and_profession_change() {
        let fixture = sample_tables();
        let mut defaults = vec![0; 16];
        defaults[0] = 100;
        defaults[15] = 300;
        let tables = GameTables::from_rows(
            (1..=16).rev().map(HotbarSlotId).collect(),
            vec![*fixture.profession(ProfessionId(1)).unwrap()],
            vec![DefaultLoadoutRow {
                profession_id: ProfessionId(1),
                hotbar_leaf_ids: defaults,
            }],
            vec![],
            vec![],
        )
        .unwrap();
        assert_eq!(
            tables.default_hotbar(ProfessionId(1)).unwrap(),
            &[slot(1, 100), slot(16, 300)]
        );
        let mut saved = tables.default_hotbar_full(ProfessionId(1)).unwrap();
        assert_eq!(saved.len(), 16);
        for position in 13..=16 {
            saved[(position - 1) as usize] = slot(position, position * 100);
        }
        assert_eq!(tables.validate_hotbar(&saved), Ok(()));
        assert_eq!(
            tables.validate_hotbar(&saved[..15]),
            Err(HotbarError::IncompleteCoverage)
        );
        saved[15].slot = 17;
        assert_eq!(
            tables.validate_hotbar(&saved),
            Err(HotbarError::UnknownSlot)
        );

        let tables = sixteen_slot_tables();
        let ProfessionChange::Replace(slots) = tables
            .profession_change(CharacterClassId(1), ProfessionId(1), ProfessionId(12))
            .unwrap()
        else {
            panic!("expected profession defaults");
        };
        assert_eq!(slots.len(), 16);
        assert_eq!(slots.last(), Some(&slot(16, 0)));
        assert_eq!(tables.validate_hotbar(&slots), Ok(()));
    }

    #[test]
    fn profession_appearance_rejects_unknown_resource_and_malformed_lineage_at_load() {
        let tables = sample_tables();
        let resources = [1104, 1102, 1107, 1204, 1202].map(ResFashionId);
        assert!(tables.validate_appearance_resources(&resources).is_ok());
        assert!(
            tables
                .validate_appearance_resources(&resources[..4])
                .is_err()
        );

        let base = tables.profession(ProfessionId(1)).unwrap();
        let advanced = tables.profession(ProfessionId(11)).unwrap();
        let invalid = [
            ProfessionRow {
                base_skins: advanced.base_skins,
                ..*base
            },
            ProfessionRow {
                base_skins: ProfessionBaseSkins {
                    hair: ResFashionId(-1),
                    ..advanced.base_skins
                },
                ..*advanced
            },
            ProfessionRow {
                parent: Some(ProfessionId(999)),
                ..*advanced
            },
            ProfessionRow {
                base_class_id: CharacterClassId(2),
                ..*advanced
            },
        ];
        for row in invalid {
            let rows = if row.parent.is_none() {
                vec![row]
            } else {
                vec![*base, row]
            };
            assert!(
                GameTables::from_rows(vec![HotbarSlotId(1)], rows, vec![], vec![], vec![]).is_err()
            );
        }
    }

    #[test]
    fn skill_upgrade_adds_one_at_role_level_threshold_and_respects_cap() {
        let t = sample_tables();
        let upgrade = |role, current, expected| {
            t.skill_upgrade(
                CharacterClassId(1),
                ProfessionId(12),
                ProfessionId(12),
                SkillLeafId(100),
                role,
                current,
                expected,
            )
        };
        assert_eq!(upgrade(6, 1, 1), Err(SkillUpgradeError::RoleLevel));
        assert_eq!(upgrade(7, 1, 1), Ok(2));
        assert_eq!(upgrade(8, 2, 2), Err(SkillUpgradeError::RoleLevel));
        assert_eq!(upgrade(9, 2, 2), Ok(3));
        assert_eq!(upgrade(100, 3, 3), Err(SkillUpgradeError::LevelLimit));
        assert_eq!(
            upgrade(100, 2, 1),
            Err(SkillUpgradeError::ExpectedLevelMismatch)
        );
        assert_eq!(
            upgrade(100, 1, 0),
            Err(SkillUpgradeError::ExpectedLevelMismatch)
        );
    }

    #[test]
    fn skill_upgrade_rejects_unknown_foreign_and_mismatched_profession() {
        let t = sample_tables();
        let upgrade = |profession, expected_profession, leaf| {
            t.skill_upgrade(
                CharacterClassId(1),
                ProfessionId(profession),
                ProfessionId(expected_profession),
                SkillLeafId(leaf),
                100,
                1,
                1,
            )
        };
        assert_eq!(upgrade(1, 1, 999), Err(SkillUpgradeError::UnknownLeaf));
        assert_eq!(upgrade(1, 1, 1200), Err(SkillUpgradeError::NotLearned));
        assert_eq!(upgrade(12, 12, 200), Err(SkillUpgradeError::NotLearned));
        assert_eq!(
            upgrade(12, 1, 100),
            Err(SkillUpgradeError::ProfessionMismatch)
        );
        assert_eq!(
            upgrade(2, 2, 200),
            Err(SkillUpgradeError::ProfessionMismatch)
        );
        assert_eq!(
            upgrade(999, 999, 100),
            Err(SkillUpgradeError::ProfessionMismatch)
        );
    }

    #[test]
    fn skill_upgrade_uses_signed_config_values_without_sentinel_reinterpretation() {
        let t = sample_tables();
        assert_eq!(
            t.skill_upgrade(
                CharacterClassId(1),
                ProfessionId(12),
                ProfessionId(12),
                SkillLeafId(1200),
                1,
                1,
                1
            ),
            Ok(2)
        );
        assert_eq!(
            t.skill_upgrade(
                CharacterClassId(2),
                ProfessionId(2),
                ProfessionId(2),
                SkillLeafId(200),
                100,
                1,
                1
            ),
            Err(SkillUpgradeError::LevelLimit)
        );
        assert_eq!(
            t.skill_upgrade(
                CharacterClassId(1),
                ProfessionId(1),
                ProfessionId(1),
                SkillLeafId(300),
                100,
                1,
                1
            ),
            Err(SkillUpgradeError::LevelLimit)
        );
    }

    #[test]
    fn confirmed_skill_levels_default_chain_to_one_and_preserve_other_professions() {
        let t = sample_tables();
        let saved = [
            SkillLevelInfo {
                leaf_id: 100,
                level: 3,
            },
            SkillLevelInfo {
                leaf_id: 200,
                level: 2,
            },
        ];
        let levels = t.confirmed_skill_levels(ProfessionId(12), &saved);
        assert_eq!(
            levels,
            vec![
                SkillLevelInfo {
                    leaf_id: 100,
                    level: 3
                },
                SkillLevelInfo {
                    leaf_id: 200,
                    level: 2
                },
                SkillLevelInfo {
                    leaf_id: 300,
                    level: 1
                },
                SkillLevelInfo {
                    leaf_id: 1200,
                    level: 1
                },
            ]
        );
    }

    #[test]
    fn base_profession_is_the_parentless_row_of_the_class() {
        let t = sample_tables();
        assert_eq!(
            t.base_profession(CharacterClassId(1)),
            Some(ProfessionId(1))
        );
        assert_eq!(
            t.base_profession(CharacterClassId(4)),
            Some(ProfessionId(4))
        );
        assert_eq!(t.base_profession(CharacterClassId(3)), None);
    }

    #[test]
    fn default_hotbar_skips_empty_slots_in_slot_order() {
        let t = sample_tables();
        assert_eq!(
            t.default_hotbar(ProfessionId(1)).unwrap(),
            &[slot(1, 100), slot(3, 300)]
        );
        assert!(t.default_hotbar(ProfessionId(11)).is_none());
    }

    #[test]
    fn profession_change_switches_sibling_advanced_professions_with_full_loadout() {
        let t = sample_tables();
        let first = t
            .profession_change(CharacterClassId(1), ProfessionId(1), ProfessionId(12))
            .unwrap();
        assert_eq!(
            first,
            ProfessionChange::Replace(vec![slot(1, 0), slot(2, 1200), slot(3, 0)])
        );
        assert_eq!(
            t.profession_change(CharacterClassId(1), ProfessionId(12), ProfessionId(1)),
            Err(ProfessionError::BaseTarget),
        );
        assert_eq!(
            t.profession_change(CharacterClassId(1), ProfessionId(12), ProfessionId(12)),
            Ok(ProfessionChange::Unchanged),
        );
        assert_eq!(
            t.profession_change(CharacterClassId(1), ProfessionId(12), ProfessionId(11)),
            Err(ProfessionError::MissingLoadout),
        );
    }

    #[test]
    fn profession_change_rejects_unknown_cross_class_and_invalid_current() {
        let t = sample_tables();
        assert_eq!(
            t.profession_change(CharacterClassId(1), ProfessionId(1), ProfessionId(999)),
            Err(ProfessionError::Unknown),
        );
        assert_eq!(
            t.profession_change(CharacterClassId(1), ProfessionId(1), ProfessionId(2)),
            Err(ProfessionError::DifferentClass),
        );
        assert_eq!(
            t.profession_change(CharacterClassId(1), ProfessionId(999), ProfessionId(12)),
            Err(ProfessionError::InvalidCurrent),
        );
    }

    #[test]
    fn validate_hotbar_rejects_partial_and_empty_entries() {
        let t = sample_tables();
        assert_eq!(t.validate_hotbar(&[]), Err(HotbarError::IncompleteCoverage));
        assert_eq!(
            t.validate_hotbar(&[slot(1, 100)]),
            Err(HotbarError::IncompleteCoverage)
        );
        assert_eq!(
            t.validate_hotbar(&[slot(1, 100), slot(2, 0), slot(3, 0)]),
            Ok(())
        );
    }

    #[test]
    fn from_rows_sorts_hotbar_slots_by_id() {
        let t = GameTables::from_rows(
            vec![HotbarSlotId(2), HotbarSlotId(1)],
            vec![ProfessionRow {
                id: ProfessionId(1),
                base_class_id: CharacterClassId(1),
                parent: None,
                base_skins: ProfessionBaseSkins::default(),
            }],
            vec![DefaultLoadoutRow {
                profession_id: ProfessionId(1),
                hotbar_leaf_ids: vec![100, 200],
            }],
            vec![],
            vec![],
        )
        .unwrap();
        assert_eq!(t.hotbar_slots(), &[HotbarSlotId(1), HotbarSlotId(2)]);
        assert_eq!(
            t.default_hotbar(ProfessionId(1)).unwrap(),
            &[slot(1, 100), slot(2, 200)]
        );
    }

    #[test]
    fn validate_hotbar_rejects_bad_entries() {
        let t = sample_tables();
        assert_eq!(
            t.validate_hotbar(&[slot(0, 100)]),
            Err(HotbarError::UnknownSlot)
        );
        assert_eq!(
            t.validate_hotbar(&[slot(4, 100)]),
            Err(HotbarError::UnknownSlot)
        );
        assert_eq!(
            t.validate_hotbar(&[slot(1, 100), slot(1, 200)]),
            Err(HotbarError::DuplicateSlot)
        );
        assert_eq!(
            t.validate_hotbar(&[slot(2, -1)]),
            Err(HotbarError::InvalidLeafId)
        );
        assert_eq!(
            t.validate_hotbar(&[slot(1, 100), slot(2, 100)]),
            Err(HotbarError::DuplicateLeaf)
        );
    }

    #[test]
    fn from_rows_rejects_inconsistent_tables() {
        let base = |id, class| ProfessionRow {
            id: ProfessionId(id),
            base_class_id: CharacterClassId(class),
            parent: None,
            base_skins: ProfessionBaseSkins::default(),
        };
        let slots = || vec![HotbarSlotId(1), HotbarSlotId(2)];
        assert!(GameTables::from_rows(vec![], vec![], vec![], vec![], vec![]).is_err());
        assert!(
            GameTables::from_rows(
                vec![HotbarSlotId(1), HotbarSlotId(1)],
                vec![],
                vec![],
                vec![],
                vec![]
            )
            .is_err()
        );
        assert!(
            GameTables::from_rows(
                slots(),
                vec![base(1, 1), base(2, 1)],
                vec![],
                vec![],
                vec![]
            )
            .is_err()
        );
        let orphan = ProfessionRow {
            parent: Some(ProfessionId(9)),
            ..base(11, 1)
        };
        assert!(
            GameTables::from_rows(slots(), vec![base(1, 1), orphan], vec![], vec![], vec![])
                .is_err()
        );
        let wrong_len = DefaultLoadoutRow {
            profession_id: ProfessionId(1),
            hotbar_leaf_ids: vec![100],
        };
        assert!(
            GameTables::from_rows(slots(), vec![base(1, 1)], vec![wrong_len], vec![], vec![])
                .is_err()
        );
        let dup_leaf = DefaultLoadoutRow {
            profession_id: ProfessionId(1),
            hotbar_leaf_ids: vec![100, 100],
        };
        assert!(
            GameTables::from_rows(slots(), vec![base(1, 1)], vec![dup_leaf], vec![], vec![])
                .is_err()
        );
    }

    /// 仓库里的真实源表必须能通过加载与校验。
    #[test]
    fn repository_tables_load() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
        let t = GameTables::load(&dir).unwrap();
        assert_eq!(
            t.hotbar_slots(),
            &(1..=16).map(HotbarSlotId).collect::<Vec<_>>()
        );
        for profession in t.professions.keys() {
            let defaults = t.default_hotbar_full(*profession).unwrap();
            assert_eq!(t.validate_hotbar(&defaults), Ok(()));
            assert!(
                defaults
                    .iter()
                    .filter(|slot| slot.slot >= 13)
                    .all(|slot| slot.leaf_id == 0)
            );
        }
        for class_id in [1, 2, 4] {
            let profession = t
                .base_profession(CharacterClassId(class_id))
                .unwrap_or_else(|| panic!("class {class_id} has no base profession"));
            assert!(t.default_hotbar(profession).is_some());
            let levels = t.confirmed_skill_levels(profession, &[]);
            assert!(!levels.is_empty());
            assert!(levels.iter().all(|entry| entry.level == 1));
        }
        // 当前项目统一上限为 99，固定动作与其他已学技能使用相同规则。
        let upgrade = |level| {
            t.skill_upgrade(
                CharacterClassId(1),
                ProfessionId(1),
                ProfessionId(1),
                SkillLeafId(10010),
                100,
                level,
                level,
            )
        };
        assert_eq!(upgrade(1), Ok(2));
        assert_eq!(upgrade(98), Ok(99));
        assert_eq!(upgrade(99), Err(SkillUpgradeError::LevelLimit));
    }
}
