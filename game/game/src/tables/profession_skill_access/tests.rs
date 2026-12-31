use super::*;

const BASE: CharacterClassId = CharacterClassId(70);
const OTHER: CharacterClassId = CharacterClassId(71);
const ROOT: ProfessionId = ProfessionId(80);
const LEFT: ProfessionId = ProfessionId(81);
const RIGHT: ProfessionId = ProfessionId(82);
const LEFT_SKILL: SkillId = SkillId(700);
const RIGHT_SKILL: SkillId = SkillId(701);
const LEFT_NEXT: SkillId = SkillId(702);
const ALIAS_ROOT: SkillId = SkillId(703);
const ALIAS_NEXT: SkillId = SkillId(704);
const ATTACK: SkillId = SkillId(705);
const CRAZY: SkillId = SkillId(706);
const FREE: SkillId = SkillId(707);
const KEY: &str = "verified_trial";
const SOURCE: &str = "return {{id=9,baseClass=70,minLevel=6,completionKey='verified_trial',\
                      branches={{professionId=81,leafIds={900}},{professionId=82,leafIds={901}}}}}";

struct References;

impl ProfessionSkillReferences for References {
    fn creation_enabled(&self, class: CharacterClassId) -> bool {
        class == BASE
    }

    fn base_profession(&self, class: CharacterClassId) -> Option<ProfessionId> {
        (class == BASE).then_some(ROOT)
    }

    fn profession(&self, id: ProfessionId) -> Option<ProfessionRow> {
        let (base_class_id, parent) = match id {
            ROOT => (BASE, None),
            LEFT | RIGHT => (BASE, Some(ROOT)),
            ProfessionId(83) => (OTHER, Some(ROOT)),
            ProfessionId(84) => (BASE, Some(LEFT)),
            _ => return None,
        };
        Some(ProfessionRow { id, base_class_id, parent, base_skins: Default::default() })
    }

    fn equippable_skill(&self, leaf: SkillLeafId) -> Option<SkillId> {
        match leaf.0 {
            900 | 902 | 905 => Some(LEFT_SKILL),
            901 => Some(RIGHT_SKILL),
            903 => Some(ALIAS_ROOT),
            906 => Some(SkillId(999)),
            _ => None,
        }
    }

    fn first_profession_has_leaf(&self, branch: ProfessionId, leaf: SkillLeafId) -> bool {
        matches!((branch, leaf.0), (LEFT, 900 | 904 | 905 | 906) | (RIGHT, 901))
    }
}

fn link(skill: SkillId, next: Option<SkillId>, attack_crazy: Option<SkillId>) -> PlayerSkillLinks {
    PlayerSkillLinks { skill, next, attack_crazy }
}

fn graph() -> PlayerSkillGraph {
    PlayerSkillGraph::new([
        link(LEFT_SKILL, Some(LEFT_NEXT), None),
        link(RIGHT_SKILL, None, None),
        link(LEFT_NEXT, Some(LEFT_SKILL), None),
        link(ALIAS_ROOT, Some(ALIAS_NEXT), None),
        link(ALIAS_NEXT, Some(LEFT_NEXT), None),
        link(ATTACK, Some(FREE), Some(CRAZY)),
        link(CRAZY, Some(ALIAS_ROOT), None),
        link(FREE, None, Some(RIGHT_SKILL)),
    ]).unwrap()
}

fn parse(source: &str, graph: PlayerSkillGraph) -> Result<ProfessionSkillAccess> {
    let lua = mlua::Lua::new();
    ProfessionSkillAccess::parse(&lua.load(source).eval::<Table>()?, &References, graph)
}

