use super::{CharacterClassId, GameTables, ResFashionId, dense_len, integer, number, read_rows};
use anyhow::{Context, ensure};
use mlua::{Table, Value};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FashionId(i32);

#[derive(Debug, Default)]
pub(super) struct FashionCatalog {
    positions: HashMap<(FashionId, CharacterClassId), i32>,
    first_wear: HashSet<(FashionId, CharacterClassId)>,
}

impl FashionCatalog {
    /// 先查创角职业，再查公共款。已持有记录不依赖当前目录是否仍展示该款。
    fn position(&self, class: CharacterClassId, id: FashionId) -> Option<i32> {
        self.positions
            .get(&(id, class))
            .or_else(|| self.positions.get(&(id, CharacterClassId(0))))
            .copied()
    }

    fn index_parts(&mut self, rows: &[Table]) -> anyhow::Result<()> {
        let mut templates = HashSet::new();
        for row in rows {
            let id = FashionId(number(row, "id")?);
            let class = CharacterClassId(number(row, "occupation")?);
            let position = number(row, "position")?;
            let template = number(row, "fashionTemplate")?;
            let shield = number(row, "shield")?;
            let time_type = number(row, "timeType")?;
            ensure!(
                id.0 > 0
                    && class.0 >= 0
                    && (0..=10).contains(&position)
                    && self.positions.insert((id, class), position).is_none(),
                "invalid or duplicate fashion {} for class {}",
                id.0,
                class.0
            );
            // 单件目录只开放帽、衣、发、脸、翼、光环、幻影，按部位保留同模板首项。
            if class.0 != 0
                && matches!(position, 1 | 2 | 4 | 5 | 6 | 9 | 10)
                && shield == 0
                && time_type == 0
                && templates.insert((class, position, if template > 0 { template } else { id.0 }))
            {
                self.first_wear.insert((id, class));
            }
        }
        Ok(())
    }

