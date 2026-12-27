use super::GameShared;
use protocol::gateway_internal::KickSessionReq;
use protocol::message_map::MessageType;
use tracing::warn;

impl GameShared {
    pub(super) fn clear_party_player_battle_for_session(&self, session_id: u32) {
        let records = self.domain.party.party_dungeons.lock().unwrap();
        let member_runs: Vec<_> = records
            .values()
            .filter_map(|record| {
                record
                    .members
                    .iter()
                    .any(|member| member.session_id == session_id)
                    .then_some((record.battle_id, record.battle_instance_id))
            })
            .collect();
        let mut battles = self.domain.battle.player_battles.lock().unwrap();
        for record in records.values() {
            for member in &record.members {
                if member.session_id == session_id
                    && battles
                        .get(&member.player_id)
                        .is_some_and(|battle| battle.battle_id == record.battle_id)
                {
                    battles.remove(&member.player_id);
                }
            }
        }
        drop(battles);
        drop(records);
        // Battle's gateway session-offline path removes the sim participant;
        // clear only an index still owned by this retained run.
        for (battle_id, battle_instance_id) in member_runs {
            self.domain.battle.clear_battle_session_for_run(
                session_id,
                battle_id,
                battle_instance_id,
            );
            self.domain.party.clear_party_battle_route_attempt(
                battle_id,
                session_id,
                battle_instance_id,
            );
        }
    }

    pub(crate) fn cleanup_account_session(&self, account_id: i64, session_id: u32) {
        let mut sessions = self.account.account_sessions.lock().unwrap();
        if !self.mark_session_offline_with_sessions(account_id, session_id, &mut sessions) {
            if sessions.values().any(|sid| *sid == session_id) {
                return;
            }
            // Battle creation can finish after the framework claimed the disconnect.
            // Only a run with this original session can own a late PvE index.
            return self.clear_session_runtime_state(session_id);
        }
        self.clear_session_routes_and_caches(session_id);
    }

    /// Party dungeon disconnect is a departure; only Duel keeps a rejoin index.
    pub(crate) fn clear_session_runtime_state(&self, session_id: u32) {
        self.clear_party_player_battle_for_session(session_id);
        self.clear_session_routes_and_caches(session_id);
    }

    fn clear_session_routes_and_caches(&self, session_id: u32) {
        self.domain.battle.clear_battle_session(session_id);
        self.domain.town.clear_town_session(session_id);
        self.domain
            .duel
            .remove_pending_duels_for_session(session_id);
        self.account
            .selected_characters
            .lock()
            .unwrap()
            .remove(&session_id);
    }

    // gateway 重连会换掉会话路由，战斗及玩家归属仍用于接收迟到结果和重新登录。
    pub(crate) fn clear_gateway_session_state(&self) {
        let sessions: Vec<_> = self
            .account
            .account_sessions
            .lock()
            .unwrap()
            .values()
            .copied()
            .collect();
        for session_id in sessions {
            self.clear_party_player_battle_for_session(session_id);
        }
        self.account.account_sessions.lock().unwrap().clear();
        {
            let mut routes = self.domain.battle.battle_sessions.lock().unwrap();
            let mut by_instance = self.domain.battle.battle_instance_sessions.lock().unwrap();
            routes.clear();
            by_instance.clear();
        }
        self.account.clear_session_transitions();
        self.domain.duel.pending_duels.lock().unwrap().clear();
        self.domain.party.party_authority.lock().unwrap().clear();
        self.account.selected_characters.lock().unwrap().clear();
        self.domain.town.town_sessions.lock().unwrap().clear();
        self.domain
            .town
            .town_instance_sessions
            .lock()
            .unwrap()
            .clear();
    }

    pub(crate) fn clear_all_runtime_state(&self) {
        self.clear_gateway_session_state();
        self.domain.battle.player_battles.lock().unwrap().clear();
        self.domain.battle.active_battles.lock().unwrap().clear();
        self.domain.party.party_dungeons.lock().unwrap().clear();
        self.domain
            .party
            .party_dungeon_member_status
            .lock()
            .unwrap()
            .clear();
        self.domain.party.clear_party_battle_route_attempts();
        self.domain.party.clear_party_recovery_tasks();
    }

    pub(super) fn is_session_logged_in(&self, session_id: u32) -> bool {
        self.account
            .account_sessions
            .lock()
            .unwrap()
            .values()
            .any(|sid| *sid == session_id)
    }

    // ── 账号管理 ────────────────────────────────────────────

    /// Permit-aware synchronous bind. Map commit and kick enqueue only; never
    /// awaits on_stop or a kick RPC. Callers must already hold the account permit.
    pub(crate) fn bind_account_commit(
        &self,
        session_id: u32,
        account_id: i64,
        claim: impl FnOnce(Option<u32>) -> bool,
    ) -> bool {
        let old_binding = {
            let mut account_sessions = self.account.account_sessions.lock().unwrap();
            if !claim(account_sessions.get(&account_id).copied()) {
                return false;
            }
            if let Some(old_session) = account_sessions.get(&account_id).copied()
                && old_session != session_id
            {
                // Direct replacement preserves the account's party slot and captaincy.
                self.clear_party_player_battle_for_session(old_session);
            }
            account_sessions.insert(account_id, session_id)
        };
        let kick_target = match old_binding {
            Some(old) if old != session_id => {
                let still_owner = {
                    let account_sessions = self.account.account_sessions.lock().unwrap();
                    account_sessions.get(&account_id).copied() == Some(session_id)
                };
                if still_owner { Some(old) } else { None }
            }
            _ => None,
        };
        if let Some(old_session_id) = kick_target {
            warn!(
                "account {} login from session {}, kicking old session {}",
                account_id, session_id, old_session_id
            );
            self.clear_session_runtime_state(old_session_id);

            let push_msg = MessageType::GameAccountKickedPush(protocol::game::AccountKickedPush {
                reason: 1,
                message: "Your account logged in elsewhere.".to_string(),
            });
            self.send_msg(&push_msg, 0, old_session_id);

            let msg = MessageType::GatewayInternalKickSessionReq(KickSessionReq {
                session_id: old_session_id,
            });
            if let Err(err) = self.session.send_control_msg(&msg, 0) {
                warn!("failed to kick old session {}: {}", old_session_id, err);
            }
        }
        true
    }

    /// Test-only bind. Acquires the account permit so fixtures cannot bypass
    /// the production `complete_authenticated_login` entry.
    #[cfg(test)]
    pub async fn bind_account(&self, session_id: u32, account_id: i64) {
        let _permit = self.account.account_gate.acquire(account_id).await;
        assert!(self.bind_account_commit(session_id, account_id, |_| true));
    }
}
