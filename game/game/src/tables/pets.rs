use std::collections::BTreeMap;

use anyhow::ensure;
use mlua::Table;
use protocol::types::PetInfo;

use super::{GameTables, number};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PetConfigId(i32);

#[derive(Debug)]
struct PetLimits {
    level_max: i32,
    star_max: i32,
}

#[derive(Debug, Default)]
pub(super) struct PetCatalog(BTreeMap<PetConfigId, PetLimits>);

impl PetCatalog {
    pub(super) fn parse(rows: &[Table]) -> anyhow::Result<Self> {
        let mut catalog = Self::default();
        for row in rows {
            // 持久化键对应配置表 id，不能以展示资源或其他字段替代。
            let id = PetConfigId(number(row, "id")?);
            let limits = PetLimits {
                level_max: number(row, "levelMax")?,
                star_max: number(row, "starMax")?,
            };
            ensure!(
                id.0 > 0 && limits.level_max >= 1 && limits.star_max >= 0,
                "invalid pet configuration {}",
                id.0
            );
            ensure!(
                catalog.0.insert(id, limits).is_none(),
                "duplicate pet {}",
                id.0
            );
        }
        ensure!(!catalog.0.is_empty(), "pet table is empty");
        Ok(catalog)
    }

    #[cfg(test)]
    pub(super) fn sample() -> Self {
        Self(
            [10, 20]
                .map(|id| {
                    (
                        PetConfigId(id),
                        PetLimits {
                            level_max: 100,
                            star_max: 25,
                        },
                    )
                })
                .into(),
        )
    }
}

impl GameTables {
    /// 仅创角使用。旧档未保存的项没有首次来源，读取时不能推断或改写。
    pub(crate) fn initial_pets(&self) -> Vec<PetInfo> {
        self.pets
            .0
            .keys()
            .map(|id| PetInfo {
                config_id: id.0,
                level: 1,
                star: 0,
            })
            .collect()
    }

    pub(crate) fn known_pet(&self, config_id: i32) -> bool {
        self.pets.0.contains_key(&PetConfigId(config_id))
    }

    /// 切换跟随与创建战斗都要求已持有、可解析且合法的宠物。0 明确表示没有跟随。
    pub(crate) fn valid_follower(&self, pets: &[PetInfo], config_id: i32) -> bool {
        config_id == 0
            || (self.known_pet(config_id)
                && pets
                    .iter()
                    .any(|pet| pet.config_id == config_id && self.valid_saved_pet(pet)))
    }

    /// 未知配置的旧记录仍须回传，不能用新配置裁剪旧值。
    pub(crate) fn valid_saved_pet(&self, pet: &PetInfo) -> bool {
        pet.config_id > 0
            && pet.level >= 1
            && pet.star >= 0
            && self
                .pets
                .0
                .get(&PetConfigId(pet.config_id))
                .is_none_or(|limits| pet.level <= limits.level_max && pet.star <= limits.star_max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::{read_rows, tests::sample_tables};
    use mlua::Lua;

    #[test]
    fn creation_seeds_all_config_keys_and_preserves_unknown_saved_pets() {
        let lua = Lua::new();
        let parse =
            |text: &str| PetCatalog::parse(&read_rows(&lua.load(text).eval().unwrap()).unwrap());
        for malformed in [
            "{}",
            "{{id=1,levelMax=10}}",
            "{{id=0,levelMax=1,starMax=1}}",
            "{{id=1,levelMax=0,starMax=1}}",
            "{{id=1,levelMax=1,starMax=-1}}",
            "{{id=1,levelMax=1,starMax=1},{id=1,levelMax=2,starMax=2}}",
        ] {
            assert!(parse(malformed).is_err());
        }
        let mut tables = sample_tables();
        tables.pets =
            parse("{{id=12,petId=1,levelMax=2,starMax=0},{id=3,levelMax=1,starMax=1}}").unwrap();
        let pet = |config_id, level, star| PetInfo {
            config_id,
            level,
            star,
        };
        assert_eq!(tables.initial_pets(), [pet(3, 1, 0), pet(12, 1, 0)]);
        assert!(tables.valid_saved_pet(&pet(12, 2, 0)));
        assert!(tables.valid_saved_pet(&pet(99, 15, 7)));
        assert!(!tables.valid_saved_pet(&pet(12, 2, 1)));
        assert!(!tables.valid_saved_pet(&pet(3, 2, 0)));
        assert!(!tables.valid_saved_pet(&pet(99, 0, 0)));
    }
}
