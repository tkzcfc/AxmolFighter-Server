use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use protocol::types::{SceneInfo, TownMovement};

use super::battle::ActivePlayerBattle;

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
    // Only a verified original standing entry may request a trusted return.
    pub standing_return: Option<super::town::StandingTownReturnAnchor>,
    pub scene: SceneInfo,
    pub movement: TownMovement,
}

#[derive(Clone, Debug)]
pub(crate) struct PartyDungeonRecord {
    pub reservation_id: PartyReservationId,
    pub battle_id: u32,
    pub battle_instance_id: u32,
    pub copy_id: i32,
    pub room_id: i32,
    pub party_dungeon_id: u64,
    pub members: Vec<PartyDungeonMemberReturn>,
}

pub(crate) struct PartyDeparture<'a> {
    pub run: &'a PartyDungeonRecord,
    pub player_id: i64,
    pub session_id: u32,
    pub intent: protocol::types::PartyDepartureIntent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PartyDungeonMemberStatus {
    #[default]
    Active,
    Removing(protocol::types::PartyDepartureIntent),
    WithdrawalConfirmed,
    Returning,
    Returned,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PartyMember {
    pub player_id: i64,
    pub character_id: i64,
    pub name: String,
    pub class_id: i32,
    pub profession_id: i32,
    pub level: i32,
    pub online: bool,
}

// Both components increase without wrapping. The issuing revision stays fixed across handoffs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PartyReservationId {
    party_id: u64,
    reserved_at_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PartySnapshot {
    pub party_id: u64,
    pub name: String,
    pub leader_player_id: i64,
    pub members: Vec<PartyMember>,
    pub revision: u64,
    pub reservation_id: Option<PartyReservationId>,
    // Admission closes at reservation; clients see occupancy only after the full handoff.
    pub dungeon_started: bool,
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

    pub fn remaining_ms(&self, now: Instant) -> u32 {
        remaining_ms(self.created_at, now)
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

    pub fn remaining_ms(&self, now: Instant) -> u32 {
        remaining_ms(self.created_at, now)
    }
}

fn remaining_ms(created_at: Instant, now: Instant) -> u32 {
    let remaining = PARTY_INVITE_TTL.saturating_sub(now.saturating_duration_since(created_at));
    let millis = remaining
        .as_millis()
        .saturating_add(u128::from(remaining.subsec_nanos() % 1_000_000 != 0));
    millis.min(u32::MAX as u128) as u32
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

impl PartySnapshot {
    pub(crate) fn in_dungeon(&self) -> bool {
        self.reservation_id.is_some()
    }

    fn has_offline_member(&self) -> bool {
        self.members.iter().any(|member| !member.online)
    }

    /// 断线期间数据库可能已提交转职。在线状态和职业在同一次队员确认里只推进一个版本。
    pub(crate) fn confirm_character(
        &mut self,
        player_id: i64,
        character_id: i64,
        profession_id: i32,
    ) -> Result<bool, PartyError> {
        let member = self
            .members
            .iter_mut()
            .find(|member| member.player_id == player_id && member.character_id == character_id)
            .ok_or(PartyError::PartyChanged)?;
        if member.online && member.profession_id == profession_id {
            return Ok(false);
        }
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        member.online = true;
        member.profession_id = profession_id;
        Ok(true)
    }
}

impl PartyAuthority {
    pub(crate) fn confirm_character(
        &mut self,
        player_id: i64,
        character_id: i64,
        profession_id: i32,
    ) -> Result<(PartySnapshot, bool), PartyError> {
        let party_id = self
            .party_by_player
            .get(&player_id)
            .ok_or(PartyError::NotInParty)?;
        let party = self
            .parties
            .get_mut(party_id)
            .ok_or(PartyError::PartyChanged)?;
        let changed = party.confirm_character(player_id, character_id, profession_id)?;
        Ok((party.clone(), changed))
    }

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
        let mut leader = leader;
        leader.online = true;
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
            reservation_id: None,
            dungeon_started: false,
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
        if party.in_dungeon() {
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
        if party.in_dungeon() {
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

    pub fn pending_join_requests(&self, party_id: u64, now: Instant) -> Vec<PendingPartyJoin> {
        let mut requests: Vec<_> = self
            .join_requests
            .values()
            .filter(|request| request.party_id == party_id && !request.is_expired(now))
            .copied()
            .collect();
        requests.sort_by_key(|request| request.request_id);
        requests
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
        if party.in_dungeon() {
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
        let revision = party
            .revision
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        let mut member = member;
        member.online = true;
        party.members.push(member);
        party.revision = revision;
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
        if party.in_dungeon() {
            return Err(PartyError::PartyChanged);
        }
        if !party
            .members
            .iter()
            .any(|member| member.player_id == target_player_id && member.online)
        {
            return Err(PartyError::InvalidTarget);
        }
        let revision = party
            .revision
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        party.leader_player_id = target_player_id;
        party.revision = revision;
        self.invitations
            .retain(|_, invite| invite.party_id != party_id);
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
        if in_dungeon && party.has_offline_member() {
            return Err(PartyError::PartyChanged);
        }
        if party.in_dungeon() == in_dungeon {
            return Err(PartyError::PartyChanged);
        }
        Self::update_dungeon_state(party, in_dungeon)
    }

    #[cfg(test)]
    pub(crate) fn publish_reservation(&mut self, id: PartyReservationId) -> Option<PartySnapshot> {
        let members = self.parties.get(&id.party_id)?.members.clone();
        self.publish_roster(id, members)
    }

    pub(crate) fn publish_roster(
        &mut self, id: PartyReservationId, members: Vec<PartyMember>,
    ) -> Option<PartySnapshot> {
        let party = self.parties.get_mut(&id.party_id)?;
        if party.reservation_id != Some(id) || party.dungeon_started
            || party.revision != id.reserved_at_revision || party.members.len() != members.len()
            || party.members.iter().zip(&members).any(|(prior, frozen)| {
                frozen.level < prior.level || *frozen != (PartyMember { level: frozen.level, ..prior.clone() })
            })
        {
            return None;
        }
        // Occupancy and the frozen levels share one revision. Neither is visible
        // on a failed handoff, and the reservation identity never changes.
        party.revision = party.revision.checked_add(1)?;
        party.members = members;
        party.dungeon_started = true;
        Some(party.clone())
    }

    pub(crate) fn release_reservation(
        &mut self,
        id: PartyReservationId,
    ) -> Result<PartySnapshot, PartyError> {
        let party = self
            .parties
            .get_mut(&id.party_id)
            .ok_or(PartyError::UnknownParty)?;
        if party.reservation_id != Some(id) {
            return Err(PartyError::PartyChanged);
        }
        Self::update_dungeon_state(party, false)
    }

    fn update_dungeon_state(
        party: &mut PartySnapshot,
        in_dungeon: bool,
    ) -> Result<PartySnapshot, PartyError> {
        let revision = party
            .revision
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        party.dungeon_started = false;
        party.reservation_id = in_dungeon.then_some(PartyReservationId {
            party_id: party.party_id,
            reserved_at_revision: revision,
        });
        party.revision = revision;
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
        if self
            .parties
            .get(&party_id)
            .is_none_or(PartySnapshot::in_dungeon)
        {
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
        let revision = party
            .revision
            .checked_add(1)
            .ok_or(PartyError::IdExhausted)?;
        let mut member = member;
        member.online = true;
        party.members.push(member);
        party.revision = revision;
        self.party_by_player
            .insert(target_player_id, invitation.party_id);
        Ok(Some(party.clone()))
    }

    pub fn party_for(&self, player_id: i64) -> Option<PartySnapshot> {
        let party_id = self.party_by_player.get(&player_id)?;
        self.parties.get(party_id).cloned()
    }

    pub fn mark_online(&mut self, player_id: i64) {
        self.set_online(player_id, true);
    }

    pub fn set_online(&mut self, player_id: i64, online: bool) -> Option<PartySnapshot> {
        let party_id = *self.party_by_player.get(&player_id)?;
        let party = self.parties.get_mut(&party_id)?;
        let member = party
            .members
            .iter_mut()
            .find(|member| member.player_id == player_id)?;
        if member.online == online {
            return Some(party.clone());
        }
        let revision = party
            .revision
            .checked_add(1)
            .expect("party revision exhausted");
        member.online = online;
        party.revision = revision;
        let leadership_changed = !online && party.leader_player_id == player_id;
        if !online {
            let Some(next_leader) = party
                .members
                .iter()
                .find(|member| member.online)
                .map(|member| member.player_id)
            else {
                self.disband_party(party_id);
                return None;
            };
            if leadership_changed {
                party.leader_player_id = next_leader;
            }
        }
        let updated = party.clone();
        if leadership_changed {
            self.invitations
                .retain(|_, invitation| invitation.party_id != party_id);
        }
        Some(updated)
    }

    /// Preserve the member slot on a disconnect. A leader handoff is based on
    /// stable roster order, never on a later reconnect or a new session id.
    /// When everyone goes offline, the party dissolves. PartyState keeps the
    /// active dungeon record so the original run can still be settled.
    pub fn mark_offline(&mut self, player_id: i64) -> Option<PartySnapshot> {
        self.set_online(player_id, false)
    }

    pub fn has_offline_member(&self, party_id: u64) -> bool {
        self.parties
            .get(&party_id)
            .is_some_and(PartySnapshot::has_offline_member)
    }

    fn member(&self, player_id: i64) -> Option<&PartyMember> {
        let party_id = self.party_by_player.get(&player_id)?;
        self.parties
            .get(party_id)?
            .members
            .iter()
            .find(|member| member.player_id == player_id)
    }

    pub fn is_offline(&self, player_id: i64) -> bool {
        self.member(player_id).is_some_and(|member| !member.online)
    }

    pub fn is_online(&self, player_id: i64) -> bool {
        self.member(player_id).is_some_and(|member| member.online)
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
        let revision = party
            .revision
            .checked_add(1)
            .expect("party revision exhausted");
        let was_captain = party.leader_player_id == player_id;
        party.members.retain(|member| member.player_id != player_id);
        party.revision = revision;
        let Some(next_leader) = party
            .members
            .iter()
            .find(|member| member.online)
            .map(|member| member.player_id)
        else {
            self.disband_party(party_id);
            return Some(PartyRemoval {
                party_id,
                revision,
                removed_player_id: player_id,
                previous_member_ids,
                remaining: None,
            });
        };
        if was_captain {
            party.leader_player_id = next_leader;
        }
        let remaining = party.clone();
        if was_captain {
            self.invitations
                .retain(|_, invitation| invitation.party_id != party_id);
        }
        Some(PartyRemoval {
            party_id,
            revision,
            removed_player_id: player_id,
            previous_member_ids,
            remaining: Some(remaining),
        })
    }

    pub fn clear(&mut self) {
        self.parties.clear();
        self.party_by_player.clear();
        self.invitations.clear();
        self.join_requests.clear();
    }

    fn disband_party(&mut self, party_id: u64) {
        self.parties.remove(&party_id);
        self.party_by_player
            .retain(|_, current| *current != party_id);
        self.invitations
            .retain(|_, invitation| invitation.party_id != party_id);
        self.join_requests
            .retain(|(current, _), _| *current != party_id);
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

pub(crate) struct PartyState {
    pub(crate) party_authority: Mutex<PartyAuthority>,
    pub(crate) party_dungeons: Mutex<HashMap<u32, PartyDungeonRecord>>,
    pub(crate) party_dungeon_member_status: Mutex<HashMap<(u32, u32), PartyDungeonMemberStatus>>,
    party_battle_route_attempts: Mutex<HashMap<(u32, u32), u32>>,
    party_recovery_tasks: Mutex<HashSet<u32>>,
    party_dungeon_counter: AtomicU64,
}

pub(crate) struct PartyRouteAttemptsGuard<'a> {
    attempts: MutexGuard<'a, HashMap<(u32, u32), u32>>,
}

impl PartyRouteAttemptsGuard<'_> {
    pub(crate) fn instance_for(&self, battle_id: u32, session_id: u32) -> Option<&u32> {
        self.attempts.get(&(battle_id, session_id))
    }

    pub(crate) fn record_initial_bindings(
        &mut self,
        record: &PartyDungeonRecord,
        sessions: &[u32],
    ) {
        for session_id in sessions {
            self.attempts
                .insert((record.battle_id, *session_id), record.battle_instance_id);
        }
    }
}

impl PartyState {
    pub(super) fn new(seed_init: u64) -> Self {
        Self {
            party_authority: Mutex::new(PartyAuthority::default()),
            party_dungeons: Mutex::new(HashMap::new()),
            party_dungeon_member_status: Mutex::new(HashMap::new()),
            party_battle_route_attempts: Mutex::new(HashMap::new()),
            party_recovery_tasks: Mutex::new(HashSet::new()),
            party_dungeon_counter: AtomicU64::new(seed_init.rotate_left(17).max(1)),
        }
    }

    pub(crate) fn next_party_dungeon_id(&self) -> u64 {
        loop {
            let id = self.party_dungeon_counter.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return id;
            }
        }
    }

    pub(crate) fn party_invitation_for(
        &self,
        target_player_id: i64,
        from_player_id: i64,
        now: Instant,
    ) -> Option<PendingPartyInvite> {
        self.party_authority
            .lock()
            .unwrap()
            .invitation_for(target_player_id, from_player_id, now)
    }

    pub(crate) fn party_for_player(&self, player_id: i64) -> Option<PartySnapshot> {
        self.party_authority.lock().unwrap().party_for(player_id)
    }

    pub(crate) fn party_has_offline_member(&self, party_id: u64) -> bool {
        self.party_authority
            .lock()
            .unwrap()
            .has_offline_member(party_id)
    }

    pub(crate) fn party_member_character_id(&self, player_id: i64) -> Option<i64> {
        self.party_authority
            .lock()
            .unwrap()
            .member(player_id)
            .map(|member| member.character_id)
    }

    pub(crate) fn browse_parties(&self) -> Vec<PartySnapshot> {
        self.party_authority.lock().unwrap().browse()
    }

    pub(crate) fn inspect_party(&self, party_id: u64) -> Option<PartySnapshot> {
        self.party_authority.lock().unwrap().inspect(party_id)
    }

    pub(crate) fn register_party_dungeon(
        &self,
        record: PartyDungeonRecord,
    ) -> Result<(), PartyError> {
        for member in &record.members {
            let attempt = member
                .enter_id
                .checked_add(1)
                .ok_or(PartyError::IdExhausted)?;
            if member.enter_id == 0 || member.return_enter_id != attempt {
                return Err(PartyError::InvalidMember);
            }
        }
        let battle_id = record.battle_id;
        let sessions: Vec<_> = record
            .members
            .iter()
            .map(|member| member.session_id)
            .collect();
        self.party_dungeons
            .lock()
            .unwrap()
            .insert(battle_id, record);
        let mut status = self.party_dungeon_member_status.lock().unwrap();
        for session_id in sessions {
            status.insert((battle_id, session_id), PartyDungeonMemberStatus::Active);
        }
        Ok(())
    }

    pub(crate) fn lock_route_attempts(&self) -> PartyRouteAttemptsGuard<'_> {
        PartyRouteAttemptsGuard {
            attempts: self.party_battle_route_attempts.lock().unwrap(),
        }
    }

    pub(crate) fn clear_party_battle_route_attempts(&self) {
        self.party_battle_route_attempts.lock().unwrap().clear();
    }

    pub(crate) fn mark_party_battle_route_attempt(
        &self,
        battle_id: u32,
        session_id: u32,
        battle_instance_id: u32,
    ) -> bool {
        let records = self.party_dungeons.lock().unwrap();
        let Some(record) = records.get(&battle_id) else {
            return false;
        };
        if record.battle_instance_id != battle_instance_id
            || !record
                .members
                .iter()
                .any(|member| member.session_id == session_id)
        {
            return false;
        }
        self.party_battle_route_attempts
            .lock()
            .unwrap()
            .insert((battle_id, session_id), battle_instance_id);
        true
    }

    pub(crate) fn clear_party_battle_route_attempt(
        &self,
        battle_id: u32,
        session_id: u32,
        battle_instance_id: u32,
    ) {
        let mut attempts = self.party_battle_route_attempts.lock().unwrap();
        if attempts.get(&(battle_id, session_id)) == Some(&battle_instance_id) {
            attempts.remove(&(battle_id, session_id));
        }
    }

    pub(crate) fn party_dungeon_for_party(&self, party_id: u64) -> Option<PartyDungeonRecord> {
        self.party_dungeons
            .lock()
            .unwrap()
            .values()
            .find(|record| record.reservation_id.party_id == party_id)
            .cloned()
    }

    pub(crate) fn party_dungeon_member_status(
        &self,
        battle_id: u32,
        session_id: u32,
    ) -> PartyDungeonMemberStatus {
        self.party_dungeon_member_status
            .lock()
            .unwrap()
            .get(&(battle_id, session_id))
            .copied()
            .unwrap_or(PartyDungeonMemberStatus::Active)
    }

    #[cfg(test)]
    pub(crate) fn take_party_dungeon(&self, battle_id: u32) -> Option<PartyDungeonRecord> {
        self.party_dungeons.lock().unwrap().remove(&battle_id)
    }

    pub(crate) fn clear_party_dungeon(&self, battle_id: u32) {
        self.party_dungeons.lock().unwrap().remove(&battle_id);
        self.party_dungeon_member_status
            .lock()
            .unwrap()
            .retain(|(current_battle_id, _), _| *current_battle_id != battle_id);
        self.party_battle_route_attempts
            .lock()
            .unwrap()
            .retain(|(current_battle_id, _), _| *current_battle_id != battle_id);
    }

    pub(crate) fn party_dungeon(&self, battle_id: u32) -> Option<PartyDungeonRecord> {
        self.party_dungeons.lock().unwrap().get(&battle_id).cloned()
    }

    pub(crate) fn party_join_request_for(
        &self,
        party_id: u64,
        requester_player_id: i64,
        now: Instant,
    ) -> Option<PendingPartyJoin> {
        self.party_authority
            .lock()
            .unwrap()
            .join_request_for(party_id, requester_player_id, now)
    }

    pub(crate) fn try_schedule_party_recovery(&self, battle_id: u32) -> bool {
        self.party_recovery_tasks.lock().unwrap().insert(battle_id)
    }

    pub(crate) fn finish_party_recovery(&self, battle_id: u32) {
        self.party_recovery_tasks.lock().unwrap().remove(&battle_id);
    }

    pub(crate) fn clear_party_recovery_tasks(&self) {
        self.party_recovery_tasks.lock().unwrap().clear();
    }

    #[cfg(test)]
    pub(crate) fn party_recovery_count(&self) -> usize {
        self.party_recovery_tasks.lock().unwrap().len()
    }

    pub(crate) fn party_recovery_pending(&self, battle_id: u32) -> bool {
        self.party_recovery_tasks
            .lock()
            .unwrap()
            .contains(&battle_id)
    }

    pub(crate) fn is_party_dungeon_battle(&self, active: &ActivePlayerBattle) -> bool {
        self.party_dungeons
            .lock()
            .unwrap()
            .get(&active.battle_id)
            .is_some_and(|record| record.battle_instance_id == active.battle_instance_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(player_id: i64) -> PartyMember {
        PartyMember {
            player_id,
            character_id: player_id + 1000,
            name: format!("player-{player_id}"),
            class_id: 1,
            profession_id: 1,
            level: 10,
            online: true,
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
    fn frozen_levels_publish_once_only_on_the_original_reservation() {
        let mut authority = PartyAuthority::default();
        let team = authority.create("Growth".into(), member(1)).unwrap();
        let first = authority.set_in_dungeon(team.party_id, 1, true).unwrap();
        let old = first.reservation_id.unwrap();
        authority.release_reservation(old).unwrap();
        let current = authority.set_in_dungeon(team.party_id, 1, true).unwrap();
        let id = current.reservation_id.unwrap();
        let mut frozen = current.members.clone();
        frozen[0].level += 1;
        assert!(authority.publish_roster(old, frozen.clone()).is_none());
        let mut changed = frozen.clone();
        changed[0].character_id += 1;
        assert!(authority.publish_roster(id, changed).is_none());
        assert_eq!(authority.inspect(team.party_id).unwrap(), current);
        let started = authority.publish_roster(id, frozen.clone()).unwrap();
        assert_eq!(started.members, frozen);
        assert_eq!(started.revision, current.revision + 1);
        assert_eq!(started.reservation_id, Some(id));
        frozen[0].level += 1;
        assert!(authority.publish_roster(id, frozen).is_none());
        assert_eq!(authority.inspect(team.party_id).unwrap(), started);
        assert_eq!(authority.release_reservation(id).unwrap().members, started.members);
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
        let reserved = authority.set_in_dungeon(party.party_id, 2, true).unwrap();
        assert!(reserved.in_dungeon());
        assert_eq!(reserved.revision, 4);
        let id = reserved.reservation_id.unwrap();
        assert_eq!(id.reserved_at_revision, reserved.revision);
        assert!(!reserved.summary().in_dungeon);
        assert!(!reserved.to_info().in_dungeon);

        let active = authority.publish_reservation(id).unwrap();
        assert_eq!(active.reservation_id, Some(id));
        assert_eq!(active.revision, reserved.revision + 1);
        assert!(active.in_dungeon());
        assert!(active.summary().in_dungeon);
        assert!(active.to_info().in_dungeon);
        assert!(authority.publish_reservation(id).is_none());
        assert_eq!(authority.inspect(party.party_id).as_ref(), Some(&active));

        let offline = authority.mark_offline(2).unwrap();
        assert_eq!(offline.leader_player_id, 1);
        assert_eq!(offline.revision, active.revision + 1);
        assert!(authority.is_offline(2));
        assert!(offline.in_dungeon());
        assert_eq!(offline.reservation_id, Some(id));
        assert!(offline.summary().in_dungeon);
        assert!(offline.to_info().in_dungeon);
        let (confirmed, changed) = authority
            .confirm_character(2, member(2).character_id, 7)
            .unwrap();
        assert!(changed);
        assert_eq!(confirmed.revision, offline.revision + 1);
        assert_eq!(confirmed.leader_player_id, 1);
        assert_eq!(confirmed.reservation_id, Some(id));
        assert!(confirmed.in_dungeon());
        assert!(confirmed.summary().in_dungeon);
        assert!(confirmed.to_info().in_dungeon);
        assert!(authority.is_online(2));
        assert!(!authority.has_offline_member(party.party_id));

        let released = authority.release_reservation(id).unwrap();
        assert_eq!(released.revision, confirmed.revision + 1);
        assert_eq!(released.reservation_id, None);
        assert!(!released.in_dungeon());
        assert!(!released.summary().in_dungeon);
        assert!(!released.to_info().in_dungeon);
    }

    #[test]
    fn captain_change_preserves_join_requests_and_dungeon_blocks_admission() {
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
            authority.join_request_for(party.party_id, 4, now),
            Some(pending)
        );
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
    fn pending_join_query_is_pure_sorted_and_does_not_restart_expiry() {
        let mut authority = PartyAuthority::default();
        let party = authority.create("Raiders".into(), member(1)).unwrap();
        let now = Instant::now();
        let expired = authority.request_join(party.party_id, 9, now).unwrap();
        let later = now + Duration::from_secs(5);
        let first = authority.request_join(party.party_id, 8, later).unwrap();
        let second = authority.request_join(party.party_id, 7, later).unwrap();
        let query_time = now + PARTY_INVITE_TTL;
        let before = authority.join_requests.clone();
        let read_only = &authority;
        assert_eq!(
            read_only.pending_join_requests(party.party_id, query_time),
            vec![first, second]
        );
        assert_eq!(authority.join_requests, before);
        assert_eq!(expired.remaining_ms(query_time), 0);
        assert_eq!(first.remaining_ms(query_time), 5_000);
        assert_eq!(
            first.remaining_ms(later + PARTY_INVITE_TTL - Duration::from_nanos(1)),
            1
        );
        assert!(
            authority
                .pending_join_requests(party.party_id, later + PARTY_INVITE_TTL)
                .is_empty()
        );
        assert_eq!(authority.join_requests, before);
    }

    #[test]
    fn successor_approves_original_join_id_after_manual_or_automatic_handoff() {
        for automatic in [false, true] {
            let mut authority = PartyAuthority::default();
            let party = authority.create("Raiders".into(), member(1)).unwrap();
            let now = Instant::now();
            authority.invite(1, 2, now).unwrap();
            authority
                .respond(2, 1, party.party_id, true, member(2), now)
                .unwrap();
            let request = authority.request_join(party.party_id, 3, now).unwrap();
            if automatic {
                authority.remove_member(1).unwrap();
            } else {
                authority.transfer_captain(party.party_id, 1, 2).unwrap();
            }
            let later = now + Duration::from_secs(12);
            assert_eq!(
                authority.pending_join_requests(party.party_id, later),
                vec![request]
            );
            assert_eq!(request.remaining_ms(later), 18_000);
            assert_eq!(
                authority.respond_join_request(request, 1, true, member(3), later),
                Err(PartyError::NotCaptain)
            );
            let joined = authority
                .respond_join_request(request, 2, true, member(3), later)
                .unwrap()
                .unwrap();
            assert_eq!(joined.members.last().unwrap().player_id, 3);
            assert_eq!(
                authority.respond_join_request(request, 2, true, member(3), later),
                Err(PartyError::NoJoinRequest)
            );
        }
    }

    #[test]
    fn disconnect_hands_captaincy_to_first_online_slot_and_reconnect_does_not_reclaim() {
        let mut authority = PartyAuthority::default();
        let now = Instant::now();
        let mut captain = member(1);
        captain.name = "Captain".into();
        captain.class_id = 3;
        captain.profession_id = 7;
        captain.character_id = 1001;
        let party = authority.create("Slots".into(), captain.clone()).unwrap();
        authority.invite(1, 2, now).unwrap();
        let party = authority
            .respond(2, 1, party.party_id, true, member(2), now)
            .unwrap()
            .unwrap();
        authority.invite(1, 3, now).unwrap();
        let party = authority
            .respond(3, 1, party.party_id, true, member(3), now)
            .unwrap()
            .unwrap();
        let offline = authority.mark_offline(1).unwrap();
        assert_eq!(offline.leader_player_id, 2);
        assert_eq!(offline.revision, party.revision + 1);
        assert_eq!(
            offline
                .members
                .iter()
                .map(|member| member.player_id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(offline.member_info()[0].slot, 0);
        assert!(!offline.member_info()[0].online);
        assert_eq!(offline.member_info()[0].name, "Captain");
        assert_eq!(offline.member_info()[0].class_id, 3);
        assert_eq!(offline.member_info()[0].profession_id, 7);
        assert_eq!(offline.members[0].character_id, 1001);
        assert_eq!(offline.members[0].profession_id, 7);
        let mut offline_captain = captain.clone();
        offline_captain.online = false;
        assert_eq!(offline.members[0], offline_captain);
        assert!(authority.is_offline(1));
        assert!(!authority.is_online(1));
        assert!(authority.has_offline_member(party.party_id));
        assert_eq!(authority.mark_offline(1), Some(offline.clone()));
        assert_eq!(
            authority.set_in_dungeon(party.party_id, 2, true),
            Err(PartyError::PartyChanged)
        );
        let before_reconnect_revision = offline.revision;
        let reconnected = authority.set_online(1, true).unwrap();
        assert!(reconnected.revision > before_reconnect_revision);
        assert_eq!(reconnected.leader_player_id, 2);
        assert_eq!(reconnected.members[0].character_id, 1001);
        assert!(reconnected.members[0].online);
        assert_eq!(reconnected.members[0], captain);
        assert!(!reconnected.member_info()[0].captain);
        assert!(authority.is_online(1));
        assert!(!authority.is_offline(1));
        assert!(!authority.has_offline_member(party.party_id));

        let invitation = authority.invite(2, 4, now).unwrap();
        let another_offline = authority.mark_offline(3).unwrap();
        assert_eq!(another_offline.leader_player_id, 2);
        assert_eq!(another_offline.revision, reconnected.revision + 1);
        assert_eq!(another_offline.members[0], captain);
        assert!(!another_offline.member_info()[0].captain);
        assert!(another_offline.member_info()[1].captain);
        assert!(!another_offline.members[2].online);
        assert_eq!(authority.mark_offline(3), Some(another_offline));
        assert_eq!(authority.invitation_for(4, 2, now), Some(invitation));
    }

    #[test]
    fn captain_disconnect_skips_offline_slots_in_stable_roster_order() {
        let mut authority = PartyAuthority::default();
        let party = authority.create("Slots".into(), member(1)).unwrap();
        let now = Instant::now();
        for player_id in [4, 3, 2] {
            authority.invite(1, player_id, now).unwrap();
            authority
                .respond(player_id, 1, party.party_id, true, member(player_id), now)
                .unwrap();
        }
        authority.mark_offline(4).unwrap();
        let offline = authority.mark_offline(1).unwrap();
        assert_eq!(offline.leader_player_id, 3);
        assert_eq!(
            offline
                .members
                .iter()
                .map(|member| (member.player_id, member.online))
                .collect::<Vec<_>>(),
            vec![(1, false), (4, false), (3, true), (2, true)]
        );
        assert_eq!(offline.member_info()[2].slot, 2);
        assert!(offline.member_info()[2].captain);
    }

    #[test]
    fn manual_captain_transfer_survives_noncaptain_disconnect_and_leave() {
        let mut authority = PartyAuthority::default();
        let party = authority.create("Transfer".into(), member(1)).unwrap();
        let now = Instant::now();
        for player_id in [2, 3] {
            authority.invite(1, player_id, now).unwrap();
            authority
                .respond(player_id, 1, party.party_id, true, member(player_id), now)
                .unwrap();
        }
        let transferred = authority.transfer_captain(party.party_id, 1, 3).unwrap();
        let offline = authority.mark_offline(2).unwrap();
        assert_eq!(offline.leader_player_id, 3);
        assert_eq!(offline.revision, transferred.revision + 1);
        assert!(offline.member_info()[2].captain);
        assert!(!offline.member_info()[0].captain);
        assert_eq!(authority.mark_offline(2), Some(offline.clone()));

        let removal = authority.remove_member(2).unwrap();
        assert_eq!(removal.revision, offline.revision + 1);
        assert!(!authority.is_online(2));
        assert!(!authority.is_offline(2));
        assert!(!authority.has_offline_member(party.party_id));
        let remaining = removal.remaining.unwrap();
        assert_eq!(remaining.revision, removal.revision);
        assert_eq!(remaining.leader_player_id, 3);
        assert_eq!(
            remaining
                .members
                .iter()
                .map(|member| member.player_id)
                .collect::<Vec<_>>(),
            vec![1, 3]
        );
    }

    #[test]
    fn captain_transfer_rejects_offline_member_without_mutating_party() {
        let mut authority = PartyAuthority::default();
        let party = authority.create("Transfer".into(), member(1)).unwrap();
        let now = Instant::now();
        authority.invite(1, 2, now).unwrap();
        authority
            .respond(2, 1, party.party_id, true, member(2), now)
            .unwrap();
        let offline = authority.mark_offline(2).unwrap();
        let invitation = authority.invite(1, 3, now).unwrap();
        assert_eq!(
            authority.transfer_captain(party.party_id, 1, 2),
            Err(PartyError::InvalidTarget)
        );
        assert_eq!(authority.inspect(party.party_id), Some(offline));
        assert_eq!(authority.invitation_for(3, 1, now), Some(invitation));
    }

    #[test]
    fn last_online_disconnect_disbands_and_explicit_leave_removes_slot() {
        let now = Instant::now();
        let mut authority = PartyAuthority::default();
        let party = authority.create("Slots".into(), member(1)).unwrap();
        authority.invite(1, 2, now).unwrap();
        authority
            .respond(2, 1, party.party_id, true, member(2), now)
            .unwrap();
        authority.mark_offline(1).unwrap();
        authority.invite(2, 3, now).unwrap();
        authority.request_join(party.party_id, 4, now).unwrap();
        assert_eq!(authority.mark_offline(2), None);
        assert_eq!(authority.mark_offline(2), None);
        assert!(authority.inspect(party.party_id).is_none());
        assert!(authority.party_for(1).is_none());
        assert!(authority.party_for(2).is_none());
        assert!(!authority.is_offline(1));
        assert!(!authority.is_offline(2));
        assert!(!authority.is_online(1));
        assert!(!authority.is_online(2));
        assert!(authority.invitation_for(3, 2, now).is_none());
        assert!(authority.join_request_for(party.party_id, 4, now).is_none());

        let mut authority = PartyAuthority::default();
        let party = authority.create("Explicit".into(), member(1)).unwrap();
        authority.invite(1, 2, now).unwrap();
        authority
            .respond(2, 1, party.party_id, true, member(2), now)
            .unwrap();
        let removal = authority.remove_member(1).unwrap();
        let remaining = removal.remaining.unwrap();
        assert_eq!(
            remaining
                .members
                .iter()
                .map(|member| member.player_id)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(remaining.leader_player_id, 2);
        assert!(authority.party_for(1).is_none());
    }

    #[test]
    fn removing_last_online_member_disbands_retained_offline_slots() {
        for in_dungeon in [false, true] {
            let mut authority = PartyAuthority::default();
            let party = authority.create("Removal".into(), member(1)).unwrap();
            let now = Instant::now();
            for player_id in [2, 3] {
                authority.invite(1, player_id, now).unwrap();
                authority
                    .respond(player_id, 1, party.party_id, true, member(player_id), now)
                    .unwrap();
            }
            if in_dungeon {
                authority.set_in_dungeon(party.party_id, 1, true).unwrap();
            }
            authority.mark_offline(1).unwrap();
            let last_online = authority.mark_offline(3).unwrap();
            assert_eq!(last_online.leader_player_id, 2);
            assert_eq!(last_online.in_dungeon(), in_dungeon);
            assert_eq!(
                last_online
                    .members
                    .iter()
                    .map(|member| member.online)
                    .collect::<Vec<_>>(),
                vec![false, true, false]
            );

            let removal = authority.remove_member(2).unwrap();
            assert_eq!(removal.party_id, party.party_id);
            assert_eq!(removal.removed_player_id, 2);
            assert_eq!(removal.previous_member_ids, vec![1, 2, 3]);
            assert_eq!(removal.revision, last_online.revision + 1);
            assert!(removal.remaining.is_none());
            assert!(authority.inspect(party.party_id).is_none());
            for player_id in [1, 2, 3] {
                assert!(authority.party_for(player_id).is_none());
                assert!(!authority.is_offline(player_id));
                assert!(!authority.is_online(player_id));
            }
            assert_eq!(authority.remove_member(2), None);
            assert_eq!(authority.set_online(1, true), None);
        }
    }

    #[test]
    fn party_return_can_release_dungeon_state_without_dropping_offline_roster_slot() {
        let mut authority = PartyAuthority::default();
        let party = authority.create("Return".into(), member(1)).unwrap();
        let now = Instant::now();
        authority.invite(1, 2, now).unwrap();
        authority
            .respond(2, 1, party.party_id, true, member(2), now)
            .unwrap();
        let request = authority.request_join(party.party_id, 4, now).unwrap();
        authority.set_in_dungeon(party.party_id, 1, true).unwrap();
        let returning = authority.mark_offline(1).unwrap();
        assert_eq!(returning.leader_player_id, 2);
        assert_eq!(authority.invite(2, 3, now), Err(PartyError::PartyChanged));
        assert_eq!(
            authority.respond_join_request(request, 2, true, member(4), now),
            Err(PartyError::PartyChanged)
        );
        let returned = authority.set_in_dungeon(party.party_id, 2, false).unwrap();
        assert!(!returned.in_dungeon());
        assert_eq!(returned.members.len(), 2);
        assert_eq!(returned.members[0].player_id, 1);
        assert!(!returned.members[0].online);

        let later = now + Duration::from_secs(12);
        authority.invite(2, 3, later).unwrap();
        let recruited = authority
            .respond(3, 2, party.party_id, true, member(3), later)
            .unwrap()
            .unwrap();
        assert_eq!(recruited.revision, returned.revision + 1);
        assert_eq!(recruited.members.len(), 3);
        assert_eq!(
            authority.pending_join_requests(party.party_id, later),
            vec![request]
        );
        assert_eq!(request.remaining_ms(later), 18_000);
        let full = authority
            .respond_join_request(request, 2, true, member(4), later)
            .unwrap()
            .unwrap();
        assert_eq!(full.revision, recruited.revision + 1);
        assert_eq!(full.members.len(), PARTY_MEMBER_LIMIT);
        assert_eq!(
            full.members
                .iter()
                .map(|member| (member.player_id, member.online))
                .collect::<Vec<_>>(),
            vec![(1, false), (2, true), (3, true), (4, true)]
        );
        assert_eq!(authority.invite(2, 5, later), Err(PartyError::PartyFull));
        assert_eq!(
            authority.request_join(party.party_id, 5, later),
            Err(PartyError::PartyFull)
        );
        assert_eq!(
            authority.set_in_dungeon(party.party_id, 2, true),
            Err(PartyError::PartyChanged)
        );
        assert_eq!(authority.inspect(party.party_id), Some(full));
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
