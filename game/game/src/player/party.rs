use std::time::{Duration, Instant};

use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::game::*;
use protocol::message_map::MessageType;
use protocol::town_internal::{TownSameScenePlayersReq, TownSameScenePlayersResp};
use tracing::warn;

use crate::game_shared::{
    PARTY_MEMBER_LIMIT, PartyError, PartyMember, PartyPresence, PartySnapshot,
};
use crate::player::{AccountPermit, PlayerSessionDelegate};

const PARTY_MAX_PRESENCE_IDS: usize = PARTY_MEMBER_LIMIT - 1;

#[cfg(test)]
mod tests;

enum PartyDungeonLeaveKind {
    ExactRun,
    NoLiveOwnership,
    InconsistentOwnership,
}

impl PlayerSessionDelegate {
    pub(crate) async fn handle_party_create(&self, req: PartyCreateReq) -> PartyCreateResp {
        let Some(player_id) = self.account_id() else {
            return party_create_error(401, "please login first");
        };
        let Some(character) = self.selected_character() else {
            return party_create_error(402, "please select character first");
        };
        let name = req.name.trim().to_string();
        if crate::game_shared::validate_name(&name).is_err() {
            return party_create_error(400, "invalid party name");
        }
        let Some(_transition) = self.shared.try_begin_transition(&[self.session_id]) else {
            return party_create_error(409, "scene transition in progress");
        };
        let presence = match self.revalidate_same_town(&[]).await {
            Ok(presence) => presence,
            Err((code, message)) => return party_create_error(code, message),
        };
        let member = party_member(player_id, &character);
        let party = match self.shared.create_party(name, member, &presence) {
            Ok(party) => party,
            Err(error) => {
                return party_create_error(party_error_code(error), party_error_message(error));
            }
        };
        party_create_response(&party)
    }

    pub(crate) async fn handle_party_invite(&self, req: PartyInviteReq) -> PartyInviteResp {
        let Some(player_id) = self.account_id() else {
            return party_invite_error(401, "please login first");
        };
        if req.target_player_id <= 0 || req.target_player_id == player_id {
            return party_invite_error(403, "invalid party target");
        }
        let Some(character) = self.selected_character() else {
            return party_invite_error(402, "please select character first");
        };
        let Some(party) = self.shared.party_for_player(player_id) else {
            return party_invite_error(404, "player is not in a party");
        };
        if party.leader_player_id != player_id {
            return party_invite_error(403, "captain authorization required");
        }
        if party.members.len() >= PARTY_MEMBER_LIMIT {
            return party_invite_error(409, "party is full");
        }
        let target_ids: Vec<i64> = party
            .members
            .iter()
            .map(|member| member.player_id)
            .filter(|id| *id != player_id)
            .chain(std::iter::once(req.target_player_id))
            .collect();
        let sessions = match self.party_participants(&target_ids) {
            Ok(participants) => participants
                .into_iter()
                .map(|(_, session)| session)
                .collect::<Vec<_>>(),
            Err((code, message)) => return party_invite_error(code, message),
        };
        let Some(_transition) = self.shared.try_begin_transition(&sessions) else {
            return party_invite_error(409, "player is changing scene");
        };
        let presence = match self.revalidate_same_town(&target_ids).await {
            Ok(presence) => presence,
            Err((code, message)) => return party_invite_error(code, message),
        };
        if sessions.len() != presence.participants.len() {
            return party_invite_error(400, "invalid party participants");
        }
        let invitation = match self.shared.invite_to_party(
            party_member(player_id, &character),
            req.target_player_id,
            &party,
            &presence,
            Instant::now(),
        ) {
            Ok(invitation) => invitation,
            Err(error) => {
                return party_invite_error(party_error_code(error), party_error_message(error));
            }
        };
        PartyInviteResp {
            code: 0,
            message: String::new(),
            invitation_id: invitation.invitation_id,
            remaining_ms: invitation.remaining_ms(Instant::now()),
        }
    }

    pub(crate) async fn handle_party_respond(&self, req: PartyRespondReq) -> PartyRespondResp {
        if !matches!(req.accept, 0 | 1) || req.party_id == 0 || req.from_player_id <= 0 {
            return party_respond_error(400, "invalid party response");
        }
        let Some(target_player_id) = self.account_id() else {
            return party_respond_error(401, "please login first");
        };
        let Some(character) = self.selected_character() else {
            return party_respond_error(402, "please select character first");
        };
        let Some(invitation) =
            self.shared
                .party_invitation_for(target_player_id, req.from_player_id, Instant::now())
        else {
            return party_respond_error(404, "no pending party invite");
        };
        if invitation.party_id != req.party_id {
            return party_respond_error(409, "party changed while accepting invite");
        }
        if invitation.invitation_id != req.invitation_id {
            return party_respond_error(409, "party invitation changed");
        }
        let Some(party) = self.shared.party_for_player(req.from_player_id) else {
            return party_respond_error(404, "inviting player is no longer in a party");
        };
        if party.party_id != req.party_id {
            return party_respond_error(409, "party changed while accepting invite");
        }
        if req.accept == 1 && self.shared.party_for_player(target_player_id).is_some() {
            return party_respond_error(408, "player is already in a party");
        }
        if req.accept == 1 && party.members.len() >= PARTY_MEMBER_LIMIT {
            return party_respond_error(409, "party is full");
        }
        let target_ids: Vec<i64> = if req.accept == 1 {
            party
                .members
                .iter()
                .map(|member| member.player_id)
                .collect()
        } else {
            vec![]
        };
        let sessions = if req.accept == 1 {
            match self.party_participants(&target_ids) {
                Ok(participants) => participants
                    .into_iter()
                    .map(|(_, session)| session)
                    .collect::<Vec<_>>(),
                Err((code, message)) => return party_respond_error(code, message),
            }
        } else {
            vec![self.session_id]
        };
        let Some(_transition) = self.shared.try_begin_transition(&sessions) else {
            return party_respond_error(409, "player is changing scene");
        };
        if self.shared.session_for_player(target_player_id) != Some(self.session_id) {
            return party_respond_error(401, "session is no longer active");
        }
        let presence = if req.accept == 1 {
            match self.revalidate_same_town(&target_ids).await {
                Ok(presence) => Some(presence),
                Err((code, message)) => return party_respond_error(code, message),
            }
        } else {
            None
        };
        if presence
            .as_ref()
            .is_some_and(|presence| sessions.len() != presence.participants.len())
        {
            return party_respond_error(400, "invalid party participants");
        }
        let party = match self.shared.respond_party_invitation(
            self.session_id,
            invitation,
            req.invitation_id,
            req.accept == 1,
            party_member(target_player_id, &character),
            &party,
            presence.as_ref(),
            Instant::now(),
        ) {
            Ok(party) => party,
            Err(error) => {
                return party_respond_error(party_error_code(error), party_error_message(error));
            }
        };
        PartyRespondResp {
            code: 0,
            message: String::new(),
            party_id: party.as_ref().map_or(0, |party| party.party_id),
            leader_player_id: party.as_ref().map_or(0, |party| party.leader_player_id),
            members: party
                .as_ref()
                .map_or_else(Vec::new, |party| party.member_info()),
            name: party
                .as_ref()
                .map_or_else(String::new, |party| party.name.clone()),
            revision: party.as_ref().map_or(0, |party| party.revision),
            in_dungeon: party.as_ref().is_some_and(|party| party.in_dungeon),
        }
    }

