use protocol::town_internal::TownScenePlayersResp;
use protocol::types::{SceneInfo, TownMovement};

#[cfg(test)]
mod tests;

pub(super) struct EntryIds {
    pub latest: u64,
    pub accepted: u64,
}

impl EntryIds {
    fn is_present(&self) -> bool {
        self.accepted != 0 && self.accepted <= self.latest
    }
}

// 61013 的编号列也用于缺席和返城对账；不能用 players 的长度截断它们。
fn entries(snapshot: &TownScenePlayersResp) -> Option<impl Iterator<Item = (i64, EntryIds)> + '_> {
    let count = snapshot.player_ids.len();
    if snapshot.code != 0
        || snapshot.enter_ids.len() != count
        || snapshot.accepted_enter_ids.len() != count
    {
        return None;
    }
    Some(snapshot.player_ids.iter().enumerate().map(move |(index, &id)| {
        let ids = EntryIds {
            latest: snapshot.enter_ids[index],
            accepted: snapshot.accepted_enter_ids[index],
        };
        (id, ids)
    }))
}

// 返城只需要本人唯一的编号对，不以 AOI 名单或已接受编号判断是否耗号。
pub(super) fn unique_entry(snapshot: &TownScenePlayersResp, player_id: i64) -> Option<EntryIds> {
    let mut matches = entries(snapshot)?.filter(|(id, _)| *id == player_id);
    let (_, ids) = matches.next()?;
    matches.next().is_none().then_some(ids)
}

pub(super) fn is_absent(snapshot: &TownScenePlayersResp, player_id: i64) -> bool {
    snapshot.code == 0
        && snapshot.scene.is_none()
        && snapshot.players.is_empty()
        && snapshot.player_ids == [player_id]
        && snapshot.enter_ids.len() == 1
        && snapshot.accepted_enter_ids == [0]
}

pub(crate) fn accepted_town_scene(
    snapshot: &TownScenePlayersResp,
    player_id: i64,
) -> Result<Option<&SceneInfo>, ()> {
    let Some(scene) = &snapshot.scene else {
        return is_absent(snapshot, player_id).then_some(None).ok_or(());
    };
    if !unique_entry(snapshot, player_id).is_some_and(|ids| ids.is_present())
        || !snapshot
            .players
            .iter()
            .map(|p| p.player_id)
            .eq(snapshot.player_ids.iter().copied())
    {
        return Err(());
    }
    Ok(Some(scene))
}

pub(crate) struct DungeonScene<'a> {
    pub scene: &'a SceneInfo,
    snapshot: &'a TownScenePlayersResp,
}

impl<'a> DungeonScene<'a> {
    pub(crate) fn parse(
        snapshot: &'a TownScenePlayersResp,
        mut members: impl Iterator<Item = i64>,
    ) -> Option<Self> {
        let scene = snapshot.scene.as_ref()?;
        if !entries(snapshot)?.all(|(_, ids)| ids.is_present())
            || !members.all(|id| {
                snapshot
                    .players
                    .iter()
                    .any(|p| p.player_id == id && p.movement.is_some())
            })
        {
            return None;
        }
        Some(Self { scene, snapshot })
    }

    // 入本预检只要求存在带位置的记录；取值时两列分别按首个匹配项，
    // 编号缺失仍在预约后、角色校验完成时报告，不能提前改为预检失败。
    pub(crate) fn movement(&self, player_id: i64) -> Option<TownMovement> {
        self.snapshot
            .players
            .iter()
            .find(|p| p.player_id == player_id)
            .map(|p| p.movement.clone().unwrap_or_default())
    }

    pub(crate) fn latest(&self, player_id: i64) -> Option<u64> {
        let (_, ids) = entries(self.snapshot)?.find(|(id, _)| *id == player_id)?;
        Some(ids.latest)
    }
}
