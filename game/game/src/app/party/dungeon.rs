use std::time::Duration;

use protocol::game::*;
use protocol::message_map::MessageType;
use tracing::warn;

use super::mapping::{dungeon_error, party_error_code, party_error_message};
use crate::account::{AccountPermit, TransitionGuard};
use crate::app::battle_spec::battle_player_spec;
use crate::domain::party::{PARTY_MEMBER_LIMIT, PartySnapshot};
use crate::game_shared::town_snapshot::DungeonScene;
use crate::player::{PlayerSessionDelegate, SelectionPin};
use crate::tables::{CopyId, RoomId};

mod opening;
pub(crate) use opening::{Accepted as OpeningAccepted, TrustedOpening};

#[cfg(test)]
mod handoff_tests;

impl PlayerSessionDelegate {
    pub(crate) async fn handle_party_enter_dungeon(
        &self,
        req: PartyEnterDungeonReq,
        permit: &mut Option<AccountPermit>,
    ) -> PartyEnterDungeonResp {
        let error = |code, message: &str| dungeon_error(&req, code, message);
        let Some(captain_id) = self.account_id() else {
            return error(401, "please login first");
        };
        let Some(party) = self.shared.domain.party.party_for_player(captain_id) else {
            return error(404, "party not found");
        };
        if party.leader_player_id != captain_id {
            return error(403, "captain authorization required");
        }
        if party.in_dungeon() {
            return error(409, "party is already in a dungeon");
        }
        if req.copy_id <= 0 || req.room_id <= 0 {
            return error(400, "invalid dungeon selection");
        }
        if party.members.is_empty() || party.members.len() > PARTY_MEMBER_LIMIT {
            return error(409, "party size is not valid for dungeon entry");
        }
        if self
            .shared
            .domain
            .party
            .party_has_offline_member(party.party_id)
        {
            return error(409, "party has an offline member");
        }
        if !self
            .shared
            .tables
            .allows_party_dungeon(CopyId(req.copy_id), RoomId(req.room_id))
        {
            return error(400, "invalid dungeon selection");
        }
        // No Town query, local reservation, id allocation or Battle bind for a
        // personal opening without an approved admission and consumption path.
        let personal = match opening::route(self, &party, &req).await {
            Ok(route) => route,
            Err((code, message)) => return error(code, message),
        };
        let mut pins = match opening::capture_roster(self, &party) {
            Ok(pins) => pins,
            Err((code, message)) => return error(code, message),
        };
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
        let Some(_guard): Option<TransitionGuard<'_>> =
            self.shared.account.try_begin_transition(&sessions)
        else {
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
            Ok(snapshot) => snapshot,
            Err(_) => return error(409, "town presence unavailable"),
        };
        let Some(town) =
            DungeonScene::parse(&town_snapshot, party.members.iter().map(|m| m.player_id))
        else {
            return error(409, "incomplete town return state");
        };
        // All original seats are pinned before the first Town await. Only a
        // verified growth CAS may replace an Arc while preparing the new room.
        if personal.is_none() && self.shared.mainline_authority().is_some() {
            for (slot, pin) in pins.iter_mut().enumerate() {
                let id = pin.owner;
                let member = &party.members[slot];
                if id.character_id != member.character_id || pin.selected.character.class_id != member.class_id
                    || pin.selected.character.profession_id != member.profession_id
                {
                    return error(409, "party member character or profession changed");
                }
                if self.refresh_growth(pin, |latest| {
                    battle_player_spec(&self.shared.tables, id.session_id, id.player_id, latest, slot as i32, 2).ok()
                }).await.is_none() {
                    return error(409, "party member growth could not be verified");
                }
            }
        }
        if self.shared.mainline_authority().is_some() && !self.pins_live(&pins) {
            return error(409, "party member selection changed");
        }
        if let Some(route) = &personal
            && let Err((code, message)) = route.before_reservation(self, &party)
        {
            return error(code, message);
        }
        let party_dungeon_id = self.shared.domain.party.next_party_dungeon_id();
        let reservation = match self.shared.reserve_party_dungeon(&party, &presence) {
            Ok(party) => party,
            Err(reason) => return error(party_error_code(reason), party_error_message(reason)),
        };
        let prepare = async {
            if let Err((code, message)) = opening::check_selections(self, &party) {
                return Err(error(code, message));
            }
            if !self.pins_live(&pins) {
                return Err(error(409, "party member selection changed"));
            }
            let mut players = Vec::with_capacity(party.members.len());
            let mut return_members = Vec::with_capacity(party.members.len());
            for (slot, member) in party.members.iter().enumerate() {
                let session_id = self
                    .shared
                    .account
                    .session_for_player(member.player_id)
                    .filter(|sid| presence.participants.contains(&(member.player_id, *sid)))
                    .ok_or_else(|| error(409, "party member session changed"))?;
                let pin = &pins[slot];
                if pin.owner.session_id != session_id {
                    return Err(error(409, "party member session changed"));
                }
                let character = &pin.selected;
                if opening::pending(character) {
                    return Err(error(409, opening::PENDING));
                }
                if character.character.character_id != member.character_id
                    || character.character.class_id != member.class_id
                    || character.character.profession_id != member.profession_id
                {
                    return Err(error(409, "party member character or profession changed"));
                }
                // Town 只确认在场和回程位置，外观可能落后于已提交的选择。
                let movement = town.movement(member.player_id).ok_or_else(|| {
                    error(406, "party member is no longer in the same town scene")
                })?;
                let spec = battle_player_spec(
                    &self.shared.tables,
                    session_id,
                    member.player_id,
                    character,
                    slot as i32,
                    2,
                )
                .map_err(|message| error(400, &message))?;
                players.push(spec);
                let enter_id = town
                    .latest(member.player_id)
                    .ok_or_else(|| error(406, "party member scene state is missing"))?;
                let standing_return = if party.members.len() == 1 {
                    self.shared.freeze_solo_standing_return(
                        &self.identity,
                        pin.owner,
                        presence.town_instance_id,
                        &town_snapshot,
                    ).map_err(|_| error(409, "town standing entry changed"))?
                } else {
                    None
                };
                return_members.push(crate::domain::party::PartyDungeonMemberReturn {
                    player_id: member.player_id,
                    session_id,
                    town_instance_id: presence.town_instance_id,
                    enter_id,
                    return_enter_id: 0,
                    standing_return,
                    scene: town.scene.clone(),
                    movement,
                });
            }
            let battle_id = self.allocate_dungeon_battle_id()
                .await
                .map_err(|err| error(-1, &format!("allocate battle id failed: {err}")))?;
            Ok((players, return_members, battle_id))
        };
        let (players, return_members, battle_id) = match prepare.await {
            Ok(inputs) => inputs,
            Err(response) => {
                self.finish_party_dungeon_reservation(&reservation);
                return response;
            }
        };
        self.start_dungeon_with(
            req,
            reservation,
            return_members,
            players,
            battle_id,
            party_dungeon_id,
            Duration::from_secs(10),
            permit,
            pins,
            personal.map(|route| (route, presence)),
        )
        .await
    }