    pub(crate) async fn handle_party_leave(
        &self,
        req: PartyLeaveReq,
        permit: &mut Option<AccountPermit>,
    ) -> PartyLeaveResp {
        self.handle_party_leave_with_timeout(req, Duration::from_secs(10), permit)
            .await
    }

    async fn handle_party_leave_with_timeout(
        &self,
        _req: PartyLeaveReq,
        rpc_timeout: Duration,
        permit: &mut Option<AccountPermit>,
    ) -> PartyLeaveResp {
        let Some(player_id) = self.account_id() else {
            return party_leave_error(401, "please login first");
        };
        let Some(_transition) = self.shared.try_begin_transition(&[self.session_id]) else {
            return party_leave_error(409, "scene transition in progress");
        };
        if self.shared.session_for_player(player_id) != Some(self.session_id) {
            return party_leave_error(401, "session is no longer active");
        }
        let Some(party) = self.shared.party_for_player(player_id) else {
            return party_leave_error(404, "player is not in a party");
        };
        if party.in_dungeon {
            match self.party_dungeon_leave_kind(player_id, &party) {
                PartyDungeonLeaveKind::ExactRun => {
                    return self
                        .handle_party_dungeon_leave(player_id, rpc_timeout, permit)
                        .await;
                }
                PartyDungeonLeaveKind::NoLiveOwnership => {}
                PartyDungeonLeaveKind::InconsistentOwnership => {
                    return party_leave_error(409, "party dungeon changed during leave");
                }
            }
        }
        self.shared
            .remove_party_member_explicit_for_session(self.session_id);
        PartyLeaveResp {
            code: 0,
            message: String::new(),
        }
    }

    /// Personal 60007 requires this live session's exact run ownership.
    /// Abnormal PvE disconnect drops the old active index, so a returning
    /// session leaves the party without 60007/unbind/return for that run.
    /// ExactRun also requires active instance, frozen record instance, and
    /// this session's battle route to name that same run. Any other live
    /// battle index is inconsistent ownership, not a fallback.
    fn party_dungeon_leave_kind(
        &self,
        player_id: i64,
        party: &PartySnapshot,
    ) -> PartyDungeonLeaveKind {
        let active = self.shared.active_battle_for_player(player_id);
        let in_battle = self.shared.session_in_battle(self.session_id);
        match (active, in_battle) {
            (None, false) => PartyDungeonLeaveKind::NoLiveOwnership,
            (Some(active), true) => {
                let owns = self
                    .shared
                    .party_dungeon(active.battle_id)
                    .is_some_and(|record| {
                        record.party_id == party.party_id
                            && record.battle_instance_id == active.battle_instance_id
                            && self.shared.session_battle_matches(
                                self.session_id,
                                record.battle_id,
                                record.battle_instance_id,
                            )
                            && record.members.iter().any(|member| {
                                member.player_id == player_id
                                    && member.session_id == self.session_id
                            })
                    });
                if owns {
                    PartyDungeonLeaveKind::ExactRun
                } else {
                    PartyDungeonLeaveKind::InconsistentOwnership
                }
            }
            _ => PartyDungeonLeaveKind::InconsistentOwnership,
        }
    }

