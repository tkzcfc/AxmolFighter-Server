use std::num::{NonZeroU32, NonZeroU64};

use protocol::game::{EnterSceneReq, EnterSceneResp};
use protocol::town_internal::TownScenePlayersResp;
use protocol::types::SceneEnterType;
use tracing::warn;

use super::reply::enter_scene_error;
use crate::account::{SelectionRef, TransitionGuard};
use crate::domain::party::PartySnapshot;
use crate::domain::town::TownSessionState;
use crate::player::{PlayerSessionDelegate, mainline::MainlineRules};

pub(super) fn enabled() -> bool {
    std::env::var_os("AXMOL_ENABLE_MAINLINE_TOWN_SPAWN").is_some_and(|value| value == "1")
}

pub(super) fn mainline_spawn_map<'a>(
    req: &EnterSceneReq,
    rules: impl FnOnce() -> &'a MainlineRules,
) -> Option<NonZeroU32> {
    if req.r#type != SceneEnterType::Map as i32 || req.owner_uid != 0 {
        return None;
    }
    let map = NonZeroU32::new(req.map_id)?;
    rules().uses_npc_town(map).then_some(map)
}

impl PlayerSessionDelegate {
    pub(super) async fn enter_mainline_town_spawn(
        &self,
        player_id: i64,
        enter_id: u64,
        map_id: NonZeroU32,
        solo: Option<(PartySnapshot, TownSessionState, SelectionRef, TownScenePlayersResp)>,
        _transition: &TransitionGuard<'_>,
    ) -> EnterSceneResp {
        let Some(selection) = self
            .shared
            .account
            .ready_selection_ref_for_session(self.session_id)
            .filter(|selection| selection.player_id == player_id)
        else {
            return enter_scene_error(enter_id, 409, "Town entry selection changed");
        };
        let expected = match solo {
            Some((party, state, original, snapshot)) if selection == original => {
                Some((party, state, snapshot))
            }
            Some(_) => return enter_scene_error(enter_id, 409, "Town entry selection changed"),
            None => None,
        };
        let Some(intent) = self
            .shared
            .domain
            .town
            .standing_map_spawn(self.session_id, map_id)
        else {
            return enter_scene_error(enter_id, 503, "concrete Town instance unavailable");
        };
        let confirmed = match self
            .shared
            .enter_standing_town(
                &self.identity,
                selection,
                NonZeroU64::new(enter_id).expect("Town enter ID already checked"),
                intent,
                expected,
            )
            .await
        {
            Ok(confirmed) => confirmed,
            Err(error) => {
                warn!(%error, session_id = self.session_id, "Town standing entry not confirmed");
                return enter_scene_error(enter_id, 409, "Town standing entry not confirmed");
            }
        };

        if self.account_id() != Some(player_id) || !self.live_on_this_session(player_id) {
            return enter_scene_error(enter_id, 401, "session is no longer active");
        }
        let ack = match self.shared.bind_standing_town_gateway(&confirmed).await {
            Ok(ack) => ack,
            Err(error) => {
                warn!(%error, session_id = self.session_id, "Town route not confirmed");
                return enter_scene_error(enter_id, 409, "Town route not confirmed");
            }
        };
        if self.account_id() != Some(player_id) || !self.live_on_this_session(player_id) {
            return enter_scene_error(enter_id, 401, "session is no longer active");
        }
        if let Some(entry) = self.shared.commit_standing_town_entry(confirmed, &ack) {
            return EnterSceneResp {
                enter_id,
                code: 0,
                message: String::new(),
                scene: entry.scene,
                players: entry.players,
            };
        }
        // A missing/mismatched ACK can leave a remote entry or route committed.
        // Report unconfirmed; neither normal entry nor a speculative leave is evidence.
        enter_scene_error(enter_id, 409, "Town route not confirmed")
    }
}

#[cfg(test)]
mod tests;
