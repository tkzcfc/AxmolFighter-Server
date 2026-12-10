use std::collections::HashMap;
use std::time::{Duration, Instant};

use protocol::game::PartyMemberInfo;
use protocol::types::{SceneInfo, TownMovement};

pub(crate) const PARTY_INVITE_TTL: Duration = Duration::from_secs(30);
pub(crate) const PARTY_MEMBER_LIMIT: usize = 4;
pub(crate) const PARTY_NAME_MAX_BYTES: usize = 48;

pub(crate) struct PartyPresence {
    pub participants: Vec<(i64, u32)>,
    pub town_instance_id: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct PartyDungeonMemberReturn {
    pub player_id: i64,
    pub session_id: u32,
    pub town_instance_id: u32,
    // Captured Town attempt high-water mark, retained even after leave.
    pub enter_id: u64,
    // One checked successor allocated before any battle routing or Town leave.
    pub return_enter_id: u64,
    pub scene: SceneInfo,
    pub movement: TownMovement,
}

#[derive(Clone, Debug)]
pub(crate) struct PartyDungeonRecord {
    pub party_id: u64,
    pub battle_id: u32,
    pub battle_instance_id: u32,
    pub copy_id: i32,
    pub room_id: i32,
    pub party_dungeon_id: u64,
    pub members: Vec<PartyDungeonMemberReturn>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PartyMember {
    pub player_id: i64,
    pub name: String,
    pub class_id: i32,
    pub level: i32,
}

impl From<&PartyMember> for PartyMemberInfo {
    fn from(member: &PartyMember) -> Self {
        Self {
            player_id: member.player_id,
            name: member.name.clone(),
            class_id: member.class_id,
            level: member.level,
            slot: 0,
            captain: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PartySnapshot {
    pub party_id: u64,
    pub name: String,
    pub leader_player_id: i64,
    pub members: Vec<PartyMember>,
    pub revision: u64,
    pub in_dungeon: bool,
}

impl PartySnapshot {
    pub fn to_info(&self) -> protocol::game::PartyInfo {
        protocol::game::PartyInfo {
            party_id: self.party_id,
            name: self.name.clone(),
            leader_player_id: self.leader_player_id,
            members: self.member_info(),
            revision: self.revision,
            in_dungeon: self.in_dungeon,
        }
    }

    pub fn summary(&self) -> protocol::game::PartySummary {
        protocol::game::PartySummary {
            party_id: self.party_id,
            name: self.name.clone(),
            leader_player_id: self.leader_player_id,
            leader_name: self
                .members
                .iter()
                .find(|member| member.player_id == self.leader_player_id)
                .map_or_else(String::new, |member| member.name.clone()),
            member_count: self.members.len() as i32,
            revision: self.revision,
            in_dungeon: self.in_dungeon,
        }
    }
}

impl PartySnapshot {
    pub fn member_info(&self) -> Vec<PartyMemberInfo> {
        self.members
            .iter()
            .enumerate()
            .map(|(slot, member)| PartyMemberInfo {
                player_id: member.player_id,
                name: member.name.clone(),
                class_id: member.class_id,
                level: member.level,
                slot: slot as i32,
                captain: member.player_id == self.leader_player_id,
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingPartyJoin {
    pub request_id: u64,
    pub party_id: u64,
    pub requester_player_id: i64,
    pub created_at: Instant,
}

impl PendingPartyJoin {
    fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.created_at) >= PARTY_INVITE_TTL
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingPartyInvite {
    pub invitation_id: u64,
    pub party_id: u64,
    pub from_player_id: i64,
    pub target_player_id: i64,
    pub created_at: Instant,
}

impl PendingPartyInvite {
    fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.created_at) >= PARTY_INVITE_TTL
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PartyRemoval {
    pub party_id: u64,
    pub revision: u64,
    pub removed_player_id: i64,
    pub previous_member_ids: Vec<i64>,
    pub remaining: Option<PartySnapshot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PartyError {
    AlreadyInParty,
    NotInParty,
    PartyFull,
    TargetAlreadyInParty,
    InviteAlreadyPending,
    NoInvite,
    PartyChanged,
    InvalidTarget,
    InvalidMember,
    InvalidName,
    InactiveSession,
    NotInTown,
    NotCaptain,
    NoJoinRequest,
    DuplicateJoinRequest,
    UnknownParty,
    IdExhausted,
}

#[derive(Default)]
pub(crate) struct PartyAuthority {
    next_party_id: u64,
    next_invitation_id: u64,
    next_join_request_id: u64,
    parties: HashMap<u64, PartySnapshot>,
    party_by_player: HashMap<i64, u64>,
    invitations: HashMap<i64, PendingPartyInvite>,
    join_requests: HashMap<(u64, i64), PendingPartyJoin>,
}

impl PartyAuthority {
    pub fn create(
        &mut self,
        name: String,
        leader: PartyMember,
    ) -> Result<PartySnapshot, PartyError> {
        validate_name(&name)?;
        if leader.player_id <= 0 {
            return Err(PartyError::InvalidMember);
        }
        if self.party_by_player.contains_key(&leader.player_id) {
            return Err(PartyError::AlreadyInParty);
        }
        let party_id = self
            .next_party_id
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        self.next_party_id = party_id;
        let snapshot = PartySnapshot {
            party_id,
            name,
            leader_player_id: leader.player_id,
            members: vec![leader.clone()],
            revision: 1,
            in_dungeon: false,
        };
        self.invitations.remove(&leader.player_id);
        self.party_by_player.insert(leader.player_id, party_id);
        self.parties.insert(party_id, snapshot.clone());
        Ok(snapshot)
    }

    pub fn invite(
        &mut self,
        from_player_id: i64,
        target_player_id: i64,
        now: Instant,
    ) -> Result<PendingPartyInvite, PartyError> {
        self.remove_expired_invites(now);
        if from_player_id == target_player_id {
            return Err(PartyError::InvalidTarget);
        }
        if target_player_id <= 0 {
            return Err(PartyError::InvalidTarget);
        }
        if self.party_by_player.contains_key(&target_player_id) {
            return Err(PartyError::TargetAlreadyInParty);
        }
        let party_id = *self
            .party_by_player
            .get(&from_player_id)
            .ok_or(PartyError::NotInParty)?;
        let party = self
            .parties
            .get(&party_id)
            .ok_or(PartyError::PartyChanged)?;
        if party.leader_player_id != from_player_id {
            return Err(PartyError::NotCaptain);
        }
        if party.in_dungeon {
            return Err(PartyError::PartyChanged);
        }
        if party.members.len() >= PARTY_MEMBER_LIMIT {
            return Err(PartyError::PartyFull);
        }
        if self.invitations.contains_key(&target_player_id) {
            return Err(PartyError::InviteAlreadyPending);
        }
        let invitation_id = self
            .next_invitation_id
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        self.next_invitation_id = invitation_id;
        let invitation = PendingPartyInvite {
            invitation_id,
            party_id,
            from_player_id,
            target_player_id,
            created_at: now,
        };
        self.invitations.insert(target_player_id, invitation);
        Ok(invitation)
    }

    pub fn invitation_for(
        &self,
        target_player_id: i64,
        from_player_id: i64,
        now: Instant,
    ) -> Option<PendingPartyInvite> {
        self.invitations
            .get(&target_player_id)
            .filter(|invite| invite.from_player_id == from_player_id && !invite.is_expired(now))
            .copied()
    }

    pub fn browse(&self) -> Vec<PartySnapshot> {
        let mut parties: Vec<_> = self.parties.values().cloned().collect();
        parties.sort_by_key(|party| party.party_id);
        parties
    }

    pub fn inspect(&self, party_id: u64) -> Option<PartySnapshot> {
        self.parties.get(&party_id).cloned()
    }

    pub fn request_join(
        &mut self,
        party_id: u64,
        requester_player_id: i64,
        now: Instant,
    ) -> Result<PendingPartyJoin, PartyError> {
        self.remove_expired_join_requests(now);
        if requester_player_id <= 0 {
            return Err(PartyError::InvalidTarget);
        }
        let party = self
            .parties
            .get(&party_id)
            .ok_or(PartyError::UnknownParty)?;
        if party.in_dungeon {
            return Err(PartyError::PartyChanged);
        }
        if party.members.len() >= PARTY_MEMBER_LIMIT {
            return Err(PartyError::PartyFull);
        }
        if self.party_by_player.contains_key(&requester_player_id) {
            return Err(PartyError::AlreadyInParty);
        }
        let key = (party_id, requester_player_id);
        if self.join_requests.contains_key(&key) {
            return Err(PartyError::DuplicateJoinRequest);
        }
        let request_id = self
            .next_join_request_id
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        self.next_join_request_id = request_id;
        let request = PendingPartyJoin {
            request_id,
            party_id,
            requester_player_id,
            created_at: now,
        };
        self.join_requests.insert(key, request);
        Ok(request)
    }

    pub fn join_request_for(
        &self,
        party_id: u64,
        requester_player_id: i64,
        now: Instant,
    ) -> Option<PendingPartyJoin> {
        self.join_requests
            .get(&(party_id, requester_player_id))
            .copied()
            .filter(|request| !request.is_expired(now))
    }

    pub fn respond_join_request(
        &mut self,
        request: PendingPartyJoin,
        captain_player_id: i64,
        accept: bool,
        member: PartyMember,
        now: Instant,
    ) -> Result<Option<PartySnapshot>, PartyError> {
        self.remove_expired_join_requests(now);
        let party = self
            .parties
            .get(&request.party_id)
            .ok_or(PartyError::UnknownParty)?;
        if party.leader_player_id != captain_player_id {
            return Err(PartyError::NotCaptain);
        }
        if party.in_dungeon {
            return Err(PartyError::PartyChanged);
        }
        if self
            .join_requests
            .get(&(request.party_id, request.requester_player_id))
            != Some(&request)
        {
            return Err(PartyError::NoJoinRequest);
        }
        self.join_requests
            .remove(&(request.party_id, request.requester_player_id));
        if !accept {
            return Ok(None);
        }
        if member.player_id != request.requester_player_id {
            return Err(PartyError::InvalidMember);
        }
        if self.party_by_player.contains_key(&member.player_id) {
            return Err(PartyError::AlreadyInParty);
        }
        let party = self
            .parties
            .get_mut(&request.party_id)
            .ok_or(PartyError::UnknownParty)?;
        if party.members.len() >= PARTY_MEMBER_LIMIT {
            return Err(PartyError::PartyFull);
        }
        party.members.push(member);
        party.revision = party
            .revision
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        self.party_by_player
            .insert(request.requester_player_id, request.party_id);
        Ok(Some(party.clone()))
    }

    pub fn transfer_captain(
        &mut self,
        party_id: u64,
        captain_player_id: i64,
        target_player_id: i64,
    ) -> Result<PartySnapshot, PartyError> {
        let party = self
            .parties
            .get_mut(&party_id)
            .ok_or(PartyError::UnknownParty)?;
        if party.leader_player_id != captain_player_id {
            return Err(PartyError::NotCaptain);
        }
        if party.in_dungeon {
            return Err(PartyError::PartyChanged);
        }
        if !party
            .members
            .iter()
            .any(|member| member.player_id == target_player_id)
        {
            return Err(PartyError::InvalidTarget);
        }
        party.leader_player_id = target_player_id;
        party.revision = party
            .revision
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        self.invitations
            .retain(|_, invite| invite.party_id != party_id);
        self.join_requests.retain(|(id, _), _| *id != party_id);
        Ok(party.clone())
    }

    pub fn set_in_dungeon(
        &mut self,
        party_id: u64,
        captain_player_id: i64,
        in_dungeon: bool,
    ) -> Result<PartySnapshot, PartyError> {
        let party = self
            .parties
            .get_mut(&party_id)
            .ok_or(PartyError::UnknownParty)?;
        if party.leader_player_id != captain_player_id {
            return Err(PartyError::NotCaptain);
        }
        if party.in_dungeon == in_dungeon {
            return Err(PartyError::PartyChanged);
        }
        party.in_dungeon = in_dungeon;
        party.revision = party
            .revision
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        Ok(party.clone())
    }

    pub fn respond(
        &mut self,
        target_player_id: i64,
        from_player_id: i64,
        party_id: u64,
        accept: bool,
        member: PartyMember,
        now: Instant,
    ) -> Result<Option<PartySnapshot>, PartyError> {
        self.remove_expired_invites(now);
        let invitation = self
            .invitations
            .get(&target_player_id)
            .filter(|invite| invite.from_player_id == from_player_id)
            .copied()
            .ok_or(PartyError::NoInvite)?;
        if invitation.party_id != party_id {
            return Err(PartyError::PartyChanged);
        }
        self.invitations.remove(&target_player_id);
        if !accept {
            return Ok(None);
        }
        if member.player_id != target_player_id || member.player_id <= 0 {
            return Err(PartyError::InvalidMember);
        }
        if self.party_by_player.contains_key(&target_player_id) {
            return Err(PartyError::TargetAlreadyInParty);
        }
        let party = self
            .parties
            .get_mut(&invitation.party_id)
            .ok_or(PartyError::PartyChanged)?;
        if !party
            .members
            .iter()
            .any(|current| current.player_id == from_player_id)
        {
            return Err(PartyError::PartyChanged);
        }
        if party.members.len() >= PARTY_MEMBER_LIMIT {
            return Err(PartyError::PartyFull);
        }
        party.members.push(member);
        party.revision = party
            .revision
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        self.party_by_player
            .insert(target_player_id, invitation.party_id);
        Ok(Some(party.clone()))
    }

    pub fn party_for(&self, player_id: i64) -> Option<PartySnapshot> {
        let party_id = self.party_by_player.get(&player_id)?;
        self.parties.get(party_id).cloned()
    }

    pub fn remove_member(&mut self, player_id: i64) -> Option<PartyRemoval> {
        self.invitations
            .retain(|target, invite| *target != player_id && invite.from_player_id != player_id);
        self.join_requests
            .retain(|(_, requester), _| *requester != player_id);
        let party_id = self.party_by_player.remove(&player_id)?;
        let party = self.parties.get_mut(&party_id)?;
        let previous_member_ids = party
            .members
            .iter()
            .map(|member| member.player_id)
            .collect();
        party.members.retain(|member| member.player_id != player_id);
        party.revision = party.revision.saturating_add(1);
        if party.members.is_empty() {
            let revision = party.revision;
            self.parties.remove(&party_id);
            return Some(PartyRemoval {
                party_id,
                revision,
                removed_player_id: player_id,
                previous_member_ids,
                remaining: None,
            });
        }
        if party.leader_player_id == player_id {
            party.leader_player_id = party.members[0].player_id;
        }
        Some(PartyRemoval {
            party_id,
            revision: party.revision,
            removed_player_id: player_id,
            previous_member_ids,
            remaining: Some(party.clone()),
        })
    }

    pub fn clear(&mut self) {
        self.parties.clear();
        self.party_by_player.clear();
        self.invitations.clear();
        self.join_requests.clear();
    }

    fn remove_expired_invites(&mut self, now: Instant) {
        self.invitations.retain(|_, invite| !invite.is_expired(now));
    }

    fn remove_expired_join_requests(&mut self, now: Instant) {
        self.join_requests
            .retain(|_, request| !request.is_expired(now));
    }
}

pub(crate) fn validate_name(name: &str) -> Result<(), PartyError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > PARTY_NAME_MAX_BYTES {
        return Err(PartyError::InvalidName);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(player_id: i64) -> PartyMember {
        PartyMember {
            player_id,
            name: format!("player-{player_id}"),
            class_id: 1,
            level: 10,
        }
    }

    #[test]
    fn party_invite_accept_leave_and_leader_transfer_are_authoritative() {
        let now = Instant::now();
        let mut authority = PartyAuthority::default();
        let created = authority.create("Party".into(), member(1)).unwrap();
        assert_eq!(created.party_id, 1);
        assert_eq!(
            authority.create("Other".into(), member(1)),
            Err(PartyError::AlreadyInParty)
        );

        authority.invite(1, 2, now).unwrap();
        let joined = authority
            .respond(2, 1, created.party_id, true, member(2), now)
            .unwrap()
            .unwrap();
        assert_eq!(
            joined
                .members
                .iter()
                .map(|m| m.player_id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(joined.leader_player_id, 1);

        let removed = authority.remove_member(1).unwrap();
        let remaining = removed.remaining.unwrap();
        assert_eq!(remaining.leader_player_id, 2);
        assert_eq!(remaining.members.len(), 1);
        assert_eq!(authority.party_for(1), None);
        assert_eq!(authority.party_for(2), Some(remaining));
    }

    #[test]
    fn party_rejects_invalid_or_stale_invites_and_enforces_capacity() {
        let now = Instant::now();
        let mut authority = PartyAuthority::default();
        authority.create("Party".into(), member(1)).unwrap();
        authority.invite(1, 2, now).unwrap();
        assert_eq!(
            authority.invite(1, 2, now),
            Err(PartyError::InviteAlreadyPending)
        );
        assert_eq!(
            authority.respond(3, 1, 1, true, member(3), now),
            Err(PartyError::NoInvite)
        );
        assert_eq!(authority.invitation_for(2, 1, now + PARTY_INVITE_TTL), None);

        let later = now + PARTY_INVITE_TTL;
        for player_id in 2..=PARTY_MEMBER_LIMIT as i64 {
            authority.invite(1, player_id, later).unwrap();
            authority
                .respond(player_id, 1, 1, true, member(player_id), later)
                .unwrap();
        }
        assert_eq!(authority.invite(1, 9, later), Err(PartyError::PartyFull));
        assert_eq!(
            authority.party_for(4).unwrap().members.len(),
            PARTY_MEMBER_LIMIT
        );
    }

    #[test]
    fn departure_cancels_invites_and_disbands_only_after_last_member_leaves() {
        let now = Instant::now();
        let mut authority = PartyAuthority::default();
        authority.create("Party".into(), member(1)).unwrap();
        authority.invite(1, 2, now).unwrap();
        authority.remove_member(1).unwrap();
        assert_eq!(authority.invitation_for(2, 1, now), None);
        assert_eq!(authority.party_for(1), None);
    }

    #[test]
    fn join_approval_is_opaque_captain_only_and_preserves_member_order() {
        let mut authority = PartyAuthority::default();
        let party = authority.create("Raiders".into(), member(1)).unwrap();
        let now = Instant::now();
        let request = authority.request_join(party.party_id, 2, now).unwrap();
        assert_eq!(
            authority.request_join(party.party_id, 2, now),
            Err(PartyError::DuplicateJoinRequest)
        );
        assert_eq!(
            authority.respond_join_request(request, 2, true, member(2), now),
            Err(PartyError::NotCaptain)
        );
        let approved = authority
            .respond_join_request(request, 1, true, member(2), now)
            .unwrap()
            .unwrap();
        assert_eq!(
            approved
                .members
                .iter()
                .map(|member| member.player_id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(approved.member_info()[0].slot, 0);
        assert!(approved.member_info()[0].captain);
        assert_eq!(approved.member_info()[1].slot, 1);
        assert_eq!(approved.name, "Raiders");
        assert_eq!(approved.revision, 2);
    }

    #[test]
    fn captain_transfer_and_dungeon_reservation_require_current_captain() {
        let mut authority = PartyAuthority::default();
        let party = authority.create("Raiders".into(), member(1)).unwrap();
        let now = Instant::now();
        authority.invite(1, 2, now).unwrap();
        let party = authority
            .respond(2, 1, party.party_id, true, member(2), now)
            .unwrap()
            .unwrap();
        assert_eq!(
            authority.transfer_captain(party.party_id, 2, 1),
            Err(PartyError::NotCaptain)
        );
        let transferred = authority.transfer_captain(party.party_id, 1, 2).unwrap();
        assert_eq!(transferred.leader_player_id, 2);
        assert_eq!(transferred.revision, 3);
        assert_eq!(
            authority.set_in_dungeon(party.party_id, 1, true),
            Err(PartyError::NotCaptain)
        );
        let active = authority.set_in_dungeon(party.party_id, 2, true).unwrap();
        assert!(active.in_dungeon);
        assert_eq!(active.revision, 4);
    }

    #[test]
    fn captain_change_invalidates_pending_actions_and_dungeon_blocks_admission() {
        let mut authority = PartyAuthority::default();
        let party = authority.create("Raiders".into(), member(1)).unwrap();
        let now = Instant::now();
        authority.invite(1, 2, now).unwrap();
        authority
            .respond(2, 1, party.party_id, true, member(2), now)
            .unwrap();
        assert_eq!(authority.invite(2, 3, now), Err(PartyError::NotCaptain));
        authority.invite(1, 3, now).unwrap();
        let pending = authority.request_join(party.party_id, 4, now).unwrap();
        authority.transfer_captain(party.party_id, 1, 2).unwrap();
        assert!(authority.invitation_for(3, 1, now).is_none());
        assert_eq!(
            authority.respond_join_request(pending, 2, true, member(4), now),
            Err(PartyError::NoJoinRequest)
        );
        let pending = authority.request_join(party.party_id, 4, now).unwrap();
        authority.set_in_dungeon(party.party_id, 2, true).unwrap();
        assert_eq!(
            authority.respond_join_request(pending, 2, true, member(4), now),
            Err(PartyError::PartyChanged)
        );
        assert_eq!(
            authority.transfer_captain(party.party_id, 2, 1),
            Err(PartyError::PartyChanged)
        );
        assert_eq!(authority.party_for(1).unwrap().members.len(), 2);
    }

    #[test]
    fn invalid_names_and_stale_join_requests_are_rejected() {
        let mut authority = PartyAuthority::default();
        assert_eq!(
            authority.create("  ".into(), member(1)),
            Err(PartyError::InvalidName)
        );
        let party = authority.create("Ok".into(), member(1)).unwrap();
        let now = Instant::now();
        let request = authority.request_join(party.party_id, 2, now).unwrap();
        assert_eq!(
            authority.join_request_for(party.party_id, 2, now + PARTY_INVITE_TTL),
            None
        );
        assert_eq!(authority.join_requests.len(), 1);
        assert_eq!(
            authority.respond_join_request(request, 1, true, member(2), now + PARTY_INVITE_TTL),
            Err(PartyError::NoJoinRequest)
        );
        assert!(authority.join_requests.is_empty());
    }
}
