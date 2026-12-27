use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

#[derive(Clone, Copy)]
pub(crate) struct BattleSessionState {
    pub battle_id: u32,
    pub battle_instance_id: u32,
}

/// 仅 Duel 按 player_id 保留跨会话的重连记录。断线后重新选角时据此恢复参战角色。
/// 接受战斗结果或 battle 实例下线时清除。组队副本不通过此记录恢复席位。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ActivePlayerBattle {
    pub battle_id: u32,
    pub battle_instance_id: u32,
    pub room_id: i32,
    /// 参战时使用的角色，重连时强制选回该角色。
    pub character_id: i64,
    /// 全部参战者职业 id（按槽位升序），重连时回填给客户端预加载特效。
    pub class_ids: Vec<i32>,
    /// 仅决斗席位携带建房时已验证的本方开局，随本玩家的场次记录销毁。
    pub duel_seat: Option<protocol::types::FrozenDuelSeat>,
}

/// game 服编排创建的一场进行中战斗：所在 battle 实例与参战玩家。
/// 战斗结果必须来自该实例且参战者一致才被接受。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BattleRecord {
    pub battle_instance_id: u32,
    pub player_ids: Vec<i64>,
}

#[derive(Default)]
pub(crate) struct BattleServiceLifecycle {
    pub(crate) epoch: u128,
    pub(crate) instances: HashMap<u32, bool>,
    instance_changed_at: HashMap<u32, u128>,
    gateway_disconnected_at: u128,
}

impl BattleServiceLifecycle {
    pub(crate) fn record_battle_instance(&mut self, instance: u32, online: bool) {
        self.epoch = self
            .epoch
            .checked_add(1)
            .expect("service lifecycle epoch exhausted");
        self.instances.insert(instance, online);
        self.instance_changed_at.insert(instance, self.epoch);
    }

    // Create 发出时尚不知道目标实例。回包后只核对该实例及 Gateway 的代次。
    pub(crate) fn battle_target_unchanged(&self, instance: u32, since: u128) -> bool {
        self.gateway_disconnected_at <= since
            && self.instances.get(&instance) != Some(&false)
            && self
                .instance_changed_at
                .get(&instance)
                .is_none_or(|&at| at <= since)
    }

    pub(crate) fn disconnect_battle_gateway(&mut self) {
        self.epoch = self
            .epoch
            .checked_add(1)
            .expect("service lifecycle epoch exhausted");
        self.gateway_disconnected_at = self.epoch;
        self.instance_changed_at.clear();
        self.instances.clear();
    }
}

#[derive(Default)]
pub(crate) struct BattleState {
    pub(crate) battle_sessions: Mutex<HashMap<u32, BattleSessionState>>,
    pub(crate) battle_instance_sessions: Mutex<HashMap<u32, HashSet<u32>>>,
    pub(crate) player_battles: Mutex<HashMap<i64, ActivePlayerBattle>>,
    pub(crate) active_battles: Mutex<HashMap<u32, BattleRecord>>,
    pub(crate) battle_service_lifecycle: Mutex<BattleServiceLifecycle>,
}

impl BattleState {
    pub(crate) fn bind_battle_session(
        &self,
        session_id: u32,
        battle_id: u32,
        battle_instance_id: u32,
    ) {
        // Keep the forward route locked until its reverse membership is committed.
        let mut routes = self.battle_sessions.lock().unwrap();
        self.bind_battle_session_locked(&mut routes, session_id, battle_id, battle_instance_id);
    }

    pub(crate) fn bind_battle_session_locked(
        &self,
        routes: &mut HashMap<u32, BattleSessionState>,
        session_id: u32,
        battle_id: u32,
        battle_instance_id: u32,
    ) {
        let mut by_instance = self.battle_instance_sessions.lock().unwrap();
        let old = routes.insert(
            session_id,
            BattleSessionState {
                battle_id,
                battle_instance_id,
            },
        );
        if let Some(old) = old
            && old.battle_instance_id != battle_instance_id
        {
            Self::remove_battle_instance_session(
                &mut by_instance,
                session_id,
                old.battle_instance_id,
            );
        }
        by_instance
            .entry(battle_instance_id)
            .or_default()
            .insert(session_id);
    }

