mod dungeon;
pub(crate) use dungeon::TrustedOpening;
#[allow(unused_imports)] // For the crate-internal host adapter, not the wire API.
pub(crate) use dungeon::OpeningAccepted;
mod leave;
mod mapping;
mod presence;

// No default runtime authority is configured for the isolated opening.
pub(crate) mod phase_one_admission;

use std::time::Instant;

use protocol::game::*;

use crate::domain::party::{PARTY_MEMBER_LIMIT, PartyMember};
use crate::player::PlayerSessionDelegate;
use mapping::*;

#[cfg(test)]
mod tests;

impl PlayerSessionDelegate {
    pub(crate) async fn handle_party_create(&self, req: PartyCreateReq) -> PartyCreateResp {
        let Some(player_id) = self.account_id() else {
            return party_create_error(401, "please login first");
        };
        let Some(character) = self.selected_character() else {
            return party_create_error(402, "please select character first");
        };
        let name = req.name.trim().to_string();
        if crate::domain::party::validate_name(&name).is_err() {
            return party_create_error(400, "invalid party name");
        }
        let Some(_transition) = self.shared.account.try_begin_transition(&[self.session_id]) else {
            return party_create_error(409, "scene transition in progress");
        };
        let presence = match self.revalidate_same_town(&[]).await {
            Ok(presence) => presence,
            Err((code, message)) => return party_create_error(code, message),
        };
        let member = party_member(player_id, &character.character);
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
        let Some(party) = self.shared.domain.party.party_for_player(player_id) else {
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
        let Some(_transition) = self.shared.account.try_begin_transition(&sessions) else {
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
            party_member(player_id, &character.character),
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
        let Some(invitation) = self.shared.domain.party.party_invitation_for(
            target_player_id,
            req.from_player_id,
            Instant::now(),
        ) else {
            return party_respond_error(404, "no pending party invite");
        };
        if invitation.party_id != req.party_id {
            return party_respond_error(409, "party changed while accepting invite");
        }
        if invitation.invitation_id != req.invitation_id {
            return party_respond_error(409, "party invitation changed");
        }
        let Some(party) = self
            .shared
            .domain
            .party
            .party_for_player(req.from_player_id)
        else {
            return party_respond_error(404, "inviting player is no longer in a party");
        };
        if party.party_id != req.party_id {
            return party_respond_error(409, "party changed while accepting invite");
        }
        if req.accept == 1
            && self
                .shared
                .domain
                .party
                .party_for_player(target_player_id)
                .is_some()
        {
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
        let Some(_transition) = self.shared.account.try_begin_transition(&sessions) else {
            return party_respond_error(409, "player is changing scene");
        };
        if self.shared.account.session_for_player(target_player_id) != Some(self.session_id) {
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
            party_member(target_player_id, &character.character),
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
            in_dungeon: party.as_ref().is_some_and(|party| party.dungeon_started),
        }
    }

    pub(crate) async fn handle_party_kick(&self, req: PartyKickReq) -> PartyKickResp {
        let Some(captain_id) = self.account_id() else {
            return party_kick_error(401, "please login first");
        };
        if self.shared.account.session_for_player(captain_id) != Some(self.session_id) {
            return party_kick_error(401, "session is no longer active");
        }
        let Some(party) = self.shared.domain.party.party_for_player(captain_id) else {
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

    pub(crate) async fn handle_party_browse(&self, _req: PartyBrowseReq) -> PartyBrowseResp {
        PartyBrowseResp {
            code: 0,
            message: String::new(),
            parties: self
                .shared
                .domain
                .party
                .browse_parties()
                .iter()
                .map(|party| party.summary())
                .collect(),
        }
    }

    pub(crate) async fn handle_party_inspect(&self, req: PartyInspectReq) -> PartyInspectResp {
        match self.shared.domain.party.inspect_party(req.party_id) {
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
            .filter(|id| self.shared.domain.party.party_for_player(*id).is_none())
            .filter_map(|id| {
                let session = self.shared.account.session_for_player(id)?;
                if self.shared.domain.battle.session_in_battle(session)
                    || self
                        .shared
                        .domain
                        .battle
                        .active_battle_for_player(id)
                        .is_some()
                {
                    return None;
                }
                let character = self.shared.account.character_for_session(session)?;
                Some(PartyMemberInfo {
                    player_id: id,
                    name: character.character.name.clone(),
                    class_id: character.character.class_id,
                    profession_id: character.character.profession_id,
                    level: character.character.level,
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
        let Some(party) = self.shared.domain.party.inspect_party(req.party_id) else {
            return PartyJoinResp {
                code: 404,
                message: "party not found".into(),
                request_id: 0,
                remaining_ms: 0,
            };
        };
        if party.in_dungeon() || party.members.len() >= PARTY_MEMBER_LIMIT {
            return PartyJoinResp {
                code: 409,
                message: "party is unavailable".into(),
                request_id: 0,
                remaining_ms: 0,
            };
        }
        if self
            .shared
            .domain
            .party
            .party_for_player(player_id)
            .is_some()
        {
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
        let Some(captain_session) = self
            .shared
            .account
            .session_for_player(party.leader_player_id)
        else {
            return PartyJoinResp {
                code: 404,
                message: "captain is offline".into(),
                request_id: 0,
                remaining_ms: 0,
            };
        };
        let Some(_guard) = self
            .shared
            .account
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
            party_member(player_id, &character.character),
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
        if self.shared.account.session_for_player(captain_id) != Some(self.session_id) {
            return PartyJoinRespondResp {
                code: 401,
                message: "session is no longer active".into(),
                party: None,
                request_id: req.request_id,
            };
        }
        let Some(captain) = self.shared.domain.party.party_for_player(captain_id) else {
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
        let Some(request) = self.shared.domain.party.party_join_request_for(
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
        let Some(_guard) = self
            .shared
            .account
            .try_begin_transition(&transition_sessions)
        else {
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
            let Some(session_id) = self
                .shared
                .account
                .session_for_player(req.requester_player_id)
            else {
                return PartyJoinRespondResp {
                    code: 404,
                    message: "requester is offline".into(),
                    party: None,
                    request_id: req.request_id,
                };
            };
            let Some(character) = self.shared.account.character_for_session(session_id) else {
                return PartyJoinRespondResp {
                    code: 402,
                    message: "requester has no selected character".into(),
                    party: None,
                    request_id: req.request_id,
                };
            };
            party_member(req.requester_player_id, &character.character)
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
        let Some(party) = self.shared.domain.party.party_for_player(captain_id) else {
            return PartyTransferCaptainResp {
                code: 404,
                message: "party not found".into(),
                party: None,
            };
        };
        if party.leader_player_id != captain_id || party.in_dungeon() {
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
        let Some(_guard) = self.shared.account.try_begin_transition(&sessions) else {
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
}
