//! 城镇服读取的配置表（`AxmolFighter-Config/table/*.lua` 源表）。
//!
//! 启动时加载并校验 town 表中的地图 id、出生锚与 NPC 放置。

pub(crate) mod npc_presence;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use anyhow::{Context, bail, ensure};
use mlua::{Lua, Table, Value};
use protocol::types::TownVec3;

use crate::rules::POSITION_SCALE;

/// 城镇地图 id（town 表 id，即 SceneEnterType::Map 的 map_id）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TownMapId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TownNpcSlot(pub i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TownNpcId(pub i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TownNpcPlacement {
    pub npc_id: TownNpcId,
    pub x_px: i32,
    pub z_px: i32,
}

#[derive(Debug)]
pub(crate) struct TownSpawnAnchor {
    pub pos: TownVec3,
    pub facing: i32,
}

#[derive(Debug, Default)]
pub struct TownTables {
    map_ids: HashSet<TownMapId>,
    spawn_anchors: BTreeMap<TownMapId, TownSpawnAnchor>,
    npc_placements: BTreeMap<(TownMapId, TownNpcSlot), TownNpcPlacement>,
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
        let mut spawn_anchors = BTreeMap::new();
        let mut npc_placements = BTreeMap::new();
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
            let map_id = TownMapId(u32::try_from(id).with_context(|| {
                format!("invalid id {id} at town row {index}")
            })?);
            ids.push(map_id);
            let anchor = read_spawn_anchor(&row, map_id)
                .with_context(|| format!("invalid spawn anchor for town map {id}"))?;
            if let Some(anchor) = anchor {
                spawn_anchors.insert(map_id, anchor);
            }
            read_npc_placements(&row, map_id, &mut npc_placements)
                .with_context(|| format!("invalid NPC placements for town map {id}"))?;
        }
        ensure!(max == ids.len(), "sparse town row array");
        Ok(Self {
            npc_placements,
            spawn_anchors,
            ..Self::from_ids(ids)?
        })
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
        Ok(Self {
            map_ids,
            ..Self::default()
        })
    }

    pub fn has_map(&self, id: TownMapId) -> bool {
        self.map_ids.contains(&id)
    }

    pub(crate) fn spawn_anchor(&self, map_id: TownMapId) -> Option<&TownSpawnAnchor> {
        self.spawn_anchors.get(&map_id)
    }

    pub(crate) fn npc_placement(
        &self,
        map_id: TownMapId,
        slot: TownNpcSlot,
    ) -> Option<&TownNpcPlacement> {
        self.npc_placements.get(&(map_id, slot))
    }
}

fn read_spawn_anchor(row: &Table, map_id: TownMapId) -> anyhow::Result<Option<TownSpawnAnchor>> {
    let read_int = |name| -> anyhow::Result<i64> {
        match row.raw_get(name)? {
            Value::Integer(value) => Ok(value),
            _ => bail!("expected integer {name}"),
        }
    };
    let read_coord = |name| -> anyhow::Result<i32> {
        let px = read_int(name)?;
        px.checked_mul(POSITION_SCALE as i64)
            .and_then(|scaled| i32::try_from(scaled).ok())
            .with_context(|| format!("{name} outside fixed-point coordinate range"))
    };
    let x = read_coord("actorPosX")?;
    let z = read_coord("actorPosZ")?;
    let facing = match read_int("actorVectorX")? {
        0 if map_id == TownMapId(0) => return Ok(None),
        -1 => 0,
        1 => 1,
        value => bail!("invalid actorVectorX {value}"),
    };
    Ok((map_id != TownMapId(0)).then_some(TownSpawnAnchor {
        pos: TownVec3 { x, y: 0, z },
        facing,
    }))
}

fn npc_column(row: &Table, name: &str) -> anyhow::Result<Vec<i32>> {
    let Value::Table(column) = row.raw_get(name)? else {
        bail!("expected array in {name}");
    };
    let mut values = BTreeMap::new();
    for pair in column.pairs::<Value, Value>() {
        let (Value::Integer(index), Value::Integer(value)) = pair? else {
            bail!("expected integer index and value in {name}");
        };
        ensure!(index > 0, "invalid index {index} in {name}");
        let value = i32::try_from(value)
            .with_context(|| format!("value outside int32 in {name}[{index}]"))?;
        values.insert(usize::try_from(index)?, value);
    }
    ensure!(
        values.keys().copied().eq(1..=values.len()),
        "sparse array in {name}"
    );
    Ok(values.into_values().collect())
}