    pub(crate) fn clear_battle_session(&self, session_id: u32) {
        self.clear_battle_route(session_id, None);
    }

    pub(crate) fn clear_battle_session_for_run(
        &self,
        session_id: u32,
        battle_id: u32,
        battle_instance_id: u32,
    ) {
        self.clear_battle_route(session_id, Some((battle_id, battle_instance_id)));
    }

    fn clear_battle_route(&self, session_id: u32, expected: Option<(u32, u32)>) {
        let mut routes = self.battle_sessions.lock().unwrap();
        let Some(state) = routes.get(&session_id).copied() else {
            return;
        };
        if expected.is_some_and(|run| run != (state.battle_id, state.battle_instance_id)) {
            return;
        }
        let mut by_instance = self.battle_instance_sessions.lock().unwrap();
        routes.remove(&session_id);
        Self::remove_battle_instance_session(
            &mut by_instance,
            session_id,
            state.battle_instance_id,
        );
    }

    fn remove_battle_instance_session(
        by_instance: &mut HashMap<u32, HashSet<u32>>,
        session_id: u32,
        instance_id: u32,
    ) {
        if let Some(sessions) = by_instance.get_mut(&instance_id) {
            sessions.remove(&session_id);
            if sessions.is_empty() {
                by_instance.remove(&instance_id);
            }
        }
    }

    // ── 玩家进行中的战斗（跨 session，用于断线重连） ─────────

    pub(crate) fn bind_player_battle(&self, player_id: i64, battle: ActivePlayerBattle) {
        self.player_battles
            .lock()
            .unwrap()
            .insert(player_id, battle);
    }

    pub(crate) fn active_battle_for_player(&self, player_id: i64) -> Option<ActivePlayerBattle> {
        self.player_battles.lock().unwrap().get(&player_id).cloned()
    }

    /// 仅当记录仍指向该战斗时清除（避免误删玩家后来开始的新战斗）。
    pub(crate) fn clear_player_battle(&self, player_id: i64, battle_id: u32) {
        let mut battles = self.player_battles.lock().unwrap();
        if battles.get(&player_id).map(|b| b.battle_id) == Some(battle_id) {
            battles.remove(&player_id);
        }
    }

    /// 战斗结束：清除所有指向该战斗的玩家记录，返回受影响的玩家。
    pub(crate) fn clear_player_battles_of(&self, battle_id: u32) -> Vec<i64> {
        let mut battles = self.player_battles.lock().unwrap();
        let players: Vec<i64> = battles
            .iter()
            .filter(|(_, b)| b.battle_id == battle_id)
            .map(|(pid, _)| *pid)
            .collect();
        for pid in &players {
            battles.remove(pid);
        }
        players
    }

    pub(crate) fn register_battle(&self, battle_id: u32, record: BattleRecord) {
        self.active_battles
            .lock()
            .unwrap()
            .insert(battle_id, record);
    }

    /// 撤销尚未真正开始的战斗（编排中途失败）：删除战斗记录与仍指向它的玩家记录。
    pub(crate) fn unregister_battle(&self, battle_id: u32) {
        self.active_battles.lock().unwrap().remove(&battle_id);
        // 实例下线可能已认领战斗，但仍保留了等待恢复的玩家索引。
        self.clear_player_battles_of(battle_id);
    }

    pub(crate) fn session_in_battle(&self, session_id: u32) -> bool {
        self.battle_sessions
            .lock()
            .unwrap()
            .contains_key(&session_id)
    }

    /// True only when this session's battle route is exactly battle_id/instance.
    pub(crate) fn session_battle_matches(
        &self,
        session_id: u32,
        battle_id: u32,
        battle_instance_id: u32,
    ) -> bool {
        self.battle_sessions
            .lock()
            .unwrap()
            .get(&session_id)
            .is_some_and(|state| {
                state.battle_id == battle_id && state.battle_instance_id == battle_instance_id
            })
    }

    pub(crate) fn battle_enrollment_epoch(&self) -> u128 {
        self.battle_service_lifecycle.lock().unwrap().epoch
    }
}
