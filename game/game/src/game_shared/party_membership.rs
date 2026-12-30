use super::GameShared;
use crate::domain::party::{
    PartyAuthority, PartyError, PartyMember, PartyPresence, PartyRemoval, PartyReservationId,
    PartySnapshot, PendingPartyInvite, PendingPartyJoin,
};
use protocol::message_map::MessageType;
use std::collections::HashMap;
use std::time::Instant;

#[cfg(test)]
type PartyDungeonReleaseProbe = Box<dyn FnOnce(&GameShared, PartyReservationId)>;

#[cfg(test)]
thread_local! {
    static BEFORE_RELEASE: std::cell::Cell<Option<PartyDungeonReleaseProbe>> = const { std::cell::Cell::new(None) };
}

impl GameShared {
    #[cfg(test)]
    pub(crate) fn before_next_party_release(
        probe: impl FnOnce(&GameShared, PartyReservationId) + 'static,
    ) {
        assert!(BEFORE_RELEASE.replace(Some(Box::new(probe))).is_none());
    }

    pub(crate) fn create_party(
        &self,
        name: String,
        leader: PartyMember,
        presence: &PartyPresence,
    ) -> Result<PartySnapshot, PartyError> {
        self.with_party_presence(presence, |authority, sessions| {
            let party = authority.create(name, leader)?;
            self.notify_party_with_sessions(&party, sessions);
            Ok(party)
        })
    }

    pub(crate) fn invite_to_party(
        &self,
        from: PartyMember,
        target_player_id: i64,
        expected: &PartySnapshot,
        presence: &PartyPresence,
        now: Instant,
    ) -> Result<PendingPartyInvite, PartyError> {
        self.with_party_presence(presence, |authority, sessions| {
            if authority.party_for(from.player_id).as_ref() != Some(expected) {
                return Err(PartyError::PartyChanged);
            }
            if expected.leader_player_id != from.player_id {
                return Err(PartyError::NotCaptain);
            }
            let invite = authority.invite(from.player_id, target_player_id, now)?;
            let push = MessageType::GamePartyInvitePush(protocol::game::PartyInvitePush {
                party_id: invite.party_id,
                from_player_id: from.player_id,
                from_name: from.name,
                from_class_id: from.class_id,
                invitation_id: invite.invitation_id,
                remaining_ms: invite.remaining_ms(now),
            });
            self.send_msg(&push, 0, sessions[&target_player_id]);
            Ok(invite)
        })
    }

    pub(crate) fn respond_party_invitation(
        &self,
        session_id: u32,
        invitation: PendingPartyInvite,
        invitation_id: u64,
        accept: bool,
        member: PartyMember,
        expected: &PartySnapshot,
        presence: Option<&PartyPresence>,
        now: Instant,
    ) -> Result<Option<PartySnapshot>, PartyError> {
        let commit = |authority: &mut PartyAuthority, sessions: &HashMap<i64, u32>| {
            if sessions.get(&member.player_id).copied() != Some(session_id) {
                return Err(PartyError::InactiveSession);
            }
            if invitation.invitation_id != invitation_id {
                return Err(PartyError::PartyChanged);
            }
            if authority.party_for(invitation.from_player_id).as_ref() != Some(expected)
                || authority.invitation_for(member.player_id, invitation.from_player_id, now)
                    != Some(invitation)
            {
                return Err(PartyError::PartyChanged);
            }
            let actor_player_id = member.player_id;
            let actor_name = member.name.clone();
            let result = authority.respond(
                member.player_id,
                invitation.from_player_id,
                invitation.party_id,
                accept,
                member,
                now,
            )?;
            if let Some(party) = &result {
                self.notify_party_with_sessions(party, sessions);
            }
            if let Some(recipient) = sessions.get(&invitation.from_player_id) {
                self.send_msg(
                    &MessageType::GamePartyActionResultPush(
                        protocol::game::PartyActionResultPush {
                            party_id: invitation.party_id,
                            action_id: invitation.invitation_id,
                            kind: protocol::game::PartyActionKind::PartyActionInvite as i32,
                            actor_player_id,
                            actor_name,
                            accepted: accept,
                        },
                    ),
                    0,
                    *recipient,
                );
            }
            Ok(result)
        };
        if let Some(presence) = presence {
            self.with_party_presence(presence, commit)
        } else {
            let sessions = self.account.account_sessions.lock().unwrap();
            let mut authority = self.domain.party.party_authority.lock().unwrap();
            commit(&mut authority, &sessions)
        }
    }

