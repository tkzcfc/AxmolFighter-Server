//! 城镇服读取的配置表（`AxmolFighter-Config/table/*.lua` 源表）。
//!
//! 只加载场景合法性所需的数据：town 表的地图 id。启动时一次性加载并校验，
//! 不合法直接让启动失败。

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, bail, ensure};
use mlua::{Lua, Table, Value};

/// 城镇地图 id（town 表 id，即 SceneEnterType::Map 的 map_id）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TownMapId(pub u32);

#[derive(Debug, Default)]
pub struct TownTables {
    map_ids: HashSet<TownMapId>,
}

impl TownTables {
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join("town.lua");
        let source = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let lua = Lua::new();
        let table: Table = lua
            .load(source)
            .set_name(format!("@{}", path.display()))
            .eval()
            .with_context(|| format!("failed to evaluate {}", path.display()))?;
        Self::from_table(&table)
            .with_context(|| format!("invalid town table in {}", path.display()))
    }

    fn from_table(table: &Table) -> anyhow::Result<Self> {
        // 行号必须恰好覆盖 1..N；地图 id 则是非负 int32，允许源表中的 0。
        let mut ids = Vec::new();
        let mut max = 0;
        for pair in table.pairs::<Value, Table>() {
            let (Value::Integer(index), row) = pair? else {
                bail!("expected integer town row index");
            };
            ensure!(index > 0, "invalid town row index {index}");
            max = max.max(usize::try_from(index)?);
            for field in row.pairs::<Value, Value>() {
                ensure!(
                    matches!(field?.0, Value::String(_)),
                    "expected string field name at town row {index}"
                );
            }
            let Value::Integer(id) = row.raw_get("id")? else {
                bail!("expected integer id at town row {index}");
            };
            ids.push(TownMapId(u32::try_from(id).with_context(|| {
                format!("invalid id {id} at town row {index}")
            })?));
        }
        ensure!(max == ids.len(), "sparse town row array");
        Self::from_ids(ids)
    }

    pub fn from_ids(ids: impl IntoIterator<Item = TownMapId>) -> anyhow::Result<Self> {
        let mut map_ids = HashSet::new();
        for id in ids {
            ensure!(
                i32::try_from(id.0).is_ok(),
                "town map id {} is outside int32",
                id.0
            );
            ensure!(map_ids.insert(id), "duplicate town map id {}", id.0);
        }
        ensure!(!map_ids.is_empty(), "town table is empty");
        Ok(Self { map_ids })
    }

    pub fn has_map(&self, id: TownMapId) -> bool {
        self.map_ids.contains(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_town_table_loads() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
        let t = TownTables::load(&dir).unwrap();
        assert!(!t.map_ids.is_empty());
    }

    #[test]
    fn malformed_lua_town_rejects_holes_mixed_keys_and_invalid_ids() {
        let lua = Lua::new();
        for source in [
            "{}",
            "{{id=1}, [3]={id=2}}",
            "{{id=1}, [0]={id=2}}",
            "{{id=1}, [-1]={id=2}}",
            "{{id=1}, [1.5]={id=2}}",
            "{{id=1}, ['2']={id=2}}",
            "{{id=1}, hidden={id=2}}",
            "{{id=1}, false}",
            "{{id=1, [1]=2}}",
            "{{}}",
            "{setmetatable({}, {__index={id=1}})}",
            "{{id='1'}}",
            "{{id=1.5}}",
            "{{id=true}}",
            "{{id=-1}}",
            "{{id=2147483648}}",
            "{{id=0}, {id=0}}",
        ] {
            let table = lua.load(source).eval::<Table>().unwrap();
            assert!(TownTables::from_table(&table).is_err(), "accepted {source}");
        }
        let table = lua
            .load("{[2]={id=0}, [1]={id=2147483647}}")
            .eval()
            .unwrap();
        let towns = TownTables::from_table(&table).unwrap();
        assert!(towns.has_map(TownMapId(0)));
        assert!(towns.has_map(TownMapId(2147483647)));
    }

    #[test]
    fn duplicate_ids_rejected() {
        assert!(TownTables::from_ids([TownMapId(1), TownMapId(1)]).is_err());
    }
}