    fn index_suits(
        &mut self,
        suits: &[Table],
        classes: &HashMap<CharacterClassId, CreationLooks>,
    ) -> anyhow::Result<()> {
        let mut seen = HashSet::new();
        for row in suits {
            let suit = number(row, "id")?;
            let occupation = CharacterClassId(number(row, "occupation")?);
            ensure!(
                suit > 0 && occupation.0 >= 0 && seen.insert(suit),
                "invalid or duplicate fashion_suit {suit}"
            );
            if number(row, "shield")? != 0 {
                continue;
            }
            let parts: Table = row.raw_get("suitParts")?;
            let count = dense_len(&parts)?;
            // 套装目录可引用公共款；只对实际开放且适用的职业解析整套。
            for &class in classes.keys() {
                if occupation.0 != 0 && occupation != class {
                    continue;
                }
                ensure!(count > 0, "empty fashion_suit {suit}");
                let mut positions = HashSet::new();
                for index in 1..=count {
                    let id = FashionId(integer(parts.raw_get(index)?)?);
                    let position = self.position(class, id).with_context(|| {
                        format!(
                            "fashion_suit {suit} has unknown part {} for class {}",
                            id.0, class.0
                        )
                    })?;
                    ensure!(
                        positions.insert(position),
                        "duplicate position {position} in fashion_suit {suit} for class {}",
                        class.0
                    );
                    self.first_wear.insert((id, class));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct CreationLooks {
    hair: HashSet<ResFashionId>,
    skin_by_clothes: HashMap<ResFashionId, ResFashionId>,
}

impl CreationLooks {
    pub(super) fn parse(row: &Table, resources: &HashSet<ResFashionId>) -> anyhow::Result<Self> {
        ensure!(
            matches!(
                row.raw_get::<Value>("canSelectFashion")?,
                Value::Boolean(true)
            ),
            "enabled class has no creation appearance selection"
        );
        let mut hair = HashSet::new();
        for look in read_rows(&row.raw_get("hairLooks")?)? {
            let id = ResFashionId(number(&look, "id")?);
            ensure!(
                resources.contains(&id) && hair.insert(id),
                "unknown or duplicate hair {}",
                id.0
            );
        }
        let mut skin_by_clothes = HashMap::new();
        for look in read_rows(&row.raw_get("clothLooks")?)? {
            let clothes = ResFashionId(number(&look, "id")?);
            let skin = ResFashionId(number(&look, "skinId")?);
            ensure!(
                resources.contains(&clothes)
                    && resources.contains(&skin)
                    && skin_by_clothes.insert(clothes, skin).is_none(),
                "unknown or duplicate clothes/skin pair {}/{}",
                clothes.0,
                skin.0
            );
        }
        ensure!(
            !hair.is_empty() && !skin_by_clothes.is_empty(),
            "empty creation appearance"
        );
        Ok(Self {
            hair,
            skin_by_clothes,
        })
    }

    #[cfg(test)]
    pub(super) fn sample(hair: i32, clothes: i32, skin: i32) -> Self {
        Self {
            hair: HashSet::from([ResFashionId(hair)]),
            skin_by_clothes: HashMap::from([(ResFashionId(clothes), ResFashionId(skin))]),
        }
    }
}

impl GameTables {
    pub(crate) fn creation_skin(
        &self,
        class: CharacterClassId,
        hair: ResFashionId,
        clothes: ResFashionId,
    ) -> Option<ResFashionId> {
        let looks = self.selection.looks.get(&class)?;
        if !looks.hair.contains(&hair) {
            return None;
        }
        looks.skin_by_clothes.get(&clothes).copied()
    }

    pub(super) fn index_fashions(&mut self, rows: &[Table], suits: &[Table]) -> anyhow::Result<()> {
        let mut catalog = FashionCatalog::default();
        catalog.index_parts(rows)?;
        catalog.index_suits(suits, &self.selection.looks)?;
        self.fashions = catalog;
        Ok(())
    }

    pub(crate) fn fashion_position(&self, class: CharacterClassId, config_id: i32) -> Option<i32> {
        self.fashions.position(class, FashionId(config_id))
    }

    pub(crate) fn allows_first_wear(&self, class: CharacterClassId, config_id: i32) -> bool {
        self.creation_enabled(class)
            && self
                .fashions
                .first_wear
                .contains(&(FashionId(config_id), class))
    }

    #[cfg(test)]
    pub(super) fn index_sample_fashions(&mut self) {
        let lua = mlua::Lua::new();
        let rows = lua
            .load(
                r#"{
            {id=11, occupation=1, position=2, fashionTemplate=0, shield=0, timeType=0},
            {id=12, occupation=1, position=2, fashionTemplate=0, shield=0, timeType=0},
            {id=13, occupation=0, position=4, fashionTemplate=0, shield=0, timeType=0},
            {id=14, occupation=1, position=1, fashionTemplate=0, shield=1, timeType=0},
            {id=15, occupation=1, position=1, fashionTemplate=0, shield=0, timeType=2},
            {id=16, occupation=0, position=1, fashionTemplate=0, shield=0, timeType=0},
            {id=17, occupation=1, position=2, fashionTemplate=11, shield=0, timeType=0},
            {id=18, occupation=2, position=1, fashionTemplate=0, shield=0, timeType=0}
        }"#,
            )
            .eval()
            .unwrap();
        let suits = lua
            .load("{{id=1, occupation=1, shield=0, suitParts={11,13}}}")
            .eval()
            .unwrap();
        self.index_fashions(&read_rows(&rows).unwrap(), &read_rows(&suits).unwrap())
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::tests::repository_profession_tables;

    #[test]
    fn creation_uses_actual_class_hair_and_explicit_clothes_skin_relations() {
        let tables = repository_profession_tables();
        let lua = mlua::Lua::new();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../AxmolFighter-Config/table");
        for row in super::super::eval_rows(&lua, &dir, "create_role").unwrap() {
            if !row.raw_get::<bool>("enabled").unwrap() {
                continue;
            }
            let class = CharacterClassId(number(&row, "id").unwrap());
            for hair in read_rows(&row.raw_get("hairLooks").unwrap()).unwrap() {
                let hair = ResFashionId(number(&hair, "id").unwrap());
                for cloth in read_rows(&row.raw_get("clothLooks").unwrap()).unwrap() {
                    let clothes = ResFashionId(number(&cloth, "id").unwrap());
                    let skin = ResFashionId(number(&cloth, "skinId").unwrap());
                    assert_eq!(tables.creation_skin(class, hair, clothes), Some(skin));
                    assert_eq!(tables.creation_skin(class, ResFashionId(0), clothes), None);
                    assert_eq!(tables.creation_skin(class, hair, ResFashionId(0)), None);
                    assert_eq!(
                        tables.creation_skin(CharacterClassId(0), hair, clothes),
                        None
                    );
                }
            }
        }
        assert_eq!(
            tables.creation_skin(
                CharacterClassId(1),
                ResFashionId(102004),
                ResFashionId(101002)
            ),
            None
        );
        assert_eq!(
            tables.creation_skin(
                CharacterClassId(3),
                ResFashionId(101004),
                ResFashionId(101002)
            ),
            None
        );
    }

    #[test]
    fn creation_rejects_missing_ambiguous_or_invalid_resource_links() {
        let lua = mlua::Lua::new();
        let resources = [1, 3, 7].map(ResFashionId).into_iter().collect();
        let valid = "{canSelectFashion=true,hairLooks={{id=3}},clothLooks={{id=7,skinId=1}}}";
        let parse = |s: &str| CreationLooks::parse(&lua.load(s).eval().unwrap(), &resources);
        assert!(parse(valid).is_ok());
        for (from, to) in [
            ("true", "1"),
            ("true", "false"),
            ("id=3", "id=8"),
            ("{id=3}", "{id=3},{id=3}"),
            ("{id=3}", ""),
            ("id=7", "id=9"),
            ("skinId=1", "skinId=2"),
            ("{id=7,skinId=1}", "{id=7,skinId=1},{id=7,skinId=3}"),
        ] {
            assert!(parse(&valid.replace(from, to)).is_err(), "accepted {to}");
        }
    }

    #[test]
    fn fashion_first_wear_uses_the_enabled_catalog_and_visible_suit_parts() {
        let tables = crate::tables::tests::sample_tables();
        let class = CharacterClassId(1);
        for config in [11, 12, 13] {
            assert!(tables.allows_first_wear(class, config));
        }
        for config in [14, 15, 16, 17] {
            assert!(tables.fashion_position(class, config).is_some());
            assert!(!tables.allows_first_wear(class, config));
        }
        assert_eq!(tables.fashion_position(class, 18), None);
        assert!(!tables.allows_first_wear(CharacterClassId(2), 13));
        assert!(!tables.allows_first_wear(CharacterClassId(3), 13));
    }

    #[test]
    fn fashion_suit_resolves_class_before_common_and_never_grants_partial_sets() {
        let mut tables = crate::tables::tests::sample_tables();
        let lua = mlua::Lua::new();
        let parse = |s: &str| read_rows(&lua.load(s).eval().unwrap()).unwrap();
        let parts = parse("{{id=5, occupation=0, position=4, fashionTemplate=0, shield=0, timeType=0},
                            {id=5, occupation=1, position=2, fashionTemplate=0, shield=0, timeType=0},
                            {id=6, occupation=0, position=2, fashionTemplate=0, shield=0, timeType=0}}");
        let suits = parse(
            "{{id=1, occupation=0, shield=0, suitParts={5}}, {id=2, occupation=1, shield=1, suitParts={6}}}",
        );
        tables.index_fashions(&parts, &suits).unwrap();
        assert_eq!(tables.fashion_position(CharacterClassId(1), 5), Some(2));
        assert_eq!(tables.fashion_position(CharacterClassId(2), 5), Some(4));
        assert!(tables.allows_first_wear(CharacterClassId(2), 5));
        assert!(!tables.allows_first_wear(CharacterClassId(1), 6));
        for items in ["5,6", "6,8", "5,[3]=6", ""] {
            let invalid = parse(&format!(
                "{{{{id=1, occupation=1, shield=0, suitParts={{{items}}}}}}}"
            ));
            assert!(tables.index_fashions(&parts, &invalid).is_err());
            assert!(!tables.allows_first_wear(CharacterClassId(1), 6));
        }
    }

    #[test]
    fn fashion_actual_lua_resolves_every_open_class_and_catalog_entry() {
        let tables = repository_profession_tables();
        let lua = mlua::Lua::new();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../AxmolFighter-Config/table");
        let rows = super::super::eval_rows(&lua, &dir, "fashion").unwrap();
        for &class in tables.selection.looks.keys() {
            let mut eligible = 0;
            for row in &rows {
                if number(row, "occupation").unwrap() != class.0 {
                    continue;
                }
                let id = number(row, "id").unwrap();
                assert_eq!(
                    tables.fashion_position(class, id),
                    Some(number(row, "position").unwrap())
                );
                let visible =
                    number(row, "timeType").unwrap() == 0 && number(row, "shield").unwrap() == 0;
                assert_eq!(tables.allows_first_wear(class, id), visible);
                eligible += usize::from(visible);
            }
            assert!(eligible > 0);
        }
    }
}