    async fn allocate_dungeon_battle_id(&self) -> Result<u32, sqlx::Error> {
        #[cfg(test)]
        if let Some(id) = self.shared.personal_opening().and_then(|port| port.fixture_battle_id()) {
            return Ok(id);
        }
        self.shared.next_battle_id().await
    }

    #[cfg(test)]
    pub(super) async fn start_party_dungeon(
        &self,
        req: PartyEnterDungeonReq,
        reservation: PartySnapshot,
        return_members: Vec<crate::domain::party::PartyDungeonMemberReturn>,
        players: Vec<protocol::types::BattlePlayerSpec>,
        battle_id: u32,
        party_dungeon_id: u64,
        rpc_timeout: Duration,
        permit: &mut Option<AccountPermit>,
    ) -> PartyEnterDungeonResp {
        let pins = opening::capture_roster(self, &reservation).unwrap();
        self.start_dungeon_with(req, reservation, return_members, players, battle_id,
            party_dungeon_id, rpc_timeout, permit, pins, None).await
    }

    // The caller holds every member's transition guard across this entire operation.
    async fn start_dungeon_with(
        &self,
        req: PartyEnterDungeonReq,
        reservation: PartySnapshot,
        mut return_members: Vec<crate::domain::party::PartyDungeonMemberReturn>,
        players: Vec<protocol::types::BattlePlayerSpec>,
        battle_id: u32,
        party_dungeon_id: u64,
        rpc_timeout: Duration,
        permit: &mut Option<AccountPermit>,
        pins: Vec<SelectionPin>,
        personal: Option<(opening::PersonalRoute<'_>, crate::domain::party::PartyPresence)>,
    ) -> PartyEnterDungeonResp {
        let party = &reservation;
        let error = |code, message: &str| dungeon_error(&req, code, message);
        let checked = match &personal {
            Some((route, presence)) => route.check_prepared(self, party, presence, &req, &players),
            None => opening::ordinary_entry(self, party, &req),
        };
        if let Err((code, message)) = checked {
            self.finish_party_dungeon_reservation(&reservation);
            return error(code, message);
        }
        if !self.pins_live(&pins) || players.len() != party.members.len() || return_members.len() != party.members.len() {
            self.finish_party_dungeon_reservation(&reservation);
            return error(409, "party roster changed during dungeon entry");
        }
        let return_ids = return_members.iter_mut().try_for_each(|member| {
            if member.enter_id == 0 {
                return Err((400, "invalid town entry id"));
            }
            member.return_enter_id = member
                .enter_id
                .checked_add(1)
                .ok_or((409, "town entry id exhausted"))?;
            Ok(())
        });
        if let Err((code, message)) = return_ids {
            self.finish_party_dungeon_reservation(&reservation);
            return error(code, message);
        }
        let captain = return_members
            .iter()
            .find(|member| member.player_id == party.leader_player_id)
            .expect("reserved party contains captain");
        // Preselection is a real bind, including when its reply is lost. No create is
        // sent until the gateway has supplied one validated concrete destination.
        let mut attempted = vec![captain.clone()];
        let enrollment_epoch = self.shared.domain.battle.battle_enrollment_epoch();
        let enrollment = self
            .bind_party_battle(captain.session_id, -1, rpc_timeout)
            .await
            .map_err(|()| "battle destination selection failed")
            .and_then(|destination| {
                let record = crate::domain::party::PartyDungeonRecord {
                    reservation_id: party.reservation_id.unwrap(),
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
                    return Err("battle destination changed during selection");
                }
                Ok(record)
            });
        let record = match enrollment {
            Ok(record) => record,
            Err(message) => {
                drop(permit.take());
                self.shared
                    .unbind_party_battle(None, captain, rpc_timeout)
                    .await;
                self.finish_party_dungeon_reservation(&reservation);
                return error(503, message);
            }
        };
        // 登记后即使立刻失去运行归属，也只能由运行回滚或恢复任务清理。
        let destination = record.battle_instance_id;
        if !self.shared.party_entry_active(&record) {
            return error(503, "battle destination went offline");
        }
        let creation = match opening::check_selections(self, party) {
            Err(reason) => Err(reason),
            Ok(()) if !self.pins_live(&pins)
                || self.shared.domain.party.inspect_party(party.party_id).as_ref() != Some(party) =>
                Err((409, "party or selection changed before battle creation")),
            Ok(()) => match personal {
                Some((route, presence)) => route.consume(
                    self, party, &presence, &record, enrollment_epoch, rpc_timeout,
                ).await,
                None => {
                    let create = MessageType::BattleInternalBattleCreateReq(opening::create_request(
                        &self.shared, &record, players.clone(),
                    ));
                    let created = self.shared.request_party_battle_timeout(&record, create, rpc_timeout).await;
                    match created {
                        Ok(MessageType::BattleInternalBattleCreateResp(resp))
                            if resp.code == 0 && resp.battle_id == battle_id
                                && resp.battle_instance_id == destination => Ok(opening::CreateAttempt::Confirmed),
                        _ => Ok(opening::CreateAttempt::Unconfirmed),
                    }
                }
            },
        };
        match creation {
            Ok(opening::CreateAttempt::Confirmed) => {}
            Ok(opening::CreateAttempt::Unconfirmed) => {
                self.rollback_party_dungeon(&record, &attempted, false, rpc_timeout, permit)
                    .await;
                return error(503, "battle creation was not confirmed");
            }
            Err((code, message)) => {
                // No Create was sent. Undo only our preselection and reservation;
                // this says nothing about durable admission or occupancy.
                drop(permit.take());
                self.shared
                    .rollback_cancelled_party_entry(&record, &attempted, false, rpc_timeout)
                    .await;
                return error(code, message);
            }
        }
        if !self.pins_live(&pins) || !self.shared.commit_party_entry_players(&reservation, &record)
        {
            self.rollback_party_dungeon(&record, &attempted, false, rpc_timeout, permit)
                .await;
            return error(409, "party changed during dungeon entry");
        }
        for (slot, member) in return_members.iter().enumerate() {
            if self.shared.account.session_for_player(member.player_id) != Some(member.session_id)
                || !self.shared.party_entry_active(&record)
                || self
                    .shared
                    .domain
                    .party
                    .inspect_party(party.party_id)
                    .as_ref()
                    != Some(&reservation)
            {
                self.rollback_party_dungeon(&record, &attempted, false, rpc_timeout, permit)
                    .await;
                return error(409, "party changed during dungeon entry");
            }
            if member.session_id != captain.session_id {
                #[cfg(test)]
                handoff_tests::before_member_mark(&self.shared, &record, slot).await;
                attempted.push(member.clone());
                if !self
                    .shared
                    .try_mark_party_battle_route_attempt(&record, member.session_id)
                {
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
            if !self
                .shared
                .commit_party_entry_route(&reservation, &record, slot)
            {
                self.rollback_party_dungeon(&record, &attempted, false, rpc_timeout, permit)
                    .await;
                return error(409, "party battle bind ownership changed");
            }
        }
        for member in &return_members {
            if self.shared.account.session_for_player(member.player_id) != Some(member.session_id)
                || !self.shared.party_entry_active(&record)
                || self
                    .shared
                    .domain
                    .party
                    .inspect_party(party.party_id)
                    .as_ref()
                    != Some(&reservation)
                || !self
                    .shared
                    .leave_town_for_party_dungeon(member.session_id, member.standing_return)
                    .await
            {
                self.rollback_party_dungeon(&record, &attempted, true, rpc_timeout, permit)
                    .await;
                return error(-1, "failed to move party into battle");
            }
            self.shared
                .domain
                .town
                .clear_town_session(member.session_id);
        }
        let Some(started) = self.shared.publish_party_dungeon_start(&reservation, &record, &players, &pins) else {
            self.rollback_party_dungeon(&record, &attempted, true, rpc_timeout, permit)
                .await;
            return error(409, "party changed during dungeon entry");
        };
        let roster = started.member_info();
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

    pub(super) async fn rollback_party_dungeon(
        &self,
        record: &crate::domain::party::PartyDungeonRecord,
        attempted: &[crate::domain::party::PartyDungeonMemberReturn],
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

    fn finish_party_dungeon_reservation(&self, reservation: &PartySnapshot) {
        let id = reservation
            .reservation_id
            .expect("reserved party has an owner");
        // The party may have dissolved or moved on while preselection was outstanding.
        let _ = self.shared.release_party_reservation(id);
    }

    pub(super) async fn bind_party_battle(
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
}
