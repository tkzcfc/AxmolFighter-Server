pub(crate) use super::selection::SkillId;
use super::{CharacterClassId, GameTables, ProfessionId, ProfessionRow, SkillLeafId, dense_len, eval_rows, eval_table, integer, number};
use anyhow::{Context, Result, bail, ensure};
use mlua::{Lua, Table, Value};
use protocol::types::SkillSlotInfo;
use std::collections::{HashMap, HashSet};
use std::path::Path;

// Matches the packed hero level bound; no content IDs are encoded in the rule loader.
const MAX_HERO_LEVEL: i32 = 150;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct TransferCompletionKey(String);

impl TransferCompletionKey {
    pub(crate) fn parse(value: &str) -> Result<Self> {
        ensure!(
            !value.is_empty() && value.bytes().all(|b| b > b' ' && b != 0x7f),
            "invalid transfer completion key"
        );
        Ok(Self(value.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Both inputs must come from the same authoritative character state. The key
/// set contains only confirmed transfer task deliveries, not story/mainline progress.
pub(crate) struct TransferQualification<'a> {
    pub(crate) base_class: CharacterClassId,
    pub(crate) current_profession: ProfessionId,
    pub(crate) level: i32,
    pub(crate) confirmed_completions: &'a HashSet<TransferCompletionKey>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AccessDenied {
    WrongClass,
    WrongBranch,
    LevelTooLow,
    MissingCompletion,
    UnknownSkill(SkillId),
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct ProfessionSkillAccessRuleId(pub(crate) i32);

/// Use Game's profession and eligible active leaf indexes plus the shared
/// first-profession skill tree. Tree membership is checked only for configured
/// grants, not for ordinary hotbar aliases.
pub(crate) trait ProfessionSkillReferences {
    fn creation_enabled(&self, class: CharacterClassId) -> bool;
    fn base_profession(&self, class: CharacterClassId) -> Option<ProfessionId>;
    fn profession(&self, id: ProfessionId) -> Option<ProfessionRow>;
    fn equippable_skill(&self, leaf: SkillLeafId) -> Option<SkillId>;
    fn first_profession_has_leaf(&self, branch: ProfessionId, leaf: SkillLeafId) -> bool;
}

/// One record per real SkillDef. `next` must match packed `SkillDef::next`
/// (`skill.nextSkill`, 0 or -1 → None), including any converter-generated records
/// that can be reached. `attack_crazy` comes from the lowered `crazy_attack` mapping.
/// Preset-only trial grants are a separate admission path, not transfer evidence.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PlayerSkillLinks {
    pub(crate) skill: SkillId,
    pub(crate) next: Option<SkillId>,
    pub(crate) attack_crazy: Option<SkillId>,
}

/// Classify the actual binding, not the key that happened to trigger it. A
/// hotbar, command or weapon alias of an Attack skill is still Ordinary.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PlayerSkillEntry {
    Ordinary(SkillId),
    Attack(SkillId),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TreeCategory {
    Base,
    First,
}

#[derive(Clone, Copy, Debug)]
struct LearnedEntry {
    leaf: SkillLeafId,
    entry: PlayerSkillEntry,
    fixed: bool,
}

struct SourceLeaf {
    skill: SkillId,
    active: bool,
    basic: i32,
    cast_mode: i32,
    command: bool,
}

impl SourceLeaf {
    fn parse(row: &Table) -> Result<Self> {
        let Value::String(command) = row.raw_get("command")? else {
            bail!("expected string skill_leaf.command");
        };
        // Pack compiles the command; Game only needs whether the leaf can have an off-hotbar entry.
        Ok(Self {
            skill: SkillId(number(row, "skillId")?),
            active: number(row, "activation")? == 1,
            basic: number(row, "basicAction")?,
            cast_mode: number(row, "castMode")?,
            command: !command.as_bytes().is_empty(),
        })
    }

    fn learned_entry(&self, leaf: SkillLeafId) -> Option<LearnedEntry> {
        let fixed = self.basic != 0;
        (self.skill.0 > 0 && (fixed || (self.active && self.command))).then_some(LearnedEntry {
            leaf,
            entry: if self.basic == 1 {
                PlayerSkillEntry::Attack(self.skill)
            } else {
                PlayerSkillEntry::Ordinary(self.skill)
            },
            fixed,
        })
    }
}

struct SourceReferences<'a> {
    tables: &'a GameTables,
    leaves: HashMap<SkillLeafId, SourceLeaf>,
    trees: HashMap<ProfessionId, Vec<LearnedEntry>>,
    owners: HashMap<SkillLeafId, (ProfessionId, TreeCategory)>,
}

impl<'a> SourceReferences<'a> {
    fn parse(tables: &'a GameTables, leaf_rows: &[Table], tree_rows: &[Table]) -> Result<Self> {
        let mut leaves = HashMap::new();
        for row in leaf_rows {
            let leaf = SkillLeafId(number(row, "id")?);
            ensure!(leaves.insert(leaf, SourceLeaf::parse(row)?).is_none(), "duplicate skill_leaf {}", leaf.0);
        }
        let mut owners = HashMap::new();
        let mut trees = HashMap::new();
        let mut ids = HashSet::new();
        for row in tree_rows {
            let id = positive_field(row, "id")?;
            ensure!(ids.insert(id), "duplicate skill_tree id {id}");
            let profession = ProfessionId(positive_field(row, "professionId")?);
            let source = tables.profession(profession)
                .with_context(|| format!("skill_tree {id} references unknown profession {}", profession.0))?;
            let category = match number(row, "category")? {
                1 if source.parent.is_none() => TreeCategory::Base,
                2 if source.parent == tables.base_profession(source.base_class_id) => TreeCategory::First,
                _ => bail!("skill_tree {id} category does not match profession lineage"),
            };
            let leaf_ids: Table = row.raw_get("leafIds")?;
            let mut entries = Vec::new();
            for index in 1..=dense_len(&leaf_ids)? {
                let leaf_id = SkillLeafId(integer(leaf_ids.raw_get(index)?)?);
                // The shared learned-leaf query skips the empty leaf sentinel.
                if leaf_id.0 == 0 {
                    continue;
                }
                let leaf = leaves.get(&leaf_id)
                    .with_context(|| format!("skill_tree {id} references unknown leaf {}", leaf_id.0))?;
                ensure!(owners.insert(leaf_id, (profession, category)).is_none(), "skill_tree {id} repeats leaf {}", leaf_id.0);
                if let Some(entry) = leaf.learned_entry(leaf_id) {
                    entries.push(entry);
                }
            }
            ensure!(trees.insert(profession, entries).is_none(), "duplicate tree for profession {}", profession.0);
        }
        for &root in tables.base_professions.values() {
            ensure!(trees.contains_key(&root), "base profession {} has no skill tree", root.0);
        }
        Ok(Self { tables, leaves, trees, owners })
    }
}

impl ProfessionSkillReferences for SourceReferences<'_> {
    fn creation_enabled(&self, class: CharacterClassId) -> bool {
        self.tables.creation_enabled(class)
    }

    fn base_profession(&self, class: CharacterClassId) -> Option<ProfessionId> {
        self.tables.base_profession(class)
    }

    fn profession(&self, profession: ProfessionId) -> Option<ProfessionRow> {
        self.tables.profession(profession).copied()
    }

    fn equippable_skill(&self, leaf: SkillLeafId) -> Option<SkillId> {
        let leaf = self.leaves.get(&leaf)?;
        (leaf.active && leaf.basic == 0 && matches!(leaf.cast_mode, 1 | 2)).then_some(leaf.skill)
    }

    fn first_profession_has_leaf(&self, branch: ProfessionId, leaf: SkillLeafId) -> bool {
        self.owners.get(&leaf) == Some(&(branch, TreeCategory::First))
    }
}

#[derive(Debug)]
pub(super) struct LoadedProfessionSkillAccess {
    rules: ProfessionSkillAccess,
    learned_by_tree: HashMap<ProfessionId, Vec<LearnedEntry>>,
}

impl LoadedProfessionSkillAccess {
    pub(super) fn load(lua: &Lua, dir: &Path, tables: &GameTables, skills: &[Table], leaves: &[Table]) -> Result<Self> {
        let refs = SourceReferences::parse(tables, leaves, &eval_rows(lua, dir, "skill_tree")?)?;
        let graph = PlayerSkillGraph::from_source(skills, &eval_rows(lua, dir, "crazy_attack")?)?;
        let rules = ProfessionSkillAccess::parse(&eval_table(lua, dir, "profession_skill_access")?, &refs, graph)?;
        rules.validate_base_default_hotbars(tables)?;
        rules.validate_prologue_isolation(tables, &eval_rows(lua, dir, "prologue_preset")?)?;

        let mut hotbar_skills: Vec<_> = tables.selection.hotbar_skills().collect();
        hotbar_skills.sort_unstable_by_key(|id| id.0);
        hotbar_skills.dedup();
        for skill in hotbar_skills {
            rules.validate_player_ingress(PlayerSkillEntry::Ordinary(skill), false)?;
        }
        let mut professions: Vec<_> = refs.trees.keys().copied().collect();
        professions.sort_unstable_by_key(|id| id.0);
        for profession in professions {
            if tables.creation_enabled(tables.professions[&profession].base_class_id) {
                for entry in &refs.trees[&profession] {
                    rules.validate_player_ingress(entry.entry, entry.fixed)
                        .with_context(|| format!("profession {} learned leaf {}", profession.0, entry.leaf.0))?;
                }
            }
        }
        Ok(Self { rules, learned_by_tree: refs.trees })
    }
}

impl GameTables {
    pub(crate) fn controls_profession_skill_branch(&self, target: ProfessionId) -> bool {
        self.profession_skill_access.as_ref().is_some_and(|access| access.rules.controls_branch(target))
    }

