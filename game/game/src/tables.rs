//! 游戏服从 table/ 与同级的 story/ 加载 Lua 源表。
//!
//! 加载创角、职业、武器、普通装配、时装、宠物与转职技能权限，启动时校验跨表引用。
//! battle 服独立复核装配并负责施放；这里不读取技能伤害或消耗公式。

mod creation;
mod dungeon;
mod pets;
mod profession_skill_access;
mod prologue;
mod selection;
mod story;
pub(crate) use dungeon::{CopyId, RoomId};
pub(crate) use dungeon::phase_one::{CopyTarget, Difficulty, PhaseOneAccess, PhaseOnePve};
use profession_skill_access::LoadedProfessionSkillAccess;
pub(crate) use profession_skill_access::{TransferCompletionKey, TransferQualification};
pub(crate) use prologue::PrologueConfig;
use selection::SelectionRules;
#[cfg(test)]
pub(crate) use selection::tests::selection_tables;

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::path::Path;

use anyhow::{Context, bail, ensure};
use mlua::{Lua, Table, Value};
use protocol::types::SkillSlotInfo;

use crate::player::mainline::{MainlineRules, NpcId, NpcPlacement};
use crate::player::character::prologue::CreationPolicy;

/// 装配栏位 id（hotbar_slot 表 id）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HotbarSlotId(pub i32);

// 对应战斗端 kHotbarKeyCount；槽位主键不等于 Lua 行号。
const HOTBAR_KEY_COUNT: i32 = 16;

/// 职业 id（profession 表 id），与创角职业 class_id 是不同的概念。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProfessionId(pub i32);

/// 创角职业 id（characters.class_id）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CharacterClassId(pub i32);

/// skill_leaf 表条目 id；用于校验装配技能与武器映射。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SkillLeafId(pub i32);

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
    dungeons: dungeon::DungeonCatalog,
    fashions: creation::FashionCatalog,
    pets: pets::PetCatalog,
    stories: story::StoryCatalog,
    phase_one: PhaseOneConfig,
    // None only during construction or in an explicit synthetic test fixture.
    profession_skill_access: Option<LoadedProfessionSkillAccess>,
    prologue_creation: CreationPolicy,
    hotbar_slots: Vec<HotbarSlotId>,
    professions: HashMap<ProfessionId, ProfessionRow>,
    base_professions: HashMap<CharacterClassId, ProfessionId>,
    /// 职业 → 默认装配（只含非空栏位，按栏位顺序）。
    default_loadouts: HashMap<ProfessionId, Vec<SkillSlotInfo>>,
}

#[derive(Debug)]
enum PhaseOneConfig {
    Loaded {
        rules: MainlineRules,
        pve: PhaseOnePve,
    },
    #[cfg(test)]
    FixtureWithoutPhaseOne,
}

