use std::time::Duration;

use protocol::game::*;
use protocol::message_map::MessageType;

use super::mapping::{party_dungeon_leave_error, party_leave_error};
use crate::account::AccountPermit;
use crate::domain::party::PartySnapshot;
use crate::player::PlayerSessionDelegate;

enum PartyDungeonLeaveKind {
    ExactRun,
    NoLiveOwnership,
    InconsistentOwnership,
}

impl PlayerSessionDelegate {
    pub(crate) async fn handle_party_leave(
        &self,
        req: PartyLeaveReq,
        permit: &mut Option<AccountPermit>,
    ) -> PartyLeaveResp {
        self.handle_party_leave_with_timeout(req, Duration::from_secs(10), permit)
            .await
    }

    pub(super) async fn handle_party_leave_with_timeout(
        &self,
        _req: PartyLeaveReq,
        rpc_timeout: Duration,
        permit: &mut Option<AccountPermit>,
    ) -> PartyLeaveResp {
        let Some(player_id) = self.account_id() else {
            return party_leave_error(401, "please login first");
        };
        let Some(_transition) = self.shared.account.try_begin_transition(&[self.session_id]) else {
            return party_leave_error(409, "scene transition in progress");
        };
        if self.shared.account.session_for_player(player_id) != Some(self.session_id) {
            return party_leave_error(401, "session is no longer active");
        }
        let Some(party) = self.shared.domain.party.party_for_player(player_id) else {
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
        let active = self
            .shared
            .domain
            .battle
            .active_battle_for_player(player_id);
        let in_battle = self.shared.domain.battle.session_in_battle(self.session_id);
        match (active, in_battle) {
            (None, false) => PartyDungeonLeaveKind::NoLiveOwnership,
            (Some(active), true) => {
                let owns = self
                    .shared
                    .domain
                    .party
                    .party_dungeon(active.battle_id)
                    .is_some_and(|record| {
                        record.party_id == party.party_id
                            && record.battle_instance_id == active.battle_instance_id
                            && self.shared.domain.battle.session_battle_matches(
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
            if self.shared.account.session_for_player(player_id) != Some(self.session_id) {
                self.shared
                    .domain
                    .party
                    .finish_party_dungeon_member_removal(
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
            if self
                .shared
                .domain
                .party
                .party_recovery_pending(record.battle_id)
            {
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
                _ if self.shared.account.session_for_player(player_id) != Some(self.session_id)
                    || self
                        .shared
                        .domain
                        .party
                        .party_recovery_pending(record.battle_id) =>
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
                    self.shared
                        .domain
                        .party
                        .finish_party_dungeon_member_removal(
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
}