#[test]
fn branch_choice_requires_both_conditions_but_does_not_grant_skills_at_root() {
    let access = parse(SOURCE, graph()).unwrap();
    let none = HashSet::new();
    let wrong = HashSet::from([TransferCompletionKey::parse("another_task").unwrap()]);
    let done = HashSet::from([TransferCompletionKey::parse(KEY).unwrap()]);
    let mut who = TransferQualification {
        base_class: BASE, current_profession: ROOT, level: 6, confirmed_completions: &none,
    };
    assert_eq!(access.check_branch(&who, LEFT), Some(Err(AccessDenied::MissingCompletion)));
    who.confirmed_completions = &wrong;
    assert_eq!(access.check_branch(&who, LEFT), Some(Err(AccessDenied::MissingCompletion)));
    who.confirmed_completions = &done;
    who.level = 5;
    assert_eq!(access.check_branch(&who, LEFT), Some(Err(AccessDenied::LevelTooLow)));
    who.level = 6;
    assert_eq!(access.check_branch(&who, LEFT), Some(Ok(())));
    assert_eq!(access.check_branch(&who, RIGHT), Some(Ok(())));
    assert_eq!(access.completion_key_for_branch(RIGHT).unwrap().as_str(), KEY);
    assert_eq!(access.check_branch(&who, ROOT), None);
    assert!(access.confirmed_rule_ids(&who).is_empty());
    assert_eq!(access.check_entry(&who, PlayerSkillEntry::Ordinary(LEFT_SKILL)), Err(AccessDenied::WrongBranch));
    who.current_profession = RIGHT;
    assert_eq!(access.confirmed_rule_ids(&who), [ProfessionSkillAccessRuleId(9)]);
    assert_eq!(access.check_entry(&who, PlayerSkillEntry::Ordinary(LEFT_SKILL)), Err(AccessDenied::WrongBranch));
    assert_eq!(access.check_entry(&who, PlayerSkillEntry::Ordinary(RIGHT_SKILL)), Ok(()));
    who.base_class = OTHER;
    assert_eq!(access.check_branch(&who, RIGHT), Some(Err(AccessDenied::WrongClass)));
    assert!(access.confirmed_rule_ids(&who).is_empty());
    assert_eq!(access.check_entry(&who, PlayerSkillEntry::Ordinary(RIGHT_SKILL)), Err(AccessDenied::WrongClass));
}

#[test]
fn aliases_and_transitive_stages_use_actual_skill_identity() {
    let access = parse(SOURCE, graph()).unwrap();
    let none = HashSet::new();
    let done = HashSet::from([TransferCompletionKey::parse(KEY).unwrap()]);
    let mut who = TransferQualification {
        base_class: BASE, current_profession: LEFT, level: 6, confirmed_completions: &none,
    };
    let aliases = [
        PlayerSkillEntry::Ordinary(References.equippable_skill(SkillLeafId(900)).unwrap()),
        PlayerSkillEntry::Ordinary(References.equippable_skill(SkillLeafId(902)).unwrap()),
        PlayerSkillEntry::Ordinary(References.equippable_skill(SkillLeafId(903)).unwrap()),
        PlayerSkillEntry::Attack(ATTACK),
    ];
    // An unlisted successor is not itself a permission grant.
    let standalone = PlayerSkillGraph::new([link(LEFT_NEXT, None, None), link(LEFT_SKILL, Some(LEFT_NEXT), None), link(RIGHT_SKILL, None, None)]).unwrap();
    assert_eq!(parse(SOURCE, standalone).unwrap().check_entry(&who, PlayerSkillEntry::Ordinary(LEFT_NEXT)), Ok(()));
    for entry in aliases {
        assert_eq!(access.check_entry(&who, entry), Err(AccessDenied::MissingCompletion));
    }
    assert_eq!(access.check_entry(&who, PlayerSkillEntry::Ordinary(ATTACK)), Ok(()));
    // An Attack append follows the normal next chain, not crazy edges of its later stages.
    assert_eq!(access.check_entry(&who, PlayerSkillEntry::Attack(FREE)), Err(AccessDenied::WrongBranch));
    assert_eq!(
        access.check_entry(&who, PlayerSkillEntry::Ordinary(SkillId(999))),
        Err(AccessDenied::UnknownSkill(SkillId(999)))
    );
    who.confirmed_completions = &done;
    who.level = 5;
    for entry in aliases {
        assert_eq!(access.check_entry(&who, entry), Err(AccessDenied::LevelTooLow));
    }
    who.level = 6;
    for entry in aliases {
        assert_eq!(access.check_entry(&who, entry), Ok(()));
    }
}