    async fn handle_party_dungeon_leave(
        &self,
        player_id: i64,
        rpc_timeout: Duration,
        permit: &mut Option<AccountPermit>,
    ) -> PartyLeaveResp {
        let (record, member) = match self
            .shared
            .begin_party_dungeon_member_leave(player_id, self.session_id)
        {
            Ok(value) => value,
            Err(error) => return party_dungeon_leave_error(error),
        };
        // Removing and the caller's transition guard own this run through all retries.
        drop(permit.take());
        let internal_request = || {
            MessageType::BattleInternalBattleRemovePartyMemberReq(
                protocol::battle_internal::BattleRemovePartyMemberReq {
                    battle_id: record.battle_id,
                    party_dungeon_id: record.party_dungeon_id,
                    player_id,
                    session_id: self.session_id,
                },
            )
        };
        loop {
            if self.shared.session_for_player(player_id) != Some(self.session_id) {
                self.shared.finish_party_dungeon_member_removal(
                    record.battle_id,
                    record.party_dungeon_id,
                    player_id,
                    self.session_id,
                    false,
                );
                return party_leave_error(401, "session is no longer active");
            }
            // A claimed result or offline recovery already ends Battle participation.
            // This member's guard still owns its personal return; group recovery waits.
            if self.shared.party_recovery_pending(record.battle_id) {
                break;
            }
            let response = self
                .shared
                .request_party_battle_timeout(&record, internal_request(), rpc_timeout)
                .await;
            match response {
                Ok(MessageType::BattleInternalBattleRemovePartyMemberResp(resp))
                    if resp.battle_id == record.battle_id
                        && resp.party_dungeon_id == record.party_dungeon_id
                        && resp.player_id == player_id
                        && resp.session_id == self.session_id
                        && resp.code == 0 =>
                {
                    break;
                }
                _ if self.shared.session_for_player(player_id) != Some(self.session_id)
                    || self.shared.party_recovery_pending(record.battle_id) =>
                {
                    continue;
                }
                Ok(MessageType::BattleInternalBattleRemovePartyMemberResp(resp))
                    if resp.battle_id == record.battle_id
                        && resp.party_dungeon_id == record.party_dungeon_id
                        && resp.player_id == player_id
                        && resp.session_id == self.session_id
                        && resp.code != 0 =>
                {
                    self.shared.finish_party_dungeon_member_removal(
                        record.battle_id,
                        record.party_dungeon_id,
                        player_id,
                        self.session_id,
                        false,
                    );
                    return party_leave_error(503, "battle member removal was rejected");
                }
                _ => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        if let Err(error) = self.shared.commit_party_member_departure(
            record.battle_id,
            record.party_dungeon_id,
            player_id,
            self.session_id,
        ) {
            return party_dungeon_leave_error(error);
        }
        self.shared
            .return_party_dungeon_member(record, member.player_id, member.session_id)
            .await;
        PartyLeaveResp {
            code: 0,
            message: String::new(),
        }
    }

    pub(crate) async fn handle_party_kick(&self, req: PartyKickReq) -> PartyKickResp {
        let Some(captain_id) = self.account_id() else {
            return party_kick_error(401, "please login first");
        };
        if self.shared.session_for_player(captain_id) != Some(self.session_id) {
            return party_kick_error(401, "session is no longer active");
        }
        let Some(party) = self.shared.party_for_player(captain_id) else {
            return party_kick_error(404, "party not found");
        };
        if party.leader_player_id != captain_id {
            return party_kick_error(403, "captain authorization required");
        }
        if req.target_player_id == captain_id {
            return party_kick_error(403, "captain cannot kick themself");
        }
        match self.shared.kick_offline_party_member(
            self.session_id,
            &party,
            captain_id,
            req.target_player_id,
        ) {
            Ok(party) => PartyKickResp {
                code: 0,
                message: String::new(),
                party: party.map(|party| party.to_info()),
            },
            Err(error) => PartyKickResp {
                code: party_error_code(error),
                message: party_error_message(error).into(),
                party: None,
            },
        }
    }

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
            let Some(town_instance_id) = self.shared.town_instance_for_session(*session_id) else {
                return Err((406, "player must be in town"));
            };
            if expected_town.is_some_and(|expected| expected != town_instance_id) {
                return Err((406, "players must be in the same town"));
            }
            expected_town = Some(town_instance_id);
        }
        let Some(town_instance_id) = self.shared.town_instance_for_session(self.session_id) else {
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
                self.shared.town_instance_for_session(*sid) != Some(town_instance_id)
            })
        {
            return Err((401, "player session changed during presence query"));
        }
        if self.shared.town_instance_for_session(self.session_id) != Some(town_instance_id) {
            return Err((406, "town presence changed during query"));
        }
        Ok(PartyPresence {
            participants,
            town_instance_id,
        })
    }

    pub(crate) async fn handle_party_browse(&self, _req: PartyBrowseReq) -> PartyBrowseResp {
        PartyBrowseResp {
            code: 0,
            message: String::new(),
            parties: self
                .shared
                .browse_parties()
                .iter()
                .map(|party| party.summary())
                .collect(),
        }
    }

    pub(crate) async fn handle_party_inspect(&self, req: PartyInspectReq) -> PartyInspectResp {
        match self.shared.inspect_party(req.party_id) {
            Some(party) => PartyInspectResp {
                code: 0,
                message: String::new(),
                party: Some(party.to_info()),
            },
            None => PartyInspectResp {
                code: 404,
                message: "party not found".into(),
                party: None,
            },
        }
    }

    pub(crate) async fn handle_party_nearby(&self, _req: PartyNearbyReq) -> PartyNearbyResp {
        let Some(player_id) = self.account_id() else {
            return PartyNearbyResp {
                code: 401,
                message: "please login first".into(),
                players: vec![],
            };
        };
        if let Err((code, message)) = self.revalidate_same_town(&[]).await {
            return PartyNearbyResp {
                code,
                message: message.into(),
                players: vec![],
            };
        }
        let ids = match self
            .shared
            .town_scene_players(self.session_id, player_id)
            .await
        {
            Ok(snapshot) => snapshot.player_ids,
            Err(_) => {
                return PartyNearbyResp {
                    code: 409,
                    message: "town presence unavailable".into(),
                    players: vec![],
                };
            }
        };
        let players = ids
            .into_iter()
            .filter(|id| *id != player_id)
            .filter(|id| self.shared.party_for_member(*id).is_none())
            .filter_map(|id| {
                let session = self.shared.session_for_player(id)?;
                if self.shared.session_in_battle(session)
                    || self.shared.active_battle_for_player(id).is_some()
                {
                    return None;
                }
                let character = self.shared.character_for_session(session)?;
                Some(PartyMemberInfo {
                    player_id: id,
                    name: character.name,
                    class_id: character.class_id,
                    profession_id: character.profession_id,
                    level: character.level,
                    slot: -1,
                    captain: false,
                    online: true,
                })
            })
            .collect();
        PartyNearbyResp {
            code: 0,
            message: String::new(),
            players,
        }
    }

    pub(crate) async fn handle_party_join(&self, req: PartyJoinReq) -> PartyJoinResp {
        let Some(player_id) = self.account_id() else {
            return PartyJoinResp {
                code: 401,
                message: "please login first".into(),
                request_id: 0,
                remaining_ms: 0,
            };
        };
        let Some(character) = self.selected_character() else {
            return PartyJoinResp {
                code: 402,
                message: "please select character first".into(),
                request_id: 0,
                remaining_ms: 0,
            };
        };
        let Some(party) = self.shared.inspect_party(req.party_id) else {
            return PartyJoinResp {
                code: 404,
                message: "party not found".into(),
                request_id: 0,
                remaining_ms: 0,
            };
        };
        if party.in_dungeon || party.members.len() >= PARTY_MEMBER_LIMIT {
            return PartyJoinResp {
                code: 409,
                message: "party is unavailable".into(),
                request_id: 0,
                remaining_ms: 0,
            };
        }
        if self.shared.party_for_member(player_id).is_some() {
            return PartyJoinResp {
                code: 407,
                message: "player is already in a party".into(),
                request_id: 0,
                remaining_ms: 0,
            };
        }
        let targets = [party.leader_player_id];
        let presence = match self.revalidate_same_town(&targets).await {
            Ok(presence) => presence,
            Err((code, message)) => {
                return PartyJoinResp {
                    code,
                    message: message.into(),
                    request_id: 0,
                    remaining_ms: 0,
                };
            }
        };
        let Some(captain_session) = self.shared.session_for_player(party.leader_player_id) else {
            return PartyJoinResp {
                code: 404,
                message: "captain is offline".into(),
                request_id: 0,
                remaining_ms: 0,
            };
        };
        let Some(_guard) = self
            .shared
            .try_begin_transition(&[self.session_id, captain_session])
        else {
            return PartyJoinResp {
                code: 409,
                message: "player is changing scene".into(),
                request_id: 0,
                remaining_ms: 0,
            };
        };
        let presence = match self.revalidate_same_town(&targets).await {
            Ok(current)
                if current.participants == presence.participants
                    && current.town_instance_id == presence.town_instance_id =>
            {
                current
            }
            _ => {
                return PartyJoinResp {
                    code: 409,
                    message: "town presence changed".into(),
                    request_id: 0,
                    remaining_ms: 0,
                };
            }
        };
        let request = match self.shared.request_party_join(
            &party,
            party_member(player_id, &character),
            &presence,
            Instant::now(),
        ) {
            Ok(request) => request,
            Err(error) => {
                return PartyJoinResp {
                    code: party_error_code(error),
                    message: party_error_message(error).into(),
                    request_id: 0,
                    remaining_ms: 0,
                };
            }
        };
        PartyJoinResp {
            code: 0,
            message: String::new(),
            request_id: request.request_id,
            remaining_ms: request.remaining_ms(Instant::now()),
        }
    }

    pub(crate) async fn handle_party_join_respond(
        &self,
        req: PartyJoinRespondReq,
    ) -> PartyJoinRespondResp {
        if !matches!(req.accept, 0 | 1) || req.request_id == 0 {
            return PartyJoinRespondResp {
                code: 400,
                message: "invalid join response".into(),
                party: None,
                request_id: req.request_id,
            };
        }
        let Some(captain_id) = self.account_id() else {
            return PartyJoinRespondResp {
                code: 401,
                message: "please login first".into(),
                party: None,
                request_id: req.request_id,
            };
        };
        if self.shared.session_for_player(captain_id) != Some(self.session_id) {
            return PartyJoinRespondResp {
                code: 401,
                message: "session is no longer active".into(),
                party: None,
                request_id: req.request_id,
            };
        }
        let Some(captain) = self.shared.party_for_member(captain_id) else {
            return PartyJoinRespondResp {
                code: 404,
                message: "captain has no party".into(),
                party: None,
                request_id: req.request_id,
            };
        };
        if captain.party_id != req.party_id || captain.leader_player_id != captain_id {
            return PartyJoinRespondResp {
                code: 403,
                message: "captain authorization required".into(),
                party: None,
                request_id: req.request_id,
            };
        }
        let Some(request) = self.shared.party_join_request_for(
            req.party_id,
            req.requester_player_id,
            Instant::now(),
        ) else {
            return PartyJoinRespondResp {
                code: 404,
                message: "join request not found".into(),
                party: None,
                request_id: req.request_id,
            };
        };
        if request.request_id != req.request_id {
            return PartyJoinRespondResp {
                code: 409,
                message: "join request changed".into(),
                party: None,
                request_id: req.request_id,
            };
        }
        let mut presence = None;
        let mut transition_sessions = vec![self.session_id];
        if req.accept == 1 {
            let targets: Vec<_> = captain
                .members
                .iter()
                .filter(|member| member.player_id != captain_id)
                .map(|member| member.player_id)
                .chain([req.requester_player_id])
                .collect();
            match self.revalidate_same_town(&targets).await {
                Ok(current) => {
                    transition_sessions =
                        current.participants.iter().map(|(_, sid)| *sid).collect();
                    presence = Some(current);
                }
                Err((code, message)) => {
                    return PartyJoinRespondResp {
                        code,
                        message: message.into(),
                        party: None,
                        request_id: req.request_id,
                    };
                }
            }
        }
        let Some(_guard) = self.shared.try_begin_transition(&transition_sessions) else {
            return PartyJoinRespondResp {
                code: 409,
                message: "party member is transitioning".into(),
                party: None,
                request_id: req.request_id,
            };
        };
        if let Some(previous) = &presence {
            let targets: Vec<_> = previous
                .participants
                .iter()
                .filter_map(|(id, _)| (*id != captain_id).then_some(*id))
                .collect();
            match self.revalidate_same_town(&targets).await {
                Ok(current)
                    if current.participants == previous.participants
                        && current.town_instance_id == previous.town_instance_id =>
                {
                    presence = Some(current)
                }
                _ => {
                    return PartyJoinRespondResp {
                        code: 409,
                        message: "town presence changed".into(),
                        party: None,
                        request_id: req.request_id,
                    };
                }
            }
        }
        let member = if req.accept == 1 {
            let Some(session_id) = self.shared.session_for_player(req.requester_player_id) else {
                return PartyJoinRespondResp {
                    code: 404,
                    message: "requester is offline".into(),
                    party: None,
                    request_id: req.request_id,
                };
            };
            let Some(character) = self.shared.character_for_session(session_id) else {
                return PartyJoinRespondResp {
                    code: 402,
                    message: "requester has no selected character".into(),
                    party: None,
                    request_id: req.request_id,
                };
            };
            party_member(req.requester_player_id, &character)
        } else {
            PartyMember {
                player_id: req.requester_player_id,
                character_id: 0,
                name: String::new(),
                class_id: 0,
                profession_id: 0,
                level: 0,
                online: true,
            }
        };
        let result = self.shared.respond_party_join(
            self.session_id,
            request,
            captain_id,
            req.accept == 1,
            member,
            presence.as_ref(),
            Instant::now(),
        );
        match result {
            Ok(party) => PartyJoinRespondResp {
                code: 0,
                message: String::new(),
                party: party.map(|party| party.to_info()),
                request_id: req.request_id,
            },
            Err(error) => PartyJoinRespondResp {
                code: party_error_code(error),
                message: party_error_message(error).into(),
                party: None,
                request_id: req.request_id,
            },
        }
    }

    pub(crate) async fn handle_party_transfer(
        &self,
        req: PartyTransferCaptainReq,
    ) -> PartyTransferCaptainResp {
        let Some(captain_id) = self.account_id() else {
            return PartyTransferCaptainResp {
                code: 401,
                message: "please login first".into(),
                party: None,
            };
        };
        let Some(party) = self.shared.party_for_member(captain_id) else {
            return PartyTransferCaptainResp {
                code: 404,
                message: "party not found".into(),
                party: None,
            };
        };
        if party.leader_player_id != captain_id || party.in_dungeon {
            return PartyTransferCaptainResp {
                code: 403,
                message: "captain authorization required".into(),
                party: None,
            };
        }
        let targets: Vec<_> = party
            .members
            .iter()
            .filter(|member| member.player_id != captain_id)
            .map(|member| member.player_id)
            .collect();
        let presence = match self.revalidate_same_town(&targets).await {
            Ok(presence) => presence,
            Err((code, message)) => {
                return PartyTransferCaptainResp {
                    code,
                    message: message.into(),
                    party: None,
                };
            }
        };
        let sessions: Vec<_> = presence
            .participants
            .iter()
            .map(|(_, session)| *session)
            .collect();
        let Some(_guard) = self.shared.try_begin_transition(&sessions) else {
            return PartyTransferCaptainResp {
                code: 409,
                message: "party member is transitioning".into(),
                party: None,
            };
        };
        let presence = match self.revalidate_same_town(&targets).await {
            Ok(current)
                if current.participants == presence.participants
                    && current.town_instance_id == presence.town_instance_id =>
            {
                current
            }
            _ => {
                return PartyTransferCaptainResp {
                    code: 409,
                    message: "town presence changed".into(),
                    party: None,
                };
            }
        };
        match self.shared.transfer_party_captain(
            self.session_id,
            &party,
            captain_id,
            req.target_player_id,
            &presence,
        ) {
            Ok(party) => PartyTransferCaptainResp {
                code: 0,
                message: String::new(),
                party: Some(party.to_info()),
            },
            Err(error) => PartyTransferCaptainResp {
                code: party_error_code(error),
                message: party_error_message(error).into(),
                party: None,
            },
        }
    }

    pub(crate) async fn handle_party_enter_dungeon(
        &self,
        req: PartyEnterDungeonReq,
        permit: &mut Option<AccountPermit>,
    ) -> PartyEnterDungeonResp {
        let error = |code, message: &str| PartyEnterDungeonResp {
            code,
            message: message.into(),
            copy_id: req.copy_id,
            battle_id: 0,
            room_id: req.room_id,
            party_dungeon_id: 0,
            roster: vec![],
        };
        let Some(captain_id) = self.account_id() else {
            return error(401, "please login first");
        };
        let Some(party) = self.shared.party_for_member(captain_id) else {
            return error(404, "party not found");
        };
        if party.leader_player_id != captain_id {
            return error(403, "captain authorization required");
        }
        if party.in_dungeon {
            return error(409, "party is already in a dungeon");
        }
        if req.copy_id <= 0 || req.room_id <= 0 {
            return error(400, "invalid dungeon selection");
        }
        if party.members.is_empty() || party.members.len() > PARTY_MEMBER_LIMIT {
            return error(409, "party size is not valid for dungeon entry");
        }
        if self.shared.party_has_offline_member(party.party_id) {
            return error(409, "party has an offline member");
        }
        let other_ids: Vec<_> = party
            .members
            .iter()
            .filter(|member| member.player_id != captain_id)
            .map(|member| member.player_id)
            .collect();
        let presence = match self.revalidate_same_town(&other_ids).await {
            Ok(presence) => presence,
            Err((code, message)) => return error(code, message),
        };
        let sessions: Vec<_> = presence.participants.iter().map(|(_, sid)| *sid).collect();
        let Some(_guard) = self.shared.try_begin_transition(&sessions) else {
            return error(409, "party member is changing scene");
        };
        let refreshed = match self.revalidate_same_town(&other_ids).await {
            Ok(presence) => presence,
            Err((code, message)) => return error(code, message),
        };
        if refreshed.participants != presence.participants
            || refreshed.town_instance_id != presence.town_instance_id
        {
            return error(409, "party presence changed");
        }
        let town_snapshot = match self
            .shared
            .town_scene_players(self.session_id, captain_id)
            .await
        {
            Ok(snapshot) if snapshot.code == 0 => snapshot,
            _ => return error(409, "town presence unavailable"),
        };
        if town_snapshot.scene.is_none()
            || town_snapshot.player_ids.len() != town_snapshot.enter_ids.len()
            || town_snapshot.player_ids.len() != town_snapshot.accepted_enter_ids.len()
            || town_snapshot.enter_ids.iter().any(|id| *id == 0)
            || town_snapshot
                .enter_ids
                .iter()
                .zip(&town_snapshot.accepted_enter_ids)
                .any(|(attempt, accepted)| *accepted == 0 || accepted > attempt)
            || party.members.iter().any(|member| {
                !town_snapshot
                    .players
                    .iter()
                    .any(|player| player.player_id == member.player_id && player.movement.is_some())
            })
        {
            return error(409, "incomplete town return state");
        }
        let party_dungeon_id = self.shared.next_party_dungeon_id();
        let reservation = match self.shared.reserve_party_dungeon(&party, &presence) {
            Ok(party) => party,
            Err(error) => {
                return PartyEnterDungeonResp {
                    code: party_error_code(error),
                    message: party_error_message(error).into(),
                    copy_id: req.copy_id,
                    battle_id: 0,
                    room_id: req.room_id,
                    party_dungeon_id: 0,
                    roster: vec![],
                };
            }
        };
        let mut players = Vec::with_capacity(party.members.len());
        let mut return_members = Vec::with_capacity(party.members.len());
        for (slot, member) in party.members.iter().enumerate() {
            let Some(session_id) = self
                .shared
                .session_for_player(member.player_id)
                .filter(|sid| presence.participants.contains(&(member.player_id, *sid)))
            else {
                self.finish_party_dungeon_reservation(party.party_id);
                return error(409, "party member session changed");
            };
            let Some(character) = (if session_id == self.session_id {
                self.selected_character()
            } else {
                self.shared.character_for_session(session_id)
            }) else {
                self.finish_party_dungeon_reservation(party.party_id);
                return error(402, "party member has no selected character");
            };
            let Some(player_info) = town_snapshot
                .players
                .iter()
                .find(|player| player.player_id == member.player_id)
            else {
                self.finish_party_dungeon_reservation(party.party_id);
                return error(406, "party member is no longer in the same town scene");
            };
            let mut spec = match super::battle::battle_player_spec(
                &self.shared.tables,
                session_id,
                member.player_id,
                &character,
                slot as i32,
                2,
            ) {
                Ok(spec) => spec,
                Err(message) => {
                    self.finish_party_dungeon_reservation(party.party_id);
                    return error(400, &message);
                }
            };
            spec.appearance = player_info.appearance.clone();
            players.push(spec);
            let Some(index) = town_snapshot
                .player_ids
                .iter()
                .position(|id| *id == member.player_id)
            else {
                self.finish_party_dungeon_reservation(party.party_id);
                return error(406, "party member scene state is missing");
            };
            return_members.push(crate::game_shared::PartyDungeonMemberReturn {
                player_id: member.player_id,
                session_id,
                town_instance_id: presence.town_instance_id,
                enter_id: town_snapshot.enter_ids[index],
                return_enter_id: 0,
                scene: town_snapshot.scene.clone().unwrap(),
                movement: player_info.movement.clone().unwrap_or_default(),
            });
        }
        let battle_id = match self.shared.next_battle_id().await {
            Ok(id) => id,
            Err(err) => {
                self.finish_party_dungeon_reservation(party.party_id);
                return error(-1, &format!("allocate battle id failed: {err}"));
            }
        };
        self.start_party_dungeon(
            req,
            reservation,
            return_members,
            players,
            battle_id,
            party_dungeon_id,
            Duration::from_secs(10),
            permit,
        )
        .await
    }

    // The caller holds every member's transition guard across this entire operation.
    async fn start_party_dungeon(
        &self,
        req: PartyEnterDungeonReq,
        reservation: PartySnapshot,
        mut return_members: Vec<crate::game_shared::PartyDungeonMemberReturn>,
        players: Vec<protocol::types::BattlePlayerSpec>,
        battle_id: u32,
        party_dungeon_id: u64,
        rpc_timeout: Duration,
        permit: &mut Option<AccountPermit>,
    ) -> PartyEnterDungeonResp {
        let party = &reservation;
        let error = |code, message: &str| PartyEnterDungeonResp {
            code,
            message: message.into(),
            copy_id: req.copy_id,
            room_id: req.room_id,
            battle_id: 0,
            party_dungeon_id: 0,
            roster: vec![],
        };
        for member in &mut return_members {
            if member.enter_id == 0 {
                self.finish_party_dungeon_reservation(party.party_id);
                return error(400, "invalid town entry id");
            }
            let Some(attempt) = member.enter_id.checked_add(1) else {
                self.finish_party_dungeon_reservation(party.party_id);
                return error(409, "town entry id exhausted");
            };
            member.return_enter_id = attempt;
        }
        let captain = return_members
            .iter()
            .find(|member| member.player_id == party.leader_player_id)
            .expect("reserved party contains captain");
        // Preselection is a real bind, including when its reply is lost. No create is
        // sent until the gateway has supplied one validated concrete destination.
        let mut attempted = vec![captain.clone()];
        let enrollment_epoch = self.shared.battle_enrollment_epoch();
        let destination = match self
            .bind_party_battle(captain.session_id, -1, rpc_timeout)
            .await
        {
            Ok(instance) => instance,
            Err(()) => {
                drop(permit.take());
                self.shared.unbind_party_battle(captain, rpc_timeout).await;
                self.finish_party_dungeon_reservation(party.party_id);
                return error(503, "battle destination selection failed");
            }
        };
        let record = crate::game_shared::PartyDungeonRecord {
            party_id: party.party_id,
            battle_id,
            battle_instance_id: destination,
            copy_id: req.copy_id,
            room_id: req.room_id,
            party_dungeon_id,
            members: return_members.clone(),
        };
        if !self.shared.enroll_party_dungeon_with_route_attempts(
            enrollment_epoch,
            record.clone(),
            &[captain.session_id],
        ) {
            drop(permit.take());
            self.shared.unbind_party_battle(captain, rpc_timeout).await;
            self.finish_party_dungeon_reservation(party.party_id);
            return error(503, "battle destination changed during selection");
        }
        if !self.shared.party_entry_active(&record) {
            return error(503, "battle destination went offline");
        }
        let create = MessageType::BattleInternalBattleCreateReq(
            protocol::battle_internal::BattleCreateReq {
                battle_id,
                room_id: req.room_id,
                random_seed: self.shared.next_random_seed(),
                pvp: false,
                players,
                mode: protocol::battle_internal::BattleMode::PartyDungeon as i32,
                copy_id: req.copy_id,
                party_dungeon_id,
            },
        );
        let created = self
            .shared
            .request_party_battle_timeout(&record, create, rpc_timeout)
            .await;
        if !matches!(created, Ok(MessageType::BattleInternalBattleCreateResp(ref resp))
            if resp.code == 0 && resp.battle_id == battle_id && resp.battle_instance_id == destination)
        {
            self.rollback_party_dungeon(&record, &attempted, false, rpc_timeout, permit)
                .await;
            return error(503, "battle creation was not confirmed");
        }
        if !self.shared.commit_party_entry_players(&reservation, &record) {
            self.rollback_party_dungeon(&record, &attempted, false, rpc_timeout, permit)
                .await;
            return error(409, "party changed during dungeon entry");
        }
        for (slot, member) in return_members.iter().enumerate() {
            if self.shared.session_for_player(member.player_id) != Some(member.session_id)
                || !self.shared.party_entry_active(&record)
                || self.shared.inspect_party(party.party_id).as_ref() != Some(&reservation)
            {
                self.rollback_party_dungeon(&record, &attempted, false, rpc_timeout, permit)
                    .await;
                return error(409, "party changed during dungeon entry");
            }
            if member.session_id != captain.session_id {
                attempted.push(member.clone());
                if !self.shared.mark_party_battle_route_attempt(
                    record.battle_id,
                    member.session_id,
                    destination,
                ) {
                    self.rollback_party_dungeon(&record, &attempted, false, rpc_timeout, permit)
                        .await;
                    return error(409, "party battle bind ownership changed");
                }
                if self
                    .bind_party_battle(member.session_id, destination as i32, rpc_timeout)
                    .await
                    .is_err()
                {
                    self.rollback_party_dungeon(&record, &attempted, false, rpc_timeout, permit)
                        .await;
                    return error(-1, "party battle bind failed");
                }
            }
            if !self.shared.commit_party_entry_route(&reservation, &record, slot) {
                self.rollback_party_dungeon(&record, &attempted, false, rpc_timeout, permit)
                    .await;
                return error(409, "party battle bind ownership changed");
            }
        }
        for member in &return_members {
            if self.shared.session_for_player(member.player_id) != Some(member.session_id)
                || !self.shared.party_entry_active(&record)
                || self.shared.inspect_party(party.party_id).as_ref() != Some(&reservation)
                || !self
                    .shared
                    .leave_town_for_party_dungeon(member.session_id)
                    .await
            {
                self.rollback_party_dungeon(&record, &attempted, true, rpc_timeout, permit)
                    .await;
                return error(-1, "failed to move party into battle");
            }
            self.shared.clear_town_session(member.session_id);
        }
        if !self
            .shared
            .publish_party_dungeon_start(&reservation, &record)
        {
            self.rollback_party_dungeon(&record, &attempted, true, rpc_timeout, permit)
                .await;
            return error(409, "party changed during dungeon entry");
        }
        let roster = reservation.member_info();
        PartyEnterDungeonResp {
            code: 0,
            message: String::new(),
            copy_id: req.copy_id,
            battle_id,
            room_id: req.room_id,
            party_dungeon_id,
            roster,
        }
    }

    async fn rollback_party_dungeon(
        &self,
        record: &crate::game_shared::PartyDungeonRecord,
        attempted: &[crate::game_shared::PartyDungeonMemberReturn],
        restore_town: bool,
        rpc_timeout: Duration,
        permit: &mut Option<AccountPermit>,
    ) {
        // Entry can no longer publish. Keep the reservation and all transition guards
        // through cancellation and restoration without blocking a replacement login.
        drop(permit.take());
        loop {
            // Result or offline recovery may already have finished during an RPC.
            if !self.shared.party_entry_active(record) {
                return;
            }
            let result = self
                .shared
                .request_party_battle_timeout(
                    record,
                    MessageType::BattleInternalBattleCancelReq(
                        protocol::battle_internal::BattleCancelReq {
                            battle_id: record.battle_id,
                        },
                    ),
                    rpc_timeout,
                )
                .await;
            if !self.shared.party_entry_active(record) {
                return;
            }
            if matches!(result, Ok(MessageType::BattleInternalBattleCancelResp(resp)) if matches!(resp.code, 0 | 1))
            {
                break;
            }
            warn!(
                "party battle cancellation unconfirmed battle={} instance={}",
                record.battle_id, record.battle_instance_id
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.shared
            .rollback_cancelled_party_entry(record, attempted, restore_town, rpc_timeout)
            .await;
    }

    fn finish_party_dungeon_reservation(&self, party_id: u64) {
        if let Some(party) = self.shared.inspect_party(party_id) {
            self.shared
                .set_party_dungeon(party_id, party.leader_player_id, false)
                .ok();
        }
    }

    async fn bind_party_battle(
        &self,
        session_id: u32,
        target: i32,
        timeout: Duration,
    ) -> Result<u32, ()> {
        let result = self
            .shared
            .request_gateway_timeout(
                MessageType::GatewayInternalBindServiceReq(
                    protocol::gateway_internal::BindServiceReq {
                        session_id,
                        service_id: backend_framework::service_id::SERVICE_ID_BATTLE,
                        target_instance_id: target,
                    },
                ),
                timeout,
            )
            .await;
        match result {
            Ok(MessageType::GatewayInternalBindServiceResp(resp))
                if resp.code == 0
                    && resp.session_id == session_id
                    && resp.service_id == backend_framework::service_id::SERVICE_ID_BATTLE
                    && resp.instance_id <= i32::MAX as u32
                    && (target == -1 || resp.instance_id == target as u32) =>
            {
                Ok(resp.instance_id)
            }
            _ => Err(()),
        }
    }

    fn party_participants(
        &self,
        target_ids: &[i64],
    ) -> Result<Vec<(i64, u32)>, (i32, &'static str)> {
        let player_id = self.account_id().ok_or((401, "please login first"))?;
        if self.shared.session_for_player(player_id) != Some(self.session_id) {
            return Err((401, "session is no longer active"));
        }
        let town = self
            .shared
            .town_instance_for_session(self.session_id)
            .ok_or((406, "player must be in town"))?;
        let mut participants = vec![];
        for id in std::iter::once(player_id).chain(target_ids.iter().copied()) {
            if id <= 0 || participants.iter().any(|(current, _)| *current == id) {
                return Err((400, "invalid presence query"));
            }
            let session_id = self
                .shared
                .session_for_player(id)
                .ok_or((404, "party player is no longer online"))?;
            if self.shared.session_in_battle(session_id)
                || self.shared.active_battle_for_player(id).is_some()
            {
                return Err((405, "player is in battle"));
            }
            if self.shared.town_instance_for_session(session_id) != Some(town) {
                return Err((406, "players must be in the same town"));
            }
            let character = if session_id == self.session_id {
                self.selected_character()
            } else {
                self.shared.character_for_session(session_id)
            };
            if character.is_none() {
                return Err((402, "please select character first"));
            }
            participants.push((id, session_id));
        }
        Ok(participants)
    }
}

fn party_member(player_id: i64, character: &protocol::types::CharacterInfo) -> PartyMember {
    PartyMember {
        player_id,
        character_id: character.character_id,
        name: character.name.clone(),
        class_id: character.class_id,
        profession_id: character.profession_id,
        level: character.level,
        online: true,
    }
}

fn party_create_response(party: &PartySnapshot) -> PartyCreateResp {
    PartyCreateResp {
        code: 0,
        message: String::new(),
        party_id: party.party_id,
        members: party.member_info(),
        leader_player_id: party.leader_player_id,
        name: party.name.clone(),
        revision: party.revision,
        in_dungeon: party.in_dungeon,
    }
}

fn party_create_error(code: i32, message: &str) -> PartyCreateResp {
    PartyCreateResp {
        code,
        message: message.to_string(),
        party_id: 0,
        members: vec![],
        leader_player_id: 0,
        name: String::new(),
        revision: 0,
        in_dungeon: false,
    }
}

fn party_invite_error(code: i32, message: &str) -> PartyInviteResp {
    PartyInviteResp {
        code,
        message: message.to_string(),
        invitation_id: 0,
        remaining_ms: 0,
    }
}

fn party_kick_error(code: i32, message: &str) -> PartyKickResp {
    PartyKickResp {
        code,
        message: message.into(),
        party: None,
    }
}

fn party_respond_error(code: i32, message: &str) -> PartyRespondResp {
    PartyRespondResp {
        code,
        message: message.to_string(),
        party_id: 0,
        members: vec![],
        leader_player_id: 0,
        name: String::new(),
        revision: 0,
        in_dungeon: false,
    }
}

fn party_leave_error(code: i32, message: &str) -> PartyLeaveResp {
    PartyLeaveResp {
        code,
        message: message.to_string(),
    }
}

fn party_dungeon_leave_error(error: PartyError) -> PartyLeaveResp {
    match error {
        PartyError::InactiveSession => party_leave_error(401, "session is no longer active"),
        _ => party_leave_error(409, "party dungeon changed during leave"),
    }
}

fn party_error_code(error: PartyError) -> i32 {
    match error {
        PartyError::AlreadyInParty => 407,
        PartyError::NotInParty => 404,
        PartyError::PartyFull => 409,
        PartyError::TargetAlreadyInParty => 408,
        PartyError::InviteAlreadyPending => 410,
        PartyError::NoInvite => 404,
        PartyError::PartyChanged => 409,
        PartyError::InvalidTarget => 403,
        PartyError::InvalidMember => 400,
        PartyError::InactiveSession => 401,
        PartyError::NotInTown => 406,
        PartyError::NotCaptain => 403,
        PartyError::NoJoinRequest => 404,
        PartyError::DuplicateJoinRequest => 409,
        PartyError::UnknownParty => 404,
        PartyError::InvalidName => 400,
        PartyError::IdExhausted => -1,
    }
}

fn party_error_message(error: PartyError) -> &'static str {
    match error {
        PartyError::AlreadyInParty => "player is already in a party",
        PartyError::NotInParty => "player is not in a party",
        PartyError::PartyFull => "party is full",
        PartyError::TargetAlreadyInParty => "target player is already in a party",
        PartyError::InviteAlreadyPending => "target player already has a pending party invite",
        PartyError::NoInvite => "no pending party invite",
        PartyError::PartyChanged => "party changed while processing invite",
        PartyError::InvalidTarget => "invalid party target",
        PartyError::InvalidMember => "invalid party member",
        PartyError::InactiveSession => "session is no longer active",
        PartyError::NotInTown => "player is no longer in town",
        PartyError::NotCaptain => "captain authorization required",
        PartyError::NoJoinRequest => "join request not found",
        PartyError::DuplicateJoinRequest => "join request already pending",
        PartyError::UnknownParty => "party not found",
        PartyError::InvalidName => "invalid party name",
        PartyError::IdExhausted => "party id exhausted",
    }
}