    /// None means no transfer gate for this target; the ordinary profession transition still applies.
    pub(crate) fn check_profession_skill_branch(
        &self, who: &TransferQualification<'_>, target: ProfessionId,
    ) -> Option<std::result::Result<(), AccessDenied>> {
        self.profession_skill_access.as_ref()?.rules.check_branch(who, target)
    }

    pub(crate) fn profession_skill_completion_key(&self, target: ProfessionId) -> Option<&TransferCompletionKey> {
        self.profession_skill_access.as_ref()?.rules.completion_key_for_branch(target)
    }

    pub(crate) fn confirmed_profession_skill_access_rule_ids(
        &self, who: &TransferQualification<'_>,
    ) -> Vec<ProfessionSkillAccessRuleId> {
        self.profession_skill_access.as_ref().map_or_else(Vec::new, |access| access.rules.confirmed_rule_ids(who))
    }

    /// Single nonempty slot / exact weapon variant preflight. No hotbar position grants permission.
    pub(crate) fn validate_authorized_hotbar_leaf(&self, who: &TransferQualification<'_>, leaf: SkillLeafId) -> Result<()> {
        self.validate_profession(who.base_class, who.current_profession)
            .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
        self.validate_authorized_hotbar_entry(who, leaf)
    }

    fn validate_authorized_hotbar_entry(&self, who: &TransferQualification<'_>, leaf: SkillLeafId) -> Result<()> {
        let skill = self.equippable_skill_id(leaf)
            .with_context(|| format!("skill leaf {} is not an equippable active leaf", leaf.0))?;
        self.validate_authorized_entry(who, PlayerSkillEntry::Ordinary(skill))
    }