    fn with_party_presence<T>(
        &self,
        presence: &PartyPresence,
        commit: impl FnOnce(&mut PartyAuthority, &HashMap<i64, u32>) -> Result<T, PartyError>,
    ) -> Result<T, PartyError> {
        // Membership commits and their pushes finish before an offline event can invalidate these routes.
        let sessions = self.account.account_sessions.lock().unwrap();
        let towns = self.domain.town.town_sessions.lock().unwrap();
        for (player_id, session_id) in &presence.participants {
            if sessions.get(player_id) != Some(session_id) {
                return Err(PartyError::InactiveSession);
            }
            if towns.get(session_id).map(|state| state.instance_id)
                != Some(presence.town_instance_id)
            {
                return Err(PartyError::NotInTown);
            }
        }
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        commit(&mut authority, &sessions)
    }

    /// 选角回执和首次队伍推送使用同一个投影规则。最终提交前在队籍锁内复核原快照。
    pub(crate) fn prepare_selection_party(
        current: &Option<PartySnapshot>,
        player_id: i64,
        character_id: i64,
        profession_id: i32,
    ) -> Result<Option<protocol::game::PartyInfo>, PartyError> {
        let Some(current) = current else {
            return Ok(None);
        };
        let mut next = current.clone();
        next.confirm_character(player_id, character_id, profession_id)?;
        Ok(Some(next.to_info()))
    }

    pub(crate) fn publish_selection_party_locked(
        &self,
        authority: &mut PartyAuthority,
        sessions: &HashMap<i64, u32>,
        player_id: i64,
        character_id: i64,
        profession_id: i32,
    ) -> PartySnapshot {
        let (party, _) = authority
            .confirm_character(player_id, character_id, profession_id)
            .expect("selection member checked under party lock");
        self.notify_party_with_sessions(&party, sessions);
        party
    }

    #[cfg(test)]
    pub(crate) fn confirm_party_member_session(
        &self,
        player_id: i64,
        session_id: u32,
        character_id: i64,
    ) -> Result<Option<PartySnapshot>, PartyError> {
        let sessions = self.account.account_sessions.lock().unwrap();
        if sessions.get(&player_id) != Some(&session_id) {
            return Err(PartyError::InactiveSession);
        }
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        let Some(current) = authority.party_for(player_id) else {
            return Ok(None);
        };
        let profession_id = current
            .members
            .iter()
            .find(|m| m.player_id == player_id && m.character_id == character_id)
            .ok_or(PartyError::PartyChanged)?
            .profession_id;
        Ok(Some(self.publish_selection_party_locked(
            &mut authority,
            &sessions,
            player_id,
            character_id,
            profession_id,
        )))
    }

    pub(crate) fn remove_party_member(&self, player_id: i64) -> Option<PartyRemoval> {
        let sessions = self.account.account_sessions.lock().unwrap();
        self.remove_party_member_with_sessions(player_id, &sessions)
    }

    pub(crate) fn remove_party_member_for_session(&self, session_id: u32) -> Option<PartyRemoval> {
        let sessions = self.account.account_sessions.lock().unwrap();
        let player_id = sessions
            .iter()
            .find_map(|(id, sid)| (*sid == session_id).then_some(*id))?;
        self.remove_party_member_with_sessions(player_id, &sessions)
    }

    /// Explicit client departure. Disconnect handling marks a retained slot offline.
    pub(crate) fn remove_party_member_explicit_for_session(
        &self,
        player_id: i64,
        session_id: u32,
        party_id: u64,
        revision: u64,
    ) -> Result<(), PartyError> {
        let sessions = self.account.account_sessions.lock().unwrap();
        if sessions.get(&player_id) != Some(&session_id) {
            return Err(PartyError::InactiveSession);
        }
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        let party = authority
            .party_for(player_id)
            .ok_or(PartyError::NotInParty)?;
        let players = self.domain.battle.player_battles.lock().unwrap();
        let routes = self.domain.battle.battle_sessions.lock().unwrap();
        // A replacement login has neither original index, even if the party is still busy.
        if party.party_id != party_id
            || party.revision != revision
            || players.contains_key(&player_id)
            || routes.contains_key(&session_id)
        {
            return Err(PartyError::PartyChanged);
        }
        self.remove_party_member_locked(&mut authority, player_id, &sessions)
            .map(|_| ())
            .ok_or(PartyError::PartyChanged)
    }

