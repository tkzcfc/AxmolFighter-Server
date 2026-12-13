use super::GameShared;
use protocol::message_map::MessageType;
use std::collections::HashSet;

impl GameShared {
    pub(crate) fn handle_battle_server_offline(&self, battle_instance_id: u32) {
        let mut lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
        lifecycle.record_battle_instance(battle_instance_id, false);
        let party_records: Vec<_> = self
            .domain
            .party
            .party_dungeons
            .lock()
            .unwrap()
            .values()
            .filter(|record| record.battle_instance_id == battle_instance_id)
            .cloned()
            .collect();
        let party_battles: HashSet<_> = party_records
            .iter()
            .map(|record| record.battle_id)
            .collect();
        self.domain
            .battle
            .active_battles
            .lock()
            .unwrap()
            .retain(|id, b| {
                b.battle_instance_id != battle_instance_id || party_battles.contains(id)
            });
        self.domain
            .battle
            .player_battles
            .lock()
            .unwrap()
            .retain(|_, b| {
                b.battle_instance_id != battle_instance_id || party_battles.contains(&b.battle_id)
            });
        let mut affected = Vec::new();
        {
            let mut routes = self.domain.battle.battle_sessions.lock().unwrap();
            let mut by_instance = self.domain.battle.battle_instance_sessions.lock().unwrap();
            if let Some(sessions) = by_instance.get_mut(&battle_instance_id) {
                sessions.retain(|sid| {
                    let Some(state) = routes.get(sid).copied() else {
                        return false;
                    };
                    if state.battle_instance_id != battle_instance_id {
                        return false;
                    }
                    affected.push((*sid, state));
                    // Party recovery owns these routes through the unbind ACK.
                    if party_battles.contains(&state.battle_id) {
                        return true;
                    }
                    routes.remove(sid);
                    false
                });
                if sessions.is_empty() {
                    by_instance.remove(&battle_instance_id);
                }
            }
        }

        for (session_id, state) in affected {
            if !self.is_session_logged_in(session_id) {
                continue;
            }

            let push =
                MessageType::GameBattleServerOfflinePush(protocol::game::BattleServerOfflinePush {
                    battle_id: state.battle_id,
                    battle_instance_id,
                    reason: 1,
                    message: "battle server offline".to_string(),
                });
            self.send_msg(&push, 0, session_id);
        }
        for record in party_records {
            self.domain
                .battle
                .active_battles
                .lock()
                .unwrap()
                .remove(&record.battle_id);
            let sessions = record
                .members
                .iter()
                .map(|member| member.session_id)
                .collect();
            self.schedule_party_recovery(record, sessions);
        }
        // Enrollment and sends may resume only after every old record has a recovery owner.
        drop(lifecycle);
    }

    pub(crate) fn handle_town_server_offline(&self, town_instance_id: u32) {
        let mut lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
        lifecycle.record_town_instance(town_instance_id, false);
        let session_ids: Vec<u32> = self
            .domain
            .town
            .town_instance_sessions
            .lock()
            .unwrap()
            .remove(&town_instance_id)
            .map(|sessions| sessions.into_iter().collect())
            .unwrap_or_default();

        for session_id in session_ids {
            let sessions = self.account.account_sessions.lock().unwrap();
            let player_id = sessions
                .iter()
                .find(|(_, sid)| **sid == session_id)
                .map(|(player_id, _)| *player_id);
            let removed = {
                let mut towns = self.domain.town.town_sessions.lock().unwrap();
                if towns
                    .get(&session_id)
                    .is_some_and(|state| state.instance_id == town_instance_id)
                {
                    towns.remove(&session_id)
                } else {
                    None
                }
            };
            if removed.is_none() || player_id.is_none() {
                continue;
            }

            let push =
                MessageType::GameTownServerOfflinePush(protocol::game::TownServerOfflinePush {
                    town_instance_id,
                    reason: 1,
                    message: "town server offline".to_string(),
                });
            self.send_msg(&push, 0, session_id);
        }
    }
}
