use protocol::game::{BattleRejoinInfo, PartyInfo, SelectCharacterReq, SelectCharacterResp};
use protocol::types::{CharacterSnapshot, SelectionResult};
use tracing::warn;

use super::prologue::PrologueMark;
use super::{PlayerSessionDelegate, response_fits};
use crate::account::{SelectedCharacter, SelectionRef};
use crate::domain::rejoin::{DuelRejoinAttempt, RejoinOutcome, resolve_select_character};
use crate::game_shared::{GameShared, SnapshotLoad};

fn failed(code: i32, message: &str, resync: bool) -> SelectCharacterResp {
    let result = if resync || code == 401 {
        SelectionResult::ResyncRequired
    } else {
        SelectionResult::Rejected
    };
    SelectCharacterResp {
        code,
        message: message.into(),
        result: result as i32,
        ..Default::default()
    }
}

fn selection_response(
    snapshot: CharacterSnapshot,
    party: Option<PartyInfo>,
    rejoin: Option<BattleRejoinInfo>,
) -> SelectCharacterResp {
    let result = if rejoin.is_some() {
        SelectionResult::DuelRejoin
    } else {
        SelectionResult::Enter
    };
    SelectCharacterResp {
        result: result.into(),
        snapshot: Some(snapshot),
        party,
        rejoin,
        ..Default::default()
    }
}

impl PlayerSessionDelegate {
    /// 按本次写入后的职业和现有队籍预演普通选角。真正重登时仍会重新核对队伍和包长。
    pub(in crate::player) fn validate_selection_after_write(
        &self,
        expected: SelectionRef,
        selected: &SelectedCharacter,
        apply: impl FnOnce(&mut SelectedCharacter),
    ) -> Result<(), (i32, &'static str)> {
        let mut next = selected.clone();
        apply(&mut next);
        let current = self
            .shared
            .domain
            .party
            .party_for_player(expected.player_id);
        let party = GameShared::prepare_selection_party(
            &current,
            expected.player_id,
            expected.character_id,
            next.character.profession_id,
        )
        .map_err(|_| (409, "party changed during character update"))?;
        let snapshot = next.into_snapshot(expected.player_id);
        if !response_fits(&selection_response(snapshot, party, None)) {
            return Err((413, "character snapshot exceeds frame size"));
        }
        Ok(())
    }

