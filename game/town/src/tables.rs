//! 城镇服读取的配置表（`AxmolFighter-Config/table/*.lua` 源表）。
//!
//! 只加载场景合法性所需的数据：town 表的地图 id。启动时一次性加载并校验，
//! 不合法直接让启动失败。

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, ensure};
use mlua::{Lua, Table};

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
        let ids = table
            .sequence_values::<Table>()
            .map(|row| row?.get::<u32>("id"))
            .collect::<mlua::Result<Vec<_>>>()
            .with_context(|| format!("{} must return an array of rows with u32 id", path.display()))?;
        Self::from_ids(ids.into_iter().map(TownMapId))
    }

    pub fn from_ids(ids: impl IntoIterator<Item = TownMapId>) -> anyhow::Result<Self> {
        let mut map_ids = HashSet::new();
        for id in ids {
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
    fn duplicate_ids_rejected() {
        assert!(TownTables::from_ids([TownMapId(1), TownMapId(1)]).is_err());
    }
}
