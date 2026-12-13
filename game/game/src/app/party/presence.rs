use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::message_map::MessageType;
use protocol::town_internal::{TownSameScenePlayersReq, TownSameScenePlayersResp};
use tracing::warn;

use crate::domain::party::{PARTY_MEMBER_LIMIT, PartyPresence};
use crate::player::PlayerSessionDelegate;

const PARTY_MAX_PRESENCE_IDS: usize = PARTY_MEMBER_LIMIT - 1;

impl PlayerSessionDelegate {
    pub(crate) async fn revalidate_same_town(
        &self,
        target_player_ids: &[i64],
    ) -> Result<PartyPresence, (i32, &'static str)> {
        if target_player_ids.len() > PARTY_MAX_PRESENCE_IDS {
            return Err((400, "invalid presence query"));
        }
        let participants = self.party_participants(target_player_ids)?;
        let mut expected_town = None;
        for (_, session_id) in &participants {
            let Some(town_instance_id) = self
                .shared
                .domain
                .town
                .town_instance_for_session(*session_id)
            else {
                return Err((406, "player must be in town"));
            };
            if expected_town.is_some_and(|expected| expected != town_instance_id) {
                return Err((406, "players must be in the same town"));
            }
            expected_town = Some(town_instance_id);
        }
        let Some(town_instance_id) = self
            .shared
            .domain
            .town
            .town_instance_for_session(self.session_id)
        else {
            return Err((406, "player must be in town"));
        };
        let Some(player_id) = self.account_id() else {
            return Err((401, "please login first"));
        };
        let response = self
            .shared
            .request_server(
                ServerSource::new(SERVICE_ID_TOWN, town_instance_id as i32),
                MessageType::TownInternalTownSameScenePlayersReq(TownSameScenePlayersReq {
                    session_id: self.session_id,
                    player_id,
                    target_player_ids: target_player_ids.to_vec(),
                }),
            )
            .await
            .map_err(|err| {
                warn!("same-town presence query failed: {}", err);
                (409, "town presence unavailable")
            })?;
        let TownSameScenePlayersResp {
            code,
            same_scene_player_ids,
            ..
        } = match response {
            MessageType::TownInternalTownSameScenePlayersResp(response) => response,
            _ => return Err((-1, "invalid town presence response")),
        };
        if code != 0 {
            return Err((code, "players are not in the same town"));
        }
        if same_scene_player_ids != target_player_ids {
            return Err((406, "players are not in the same town scene"));
        }
        if self.party_participants(target_player_ids)? != participants
            || participants.iter().any(|(_, sid)| {
                self.shared.domain.town.town_instance_for_session(*sid) != Some(town_instance_id)
            })
        {
            return Err((401, "player session changed during presence query"));
        }
        if self
            .shared
            .domain
            .town
            .town_instance_for_session(self.session_id)
            != Some(town_instance_id)
        {
            return Err((406, "town presence changed during query"));
        }
        Ok(PartyPresence {
            participants,
            town_instance_id,
        })
    }

    pub(super) fn party_participants(
        &self,
        target_ids: &[i64],
    ) -> Result<Vec<(i64, u32)>, (i32, &'static str)> {
        let player_id = self.account_id().ok_or((401, "please login first"))?;
        if self.shared.account.session_for_player(player_id) != Some(self.session_id) {
            return Err((401, "session is no longer active"));
        }
        let town = self
            .shared
            .domain
            .town
            .town_instance_for_session(self.session_id)
            .ok_or((406, "player must be in town"))?;
        let mut participants = vec![];
        for id in std::iter::once(player_id).chain(target_ids.iter().copied()) {
            if id <= 0 || participants.iter().any(|(current, _)| *current == id) {
                return Err((400, "invalid presence query"));
            }
            let session_id = self
                .shared
                .account
                .session_for_player(id)
                .ok_or((404, "party player is no longer online"))?;
            if self.shared.domain.battle.session_in_battle(session_id)
                || self
                    .shared
                    .domain
                    .battle
                    .active_battle_for_player(id)
                    .is_some()
            {
                return Err((405, "player is in battle"));
            }
            if self
                .shared
                .domain
                .town
                .town_instance_for_session(session_id)
                != Some(town)
            {
                return Err((406, "players must be in the same town"));
            }
            let character = if session_id == self.session_id {
                self.selected_character()
            } else {
                self.shared.account.character_for_session(session_id)
            };
            if character.is_none() {
                return Err((402, "please select character first"));
            }
            participants.push((id, session_id));
        }
        Ok(participants)
    }
}
