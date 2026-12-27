use super::{CharacterClassId, GameTables, ResFashionId, number, read_rows};
use anyhow::ensure;
use mlua::{Table, Value};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct FashionId(i32);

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

    pub(super) fn index_fashions(&mut self, rows: &[Table]) -> anyhow::Result<()> {
        for row in rows {
            let id = FashionId(number(row, "id")?);
            let class = CharacterClassId(number(row, "occupation")?);
            let position = number(row, "position")?;
            ensure!(
                id.0 > 0
                    && class.0 >= 0
                    && (0..=10).contains(&position)
                    && self
                        .fashion_positions
                        .insert((id, class), position)
                        .is_none(),
                "invalid or duplicate fashion {} for class {}",
                id.0,
                class.0
            );
        }
        Ok(())
    }

    /// 先解析职业专属款，缺少专属款时才取公共款。配置编号不是时装实例编号。
    pub(crate) fn fashion_position(&self, class: CharacterClassId, config_id: i32) -> Option<i32> {
        let id = FashionId(config_id);
        self.fashion_positions
            .get(&(id, class))
            .or_else(|| self.fashion_positions.get(&(id, CharacterClassId(0))))
            .copied()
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
}
