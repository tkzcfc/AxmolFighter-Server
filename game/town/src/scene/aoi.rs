use super::{Player, PushBatch, Scene};
use crate::rules::AoiConfig;
use protocol::town::{ScenePlayerEnterPush, ScenePlayerLeavePush};

impl Scene {
    /// 关闭 AOI 时直接遍历场景；开启时只访问已有订阅，避免每个脏玩家扫描全场。
    pub(super) fn interested_players(
        &self,
        player_id: i64,
    ) -> impl Iterator<Item = (i64, &Player)> {
        let (neighbors, everyone) = if self.grid.is_some() {
            (Some(self.players[&player_id].neighbors.iter()), None)
        } else {
            (None, Some(self.players.iter()))
        };
        neighbors
            .into_iter()
            .flatten()
            .map(|id| (*id, &self.players[id]))
            .chain(
                everyone
                    .into_iter()
                    .flatten()
                    .filter(move |(id, _)| **id != player_id)
                    .map(|(id, player)| (*id, player)),
            )
    }

    /// 只有移动者的关系可能变化。已有关系使用退出半径，新关系由附近网格发现。
    pub(super) fn refresh_interest(
        &mut self,
        player_id: i64,
        aoi: AoiConfig,
        notify_self: bool,
        pushes: &mut PushBatch,
    ) {
        let player = &self.players[&player_id];
        let grid = self.grid.as_ref().expect("AOI scene must have a grid");
        let position = &player.movement.pos;
        let neighbors = aoi.neighbors(
            player_id,
            position,
            grid.candidates(position),
            &player.neighbors,
            |id| &self.players[&id].movement.pos,
        );
        let entering: Vec<i64> = neighbors.difference(&player.neighbors).copied().collect();
        let leaving: Vec<i64> = player.neighbors.difference(&neighbors).copied().collect();
        let session_id = player.session_id;
        let enter_id = player.enter_id;
        let info = player.to_info(player_id);

        for other_id in leaving {
            let other = self
                .players
                .get_mut(&other_id)
                .expect("neighbor must exist");
            other.neighbors.remove(&player_id);
            pushes.leave(other, player_id);
            if notify_self {
                pushes.player_leave.push((
                    session_id,
                    ScenePlayerLeavePush {
                        enter_id,
                        player_id: other_id,
                    },
                ));
            }
        }
        for other_id in entering {
            let other = self
                .players
                .get_mut(&other_id)
                .expect("candidate must exist");
            other.neighbors.insert(player_id);
            pushes.enter(other, info.clone());
            if notify_self {
                pushes.player_enter.push((
                    session_id,
                    ScenePlayerEnterPush {
                        enter_id,
                        player: Some(other.to_info(other_id)),
                    },
                ));
            }
        }
        self.players.get_mut(&player_id).unwrap().neighbors = neighbors;
    }

    pub(super) fn subscribe_new(
        &mut self,
        player_id: i64,
        aoi: Option<AoiConfig>,
        pushes: &mut PushBatch,
    ) {
        if let Some(aoi) = aoi {
            // 进入者通过响应取得完整快照，不再发送重复进入推送。
            self.refresh_interest(player_id, aoi, false, pushes);
        } else {
            let info = self.players[&player_id].to_info(player_id);
            for (_, other) in self.interested_players(player_id) {
                pushes.enter(other, info.clone());
            }
        }
    }

    pub(super) fn resubscribe(
        &mut self,
        player_id: i64,
        aoi: Option<AoiConfig>,
        pushes: &mut PushBatch,
    ) {
        let old_neighbors = self.players[&player_id].neighbors.clone();
        if let Some(aoi) = aoi {
            self.refresh_interest(player_id, aoi, false, pushes);
        }
        // 新邻居已收到完整进入快照；保留的邻居还需获知重新进入时更新的外观。
        let appearance = self.players[&player_id].appearance.clone();
        for (other_id, other) in self.interested_players(player_id) {
            if aoi.is_none() || old_neighbors.contains(&other_id) {
                pushes.appearance(other, player_id, appearance.clone());
            }
        }
    }

    pub(super) fn unsubscribe(&mut self, player_id: i64, player: &Player, pushes: &mut PushBatch) {
        if let Some(grid) = &mut self.grid {
            grid.remove(player_id, &player.movement.pos);
            for other_id in &player.neighbors {
                let other = self.players.get_mut(other_id).expect("neighbor must exist");
                other.neighbors.remove(&player_id);
                pushes.leave(other, player_id);
            }
        } else {
            for other in self.players.values() {
                pushes.leave(other, player_id);
            }
        }
    }
}