    pub(crate) async fn handle_select_character(
        &self,
        req: SelectCharacterReq,
    ) -> SelectCharacterResp {
        let Some(player_id) = self
            .account_id()
            .filter(|&player| self.live_on_this_session(player))
        else {
            return failed(401, "session is no longer active", true);
        };
        let account = &self.shared.account;
        let Some(_transition) = account.try_begin_transition(&[self.session_id]) else {
            return failed(409, "scene transition in progress", false);
        };
        let expected = account.selection_ref_for_session(self.session_id);
        if expected.is_some_and(|selected| selected.player_id != player_id)
            || account.ready_selection_ref_for_session(self.session_id) != expected
        {
            return failed(409, "selected character is not ready", true);
        }
        let requested = req.character_id;
        if requested <= 0 {
            return failed(2, "character not found or not owned by this account", false);
        }
        if let Err((code, message)) = self.validate_party_character_selection(player_id, requested)
        {
            return failed(code, message, false);
        }
        let battle = &self.shared.domain.battle;
        let (mut actual, mut duel) =
            resolve_select_character(requested, battle.active_battle_for_player(player_id));
        if actual != requested {
            // 决斗只允许覆盖本账号原本可选的角色。参战者另由完整快照联合核对。
            let owned = self.shared.owns_character(player_id, requested).await;
            if let Err((code, message)) =
                self.validate_party_character_selection(player_id, requested)
            {
                return failed(code, message, false);
            }
            match owned {
                Ok(true) => {}
                Ok(false) => {
                    return failed(2, "character not found or not owned by this account", false);
                }
                Err(err) => {
                    warn!("select character ownership check failed: {}", err);
                    return failed(-1, "internal server error", false);
                }
            }
        }
        loop {
            if let Err((code, message)) = self.validate_party_character_selection(player_id, actual)
            {
                return failed(code, message, false);
            }
            if account.ready_selection_ref_for_session(self.session_id) != expected {
                return failed(409, "selected character changed", true);
            }
            let before = battle.active_battle_for_player(player_id);
            if before != duel {
                if before.is_some() {
                    return failed(405, "battle changed during selection", true);
                }
                actual = requested;
                duel = None;
                continue;
            }
            let loaded = self
                .shared
                .load_character_snapshot(player_id, actual, SnapshotLoad::Select)
                .await;
            // Verify the resolved participant, not the requested fallback.
            // Recheck session, selection and battle after both independent reads.
            let publishable = match &loaded {
                Ok(Some(snapshot)) => self.mainline_snapshot_publishable(player_id, actual, snapshot).await,
                _ => true,
            };
            if let Err((code, message)) = self.validate_party_character_selection(player_id, actual)
            {
                return failed(code, message, false);
            }
            if account.ready_selection_ref_for_session(self.session_id) != expected {
                return failed(409, "selected character changed", true);
            }
            let after = battle.active_battle_for_player(player_id);
            if after != duel {
                if after.is_some() {
                    return failed(405, "battle changed during selection", true);
                }
                actual = requested;
                duel = None;
                continue;
            }
            let snapshot = match loaded {
                Ok(Some(snapshot))
                    if snapshot.player_id == player_id
                        && snapshot.inventory.is_some()
                        && snapshot
                            .character
                            .as_ref()
                            .is_some_and(|character| character.character_id == actual) =>
                {
                    snapshot
                }
                Ok(_) => {
                    return failed(
                        2,
                        "character not found or not owned by this account",
                        duel.is_some(),
                    );
                }
                Err(err) => {
                    warn!("load character {} failed: {}", actual, err);
                    return failed(-1, "internal server error", duel.is_some());
                }
            };
            if !publishable {
                return failed(409, "character progress not confirmed", true);
            }
            let Some(active) = duel.take() else {
                return self
                    .finish_select_character(player_id, requested, expected, snapshot, None);
            };
            // 在发出有副作用的绑定请求之前先拒绝超出消息上限的快照。
            if self
                .shared
                .domain
                .party
                .party_for_player(player_id)
                .is_some()
            {
                return failed(409, "duel conflicts with party membership", true);
            }
            let preview = selection_response(snapshot, None, Some(active.rejoin_info()));
            if !response_fits(&preview) {
                return failed(-1, "character snapshot exceeds frame size", false);
            }
            let snapshot = preview.snapshot.expect("prepared selection snapshot");
            match self.rejoin_active_battle(player_id, active).await {
                RejoinOutcome::Rejoined(attempt) => {
                    return self.finish_select_character(
                        player_id,
                        requested,
                        expected,
                        snapshot,
                        Some(attempt),
                    );
                }
                RejoinOutcome::Unavailable => return failed(405, "duel rejoin unavailable", true),
                // 不能把刚才读出的参战者用于普通入城。下一轮只允许重新核对原请求。
                RejoinOutcome::Stale => actual = requested,
            }
        }
    }

    pub(crate) fn validate_party_character_selection(
        &self,
        player_id: i64,
        character_id: i64,
    ) -> Result<(), (i32, &'static str)> {
        if self.account_id() != Some(player_id) || !self.live_on_this_session(player_id) {
            return Err((401, "session is no longer active"));
        }
        let domain = &self.shared.domain;
        if let Some(party) = domain.party.party_for_player(player_id)
            && (party
                .members
                .iter()
                .find(|m| m.player_id == player_id)
                .is_none_or(|m| m.character_id != character_id)
                || self
                    .selected_character()
                    .is_some_and(|selected| selected.character.character_id != character_id))
        {
            return Err((409, "leave the party before switching character"));
        }
        // 断线的副本队员仍可保留队籍。正在绑定的场次和已有的在线路由都不能再次分配。
        if domain.battle.session_in_battle(self.session_id)
            || domain
                .battle
                .active_battle_for_player(player_id)
                .is_some_and(|active| domain.party.is_party_dungeon_battle(&active))
        {
            return Err((405, "player is in battle"));
        }
        Ok(())
    }

