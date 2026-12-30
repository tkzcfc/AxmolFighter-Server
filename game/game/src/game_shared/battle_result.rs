use super::GameShared;
use crate::domain::battle::BattleRecord;
use crate::domain::party::{PartyDungeonMemberStatus, PartyDungeonRecord};
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_BATTLE;
use protocol::battle_internal::BattleResultReq;
use protocol::gateway_internal::UnbindServiceReq;
use protocol::message_map::MessageType;
use protocol::types::PartyDepartureIntent;
use std::collections::{HashMap, HashSet};
use std::future::{Future, poll_fn};
use tracing::info;
use tracing::warn;

impl GameShared {
    #[cfg(test)]
    pub(super) fn accept_battle_result(
        &self,
        source: ServerSource,
        req: &BattleResultReq,
    ) -> Result<(), String> {
        let battles = self.domain.battle.active_battles.lock().unwrap();
        Self::validate_result(
            source,
            req,
            &battles,
            self.domain.party.party_dungeon(req.battle_id).as_ref(),
        )
    }

    fn validate_result(
        source: ServerSource,
        req: &BattleResultReq,
        battles: &HashMap<u32, BattleRecord>,
        party_dungeon: Option<&PartyDungeonRecord>,
    ) -> Result<(), String> {
        let Some(record) = battles.get(&req.battle_id) else {
            return Err(format!("unknown battle_id={}", req.battle_id));
        };
        if source.service_id != SERVICE_ID_BATTLE
            || source.instance_id < 0
            || record.battle_instance_id != source.instance_id as u32
        {
            return Err(format!(
                "battle_id={} belongs to instance {} but result came from {}",
                req.battle_id, record.battle_instance_id, source
            ));
        }
        let mut expected = record.player_ids.clone();
        expected.sort_unstable();
        let mut reported: Vec<i64> = req.players.iter().map(|p| p.player_id).collect();
        reported.sort_unstable();
        if expected != reported {
            return Err(format!(
                "battle_id={} participants mismatch expected={:?} reported={:?}",
                req.battle_id, expected, reported
            ));
        }
        let mut withdrawn = HashSet::new();
        for &id in &req.withdrawn_player_ids {
            if id <= 0 || !withdrawn.insert(id) || !record.player_ids.contains(&id) {
                return Err(format!(
                    "invalid withdrawal roster battle_id={}",
                    req.battle_id
                ));
            }
        }
        match (req.mode, party_dungeon) {
            (mode, Some(party_dungeon))
                if mode == protocol::battle_internal::BattleMode::PartyDungeon as i32
                    && party_dungeon.battle_id == req.battle_id
                    && party_dungeon.battle_instance_id == record.battle_instance_id
                    && record.player_ids.len() == party_dungeon.members.len()
                    && expected.windows(2).all(|ids| ids[0] != ids[1])
                    && req.copy_id == party_dungeon.copy_id
                    && req.party_dungeon_id == party_dungeon.party_dungeon_id
                    && matches!(
                        req.pve_result,
                        value if value == protocol::battle_internal::PveResult::Victory as i32
                            || value == protocol::battle_internal::PveResult::Failure as i32
                            || value == protocol::battle_internal::PveResult::Aborted as i32
                    )
                    && record.player_ids.iter().copied().collect::<HashSet<_>>()
                        == party_dungeon
                            .members
                            .iter()
                            .map(|member| member.player_id)
                            .collect() => {}
            (mode, None)
                if mode == protocol::battle_internal::BattleMode::Duel as i32
                    && withdrawn.is_empty()
                    && req.copy_id == 0
                    && req.party_dungeon_id == 0
                    && req.pve_result == protocol::battle_internal::PveResult::None as i32 => {}
            _ => {
                return Err(format!(
                    "battle result mode metadata mismatch battle_id={}",
                    req.battle_id
                ));
            }
        }
        Ok(())
    }

    pub(crate) async fn handle_battle_result(&self, source: ServerSource, req: BattleResultReq) {
        // Serialize validation, claim and evidence with both offline and 60007 enqueue.
        let session_ids: Vec<u32> = {
            let _lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
            let mut active = self.domain.battle.active_battles.lock().unwrap();
            let runs = self.domain.party.party_dungeons.lock().unwrap();
            let run = runs.get(&req.battle_id);
            if let Err(reason) = Self::validate_result(source, &req, &active, run) {
                warn!("rejected battle result: {}", reason);
                return;
            }
            active.remove(&req.battle_id);
            let session_ids = self
                .domain
                .battle
                .battle_sessions
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, state)| state.battle_id == req.battle_id)
                .map(|(sid, _)| *sid)
                .collect();
            if let Some(run) = run {
                use PartyDungeonMemberStatus::{Removing, WithdrawalConfirmed};
                let mut statuses = self
                    .domain
                    .party
                    .party_dungeon_member_status
                    .lock()
                    .unwrap();
                for seat in &run.members {
                    if req.withdrawn_player_ids.contains(&seat.player_id)
                        && let Some(state) = statuses.get_mut(&(run.battle_id, seat.session_id))
                        && *state == Removing(PartyDepartureIntent::WithdrawDungeon)
                    {
                        *state = WithdrawalConfirmed;
                    }
                }
                drop(statuses);
                self.schedule_party_recovery(run.clone(), session_ids);
                return;
            }
            session_ids
        };

        // 玩家记录与 session 无关：断线中的玩家没有 session，也必须清掉，否则重新登录会误入已结束的战斗。
        self.domain.battle.clear_player_battles_of(req.battle_id);

        info!(
            "battle result battle_id={} winner_camp={} reason={} end_frame={}",
            req.battle_id, req.winner_camp, req.reason, req.end_frame
        );

        let battle_instance_id = source.instance_id as u32;
        for &session_id in &session_ids {
            let unbind = MessageType::GatewayInternalUnbindServiceReq(UnbindServiceReq {
                session_id,
                service_id: SERVICE_ID_BATTLE,
            });
            let request = self.request_gateway(unbind);
            tokio::pin!(request);
            let mut sent = false;
            let response = poll_fn(|cx| {
                if sent {
                    return request.as_mut().poll(cx).map(Some);
                }
                // The first poll enqueues the RPC. A previous member's ACK may
                // have taken long enough for this session to start another Duel.
                let routes = self.domain.battle.battle_sessions.lock().unwrap();
                if !routes.get(&session_id).is_some_and(|route| {
                    route.battle_id == req.battle_id
                        && route.battle_instance_id == battle_instance_id
                }) {
                    return std::task::Poll::Ready(None);
                }
                sent = true;
                request.as_mut().poll(cx).map(Some)
            })
            .await;
            let Some(response) = response else {
                continue;
            };
            match response {
                Ok(MessageType::GatewayInternalUnbindServiceResp(resp)) if resp.code == 0 => {}
                Ok(MessageType::GatewayInternalUnbindServiceResp(resp)) => {
                    warn!(
                        "unbind battle service failed session={} code={} message={}",
                        session_id, resp.code, resp.message
                    );
                }
                Ok(_) => {
                    warn!(
                        "unexpected unbind battle service response session={}",
                        session_id
                    );
                }
                Err(err) => {
                    warn!(
                        "unbind battle service failed session={}: {}",
                        session_id, err
                    );
                }
            }
            self.domain.battle.clear_battle_session_for_run(
                session_id,
                req.battle_id,
                battle_instance_id,
            );
        }
    }
}