    pub(crate) fn kick_offline_party_member(
        &self,
        captain_session_id: u32,
        expected: &PartySnapshot,
        captain_player_id: i64,
        target_player_id: i64,
    ) -> Result<Option<PartySnapshot>, PartyError> {
        let sessions = self.account.account_sessions.lock().unwrap();
        if sessions.get(&captain_player_id) != Some(&captain_session_id) {
            return Err(PartyError::InactiveSession);
        }
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        if authority.party_for(captain_player_id).as_ref() != Some(expected)
            || expected.leader_player_id != captain_player_id
            || target_player_id == captain_player_id
            || authority
                .party_for(target_player_id)
                .as_ref()
                .map(|party| party.party_id)
                != Some(expected.party_id)
            || !authority.is_offline(target_player_id)
        {
            return Err(PartyError::PartyChanged);
        }
        let was_captain = authority
            .party_for(target_player_id)
            .is_some_and(|party| party.leader_player_id == target_player_id);
        let removal = authority
            .remove_member(target_player_id)
            .ok_or(PartyError::PartyChanged)?;
        self.notify_party_removal(&authority, &sessions, &removal, was_captain);
        Ok(removal.remaining)
    }

    fn notify_party_removal(
        &self,
        authority: &PartyAuthority,
        sessions: &HashMap<i64, u32>,
        removal: &PartyRemoval,
        was_captain: bool,
    ) {
        for member_id in &removal.previous_member_ids {
            let Some(session_id) = sessions.get(member_id).copied() else {
                continue;
            };
            let message = if *member_id == removal.removed_player_id || removal.remaining.is_none()
            {
                protocol::game::PartyStatePush {
                    party_id: removal.party_id,
                    members: vec![],
                    leader_player_id: 0,
                    name: String::new(),
                    revision: removal.revision,
                    in_dungeon: false,
                }
            } else {
                let party = removal.remaining.as_ref().unwrap();
                protocol::game::PartyStatePush {
                    party_id: party.party_id,
                    members: party.member_info(),
                    leader_player_id: party.leader_player_id,
                    name: party.name.clone(),
                    revision: party.revision,
                    in_dungeon: party.dungeon_started,
                }
            };
            self.send_msg(&MessageType::GamePartyStatePush(message), 0, session_id);
        }
        if was_captain && let Some(party) = &removal.remaining {
            self.notify_pending_party_joins(authority, party, sessions, Instant::now());
        }
    }

    // The framework callback, dispatch cleanup and session stop can arrive in any
    // order. The original binding owns a single handoff and PvE cleanup.
    pub(crate) fn mark_session_offline_with_sessions(
        &self,
        player_id: i64,
        session_id: u32,
        sessions: &mut HashMap<i64, u32>,
    ) -> bool {
        if sessions.get(&player_id) != Some(&session_id) {
            return false;
        }
        self.mark_party_member_offline_with_sessions(player_id, sessions);
        self.clear_party_player_battle_for_session(session_id);
        true
    }

    fn mark_party_member_offline_with_sessions(
        &self,
        player_id: i64,
        sessions: &mut HashMap<i64, u32>,
    ) {
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        let previous = authority.party_for(player_id);
        let party = authority.mark_offline(player_id);
        sessions.remove(&player_id);
        let online_sessions: HashMap<_, _> = sessions
            .iter()
            .filter(|(id, _)| !authority.is_offline(**id))
            .map(|(id, session_id)| (*id, *session_id))
            .collect();
        let Some(party) = party else {
            return;
        };
        self.notify_party_with_sessions(&party, &online_sessions);
        if previous
            .as_ref()
            .is_some_and(|old| old.leader_player_id != party.leader_player_id)
        {
            self.notify_pending_party_joins(&authority, &party, &online_sessions, Instant::now());
        }
    }

    pub(super) fn remove_party_member_with_sessions(
        &self,
        player_id: i64,
        sessions: &HashMap<i64, u32>,
    ) -> Option<PartyRemoval> {
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        self.remove_party_member_locked(&mut authority, player_id, sessions)
    }

    pub(super) fn remove_party_member_locked(
        &self,
        authority: &mut PartyAuthority,
        player_id: i64,
        sessions: &HashMap<i64, u32>,
    ) -> Option<PartyRemoval> {
        let was_captain = authority
            .party_for(player_id)
            .is_some_and(|party| party.leader_player_id == player_id);
        let removal = authority.remove_member(player_id)?;
        self.notify_party_removal(authority, sessions, &removal, was_captain);
        Some(removal)
    }