#[test]
fn lua_is_strict_at_each_list_and_row() {
    for (from, to) in [
        ("return {{", "return {[2]={"),
        ("id=9", "id='9'"),
        ("id=9", "id=2147483648"),
        ("baseClass=70", "baseClass=0"),
        ("minLevel=6", "minLevel=6.0"),
        ("minLevel=6", "minLevel=-1"),
        ("minLevel=6,", ""),
        ("id=9", "id=9,extra=true"),
        ("completionKey='verified_trial'", "completionKey=17"),
        ("'verified_trial'", "' verification '"),
        // The other branch gets implicit index 1, so index 3 leaves a real gap at 2.
        ("branches={{", "branches={[3]={"),
        ("professionId=81", "professionId=81,extra=true"),
        ("leafIds={900}", "leafIds={}"),
        ("leafIds={900}", "leafIds={900, [3]=905}"),
        ("leafIds={900}", "leafIds={900, extra=905}"),
        ("leafIds={900}", "leafIds={'900'}"),
        ("leafIds={900}", "leafIds={900,900}"),
    ] {
        assert!(parse(&SOURCE.replace(from, to), graph()).is_err(), "accepted {to}");
    }
    assert!(parse("return {}", graph()).is_err());
}

#[test]
fn parser_validates_profession_leaf_and_skill_references() {
    for (from, to) in [
        ("baseClass=70", "baseClass=71"),
        ("professionId=81", "professionId=80"), // root
        ("professionId=81", "professionId=83"), // wrong class
        ("professionId=81", "professionId=84"), // not a direct branch
        ("professionId=81", "professionId=85"), // missing
        ("professionId=82,leafIds={901}", "professionId=81,leafIds={900}"),
        ("leafIds={900}", "leafIds={901}"), // sibling's tree
        ("leafIds={900}", "leafIds={904}"), // unequippable
        ("leafIds={900}", "leafIds={906}"), // missing SkillDef
        ("leafIds={900}", "leafIds={900,905}"), // duplicate explicit SkillId
    ] {
        assert!(parse(&SOURCE.replace(from, to), graph()).is_err(), "accepted {to}");
    }
}

#[test]
fn packed_ingress_checks_actual_player_roots_without_granting_transitive_neighbors() {
    let access = parse(SOURCE, graph()).unwrap();
    assert!(access.validate_player_ingress(PlayerSkillEntry::Ordinary(LEFT_SKILL), false).is_ok());
    assert!(access.validate_player_ingress(PlayerSkillEntry::Ordinary(LEFT_SKILL), true).is_err());
    assert!(access.validate_player_ingress(PlayerSkillEntry::Ordinary(ALIAS_ROOT), false).is_err());
    assert!(access.validate_player_ingress(PlayerSkillEntry::Ordinary(ATTACK), false).is_ok());
    assert!(access.validate_player_ingress(PlayerSkillEntry::Attack(ATTACK), true).is_err());
    let cross_branch = PlayerSkillGraph::new([
        link(LEFT_SKILL, Some(LEFT_NEXT), None),
        link(LEFT_NEXT, Some(RIGHT_SKILL), None),
        link(RIGHT_SKILL, None, None),
    ]).unwrap();
    assert!(parse(SOURCE, cross_branch).unwrap().validate_player_ingress(PlayerSkillEntry::Ordinary(LEFT_SKILL), false).is_err());
}

#[test]
fn source_graph_matches_next_sentinels_and_explicit_crazy_mapping() {
    let lua = Lua::new();
    let skills: Table = lua.load("return {{id=1,nextSkill=0},{id=2,nextSkill=-1},{id=3,nextSkill=2}}").eval().unwrap();
    let crazy: Table = lua.load("return {{id=1,crazySkillId=3}}").eval().unwrap();
    let graph = PlayerSkillGraph::from_source(&super::super::read_rows(&skills).unwrap(), &super::super::read_rows(&crazy).unwrap()).unwrap();
    assert_eq!(graph.reachable(PlayerSkillEntry::Ordinary(SkillId(1))).unwrap(), [SkillId(1)]);
    assert_eq!(graph.reachable(PlayerSkillEntry::Attack(SkillId(1))).unwrap(), [SkillId(1), SkillId(3), SkillId(2)]);
}