    pub(crate) fn finish_select_character(
        &self,
        player_id: i64,
        requested: i64,
        expected: Option<SelectionRef>,
        snapshot: CharacterSnapshot,
        restored: Option<DuelRejoinAttempt>,
    ) -> SelectCharacterResp {
        let external = restored.is_some();
        let actual = restored
            .as_ref()
            .map_or(requested, |grant| grant.active.character_id);
        if snapshot.player_id != player_id
            || snapshot.inventory.is_none()
            || snapshot
                .prologue
                .as_ref()
                .and_then(PrologueMark::from_wire)
                .is_none()
            || snapshot
                .character
                .as_ref()
                .is_none_or(|character| character.character_id != actual)
        {
            return failed(409, "invalid selection candidate", external);
        }
        let domain = &self.shared.domain;
        let current_party = domain.party.party_for_player(player_id);
        if external && current_party.is_some() {
            return failed(409, "duel conflicts with party membership", true);
        }
        let profession_id = snapshot
            .character
            .as_ref()
            .expect("validated selection")
            .profession_id;
        let Ok(party) =
            GameShared::prepare_selection_party(&current_party, player_id, actual, profession_id)
        else {
            return failed(409, "party changed during selection", external);
        };
        let response = selection_response(
            snapshot.clone(),
            party,
            restored.as_ref().map(|grant| grant.active.rejoin_info()),
        );
        if !response_fits(&response) {
            return failed(-1, "character snapshot exceeds frame size", external);
        }
        // 与副本进入和下线处理保持同一锁序。准备阶段内的 SQL/RPC 均已结束。
        let lifecycle = domain.battle.battle_service_lifecycle.lock().unwrap();
        let sessions = self.shared.account.account_sessions.lock().unwrap();
        if !self.identity.is_active()
            || self.account_id() != Some(player_id)
            || sessions.get(&player_id) != Some(&self.session_id)
        {
            return failed(401, "session is no longer active", true);
        }
        let mut authority = domain.party.party_authority.lock().unwrap();
        if authority.party_for(player_id) != current_party {
            return failed(409, "party changed during selection", external);
        }
        let records = domain.battle.active_battles.lock().unwrap();
        let players = domain.battle.player_battles.lock().unwrap();
        let mut routes = domain.battle.battle_sessions.lock().unwrap();
        if routes.contains_key(&self.session_id) {
            return failed(405, "battle route changed during selection", true);
        }
        if let Some(grant) = &restored {
            if grant.account_id != player_id
                || grant.session_id != self.session_id
                || grant.lifecycle_epoch != lifecycle.epoch
                || records.get(&grant.active.battle_id) != Some(&grant.record)
                || players.get(&player_id) != Some(&grant.active)
                || grant.active.duel_seat.is_none()
            {
                return failed(405, "duel changed during selection", true);
            }
        } else if players.contains_key(&player_id) {
            return failed(405, "battle changed during selection", true);
        }
        if !self
            .shared
            .account
            .commit_selection_locked(self.session_id, expected, snapshot)
        {
            return failed(409, "selected character changed", true);
        }
        if let Some(grant) = restored {
            domain.battle.bind_battle_session_locked(
                &mut routes,
                self.session_id,
                grant.active.battle_id,
                grant.active.battle_instance_id,
            );
        }
        if current_party.is_some() {
            let published = self.shared.publish_selection_party_locked(
                &mut authority,
                &sessions,
                player_id,
                actual,
                profession_id,
            );
            debug_assert_eq!(Some(published.to_info()), response.party);
        }
        response
    }
}
