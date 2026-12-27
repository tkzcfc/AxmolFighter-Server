use super::GameShared;
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonMemberStatus, PartyDungeonRecord,
};
use crate::domain::town::TownSessionState;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::message_map::MessageType;
use std::collections::HashMap;
use std::time::Duration;

use protocol::town_internal::{TownEnterSceneReq, TownScenePlayersResp, TownUpdateAppearanceReq};
use protocol::types::TownAppearance;

enum ReturnPresence {
    NeedsEnter,
    Accepted(TownScenePlayersResp),
}

impl GameShared {
    pub(super) async fn return_party_dungeon_timeout(
        &self,
        mut record: PartyDungeonRecord,
        battle_sessions: &[u32],
        rpc_timeout: Duration,
        finish_party: bool,
    ) {
        record
            .members
            .retain(|m| battle_sessions.contains(&m.session_id));
        self.restore_party_members(record, rpc_timeout, finish_party, None)
            .await;
    }

    pub(super) async fn restore_cancelled_party_entry(&self, record: &PartyDungeonRecord) {
        self.restore_party_members(record.clone(), Duration::from_secs(10), true, Some(record))
            .await;
    }

    async fn restore_party_members(
        &self,
        mut record: PartyDungeonRecord,
        rpc_timeout: Duration,
        finish_party: bool,
        entry: Option<&PartyDungeonRecord>,
    ) {
        let mut bindings = HashMap::new();
        let mut appearances = HashMap::new();
        let mut epoch = self.domain.town.town_service_epoch();
        loop {
            if entry.is_some_and(|run| !self.party_entry_active(run)) {
                return;
            }
            let current = self.domain.town.town_service_epoch();
            if epoch != current {
                bindings.clear();
                epoch = current;
            }
            let battle_id = record.battle_id;
            record.members.retain(|m| {
                self.account.session_for_player(m.player_id) == Some(m.session_id)
                    && self
                        .domain
                        .party
                        .party_dungeon_member_status(battle_id, m.session_id)
                        != PartyDungeonMemberStatus::Returned
            });
            let mut ready = true;
            for member in &mut record.members {
                let sid = member.session_id;
                let original = self
                    .domain
                    .town
                    .town_sessions
                    .lock()
                    .unwrap()
                    .get(&sid)
                    .copied();
                if original.is_some() && bindings.get(&sid).copied() == original {
                    continue;
                }
                if let Some(binding) = self
                    .prepare_party_return(
                        battle_id,
                        member,
                        epoch,
                        original,
                        rpc_timeout,
                        appearances.entry(sid).or_default(),
                    )
                    .await
                {
                    bindings.insert(sid, binding);
                } else {
                    ready = false;
                }
            }

            // Only a fresh, post-batch AOI query may supply the published roster.
            let mut snapshots = HashMap::new();
            if ready {
                for member in &mut record.members {
                    if self.account.session_for_player(member.player_id) != Some(member.session_id)
                    {
                        continue;
                    }
                    if self.domain.town.town_service_epoch() != epoch {
                        ready = false;
                        break;
                    }
                    match self.return_presence(battle_id, member, rpc_timeout).await {
                        Some(ReturnPresence::Accepted(snapshot)) => {
                            snapshots.insert(member.session_id, snapshot);
                        }
                        Some(ReturnPresence::NeedsEnter) => {
                            bindings.remove(&member.session_id);
                            ready = false;
                        }
                        None => ready = false,
                    }
                }
            }
            if entry.is_some_and(|run| !self.party_entry_active(run)) {
                return;
            }
            if ready
                && self.publish_party_return(&record, epoch, &bindings, snapshots, finish_party)
            {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    // Unavailable evidence must never trigger a speculative enter.
    async fn return_presence(
        &self,
        battle_id: u32,
        member: &mut PartyDungeonMemberReturn,
        timeout: Duration,
    ) -> Option<ReturnPresence> {
        let snapshot = self
            .query_town_presence_timeout(
                member.session_id,
                member.player_id,
                member.town_instance_id,
                true,
                timeout,
            )
            .await
            .ok()?;
        if snapshot.code != 0
            || snapshot.player_ids.len() != snapshot.enter_ids.len()
            || snapshot.player_ids.len() != snapshot.accepted_enter_ids.len()
        {
            return None;
        }
        let mut matches = snapshot
            .player_ids
            .iter()
            .enumerate()
            .filter(|(_, id)| **id == member.player_id);
        let (index, _) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let latest = snapshot.enter_ids[index];
        if latest == member.return_enter_id
            && snapshot.accepted_enter_ids[index] == latest
            && snapshot.scene.as_ref() == Some(&member.scene)
        {
            return Some(ReturnPresence::Accepted(snapshot));
        }
        // A rejected attempt also consumes its ID. Retain the successor through
        // timeouts and Town restarts even if the next snapshot has a lower mark.
        if latest >= member.return_enter_id {
            let next = latest.checked_add(1)?;
            member.return_enter_id = next;
            let mut records = self.domain.party.party_dungeons.lock().unwrap();
            if let Some(stored) = records.get_mut(&battle_id)
                && let Some(entry) = stored
                    .members
                    .iter_mut()
                    .find(|m| m.player_id == member.player_id && m.session_id == member.session_id)
            {
                entry.return_enter_id = entry.return_enter_id.max(next);
                member.return_enter_id = entry.return_enter_id;
            }
        }
        Some(ReturnPresence::NeedsEnter)
    }

    async fn prepare_party_return(
        &self,
        battle_id: u32,
        member: &mut PartyDungeonMemberReturn,
        epoch: u128,
        original: Option<TownSessionState>,
        timeout: Duration,
        sent: &mut Option<TownAppearance>,
    ) -> Option<TownSessionState> {
        let sid = member.session_id;
        let instance = member.town_instance_id;
        let player_id = member.player_id;
        let current = || {
            let lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
            lifecycle.epoch == epoch
                && lifecycle.instances.get(&instance) != Some(&false)
                && self.account.session_for_player(player_id) == Some(sid)
                && self
                    .domain
                    .town
                    .town_sessions
                    .lock()
                    .unwrap()
                    .get(&sid)
                    .copied()
                    == original
        };
        if !current() {
            return None;
        }
        if let ReturnPresence::NeedsEnter = self.return_presence(battle_id, member, timeout).await?
        {
            if !current() {
                return None;
            }
            let character = self.account.character_for_session(sid)?;
            *sent = Some(crate::mapping::appearance_from_character(&self.tables, &character).ok()?);
            let enter = MessageType::TownInternalTownEnterSceneReq(TownEnterSceneReq {
                session_id: sid,
                player_id,
                r#type: member.scene.r#type,
                map_id: member.scene.map_id,
                owner_uid: member.scene.owner_uid,
                movement: Some(member.movement.clone()),
                appearance: sent.clone(),
                enter_id: member.return_enter_id,
            });
            let response = self
                .request_server_timeout(
                    ServerSource::new(SERVICE_ID_TOWN, instance as i32),
                    enter,
                    timeout,
                )
                .await
                .ok()?;
            if !matches!(response, MessageType::TownInternalTownEnterSceneResp(resp)
                if resp.code == 0 && resp.enter_id == member.return_enter_id
                    && resp.town_instance_id == instance && resp.scene.as_ref() == Some(&member.scene))
            {
                return None;
            }
        }
        if !current() {
            return None;
        }
        let bind = MessageType::GatewayInternalBindServiceReq(
            protocol::gateway_internal::BindServiceReq {
                session_id: sid,
                service_id: SERVICE_ID_TOWN,
                target_instance_id: instance as i32,
            },
        );
        if !matches!(self.request_gateway_timeout(bind, timeout).await,
            Ok(MessageType::GatewayInternalBindServiceResp(resp)) if resp.code == 0
                && resp.session_id == sid && resp.service_id == SERVICE_ID_TOWN && resp.instance_id == instance)
        {
            return None;
        }
        let lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let mut towns = self.domain.town.town_sessions.lock().unwrap();
        if lifecycle.epoch != epoch
            || sessions.get(&player_id) != Some(&sid)
            || towns.get(&sid).copied() != original
        {
            return None;
        }
        self.domain.town.bind_town_locked(&mut towns, sid, instance);
        // Appearance writers commit their cache before looking up the Town route.
        // Serialize the latest read and enqueue with both operations, including
        // when a lost Enter ACK was recovered via the accepted entry ID.
        let selections = self.account.selections.lock().unwrap();
        if let Some(previous) = sent.as_ref() {
            let (identity, selected) = selections.ready(sid)?;
            if identity.player_id != player_id {
                return None;
            }
            let latest = crate::mapping::appearance_from_character(&self.tables, selected).ok()?;
            if previous != &latest {
                let update =
                    MessageType::TownInternalTownUpdateAppearanceReq(TownUpdateAppearanceReq {
                        session_id: sid,
                        player_id,
                        appearance: Some(latest.clone()),
                    });
                self.session
                    .send_server_msg(
                        ServerSource::new(SERVICE_ID_TOWN, instance as i32),
                        &update,
                        0,
                    )
                    .ok()?;
                *sent = Some(latest);
            }
        }
        towns.get(&sid).copied()
    }

    fn publish_party_return(
        &self,
        record: &PartyDungeonRecord,
        epoch: u128,
        bindings: &HashMap<u32, TownSessionState>,
        mut snapshots: HashMap<u32, TownScenePlayersResp>,
        finish_party: bool,
    ) -> bool {
        let lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let towns = self.domain.town.town_sessions.lock().unwrap();
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        let mut statuses = self
            .domain
            .party
            .party_dungeon_member_status
            .lock()
            .unwrap();
        let live: Vec<_> = record
            .members
            .iter()
            .filter(|m| {
                sessions.get(&m.player_id) == Some(&m.session_id)
                    && statuses.get(&(record.battle_id, m.session_id))
                        != Some(&PartyDungeonMemberStatus::Returned)
            })
            .collect();
        if live.iter().any(|m| {
            lifecycle.epoch != epoch
                || lifecycle.instances.get(&m.town_instance_id) == Some(&false)
                || towns
                    .get(&m.session_id)
                    .is_none_or(|state| bindings.get(&m.session_id) != Some(state))
                || !snapshots.contains_key(&m.session_id)
        }) {
            return false;
        }
        if finish_party
            && let Some(party) = authority.inspect(record.party_id)
            && party.in_dungeon
        {
            let Ok(updated) =
                authority.set_in_dungeon(record.party_id, party.leader_player_id, false)
            else {
                return false;
            };
            self.notify_party_with_sessions(&updated, &sessions);
        }
        for member in live {
            let sid = member.session_id;
            let snapshot = snapshots.remove(&sid).unwrap();
            statuses.insert((record.battle_id, sid), PartyDungeonMemberStatus::Returned);
            self.send_msg(
                &MessageType::GamePartyDungeonReturnPush(protocol::game::PartyDungeonReturnPush {
                    battle_id: record.battle_id,
                    copy_id: record.copy_id,
                    party_dungeon_id: record.party_dungeon_id,
                    scene: snapshot.scene,
                    players: snapshot.players,
                    enter_id: member.return_enter_id,
                }),
                0,
                sid,
            );
        }
        true
    }
}
