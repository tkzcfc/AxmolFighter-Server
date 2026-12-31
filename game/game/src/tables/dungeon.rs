use std::collections::{HashMap, HashSet};

use anyhow::{Context, ensure};
use mlua::Table;

use super::{GameTables, dense_len, integer, number};

pub(crate) mod phase_one;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ChapterId(i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct StageId(pub i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CopyId(pub i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RoomId(pub i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DungeonEntry {
    stage: StageId,
    first_room: RoomId,
}

/// 只保留可见章节的正式副本及其首房。房间实体和地图由打包及战斗端校验。
#[derive(Debug, Default)]
pub(super) struct DungeonCatalog(HashMap<CopyId, DungeonEntry>);

impl DungeonCatalog {
    pub(super) fn parse(
        chapters: &[Table],
        copies: &[Table],
        stages: &[Table],
    ) -> anyhow::Result<Self> {
        let mut stage_rooms = HashMap::new();
        for row in stages {
            let id = StageId(number(row, "id").context("stage")?);
            ensure!(id.0 > 0, "invalid stage id {}", id.0);
            let room = RoomId(number(row, "roomId").with_context(|| format!("stage {}", id.0))?);
            ensure!(room.0 >= 0, "stage {} has negative roomId", id.0);
            ensure!(
                stage_rooms.insert(id, room).is_none(),
                "duplicate stage id {}",
                id.0
            );
        }

        // 未引用的关卡可暂不绑定首房；目录外的副本也必须有完整的关卡链。
        let mut copy_entries = HashMap::new();
        for row in copies {
            let id = CopyId(number(row, "id").context("copy")?);
            ensure!(id.0 > 0, "invalid copy id {}", id.0);
            let stage = StageId(number(row, "stageId").with_context(|| format!("copy {}", id.0))?);
            let &room = stage_rooms
                .get(&stage)
                .with_context(|| format!("copy {} has unknown stageId {}", id.0, stage.0))?;
            ensure!(room.0 > 0, "copy {} uses unbound stage {}", id.0, stage.0);
            ensure!(
                copy_entries.insert(id, DungeonEntry { stage, first_room: room }).is_none(),
                "duplicate copy id {}",
                id.0
            );
        }

        let mut seen = HashSet::new();
        let mut entries = HashMap::new();
        for row in chapters {
            let id = ChapterId(number(row, "id").context("chapter")?);
            ensure!(id.0 > 0, "invalid chapter id {}", id.0);
            ensure!(seen.insert(id), "duplicate chapter id {}", id.0);
            if number(row, "isHide").with_context(|| format!("chapter {}", id.0))? != 0 {
                continue;
            }
            let field = format!("chapter {} mainCopys", id.0);
            let members: Table = row.raw_get("mainCopys").with_context(|| field.clone())?;
            let count = dense_len(&members).with_context(|| field.clone())?;
            for index in 1..=count {
                let copy = CopyId(
                    integer(members.raw_get(index)?).with_context(|| format!("{field}[{index}]"))?,
                );
                let &entry = copy_entries
                    .get(&copy)
                    .with_context(|| format!("{field}[{index}] has unknown copy {}", copy.0))?;
                ensure!(
                    entries.insert(copy, entry).is_none(),
                    "{field}[{index}] duplicates visible copy {}",
                    copy.0
                );
            }
        }
        Ok(Self(entries))
    }

    #[cfg(test)]
    pub(super) fn sample() -> Self {
        Self([(CopyId(17), DungeonEntry { stage: StageId(17), first_room: RoomId(20017) })].into())
    }

    fn entry(&self, copy: CopyId) -> Option<DungeonEntry> {
        self.0.get(&copy).copied()
    }
}

impl GameTables {
    pub(crate) fn allows_party_dungeon(&self, copy: CopyId, room: RoomId) -> bool {
        self.dungeons.entry(copy).is_some_and(|entry| entry.first_room == room)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::{eval_rows, read_rows, tests::sample_tables};
    use mlua::Lua;
    use std::path::Path;

    #[test]
    fn repository_party_dungeons_match_every_copy_and_initial_room() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
        let tables = GameTables::load(&dir).unwrap();
        let lua = Lua::new();
        let rooms: HashMap<_, _> = eval_rows(&lua, &dir, "stage")
            .unwrap()
            .iter()
            .map(|row| {
                let stage = StageId(number(row, "id").unwrap());
                let room = RoomId(number(row, "roomId").unwrap());
                (stage, room)
            })
            .collect();
        let copies = eval_rows(&lua, &dir, "copy").unwrap();
        assert_eq!(copies.len(), 641);
        assert_eq!(tables.dungeons.0.len(), 640);
        // 当前数据只有 106 不在正式目录；逐行核对首房，不能只比总数或房间集合。
        for row in copies {
            let copy = CopyId(number(&row, "id").unwrap());
            let first = rooms[&StageId(number(&row, "stageId").unwrap())];
            for &room in rooms.values() {
                assert_eq!(
                    tables.allows_party_dungeon(copy, room),
                    copy != CopyId(106) && room == first,
                    "{copy:?}, {room:?}"
                );
            }
        }
        assert!(!tables.allows_party_dungeon(CopyId(106), RoomId(2010601)));
        for copy in [10106, 20106] {
            assert!(tables.allows_party_dungeon(CopyId(copy), RoomId(2010601)));
        }
    }

    fn parse(chapters: &str, copies: &str, stages: &str) -> anyhow::Result<DungeonCatalog> {
        let lua = Lua::new();
        let rows = |text: &str| read_rows(&lua.load(text).eval()?);
        DungeonCatalog::parse(&rows(chapters)?, &rows(copies)?, &rows(stages)?)
    }

    #[test]
    fn visible_membership_not_copy_number_or_shared_room_grants_entry() {
        let mut tables = sample_tables();
        tables.dungeons = parse(
            "{{id=1,isHide=2,mainCopys={17,106}}, {id=2,isHide=0,mainCopys={106},copys={18}}}",
            "{{id=17,stageId=9},{id=18,stageId=9},{id=106,stageId=10}}",
            "{{id=9,roomId=35},{id=10,roomId=35},{id=11,roomId=0}}",
        )
        .unwrap();
        assert!(tables.allows_party_dungeon(CopyId(106), RoomId(35)));
        assert!(!tables.allows_party_dungeon(CopyId(106), RoomId(36)));
        for copy in [17, 18] {
            assert!(!tables.allows_party_dungeon(CopyId(copy), RoomId(35)));
        }
    }

    #[test]
    fn malformed_dungeon_ids_references_and_visible_membership_fail_loading() {
        let chapter = "{{id=1,isHide=0,mainCopys={17}}}";
        let copy = "{{id=17,stageId=9}}";
        let stage = "{{id=9,roomId=35}}";
        assert!(parse(chapter, copy, stage).is_ok());
        for bad in [
            "{[2]={id=1,isHide=0,mainCopys={17}}}",
            "{{id=0,isHide=0,mainCopys={17}}}",
            "{{id=1,isHide=0,mainCopys={17}},{id=1,isHide=1}}",
            "{{id=1,isHide='0',mainCopys={17}}}",
            "{{id=1,isHide=0}}",
            "{{id=1,isHide=0,mainCopys={0}}}",
            "{{id=1,isHide=0,mainCopys={'17'}}}",
            "{{id=1,isHide=0,mainCopys={[2]=17}}}",
            "{{id=1,isHide=0,mainCopys={17,hidden=18}}}",
            "{{id=1,isHide=0,mainCopys={18}}}",
            "{{id=1,isHide=0,mainCopys={17,17}}}",
            "{{id=1,isHide=0,mainCopys={17}},{id=2,isHide=0,mainCopys={17}}}",
        ] {
            assert!(parse(bad, copy, stage).is_err(), "accepted {bad}");
        }
        for bad in [
            "{{id=17,stageId=9},{id=0,stageId=9}}",
            "{{id=17,stageId=9},{id=17,stageId=9}}",
            "{{id=17,stageId=9},{id=18,stageId=10}}",
            "{{id=17,stageId=0}}",
            "{{id=17,stageId=9.5}}",
        ] {
            assert!(parse(chapter, bad, stage).is_err(), "accepted {bad}");
        }
        for bad in [
            "{{id=9,roomId=35},{id=-1,roomId=35}}",
            "{{id=9,roomId=35},{id=9,roomId=35}}",
            "{{id=9,roomId=35},{id=10,roomId=-1}}",
            "{{id=9,roomId=2147483648}}",
            "{{id=9,roomId=0}}",
        ] {
            assert!(parse(chapter, copy, bad).is_err(), "accepted {bad}");
        }
    }
}