    fn notify_pending_party_joins(
        &self,
        authority: &PartyAuthority,
        party: &PartySnapshot,
        sessions: &HashMap<i64, u32>,
        now: Instant,
    ) {
        let Some(captain_session) = sessions.get(&party.leader_player_id) else {
            return;
        };
        for request in authority.pending_join_requests(party.party_id, now) {
            let Some(requester_session) = sessions.get(&request.requester_player_id) else {
                continue;
            };
            let Some(character) = self.account.character_for_session(*requester_session) else {
                continue;
            };
            self.send_msg(
                &MessageType::GamePartyJoinRequestPush(protocol::game::PartyJoinRequestPush {
                    party_id: request.party_id,
                    requester_player_id: request.requester_player_id,
                    requester_name: character.character.name.clone(),
                    requester_class_id: character.character.class_id,
                    requester_level: character.character.level,
                    request_id: request.request_id,
                    remaining_ms: request.remaining_ms(now),
                }),
                0,
                *captain_session,
            );
        }
    }

    pub(super) fn notify_party_with_sessions(
        &self,
        party: &PartySnapshot,
        sessions: &HashMap<i64, u32>,
    ) {
        let push = MessageType::GamePartyStatePush(protocol::game::PartyStatePush {
            party_id: party.party_id,
            members: party.member_info(),
            leader_player_id: party.leader_player_id,
            name: party.name.clone(),
            revision: party.revision,
            in_dungeon: party.dungeon_started,
        });
        for member in &party.members {
            if let Some(session_id) = sessions.get(&member.player_id).copied() {
                self.send_msg(&push, 0, session_id);
            }
        }
    }

    pub(crate) fn invite_to_party_complete(
        &self,
        from: PartyMember,
        target_player_id: i64,
        expected: &PartySnapshot,
        presence: &PartyPresence,
        now: Instant,
    ) -> Result<PendingPartyInvite, PartyError> {
        self.invite_to_party(from, target_player_id, expected, presence, now)
    }

    #[cfg(test)]
    pub(crate) fn set_party_dungeon(
        &self,
        party_id: u64,
        captain_player_id: i64,
        in_dungeon: bool,
    ) -> Result<PartySnapshot, PartyError> {
        let sessions = self.account.account_sessions.lock().unwrap();
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        let party = authority.set_in_dungeon(party_id, captain_player_id, in_dungeon)?;
        let party = match party.reservation_id {
            Some(id) => authority.publish_reservation(id).unwrap(),
            None => party,
        };
        self.notify_party_with_sessions(&party, &sessions);
        Ok(party)
    }

    pub(crate) fn release_party_reservation(
        &self,
        id: PartyReservationId,
    ) -> Result<PartySnapshot, PartyError> {
        #[cfg(test)]
        if let Some(probe) = BEFORE_RELEASE.take() {
            probe(self, id);
        }
        let sessions = self.account.account_sessions.lock().unwrap();
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        let party = authority.release_reservation(id)?;
        self.notify_party_with_sessions(&party, &sessions);
        Ok(party)
    }

    pub(crate) fn reserve_party_dungeon(
        &self,
        expected: &PartySnapshot,
        presence: &PartyPresence,
    ) -> Result<PartySnapshot, PartyError> {
        self.with_party_presence(presence, |authority, _| {
            if authority.party_for(expected.leader_player_id).as_ref() != Some(expected) {
                return Err(PartyError::PartyChanged);
            }
            authority.set_in_dungeon(expected.party_id, expected.leader_player_id, true)
        })
    }

    pub(crate) fn request_party_join(
        &self,
        expected: &PartySnapshot,
        requester: PartyMember,
        presence: &PartyPresence,
        now: Instant,
    ) -> Result<PendingPartyJoin, PartyError> {
        self.with_party_presence(presence, |authority, sessions| {
            if authority.inspect(expected.party_id).as_ref() != Some(expected) {
                return Err(PartyError::PartyChanged);
            }
            if sessions.get(&requester.player_id)
                != presence
                    .participants
                    .iter()
                    .find(|(player_id, _)| *player_id == requester.player_id)
                    .map(|(_, session)| session)
            {
                return Err(PartyError::InactiveSession);
            }
            let captain_session = sessions
                .get(&expected.leader_player_id)
                .ok_or(PartyError::InactiveSession)?;
            let request = authority.request_join(expected.party_id, requester.player_id, now)?;
            self.send_msg(
                &MessageType::GamePartyJoinRequestPush(protocol::game::PartyJoinRequestPush {
                    party_id: request.party_id,
                    requester_player_id: requester.player_id,
                    requester_name: requester.name,
                    requester_class_id: requester.class_id,
                    requester_level: requester.level,
                    request_id: request.request_id,
                    remaining_ms: request.remaining_ms(now),
                }),
                0,
                *captain_session,
            );
            Ok(request)
        })
    }