fn read_npc_placements(
    row: &Table,
    map_id: TownMapId,
    placements: &mut BTreeMap<(TownMapId, TownNpcSlot), TownNpcPlacement>,
) -> anyhow::Result<()> {
    let ids = npc_column(row, "npcIds")?;
    let slots = npc_column(row, "npcSlots")?;
    let xs = npc_column(row, "npcPosX")?;
    let zs = npc_column(row, "npcPosZ")?;
    ensure!(
        slots.len() == ids.len() && xs.len() == ids.len() && zs.len() == ids.len(),
        "NPC placement arrays must have equal lengths"
    );
    for (index, (((id, slot), x_px), z_px)) in
        ids.into_iter().zip(slots).zip(xs).zip(zs).enumerate()
    {
        let index = index + 1;
        ensure!(id >= 0, "invalid NPC id {id} at index {index}");
        // 空占位由 id=0 表示，其余字段不生成放置；源表允许保留旧站位。
        if id == 0 {
            continue;
        }
        ensure!(slot > 0, "invalid NPC slot {slot} at index {index}");
        let placement = TownNpcPlacement {
            npc_id: TownNpcId(id),
            x_px,
            z_px,
        };
        ensure!(
            placements.insert((map_id, TownNpcSlot(slot)), placement).is_none(),
            "duplicate NPC slot {slot}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_town_table_loads() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
        let t = TownTables::load(&dir).unwrap();
        assert!(!t.map_ids.is_empty());
        assert_eq!(
            t.npc_placement(TownMapId(23), TownNpcSlot(4)),
            Some(&TownNpcPlacement {
                npc_id: TownNpcId(111),
                x_px: 3704,
                z_px: 144,
            })
        );
        assert_eq!(t.npc_placement(TownMapId(99), TownNpcSlot(2)), None);
        assert!(t.spawn_anchor(TownMapId(0)).is_none());
        let campus = t.spawn_anchor(TownMapId(41)).unwrap();
        assert_eq!((campus.pos.x, campus.pos.y, campus.pos.z, campus.facing), (850_000, 0, 200_000, 1));
        assert_eq!(t.spawn_anchor(TownMapId(44)).unwrap().facing, 0);
    }

    #[test]
    fn malformed_lua_town_rejects_holes_mixed_keys_and_invalid_ids() {
        let lua = Lua::new();
        let row = "local function row(id) return {id=id, actorPosX=0, actorPosZ=0, actorVectorX=1,
                    npcIds={}, npcSlots={}, npcPosX={}, npcPosZ={}} end";
        for rows in [
            "{}",
            "{row(1), [3]=row(2)}",
            "{row(1), [0]=row(2)}",
            "{row(1), [-1]=row(2)}",
            "{row(1), [1.5]=row(2)}",
            "{row(1), ['2']=row(2)}",
            "{row(1), hidden=row(2)}",
            "{row(1), false}",
            "{(function() local r=row(1); r[1]=2; return r end)()}",
            "{row(nil)}",
            "{setmetatable(row(nil), {__index={id=1}})}",
            "{row('1')}",
            "{row(1.5)}",
            "{row(true)}",
            "{row(-1)}",
            "{row(2147483648)}",
            "{row(0), row(0)}",
        ] {
            let table = lua.load(format!("{row}\nreturn {rows}")).eval().unwrap();
            assert!(TownTables::from_table(&table).is_err(), "accepted {rows}");
        }
        let table = lua
            .load(format!("{row}\nreturn {{[2]=row(0), [1]=row(2147483647)}}"))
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

    #[test]
    fn npc_placements_follow_explicit_slots_in_each_map() {
        let lua = Lua::new();
        let table = lua
            .load(
                "{{id=7, actorPosX=0, actorPosZ=0, actorVectorX=1,
                   npcIds={[2]=21, [1]=20}, npcSlots={4, 2}, npcPosX={-10, 15}, npcPosZ={3, 7}},
                  {id=8, actorPosX=0, actorPosZ=0, actorVectorX=1,
                   npcIds={30, 0}, npcSlots={4, 9}, npcPosX={10, 11}, npcPosZ={3, 4}}}",
            )
            .eval()
            .unwrap();
        let towns = TownTables::from_table(&table).unwrap();
        assert_eq!(
            towns.npc_placement(TownMapId(7), TownNpcSlot(4)).unwrap().x_px,
            -10
        );
        assert_eq!(
            towns.npc_placement(TownMapId(7), TownNpcSlot(2)).unwrap().npc_id,
            TownNpcId(21)
        );
        assert_eq!(
            towns.npc_placement(TownMapId(8), TownNpcSlot(4)).unwrap().npc_id,
            TownNpcId(30)
        );
        assert_eq!(towns.npc_placement(TownMapId(7), TownNpcSlot(1)), None);
        assert_eq!(towns.npc_placement(TownMapId(8), TownNpcSlot(9)), None);
    }

    #[test]
    fn malformed_npc_columns_are_rejected() {
        let lua = Lua::new();
        for fields in [
            "npcSlots={1}, npcPosX={5}, npcPosZ={5}",
            "npcIds={1}, npcSlots={1}, npcPosX={5}, npcPosZ={}",
            "npcIds={1}, npcSlots={[2]=1}, npcPosX={5}, npcPosZ={5}",
            "npcIds={1}, npcSlots={1, extra=2}, npcPosX={5}, npcPosZ={5}",
            "npcIds={1}, npcSlots={1}, npcPosX={'5'}, npcPosZ={5}",
            "npcIds={1}, npcSlots={1}, npcPosX={5}, npcPosZ={2147483648}",
            "npcIds={-1}, npcSlots={1}, npcPosX={5}, npcPosZ={5}",
            "npcIds={1}, npcSlots={0}, npcPosX={5}, npcPosZ={5}",
            "npcIds={1, 2}, npcSlots={1, 1}, npcPosX={5, 5}, npcPosZ={5, 5}",
        ] {
            let table = lua
                .load(format!("{{{{id=7, actorPosX=0, actorPosZ=0, actorVectorX=1, {fields}}}}}"))
                .eval()
                .unwrap();
            assert!(TownTables::from_table(&table).is_err(), "accepted {fields}");
        }
    }

    #[test]
    fn invalid_spawn_anchors_fail_table_load() {
        let lua = Lua::new();
        for fields in [
            "actorPosX=10, actorVectorX=1",
            "actorPosX=10, actorPosZ='20', actorVectorX=1",
            "actorPosX=2147484, actorPosZ=20, actorVectorX=1",
            "actorPosX=9223372036854775807, actorPosZ=20, actorVectorX=1",
            "actorPosX=10, actorPosZ=20, actorVectorX=0",
        ] {
            let table = lua
                .load(format!("{{{{id=7, npcIds={{}}, npcSlots={{}}, npcPosX={{}}, npcPosZ={{}}, {fields}}}}}"))
                .eval()
                .unwrap();
            assert!(TownTables::from_table(&table).is_err(), "accepted {fields}");
        }
    }
}