    pub(crate) fn validate_authorized_weapon(&self, who: &TransferQualification<'_>, weapon: i32) -> Result<()> {
        self.validate_profession(who.base_class, who.current_profession)
            .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
        if let Some(leaf) = self.weapon_active_leaf(who.current_profession, weapon)? {
            self.validate_authorized_hotbar_entry(who, leaf)?;
        }
        Ok(())
    }

    /// Validate dense saved/proposed slots plus the skills actually learned by this current profession.
    /// For a transaction preview, use the proposed profession and independently confirmed facts.
    pub(crate) fn validate_authorized_character_loadout(
        &self, who: &TransferQualification<'_>, hotbar: &[SkillSlotInfo], weapon: i32,
    ) -> Result<()> {
        self.validate_hotbar(hotbar).map_err(|error| anyhow::anyhow!("{}", error.message()))?;
        self.validate_authorized_weapon(who, weapon)?;
        if let Some(access) = &self.profession_skill_access {
            let mut chain = Vec::new();
            let mut profession = Some(who.current_profession);
            while let Some(id) = profession {
                chain.push(id);
                profession = self.professions[&id].parent;
            }
            for id in chain.into_iter().rev() {
                if let Some(entries) = access.learned_by_tree.get(&id) {
                    for entry in entries {
                        // An equipped command already uses the ordinary hotbar entry.
                        if entry.fixed || !hotbar.iter().any(|slot| slot.leaf_id == entry.leaf.0) {
                            self.validate_authorized_entry(who, entry.entry)
                                .with_context(|| format!("learned skill leaf {}", entry.leaf.0))?;
                        }
                    }
                }
            }
        }
        for slot in hotbar.iter().filter(|slot| slot.leaf_id != 0) {
            self.validate_authorized_hotbar_entry(who, SkillLeafId(slot.leaf_id))
                .with_context(|| format!("hotbar slot {}", slot.slot))?;
        }
        Ok(())
    }

