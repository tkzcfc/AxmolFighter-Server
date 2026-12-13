use super::{
    SceneManager, TownSameScenePlayersReq, TownSameScenePlayersResp, TownScenePlayersReq,
    TownScenePlayersResp,
};

impl SceneManager {
    pub(super) fn session_presence_game_instance(&self, session_id: u32) -> Option<u32> {
        let player_id = *self.session_players.get(&session_id)?;
        Some(self.scenes[&self.player_scenes[&player_id]].players[&player_id].game_instance_id)
    }

    pub(super) fn same_scene_players(
        &self,
        game_instance_id: u32,
        req: TownSameScenePlayersReq,
    ) -> TownSameScenePlayersResp {
        let reject = |code, message: &str| TownSameScenePlayersResp {
            code,
            message: message.into(),
            same_scene_player_ids: vec![],
        };
        let Some(session_player_id) = self.session_players.get(&req.session_id).copied() else {
            return reject(404, "requester is not in town");
        };
        if session_player_id != req.player_id {
            return reject(403, "session player mismatch");
        }
        let Some(scene_id) = self.player_scenes.get(&req.player_id).copied() else {
            return reject(404, "requester is not in town");
        };
        let Some(player) = self
            .scenes
            .get(&scene_id)
            .and_then(|scene| scene.players.get(&req.player_id))
        else {
            return reject(404, "requester is not in town");
        };
        if player.game_instance_id != game_instance_id {
            return reject(403, "requester game instance mismatch");
        }

        TownSameScenePlayersResp {
            code: 0,
            message: String::new(),
            same_scene_player_ids: req
                .target_player_ids
                .into_iter()
                .filter(|player_id| self.player_scenes.get(player_id).copied() == Some(scene_id))
                .collect(),
        }
    }

    pub(super) fn scene_players(
        &self,
        game_instance_id: u32,
        req: TownScenePlayersReq,
    ) -> TownScenePlayersResp {
        let reject = |code, message: &str| TownScenePlayersResp {
            code,
            message: message.into(),
            ..Default::default()
        };
        let Some(player_id) = self.session_players.get(&req.session_id).copied() else {
            let attempt = self.attempts.latest(req.session_id);
            if attempt.is_some_and(|attempt| attempt.game_instance_id != game_instance_id) {
                return reject(403, "session game instance mismatch");
            }
            // 离场后仍返回已消耗的编号，供 Game 分配下一次进入编号。
            return TownScenePlayersResp {
                player_ids: vec![req.player_id],
                enter_ids: vec![attempt.map_or(0, |attempt| attempt.enter_id)],
                accepted_enter_ids: vec![0],
                ..Default::default()
            };
        };
        if player_id != req.player_id {
            return reject(403, "session player mismatch");
        }
        let Some(scene_id) = self.player_scenes.get(&player_id).copied() else {
            return reject(404, "requester is not in town");
        };
        let scene = &self.scenes[&scene_id];
        if scene.players[&player_id].game_instance_id != game_instance_id {
            return reject(403, "requester game instance mismatch");
        }
        let mut player_ids: Vec<_> = if req.subscribed_only {
            std::iter::once(player_id)
                .chain(scene.interested_players(player_id).map(|(id, _)| id))
                .collect()
        } else {
            scene.players.keys().copied().collect()
        };
        player_ids.sort_unstable();
        let players: Vec<_> = player_ids
            .iter()
            .map(|id| scene.players[id].to_info(*id))
            .collect();
        let enter_ids: Vec<_> = player_ids
            .iter()
            .map(|id| {
                self.attempts
                    .latest(scene.players[id].session_id)
                    .expect("present session must have an attempt")
                    .enter_id
            })
            .collect();
        let accepted_enter_ids = player_ids
            .iter()
            .map(|id| scene.players[id].enter_id)
            .collect();
        TownScenePlayersResp {
            code: 0,
            message: String::new(),
            player_ids,
            scene: Some(scene.info.clone()),
            players,
            enter_ids,
            accepted_enter_ids,
        }
    }
}