impl GameTables {
    /// 从受信 Lua 源表加载规则，并在启动时验证跨表引用。
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        Self::load_with_prologue(dir, None)
    }

    pub(crate) fn prologue_creation_policy(&self) -> CreationPolicy {
        self.prologue_creation
    }

    pub(crate) fn load_with_prologue(
        dir: &Path,
        config: Option<PrologueConfig>,
    ) -> anyhow::Result<Self> {
        let lua = Lua::new();

        let hotbar_slots = eval_rows(&lua, dir, "hotbar_slot")?
            .iter()
            .map(|row| number(row, "id").map(HotbarSlotId))
            .collect::<anyhow::Result<Vec<_>>>()
            .context("hotbar_slot")?;

        ensure!(
            hotbar_slots.len() == HOTBAR_KEY_COUNT as usize,
            "hotbar_slot must contain exactly {HOTBAR_KEY_COUNT} rows"
        );
        let professions = load_professions(&lua, dir)?;

        let loadouts = eval_rows(&lua, dir, "default_loadout")?
            .iter()
            .map(parse_loadout)
            .collect::<anyhow::Result<Vec<_>>>()
            .context("default_loadout")?;

        let dungeons = dungeon::DungeonCatalog::parse(
            &eval_rows(&lua, dir, "chapter")?,
            &eval_rows(&lua, dir, "copy")?,
            &eval_rows(&lua, dir, "stage")?,
        )
        .context("invalid party dungeon catalog")?;
        let pve = PhaseOnePve::parse(&eval_rows(&lua, dir, "pve_first_steps")?, &dungeons)
            .context("invalid pve_first_steps rules")?;
        let rules = load_mainline(&lua, dir, &pve)?;
        let mut tables = Self::from_config_rows(
            hotbar_slots,
            professions,
            loadouts,
            PhaseOneConfig::Loaded { rules, pve },
        )
        .with_context(|| format!("invalid config tables in {}", dir.display()))?;
        tables.dungeons = dungeons;
        let resources = tables.validate_appearance_resources(&load_appearance_resources(&lua, dir)?)?;
        tables.stories =
            story::StoryCatalog::parse(&eval_rows(&lua, &dir.join("../story"), "other_story")?)
                .context("other_story")?;
        let skills = eval_rows(&lua, dir, "skill")?;
        let leaves = eval_rows(&lua, dir, "skill_leaf")?;
        let (selection, spines) = SelectionRules::load(
            &lua,
            dir,
            &skills,
            &leaves,
            &resources,
            &tables,
        )
        .with_context(|| format!("invalid selection tables in {}", dir.display()))?;
        // 只在加载期间共享同一份已校验的骨架集合，不把资源索引留在运行时。
        tables.pets =
            pets::PetCatalog::parse(&eval_rows(&lua, dir, "pet")?, &spines).context("pet")?;
        tables.selection = selection;
        tables.profession_skill_access = Some(LoadedProfessionSkillAccess::load(
            &lua, dir, &tables, &skills, &leaves,
        ).context("invalid profession skill access tables")?);
        tables.index_fashions(
            &eval_rows(&lua, dir, "fashion")?,
            &eval_rows(&lua, dir, "fashion_suit")?,
        )?;
        for (profession, entries) in &tables.default_loadouts {
            for entry in entries {
                tables
                    .validate_hotbar_leaf(entry.leaf_id)
                    .with_context(|| {
                        format!("default_loadout {} slot {}", profession.0, entry.slot)
                    })?;
            }
        }
        if let Some(config) = config {
            tables.prologue_creation = config
                .resolve(&lua, dir, &tables, &skills, &leaves)
                .context("invalid prologue creation policy")?;
        }
        Ok(tables)
    }

    #[cfg(test)]
    fn from_rows(
        hotbar_slots: Vec<HotbarSlotId>,
        professions: Vec<ProfessionRow>,
        loadouts: Vec<DefaultLoadoutRow>,
    ) -> anyhow::Result<Self> {
        Self::from_config_rows(
            hotbar_slots,
            professions,
            loadouts,
            PhaseOneConfig::FixtureWithoutPhaseOne,
        )
    }

    /// 由已解析的表行构建并校验。
    fn from_config_rows(
        hotbar_slots: Vec<HotbarSlotId>,
        professions: Vec<ProfessionRow>,
        loadouts: Vec<DefaultLoadoutRow>,
        phase_one: PhaseOneConfig,
    ) -> anyhow::Result<Self> {
        ensure!(!hotbar_slots.is_empty(), "hotbar_slot table is empty");
        let mut hotbar_slots = hotbar_slots;
        hotbar_slots.sort_by_key(|slot| slot.0);
        let mut seen_slots = HashSet::new();
        for slot in &hotbar_slots {
            ensure!(
                (1..=HOTBAR_KEY_COUNT).contains(&slot.0),
                "hotbar_slot id {} must be in 1..={HOTBAR_KEY_COUNT}",
                slot.0
            );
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

        Ok(Self {
            selection: SelectionRules::default(),
            dungeons: dungeon::DungeonCatalog::default(),
            fashions: creation::FashionCatalog::default(),
            pets: pets::PetCatalog::default(),
            stories: story::StoryCatalog::default(),
            phase_one,
            profession_skill_access: None,
            prologue_creation: CreationPolicy::Disabled,
            hotbar_slots,
            professions: by_id,
            base_professions,
            default_loadouts,
        })
    }

    #[allow(dead_code)] // Consumed by the mainline player adapter.
    pub(crate) fn mainline(&self) -> &MainlineRules {
        match &self.phase_one {
            PhaseOneConfig::Loaded { rules, .. } => rules,
            #[cfg(test)]
            PhaseOneConfig::FixtureWithoutPhaseOne => {
                panic!("this GameTables fixture has no mainline configuration")
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn phase_one_pve_if_loaded(&self) -> Option<&PhaseOnePve> {
        match &self.phase_one {
            PhaseOneConfig::Loaded { pve, .. } => Some(pve),
            PhaseOneConfig::FixtureWithoutPhaseOne => None,
        }
    }

    pub(crate) fn phase_one_pve(&self) -> &PhaseOnePve {
        match &self.phase_one {
            PhaseOneConfig::Loaded { pve, .. } => pve,
            #[cfg(test)]
            PhaseOneConfig::FixtureWithoutPhaseOne => {
                panic!("this GameTables fixture has no phase-one PvE configuration")
            }
        }
    }

    pub fn hotbar_slots(&self) -> &[HotbarSlotId] {
        &self.hotbar_slots
    }

    fn validate_appearance_resources(&self, resources: &[ResFashionId]) -> anyhow::Result<HashSet<ResFashionId>> {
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
        Ok(known)
    }

    /// 创角职业对应的基础职业（parentProfessionId 为 0 的那一行）。
    pub fn base_profession(&self, class_id: CharacterClassId) -> Option<ProfessionId> {
        self.base_professions.get(&class_id).copied()
    }

    pub fn profession(&self, profession_id: ProfessionId) -> Option<&ProfessionRow> {
        self.professions.get(&profession_id)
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

fn parse_loadout(row: &Table) -> anyhow::Result<DefaultLoadoutRow> {
    let profession_id = ProfessionId(number(row, "id")?);
    let leaves: Table = row
        .raw_get("hotbarLeafIds")
        .context("expected hotbarLeafIds array")?;
    let count = dense_len(&leaves).context("hotbarLeafIds")?;
    let hotbar_leaf_ids = (1..=count)
        .map(|index| {
            integer(leaves.raw_get(index)?).with_context(|| format!("hotbarLeafIds[{index}]"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(DefaultLoadoutRow {
        profession_id,
        hotbar_leaf_ids,
    })
}

fn load_professions(lua: &Lua, dir: &Path) -> anyhow::Result<Vec<ProfessionRow>> {
    eval_rows(lua, dir, "profession")?
        .iter()
        .map(|row| {
            let parent = number(row, "parentProfessionId")?;
            Ok(ProfessionRow {
                id: ProfessionId(number(row, "id")?),
                base_class_id: CharacterClassId(number(row, "baseClassId")?),
                parent: (parent != 0).then_some(ProfessionId(parent)),
                base_skins: ProfessionBaseSkins {
                    hair: ResFashionId(number(row, "defaultHair")?),
                    clothes: ResFashionId(number(row, "defaultClothes")?),
                    skin: ResFashionId(number(row, "defaultSkin")?),
                },
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()
        .context("profession")
}

fn load_appearance_resources(lua: &Lua, dir: &Path) -> anyhow::Result<Vec<ResFashionId>> {
    eval_rows(lua, dir, "res_fashion")?
        .iter()
        .map(|row| number(row, "id").map(ResFashionId))
        .collect::<anyhow::Result<Vec<_>>>()
        .context("res_fashion")
}

fn integer(value: Value) -> anyhow::Result<i32> {
    let Value::Integer(value) = value else {
        bail!("expected integer, got {}", value.type_name());
    };
    i32::try_from(value).with_context(|| format!("{value} is outside int32"))
}

fn number(row: &Table, name: &str) -> anyhow::Result<i32> {
    integer(row.raw_get(name)?).with_context(|| format!("invalid field {name}"))
}

// Lua 的长度只保证给出一个边界；所有键均为正整数且最大键等于键数才无空洞。
fn dense_len(array: &Table) -> anyhow::Result<usize> {
    let mut count = 0;
    let mut max = 0;
    for pair in array.pairs::<Value, Value>() {
        let (Value::Integer(index), _) = pair? else {
            bail!("expected integer array index");
        };
        ensure!(index > 0, "invalid array index {index}");
        max = max.max(usize::try_from(index)?);
        count += 1;
    }
    ensure!(
        max == count,
        "sparse array: {count} entries through index {max}"
    );
    Ok(count)
}

fn read_rows(array: &Table) -> anyhow::Result<Vec<Table>> {
    let count = dense_len(array)?;
    (1..=count)
        .map(|index| {
            let row: Table = array
                .raw_get(index)
                .with_context(|| format!("expected table at row {index}"))?;
            for pair in row.pairs::<Value, Value>() {
                ensure!(
                    matches!(pair?.0, Value::String(_)),
                    "expected string field name at row {index}"
                );
            }
            Ok(row)
        })
        .collect()
}

fn load_mainline(
    lua: &Lua,
    dir: &Path,
    pve: &PhaseOnePve,
) -> anyhow::Result<MainlineRules> {
    let rules = MainlineRules::parse(eval_table(lua, dir, "mainline_task")?)
        .context("invalid mainline_task rules")?;
    let towns = eval_rows(lua, dir, "town")?;
    let npcs = eval_rows(lua, dir, "npc")?;
    let placements = mainline_placements(&towns, &npcs)
        .context("invalid town or npc source for mainline_task")?;
    rules.validate_references(
        |target| pve.contains(target),
        |npc| placements.get(&(npc.town_id, npc.slot)) == Some(&npc),
    ).context("invalid mainline_task references")?;
    Ok(rules)
}

fn mainline_placements(
    towns: &[Table],
    npcs: &[Table],
) -> anyhow::Result<HashMap<(NonZeroU32, NonZeroU32), NpcPlacement>> {
    let positive = |value: i32| u32::try_from(value).ok().and_then(NonZeroU32::new);
    let mut known_npcs = HashSet::new();
    for row in npcs {
        let id = number(row, "id")?;
        let id = positive(id).with_context(|| format!("invalid npc id {id}"))?;
        ensure!(known_npcs.insert(NpcId(id)), "duplicate npc id {id}");
    }
    let mut town_ids = HashSet::new();
    let mut placements = HashMap::new();
    for row in towns {
        let id = number(row, "id")?;
        ensure!(id >= 0 && town_ids.insert(id), "invalid or duplicate town id {id}");
        let read_column = |name| -> anyhow::Result<Vec<i32>> {
            let column: Table = row.raw_get(name)?;
            (1..=dense_len(&column)?)
                .map(|index| integer(column.raw_get(index)?))
                .collect()
        };
        let column = |name| read_column(name).with_context(|| format!("town {id} {name}"));
        let ids = column("npcIds")?;
        let slots = column("npcSlots")?;
        let xs = column("npcPosX")?;
        let zs = column("npcPosZ")?;
        ensure!(ids.len() == slots.len() && ids.len() == xs.len() && ids.len() == zs.len(),
            "town {id} NPC placement columns have different lengths");
        let Some(town_id) = positive(id) else { continue };
        for (npc_id, slot) in ids.into_iter().zip(slots) {
            // Town treats NPC id zero as an empty slot, even if it retains a position.
            if npc_id == 0 {
                continue;
            }
            let npc_id = NpcId(positive(npc_id).with_context(|| format!("invalid NPC id in town {id}"))?);
            let slot = positive(slot).with_context(|| format!("invalid NPC slot {slot} in town {id}"))?;
            // Some towns contain unrelated NPCs; only task contacts must resolve into npc.lua.
            let binding = NpcPlacement { town_id, slot, npc_id };
            ensure!(placements.insert((town_id, slot), binding).is_none(),
                "duplicate NPC slot {slot} in town {id}");
        }
    }
    placements.retain(|_, binding| known_npcs.contains(&binding.npc_id));
    Ok(placements)
}

fn eval_table(lua: &Lua, dir: &Path, name: &str) -> anyhow::Result<Table> {
    let path = dir.join(format!("{name}.lua"));
    let source = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    lua
        .load(source)
        .set_name(format!("@{}", path.display()))
        .eval()
        .with_context(|| format!("failed to evaluate {}", path.display()))
}

fn eval_rows(lua: &Lua, dir: &Path, name: &str) -> anyhow::Result<Vec<Table>> {
    // 创角、技能隔离与序章必须使用同一次 Lua 求值的结果。注册表仅存活于本次加载。
    let array = if matches!(name, "create_role" | "prologue_preset") {
        let path = dir.join(format!("{name}.lua"));
        let key = path.to_str().context("invalid Lua table path")?;
        if let Some(array) = lua.named_registry_value::<Option<Table>>(key)? {
            array
        } else {
            let array = eval_table(lua, dir, name)?;
            lua.set_named_registry_value(key, array.clone())?;
            array
        }
    } else {
        eval_table(lua, dir, name)?
    };
    read_rows(&array)
        .with_context(|| format!("invalid row array in {}", dir.join(format!("{name}.lua")).display()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn mainline_contacts_use_the_npc_at_the_exact_town_slot() {
        let lua = Lua::new();
        let npcs = lua.load("return {{id=4}, {id=7}}").eval::<Table>().unwrap();
        let towns = lua.load(
            "return {{id=41, npcSlots={2,1}, npcIds={4,7}, npcPosX={10,20}, npcPosZ={30,40}}}",
        ).eval::<Table>().unwrap();
        let placements = mainline_placements(&read_rows(&towns).unwrap(), &read_rows(&npcs).unwrap())
            .unwrap();
        let town = NonZeroU32::new(41).unwrap();
        assert_eq!(placements[&(town, NonZeroU32::new(1).unwrap())].npc_id.0.get(), 7);
        assert_eq!(placements[&(town, NonZeroU32::new(2).unwrap())].npc_id.0.get(), 4);
    }

    #[test]
    fn repository_mainline_uses_real_phase_one_tables() {
        use crate::player::mainline::{
            AcceptAt, CharacterFacts, CharacterId, MainlineView, Reward, Step, TaskId,
        };

        let tables = repository_profession_tables();
        let rules = tables.mainline();
        let level = NonZeroU32::new(1).unwrap();
        let interaction = rules.interaction();
        assert_eq!((interaction.max_delta_x.get(), interaction.max_delta_z.get()), (100, 40));
        let normal_second = CopyTarget {
            copy: CopyId(102), difficulty: Difficulty::Normal,
        };
        assert!(tables.phase_one_pve().contains(normal_second));
        assert!(!tables.phase_one_pve().contains(CopyTarget {
            difficulty: Difficulty::Hard,
            ..normal_second
        }));
        let character = CharacterId(31);
        let state = rules.start(character);
        let facts = CharacterFacts {
            character,
            level,
            clears: &HashSet::new(),
            town: None,
        };
        let MainlineView::Current(task) = rules.view(&state, &facts).unwrap() else {
            panic!("missing mainline entry task");
        };
        assert_eq!(task.task, TaskId(level));
        assert_eq!(task.reward, Reward::None);
        assert_eq!(task.rule_version, rules.rule_version());
        assert_eq!(task.acceptance, None);
        assert!(matches!(task.step, Step::Accept(AcceptAt::List, _)));
    }

    #[test]
    fn malformed_lua_rows_reject_holes_mixed_keys_and_non_records() {
        let lua = Lua::new();
        for source in [
            "{{id=1}, [3]={id=2}}",
            "{[2]={id=2}}",
            "{{id=1}, [0]={id=2}}",
            "{{id=1}, [-1]={id=2}}",
            "{{id=1}, ['2']={id=2}}",
            "{{id=1}, [1.5]={id=2}}",
            "{{id=1}, hidden={id=2}}",
            "{{id=1}, false}",
            "{{id=1, [1]=2}}",
        ] {
            let array = lua.load(source).eval::<Table>().unwrap();
            assert!(read_rows(&array).is_err(), "accepted {source}");
        }
        let array = lua.load("{[2]={id=10}, [1]={id=20}}").eval().unwrap();
        let rows = read_rows(&array).unwrap();
        assert_eq!(number(&rows[0], "id").unwrap(), 20);
        assert_eq!(number(&rows[1], "id").unwrap(), 10);
    }

    #[test]
    fn malformed_lua_loadout_rejects_coercion_missing_fields_and_hidden_slots() {
        let lua = Lua::new();
        for source in [
            "{hotbarLeafIds={0}}",
            "{id=1}",
            "{id='1', hotbarLeafIds={0}}",
            "{id=1.5, hotbarLeafIds={0}}",
            "{id=2147483648, hotbarLeafIds={0}}",
            "{id=1, hotbarLeafIds={0, [3]=1}}",
            "{id=1, hotbarLeafIds={0, hidden=1}}",
            "{id=1, hotbarLeafIds={0, '2'}}",
            "{id=1, hotbarLeafIds={0, 2.5}}",
            "{id=1, hotbarLeafIds={0, false}}",
            "{id=1, hotbarLeafIds={0, 2147483648}}",
            "setmetatable({hotbarLeafIds={0}}, {__index={id=1}})",
        ] {
            let row = lua.load(source).eval::<Table>().unwrap();
            assert!(parse_loadout(&row).is_err(), "accepted {source}");
        }
        let row = lua
            .load("{id=1, hotbarLeafIds={[2]=0, [1]=7}}")
            .eval()
            .unwrap();
        assert_eq!(parse_loadout(&row).unwrap().hotbar_leaf_ids, [7, 0]);
        assert!(GameTables::from_rows(vec![HotbarSlotId(17)], vec![], vec![]).is_err());
    }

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
        )
        .unwrap();
        tables.selection = SelectionRules::sample();
        tables.dungeons = dungeon::DungeonCatalog::sample();
        tables.pets = pets::PetCatalog::sample();
        tables.stories = story::StoryCatalog::sample();
        tables.index_sample_fashions();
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
                GameTables::from_rows(vec![HotbarSlotId(1)], rows, vec![]).is_err()
            );
        }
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
        assert!(GameTables::from_rows(vec![], vec![], vec![]).is_err());
        assert!(
            GameTables::from_rows(
                vec![HotbarSlotId(1), HotbarSlotId(1)],
                vec![],
                vec![]
            )
            .is_err()
        );
        assert!(
            GameTables::from_rows(
                slots(),
                vec![base(1, 1), base(2, 1)],
                vec![]
            )
            .is_err()
        );
        let orphan = ProfessionRow {
            parent: Some(ProfessionId(9)),
            ..base(11, 1)
        };
        assert!(
            GameTables::from_rows(slots(), vec![base(1, 1), orphan], vec![])
                .is_err()
        );
        let wrong_len = DefaultLoadoutRow {
            profession_id: ProfessionId(1),
            hotbar_leaf_ids: vec![100],
        };
        assert!(
            GameTables::from_rows(slots(), vec![base(1, 1)], vec![wrong_len])
                .is_err()
        );
        let dup_leaf = DefaultLoadoutRow {
            profession_id: ProfessionId(1),
            hotbar_leaf_ids: vec![100, 100],
        };
        assert!(
            GameTables::from_rows(slots(), vec![base(1, 1)], vec![dup_leaf])
                .is_err()
        );
    }

    /// 仓库里的真实源表必须能通过加载与校验。
    #[test]
    fn repository_tables_load() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
        let t = GameTables::load(&dir).unwrap();
        assert!(t.known_story(10_001_010_101));
        assert!(!t.known_story(i64::MAX));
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
        }
    }
}