#[test]
fn repository_rules_keep_default_branch_loadouts_behind_confirmed_delivery() {
    let tables = super::super::tests::repository_profession_tables();
    let base = CharacterClassId(1);
    let left = ProfessionId(11);
    let right = ProfessionId(12);
    let none = HashSet::new();
    let key = tables.profession_skill_completion_key(left).unwrap();
    assert_eq!(key.as_str(), "swordman_transfer");
    let confirmed = HashSet::from([key.clone()]);
    let mut who = TransferQualification { base_class: base, current_profession: left, level: 20, confirmed_completions: &none };
    let root = tables.base_profession(base).unwrap();
    assert!(tables.weapon_active_leaf(root, 143001).unwrap().is_some());
    tables.validate_authorized_weapon(&TransferQualification { current_profession: root, ..who }, 143001).unwrap();
    assert!(tables.controls_profession_skill_branch(left));
    assert!(tables.controls_profession_skill_branch(right));
    assert_eq!(tables.check_profession_skill_branch(&who, ProfessionId(21)), None);
    assert_eq!(tables.check_profession_skill_branch(&who, right), Some(Err(AccessDenied::MissingCompletion)));
    let loadout = tables.default_hotbar_full(left).unwrap();
    assert!(tables.validate_authorized_character_loadout(&who, &loadout, 0).is_err());
    assert!(tables.confirmed_profession_skill_access_rule_ids(&who).is_empty());
    who.confirmed_completions = &confirmed;
    assert_eq!(tables.check_profession_skill_branch(&who, right), Some(Ok(())));
    assert_eq!(tables.confirmed_profession_skill_access_rule_ids(&who), [ProfessionSkillAccessRuleId(1)]);
    tables.validate_authorized_character_loadout(&who, &loadout, 0).unwrap();
    who.current_profession = right;
    assert!(tables.validate_authorized_character_loadout(&who, &loadout, 0).is_err());
    tables.validate_authorized_character_loadout(&who, &tables.default_hotbar_full(right).unwrap(), 0).unwrap();
}

fn sample_rules(graph: PlayerSkillGraph, left_skill: SkillId) -> ProfessionSkillAccess {
    let source = SOURCE.replace("baseClass=70", "baseClass=1")
        .replace("professionId=81", "professionId=11").replace("professionId=82", "professionId=12");
    struct LocalRefs(SkillId);
    impl ProfessionSkillReferences for LocalRefs {
        fn creation_enabled(&self, class: CharacterClassId) -> bool { class == CharacterClassId(1) }
        fn base_profession(&self, _: CharacterClassId) -> Option<ProfessionId> { Some(ProfessionId(1)) }
        fn profession(&self, id: ProfessionId) -> Option<ProfessionRow> {
            let parent = match id.0 { 1 => None, 11 | 12 => Some(ProfessionId(1)), _ => return None };
            Some(ProfessionRow { id, base_class_id: CharacterClassId(1), parent, base_skins: Default::default() })
        }
        fn equippable_skill(&self, leaf: SkillLeafId) -> Option<SkillId> {
            match leaf.0 { 900 => Some(self.0), 901 => Some(RIGHT_SKILL), _ => None }
        }
        fn first_profession_has_leaf(&self, branch: ProfessionId, leaf: SkillLeafId) -> bool {
            matches!((branch.0, leaf.0), (11, 900) | (12, 901))
        }
    }
    let lua = Lua::new();
    let rows: Table = lua.load(source.as_str()).eval().unwrap();
    ProfessionSkillAccess::parse(&rows, &LocalRefs(left_skill), graph).unwrap()
}

