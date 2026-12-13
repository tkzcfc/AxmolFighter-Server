use protocol::types::{SceneEnterType, SceneInfo};

use crate::tables::{TownMapId, TownTables};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SceneKey {
    Map(u32),
    Home(u64),
}

impl SceneKey {
    /// map_id 与 owner_uid 都来自客户端，地图必须在 town 表中。
    /// 家园目前没有访问授权关系，只允许进入自己的家园。
    pub(crate) fn from_parts(
        scene_type: i32,
        map_id: u32,
        owner_uid: u64,
        player_id: i64,
        tables: &TownTables,
    ) -> Result<Self, &'static str> {
        match SceneEnterType::try_from(scene_type) {
            Ok(SceneEnterType::Map) if map_id == 0 => Err("map_id must be greater than 0"),
            Ok(SceneEnterType::Map) if !tables.has_map(TownMapId(map_id)) => Err("unknown map_id"),
            Ok(SceneEnterType::Map) => Ok(Self::Map(map_id)),
            Ok(SceneEnterType::Home) if owner_uid == 0 => Err("owner_uid must be greater than 0"),
            Ok(SceneEnterType::Home) if u64::try_from(player_id).ok() != Some(owner_uid) => {
                Err("not allowed to enter another player's home")
            }
            Ok(SceneEnterType::Home) => Ok(Self::Home(owner_uid)),
            Ok(SceneEnterType::None) | Err(_) => Err("invalid scene enter type"),
        }
    }

    pub(crate) fn scene_info(self) -> SceneInfo {
        match self {
            Self::Map(map_id) => SceneInfo {
                r#type: SceneEnterType::Map as i32,
                map_id,
                owner_uid: 0,
            },
            Self::Home(owner_uid) => SceneInfo {
                r#type: SceneEnterType::Home as i32,
                map_id: 0,
                owner_uid,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_map_then_home_identity_with_existing_error_precedence() {
        let tables = TownTables::from_ids([TownMapId(7)]).unwrap();
        assert!(matches!(
            SceneKey::from_parts(SceneEnterType::Map as i32, 0, 1, 1, &tables),
            Err("map_id must be greater than 0")
        ));
        assert!(matches!(
            SceneKey::from_parts(SceneEnterType::Map as i32, 8, 0, 1, &tables),
            Err("unknown map_id")
        ));
        assert!(matches!(
            SceneKey::from_parts(SceneEnterType::Home as i32, 0, 0, 1, &tables),
            Err("owner_uid must be greater than 0")
        ));
        assert!(matches!(
            SceneKey::from_parts(SceneEnterType::Home as i32, 0, 2, 1, &tables),
            Err("not allowed to enter another player's home")
        ));
        assert_eq!(
            SceneKey::from_parts(SceneEnterType::Home as i32, 9, 1, 1, &tables)
                .unwrap()
                .scene_info()
                .owner_uid,
            1
        );
    }
}
