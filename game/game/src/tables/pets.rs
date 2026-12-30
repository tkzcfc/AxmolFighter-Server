use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, ensure};
use mlua::Table;
use protocol::types::PetInfo;

use super::{GameTables, number, selection::SpineId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PetConfigId(i32);

#[derive(Debug)]
struct PetRules {
    level_max: i32,
    star_max: i32,
    can_follow: bool,
}

#[derive(Debug, Default)]
pub(super) struct PetCatalog(BTreeMap<PetConfigId, PetRules>);

impl PetCatalog {
    pub(super) fn parse(rows: &[Table], spines: &HashSet<SpineId>) -> anyhow::Result<Self> {
        let mut catalog = Self::default();
        for row in rows {
            // 持久化键对应配置表 id，不能以展示资源或其他字段替代。
            let id = PetConfigId(number(row, "id")?);
            let spine = SpineId(number(row, "spineId").with_context(|| format!("pet {}", id.0))?);
            ensure!(
                spine.0 == 0 || (spine.0 > 0 && spines.contains(&spine)),
                "pet {} has invalid spineId {}",
                id.0,
                spine.0
            );
            let rules = PetRules {
                level_max: number(row, "levelMax")?,
                star_max: number(row, "starMax")?,
                can_follow: spine.0 > 0,
            };
            ensure!(
                id.0 > 0 && rules.level_max >= 1 && rules.star_max >= 0,
                "invalid pet configuration {}",
                id.0
            );
            ensure!(
                catalog.0.insert(id, rules).is_none(),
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
                        PetRules {
                            level_max: 100,
                            star_max: 25,
                            can_follow: true,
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

    /// 只判断配置资格。零骨架不影响持有和养成，不能作为新的跟随目标。
    pub(crate) fn can_follow(&self, config_id: i32) -> bool {
        self.pets
            .0
            .get(&PetConfigId(config_id))
            .is_some_and(|rules| rules.can_follow)
    }

    /// 锁内合并与新建房还须核对持有和数值；0 明确表示没有跟随。
    pub(crate) fn valid_follower(&self, pets: &[PetInfo], config_id: i32) -> bool {
        config_id == 0
            || (self.can_follow(config_id)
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
                .is_none_or(|rules| pet.level <= rules.level_max && pet.star <= rules.star_max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::read_rows;
    use crate::tables::tests::{repository_profession_tables, sample_tables};
    use mlua::Lua;

    fn parse(text: &str) -> anyhow::Result<PetCatalog> {
        let lua = Lua::new();
        let rows = read_rows(&lua.load(text).eval()?)?;
        PetCatalog::parse(&rows, &HashSet::from([SpineId(70)]))
    }

    #[test]
    fn pet_spine_requires_an_explicit_integer_zero_or_registered_positive_id() {
        for value in [
            "nil",
            "-1",
            "0.0",
            "70.0",
            "70.5",
            "'70'",
            "false",
            "{}",
            "71",
            "2147483648",
        ] {
            let source = format!("{{{{id=1,levelMax=1,starMax=0,spineId={value}}}}}");
            let err = parse(&source).unwrap_err();
            assert!(format!("{err:#}").contains("spineId"), "{value}: {err:#}");
        }
        assert!(parse("{{id=1,levelMax=1,starMax=0}}").is_err());
        assert!(parse("{{id=1,levelMax=1,starMax=0,spineId=0}}").is_ok());
        assert!(parse("{{id=1,levelMax=1,starMax=0,spineId=70}}").is_ok());
    }

    #[test]
    fn repository_pet_catalog_preserves_all_keys_and_separates_followers() {
        let tables = repository_profession_tables();
        let pets = tables.initial_pets();
        assert_eq!(pets.len(), 86);
        assert!(
            pets.windows(2)
                .all(|pair| pair[0].config_id < pair[1].config_id)
        );
        let mut followers = 0;
        let mut growth_only = Vec::new();
        for pet in &pets {
            let id = pet.config_id;
            assert_eq!((pet.level, pet.star), (1, 0));
            assert!(tables.known_pet(id) && tables.valid_saved_pet(pet));
            assert_eq!(tables.valid_follower(&pets, id), tables.can_follow(id));
            assert!(!tables.valid_follower(&[], id));
            if tables.can_follow(id) {
                followers += 1;
            } else {
                growth_only.push(id);
                let rules = &tables.pets.0[&PetConfigId(id)];
                let maxed = PetInfo {
                    config_id: id,
                    level: rules.level_max,
                    star: rules.star_max,
                };
                assert!(tables.valid_saved_pet(&maxed));
                assert!(!tables.valid_follower(std::slice::from_ref(&maxed), id));
            }
        }
        assert_eq!((followers, growth_only.len()), (74, 12));
        assert_eq!(
            growth_only,
            [
                17215, 17216, 17217, 17218, 17219, 17220, 17221, 17518, 17523, 17524, 17525, 17526
            ]
        );
    }

    #[test]
    fn creation_seeds_all_config_keys_and_preserves_unknown_saved_pets() {
        for malformed in [
            "{}",
            "{{spineId=70,id=1,levelMax=10}}",
            "{{spineId=70,id=0,levelMax=1,starMax=1}}",
            "{{spineId=70,id=1,levelMax=0,starMax=1}}",
            "{{spineId=70,id=1,levelMax=1,starMax=-1}}",
            "{{spineId=70,id=1,levelMax=1,starMax=1},{spineId=70,id=1,levelMax=2,starMax=2}}",
        ] {
            assert!(parse(malformed).is_err());
        }
        let mut tables = sample_tables();
        tables.pets =
            parse("{{spineId=70,id=12,petId=1,levelMax=2,starMax=0},{spineId=70,id=3,levelMax=1,starMax=1}}").unwrap();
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