#[test]
fn character_loadout_checks_learned_command_and_the_exact_weapon_alias() {
    let mut tables = super::super::tests::sample_tables();
    let profession = ProfessionId(11);
    let graph = PlayerSkillGraph::new([link(SkillId(100), None, None), link(RIGHT_SKILL, None, None)]).unwrap();
    tables.profession_skill_access = Some(LoadedProfessionSkillAccess {
        rules: sample_rules(graph, SkillId(100)),
        learned_by_tree: HashMap::from([(profession, vec![LearnedEntry {
            leaf: SkillLeafId(900), entry: PlayerSkillEntry::Ordinary(SkillId(100)), fixed: false,
        }])]),
    });
    let none = HashSet::new();
    let confirmed = HashSet::from([TransferCompletionKey::parse(KEY).unwrap()]);
    let mut who = TransferQualification {
        base_class: CharacterClassId(1), current_profession: profession, level: 6, confirmed_completions: &none,
    };
    let empty = tables.complete_hotbar(&[]);
    assert!(tables.validate_authorized_character_loadout(&who, &empty, 0).is_err());
    assert!(tables.validate_authorized_weapon(&who, 3001).is_err());
    who.confirmed_completions = &confirmed;
    tables.validate_authorized_character_loadout(&who, &empty, 3001).unwrap();
    who.current_profession = ProfessionId(12);
    assert!(tables.validate_authorized_weapon(&who, 3001).is_err());
}

#[test]
fn startup_rejects_unconfirmed_default_hotbar_and_temporary_weapon_chains() {
    let tables = super::super::tests::sample_tables();
    let lua = Lua::new();
    let presets = [lua.load("return {baseClass=1, ultimate={skillId=802, sourceSkillId=800}, \
                            stages={{weaponId=3001, trials={{skillId=801}}}}}").eval::<Table>().unwrap()];
    let entry = SkillId(100); // Default hotbar slot 1 and weapon 3001 both resolve here through leaf 100.
    let middle = SkillId(101);
    let promotion_default = SkillId(1200);
    let rules = |restricted, entry_next, middle_next, crazy| {
        let other_skills = [200, 300, 400, 401, 402, 800, 801, promotion_default.0, RIGHT_SKILL.0];
        let graph = PlayerSkillGraph::new(
            [link(entry, entry_next, crazy), link(middle, middle_next, None)]
                .into_iter()
                .chain(other_skills.map(|id| link(SkillId(id), None, None))),
        ).unwrap();
        sample_rules(graph, restricted)
    };

    for (access, expected) in [
        (rules(entry, None, None, None), "unconfirmed skill 100 reaches restricted skill 100"),
        (
            rules(promotion_default, Some(middle), Some(promotion_default), None),
            "unconfirmed skill 100 reaches restricted skill 1200",
        ),
    ] {
        let hotbar = access.validate_base_default_hotbars(&tables).unwrap_err();
        assert_eq!(hotbar.to_string(), "base default hotbar profession 1 slot 1");
        assert_eq!(hotbar.root_cause().to_string(), expected);
        let weapon = access.validate_prologue_isolation(&tables, &presets).unwrap_err();
        assert_eq!(weapon.to_string(), "prologue temporary weapon 3001 for class 1");
        assert_eq!(weapon.root_cause().to_string(), expected);
    }

    // A promotion default may be restricted. An ordinary root ignores its Attack crazy variant.
    let access = rules(promotion_default, Some(middle), None, Some(promotion_default));
    assert_eq!(tables.default_hotbar(ProfessionId(12)).unwrap()[0].leaf_id, promotion_default.0);
    access.validate_base_default_hotbars(&tables).unwrap();
    access.validate_prologue_isolation(&tables, &presets).unwrap();
}

#[test]
fn graph_rejects_invalid_or_unresolved_ids() {
    for row in [
        link(SkillId(0), None, None),
        link(FREE, Some(ATTACK), None),
        link(FREE, None, Some(CRAZY)),
    ] {
        assert!(PlayerSkillGraph::new([row]).is_err());
    }
    assert!(PlayerSkillGraph::new([link(FREE, None, None); 2]).is_err());
}