    fn validate_authorized_entry(&self, who: &TransferQualification<'_>, entry: PlayerSkillEntry) -> Result<()> {
        if let Some(access) = &self.profession_skill_access {
            access.rules.check_entry(who, entry)
                .map_err(|error| anyhow::anyhow!("player skill access denied: {error:?}"))?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct PlayerSkillGraph {
    links: HashMap<SkillId, PlayerSkillLinks>,
}

impl PlayerSkillGraph {
    pub(super) fn from_source(skills: &[Table], crazy: &[Table]) -> Result<Self> {
        let mut variants = HashMap::new();
        for row in crazy {
            let base = SkillId(positive_field(row, "id")?);
            let variant = SkillId(positive_field(row, "crazySkillId")?);
            ensure!(variants.insert(base, variant).is_none(), "duplicate crazy_attack base skill {}", base.0);
        }
        let mut links = Vec::with_capacity(skills.len());
        for row in skills {
            let skill = SkillId(positive_field(row, "id")?);
            let next = match number(row, "nextSkill")? {
                -1 | 0 => None,
                id if id > 0 => Some(SkillId(id)),
                id => bail!("skill {} has invalid nextSkill {id}", skill.0),
            };
            links.push(PlayerSkillLinks { skill, next, attack_crazy: variants.remove(&skill) });
        }
        ensure!(variants.is_empty(), "crazy_attack references unknown base skill");
        Self::new(links)
    }

    pub(crate) fn new(rows: impl IntoIterator<Item = PlayerSkillLinks>) -> Result<Self> {
        let mut links = HashMap::new();
        let mut ordered = Vec::new();
        for row in rows {
            ensure!(
                row.skill.0 > 0 && links.insert(row.skill, row).is_none(),
                "invalid or duplicate skill {} in player skill graph",
                row.skill.0
            );
            ordered.push(row);
        }
        for row in ordered {
            for (name, target) in [("next", row.next), ("Attack crazy", row.attack_crazy)] {
                if let Some(target) = target {
                    ensure!(
                        links.contains_key(&target),
                        "skill {} has unknown {name} skill {}",
                        row.skill.0,
                        target.0
                    );
                }
            }
        }
        Ok(Self { links })
    }

    fn reachable(&self, entry: PlayerSkillEntry) -> std::result::Result<Vec<SkillId>, AccessDenied> {
        let (first, is_attack) = match entry {
            PlayerSkillEntry::Ordinary(skill) => (skill, false),
            PlayerSkillEntry::Attack(skill) => (skill, true),
        };
        let row = self.links.get(&first).ok_or(AccessDenied::UnknownSkill(first))?;
        let mut seen = HashSet::new();
        let mut reachable = Vec::new();
        let mut append = |root| {
            let mut next = Some(root);
            while let Some(skill) = next {
                if !seen.insert(skill) {
                    break;
                }
                reachable.push(skill);
                next = self.links[&skill].next;
            }
        };
        append(first);
        // LoadoutBook only adds the crazy chain for the first SkillDef of Attack.
        if is_attack && let Some(crazy) = row.attack_crazy {
            append(crazy);
        }
        Ok(reachable)
    }
}

#[derive(Debug)]
struct TransferRule {
    id: ProfessionSkillAccessRuleId,
    base_class: CharacterClassId,
    min_level: i32,
    completion_key: TransferCompletionKey,
}

impl TransferRule {
    fn check(&self, who: &TransferQualification<'_>) -> std::result::Result<(), AccessDenied> {
        if who.base_class != self.base_class {
            return Err(AccessDenied::WrongClass);
        }
        if who.level < self.min_level {
            return Err(AccessDenied::LevelTooLow);
        }
        if !who.confirmed_completions.contains(&self.completion_key) {
            return Err(AccessDenied::MissingCompletion);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct ProfessionSkillAccess {
    branches: HashMap<ProfessionId, TransferRule>,
    owners: HashMap<SkillId, ProfessionId>,
    graph: PlayerSkillGraph,
}

impl ProfessionSkillAccess {
    /// An overlay, not a replacement for ordinary loadout validation. There is no
    /// empty/default graph: callers must supply the authoritative player edges.
    pub(crate) fn parse(
        source: &Table,
        refs: &impl ProfessionSkillReferences,
        graph: PlayerSkillGraph,
    ) -> Result<Self> {
        let mut branches = HashMap::new();
        let mut owners = HashMap::new();
        let mut ids = HashSet::new();
        let mut keys = HashSet::new();
        let mut leaves = HashSet::new();
        for index in 1..=nonempty_array(source, "profession_skill_access")? {
            let row: Table = source.raw_get(index)?;
            fields(&row, &["id", "baseClass", "minLevel", "completionKey", "branches"])?;
            let id = positive_field(&row, "id")?;
            let base_class = CharacterClassId(positive_field(&row, "baseClass")?);
            let min_level = positive_field(&row, "minLevel")?;
            let Value::String(key) = row.raw_get("completionKey")? else {
                bail!("profession_skill_access {id}: expected string completionKey");
            };
            let completion_key = TransferCompletionKey::parse(&key.to_str()?)?;
            ensure!(ids.insert(id), "duplicate profession_skill_access id {id}");
            ensure!(refs.creation_enabled(base_class), "access baseClass {} is not enabled", base_class.0);
            ensure!(min_level <= MAX_HERO_LEVEL, "access minLevel exceeds maximum hero level");
            ensure!(
                keys.insert(completion_key.clone()),
                "duplicate access completionKey {}",
                completion_key.as_str()
            );

            let root = refs.base_profession(base_class)
                .and_then(|root| refs.profession(root).filter(|row| row.id == root))
                .filter(|row| row.base_class_id == base_class && row.parent.is_none())
                .with_context(|| format!("invalid access baseClass {}", base_class.0))?;
            let branch_rows: Table = row.raw_get("branches")?;
            for branch_index in 1..=nonempty_array(&branch_rows, "branches")? {
                let branch: Table = branch_rows.raw_get(branch_index)?;
                fields(&branch, &["professionId", "leafIds"])?;
                let profession = ProfessionId(positive_field(&branch, "professionId")?);
                ensure!(
                    refs.profession(profession).is_some_and(|row| row.id == profession
                        && row.parent == Some(root.id) && row.base_class_id == base_class),
                    "invalid transfer branch {} for baseClass {}",
                    profession.0,
                    base_class.0
                );
                let rule = TransferRule { id: ProfessionSkillAccessRuleId(id), base_class, min_level, completion_key: completion_key.clone() };
                ensure!(branches.insert(profession, rule).is_none(), "duplicate transfer branch {}", profession.0);

                let leaf_ids: Table = branch.raw_get("leafIds")?;
                for leaf_index in 1..=nonempty_array(&leaf_ids, "leafIds")? {
                    let leaf = SkillLeafId(integer(leaf_ids.raw_get(leaf_index)?)?);
                    ensure!(leaf.0 > 0 && leaves.insert(leaf), "invalid or duplicate access leaf {}", leaf.0);
                    ensure!(
                        refs.first_profession_has_leaf(profession, leaf),
                        "access leaf {} is not in the tree for branch {}",
                        leaf.0,
                        profession.0
                    );
                    let skill = refs.equippable_skill(leaf)
                        .with_context(|| format!("access leaf {} is not an equippable active leaf", leaf.0))?;
                    ensure!(graph.links.contains_key(&skill), "access leaf {} has unknown skill {}", leaf.0, skill.0);
                    ensure!(owners.insert(skill, profession).is_none(), "duplicate access grant skill {}", skill.0);
                }
            }
        }
        Ok(Self { branches, owners, graph })
    }

    /// Rules for choosing a configured transfer branch; this does not grant skills
    /// before the caller confirms the change. Validate the transition separately.
    pub(crate) fn check_branch(
        &self,
        who: &TransferQualification<'_>,
        target: ProfessionId,
    ) -> Option<std::result::Result<(), AccessDenied>> {
        self.branches.get(&target).map(|rule| rule.check(who))
    }

    pub(crate) fn controls_branch(&self, target: ProfessionId) -> bool {
        self.branches.contains_key(&target)
    }

    pub(crate) fn confirmed_rule_ids(&self, who: &TransferQualification<'_>) -> Vec<ProfessionSkillAccessRuleId> {
        // Each profession belongs to at most one rule, so this is already ordered and unique.
        self.branches.get(&who.current_profession)
            .filter(|rule| rule.check(who).is_ok())
            .map(|rule| rule.id).into_iter().collect()
    }

    pub(crate) fn completion_key_for_branch(
        &self,
        target: ProfessionId,
    ) -> Option<&TransferCompletionKey> {
        self.branches.get(&target).map(|rule| &rule.completion_key)
    }

    /// Validate each actual player entry (including learned fixed/command and
    /// weapon entries). An ordinary skill can be unrestricted on its own and
    /// still be a forbidden alias because a later bound stage is restricted.
    pub(crate) fn check_entry(
        &self,
        who: &TransferQualification<'_>,
        entry: PlayerSkillEntry,
    ) -> std::result::Result<(), AccessDenied> {
        for skill in self.graph.reachable(entry)? {
            if let Some(&owner) = self.owners.get(&skill) {
                if who.current_profession != owner {
                    return Err(AccessDenied::WrongBranch);
                }
                self.branches[&owner].check(who)?;
            }
        }
        Ok(())
    }

    pub(super) fn validate_player_ingress(&self, entry: PlayerSkillEntry, fixed: bool) -> Result<()> {
        let chain = self.graph.reachable(entry)
            .map_err(|error| anyhow::anyhow!("invalid player skill entry: {error:?}"))?;
        let root = chain[0];
        let owner = self.owners.get(&root);
        ensure!(!fixed || owner.is_none(), "fixed player action aliases restricted skill {}", root.0);
        for skill in chain {
            if let Some(target) = self.owners.get(&skill) {
                ensure!(owner == Some(target), "player entry {} reaches incompatible restricted skill {}", root.0, skill.0);
            }
        }
        Ok(())
    }

    // These entries are available before transfer confirmation, even if another
    // ordinary hotbar or weapon entry with the same SkillId could be gated.
    fn validate_unconfirmed_chain(&self, skill: SkillId) -> Result<()> {
        let chain = self.graph.reachable(PlayerSkillEntry::Ordinary(skill))
            .map_err(|error| anyhow::anyhow!("invalid unconfirmed player entry: {error:?}"))?;
        for reached in chain {
            ensure!(
                !self.owners.contains_key(&reached),
                "unconfirmed skill {} reaches restricted skill {}",
                skill.0,
                reached.0
            );
        }
        Ok(())
    }

    fn validate_base_default_hotbars(&self, tables: &GameTables) -> Result<()> {
        let mut roots: Vec<_> = tables.base_professions.iter().collect();
        roots.sort_unstable_by_key(|(_, root)| root.0);
        for (&class, &root) in roots {
            if !tables.creation_enabled(class) {
                continue;
            }
            let Some(slots) = tables.default_hotbar(root) else { continue };
            for slot in slots {
                let result = || {
                    let skill = tables.equippable_skill_id(SkillLeafId(slot.leaf_id))
                        .with_context(|| format!("invalid active leaf {}", slot.leaf_id))?;
                    self.validate_unconfirmed_chain(skill)
                };
                result().with_context(|| format!("base default hotbar profession {} slot {}", root.0, slot.slot))?;
            }
        }
        Ok(())
    }

    fn validate_prologue_isolation(&self, tables: &GameTables, presets: &[Table]) -> Result<()> {
        let exclusive = |skill: SkillId| -> Result<()> {
            ensure!(!self.owners.contains_key(&skill), "prologue entry aliases restricted skill {}", skill.0);
            Ok(())
        };
        let standalone = |skill: SkillId| -> Result<()> {
            let links = self.graph.links.get(&skill)
                .with_context(|| format!("unknown prologue source skill {}", skill.0))?;
            ensure!(links.next.is_none() && links.attack_crazy.is_none(), "prologue source skill {} must be standalone", skill.0);
            Ok(())
        };
        for row in presets {
            let class = CharacterClassId(positive_field(row, "baseClass")?);
            let root = tables.base_profession(class).context("unknown prologue baseClass")?;
            let ultimate: Table = row.raw_get("ultimate")?;
            // Pack synthesizes this distinct SkillDef and enforces standalone execution.
            exclusive(SkillId(positive_field(&ultimate, "skillId")?))?;
            standalone(SkillId(positive_field(&ultimate, "sourceSkillId")?))?;
            let stages: Table = row.raw_get("stages")?;
            for stage in super::read_rows(&stages)? {
                let weapon = number(&stage, "weaponId")?;
                if let Some(leaf) = tables.weapon_active_leaf(root, weapon)? {
                    let skill = tables.equippable_skill_id(leaf).context("invalid prologue temporary weapon leaf")?;
                    self.validate_unconfirmed_chain(skill)
                        .with_context(|| format!("prologue temporary weapon {weapon} for class {}", class.0))?;
                }
                let trials: Table = stage.raw_get("trials")?;
                for trial in super::read_rows(&trials)? {
                    let skill = SkillId(positive_field(&trial, "skillId")?);
                    exclusive(skill)?;
                    standalone(skill)?;
                }
            }
        }
        Ok(())
    }
}

fn fields(row: &Table, names: &[&str]) -> Result<()> {
    for pair in row.pairs::<Value, Value>() {
        let (Value::String(name), _) = pair? else {
            bail!("expected string field name");
        };
        let name = name.to_str()?;
        ensure!(names.contains(&&*name), "unknown access field {name}");
    }
    for &name in names {
        ensure!(!matches!(row.raw_get::<Value>(name)?, Value::Nil), "missing access field {name}");
    }
    Ok(())
}

fn positive_field(row: &Table, name: &str) -> Result<i32> {
    let value = number(row, name)?;
    ensure!(value > 0, "expected positive {name}");
    Ok(value)
}

fn nonempty_array(array: &Table, name: &str) -> Result<usize> {
    let len = dense_len(array).with_context(|| format!("invalid {name} array"))?;
    ensure!(len > 0, "empty {name} array");
    Ok(len)
}

#[cfg(test)]
mod tests;