    pub(crate) fn respond_party_join(
        &self,
        captain_session_id: u32,
        request: PendingPartyJoin,
        captain_player_id: i64,
        accept: bool,
        member: PartyMember,
        presence: Option<&PartyPresence>,
        now: Instant,
    ) -> Result<Option<PartySnapshot>, PartyError> {
        let commit = |authority: &mut PartyAuthority, sessions: &HashMap<i64, u32>| {
            if sessions.get(&captain_player_id) != Some(&captain_session_id) {
                return Err(PartyError::InactiveSession);
            }
            let actor = authority
                .party_for(captain_player_id)
                .and_then(|party| {
                    party
                        .members
                        .into_iter()
                        .find(|member| member.player_id == captain_player_id)
                })
                .ok_or(PartyError::NotCaptain)?;
            let party =
                authority.respond_join_request(request, captain_player_id, accept, member, now)?;
            if let Some(party) = &party {
                self.notify_party_with_sessions(party, sessions);
            }
            if let Some(recipient) = sessions.get(&request.requester_player_id) {
                self.send_msg(
                    &MessageType::GamePartyActionResultPush(
                        protocol::game::PartyActionResultPush {
                            party_id: request.party_id,
                            action_id: request.request_id,
                            kind: protocol::game::PartyActionKind::PartyActionJoinRequest as i32,
                            actor_player_id: captain_player_id,
                            actor_name: actor.name,
                            accepted: accept,
                        },
                    ),
                    0,
                    *recipient,
                );
            }
            Ok(party)
        };
        if let Some(presence) = presence {
            self.with_party_presence(presence, commit)
        } else {
            let sessions = self.account.account_sessions.lock().unwrap();
            let mut authority = self.domain.party.party_authority.lock().unwrap();
            commit(&mut authority, &sessions)
        }
    }

    pub(crate) fn transfer_party_captain(
        &self,
        session_id: u32,
        expected: &PartySnapshot,
        captain_player_id: i64,
        target_player_id: i64,
        presence: &PartyPresence,
    ) -> Result<PartySnapshot, PartyError> {
        self.with_party_presence(presence, |authority, sessions| {
            if sessions.get(&captain_player_id) != Some(&session_id)
                || authority.party_for(captain_player_id).as_ref() != Some(expected)
            {
                return Err(PartyError::PartyChanged);
            }
            let party = authority.transfer_captain(
                expected.party_id,
                captain_player_id,
                target_player_id,
            )?;
            self.notify_party_with_sessions(&party, sessions);
            self.notify_pending_party_joins(authority, &party, sessions, Instant::now());
            Ok(party)
        })
    }
}

impl crate::player::PlayerSessionDelegate {
    /// SQL 等待期间不持有队籍锁。只更新原队中仍然在线的同一角色，保留期间其他成员的变动。
    pub(crate) fn project_party_profession(
        &self,
        expected: crate::account::SelectionRef,
        original_party: Option<u64>,
    ) -> bool {
        let Some(party_id) = original_party else {
            return true;
        };
        let player_id = expected.player_id;
        let sessions = self.shared.account.account_sessions.lock().unwrap();
        if expected.session_id != self.session_id
            || !self.identity.is_active()
            || self.account_id() != Some(player_id)
            || sessions.get(&player_id) != Some(&self.session_id)
        {
            return false;
        }
        let mut authority = self.shared.domain.party.party_authority.lock().unwrap();
        let Some(party) = authority
            .party_for(player_id)
            .filter(|party| party.party_id == party_id)
        else {
            // 新队从当前选角资料创建，不能把原队操作写入新队。
            return true;
        };
        let selections = self.shared.account.selections.lock().unwrap();
        let Some((identity, selected)) = selections.ready(expected.session_id) else {
            return false;
        };
        if identity != expected
            || !party.members.iter().any(|member| {
                member.player_id == player_id
                    && member.character_id == identity.character_id
                    && member.class_id == selected.character.class_id
                    && member.online
            })
        {
            return false;
        }
        let Ok((latest, changed)) = authority.confirm_character(
            player_id,
            identity.character_id,
            selected.character.profession_id,
        ) else {
            return false;
        };
        drop(selections);
        if changed {
            self.shared.notify_party_with_sessions(&latest, &sessions);
        }
        true
    }
}
