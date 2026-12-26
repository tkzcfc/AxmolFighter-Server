use super::*;
use crate::rules::{MAX_STATE_BYTES, POSITION_SCALE, SceneBounds};
use crate::tables::TownMapId;
use protocol::types::{SceneEnterType, TownMovement, TownVec3, TownVel};

mod motion_samples;

fn test_tables() -> Arc<TownTables> {
    Arc::new(TownTables::from_ids([TownMapId(1001), TownMapId(1002)]).unwrap())
}

// 测试位置以像素表示，按定点缩放（1/1000 像素）转换为协议定点单位。
fn px(v: i32) -> i32 {
    v * 1000
}

fn vec3(x: i32, y: i32, z: i32) -> TownVec3 {
    TownVec3 {
        x: px(x),
        y: px(y),
        z: px(z),
    }
}

fn mov(pos: TownVec3) -> AcceptedMovement {
    AcceptedMovement {
        pos,
        facing: 1,
        moving: false,
        vel: TownVel::default(),
        state: "idle".to_string(),
    }
}

fn appearance(class_id: i32, name: &str) -> TownAppearance {
    TownAppearance {
        class_id,
        name: name.to_string(),
        level: 1,
        fashions: vec![],
        pet_id: 0,
        base_skins: vec![],
        current_weapon_id: Some(0),
    }
}

fn enter_map(session_id: u32, player_id: i64, map_id: u32, pos: TownVec3) -> TownEnterSceneReq {
    TownEnterSceneReq {
        enter_id: 1,
        session_id,
        player_id,
        r#type: SceneEnterType::Map as i32,
        map_id,
        owner_uid: 0,
        movement: Some(TownMovement {
            pos: Some(pos),
            facing: 1,
            moving: false,
            vel: Some(TownVel::default()),
            state: "idle".to_string(),
        }),
        appearance: Some(appearance(1, "p")),
    }
}

fn scene_players_req(
    session_id: u32,
    player_id: i64,
    subscribed_only: bool,
) -> TownScenePlayersReq {
    TownScenePlayersReq {
        session_id,
        player_id,
        subscribed_only,
    }
}

fn report(pos: TownVec3, seq: u32) -> TownMoveReport {
    report_with_ack(pos, seq, 0)
}

fn report_with_ack(pos: TownVec3, seq: u32, ack_correction_seq: u32) -> TownMoveReport {
    TownMoveReport {
        enter_id: 1,
        client_seq: seq,
        sample_frame: u64::from(seq),
        client_time_ms: 0,
        ack_correction_seq,
        movement: Some(TownMovement {
            pos: Some(pos),
            facing: 1,
            moving: true,
            vel: Some(TownVel::default()),
            state: "walk".to_string(),
        }),
    }
}

/// 读取玩家当前权威位置（定点）。
fn player_pos(manager: &SceneManager, player_id: i64) -> TownVec3 {
    let scene_id = *manager.player_scenes.get(&player_id).unwrap();
    let scene = manager.scenes.get(&scene_id).unwrap();
    scene.players.get(&player_id).unwrap().movement.pos.clone()
}

/// 覆盖玩家的上次上报时刻（用于注入历史时间）。
fn set_player_last_report(manager: &mut SceneManager, player_id: i64, at: Instant) {
    let scene_id = *manager.player_scenes.get(&player_id).unwrap();
    let scene = manager.scenes.get_mut(&scene_id).unwrap();
    scene.players.get_mut(&player_id).unwrap().last_report_at = at;
}

/// 校验测试用配置：max_speed=1000, tolerance=1.0, burst=0.5 → 预算上限 500px、恢复 1000px/s。
fn validate_config() -> SyncConfig {
    SyncConfig {
        max_speed: 1000.0,
        tolerance: 1.0,
        burst_seconds: 0.5,
        aoi_radius: 0.0,
        aoi_leave_radius: 0.0,
        tick_ms: 100,
        bounds: None,
    }
}

fn aoi_config() -> SyncConfig {
    SyncConfig {
        aoi_radius: 10.0,
        aoi_leave_radius: 12.0,
        ..validate_config()
    }
}

fn snapshot_ids(response: &TownEnterSceneResp) -> HashSet<i64> {
    response
        .players
        .iter()
        .map(|player| player.player_id)
        .collect()
}

fn enter_pairs(pushes: &PushBatch) -> HashSet<(u32, i64)> {
    pushes
        .player_enter
        .iter()
        .map(|(sid, push)| (*sid, push.player.as_ref().unwrap().player_id))
        .collect()
}

fn state_pairs(pushes: &PushBatch) -> HashSet<(u32, i64)> {
    pushes
        .player_states
        .iter()
        .flat_map(|(sid, push)| push.players.iter().map(|entry| (*sid, entry.player_id)))
        .collect()
}

fn leave_pairs(pushes: &PushBatch) -> HashSet<(u32, i64)> {
    pushes
        .player_leave
        .iter()
        .map(|(sid, push)| (*sid, push.player_id))
        .collect()
}

fn attempt(req: TownEnterSceneReq, enter_id: u64) -> TownEnterSceneReq {
    TownEnterSceneReq { enter_id, ..req }
}

fn player_neighbors(manager: &SceneManager, player_id: i64) -> &HashSet<i64> {
    &manager.scenes[&manager.player_scenes[&player_id]].players[&player_id].neighbors
}

fn displacement_px(from: &TownVec3, to: &TownVec3) -> f64 {
    let dx = i128::from(to.x) - i128::from(from.x);
    let dy = i128::from(to.y) - i128::from(from.y);
    let dz = i128::from(to.z) - i128::from(from.z);
    ((dx * dx + dy * dy + dz * dz) as f64).sqrt() / f64::from(POSITION_SCALE)
}

// ── 校验：预算 clamp 与校正 ──────────────────────────────

#[test]
fn validate_clamps_excessive_displacement() {
    let config = validate_config();
    let last = mov(vec3(0, 0, 0));
    // 预算 1000px；上报 2000px 应被 clamp 回 1000px 处，预算清零。
    let reported = mov(vec3(2000, 0, 0));
    let budget = 1000.0;
    let result = validate_movement(&last, &reported, budget, config.bounds);
    assert!(result.corrected);
    assert_eq!(result.accepted.pos.x, px(1000));
    assert_eq!(result.accepted.pos.y, 0);
    assert_eq!(result.remaining_budget_px, 0.0);
}

#[test]
fn validate_accepts_within_budget() {
    let config = validate_config();
    let last = mov(vec3(0, 0, 0));
    let reported = mov(vec3(500, 0, 0));
    let budget = 1000.0;
    let result = validate_movement(&last, &reported, budget, config.bounds);
    assert!(!result.corrected);
    assert_eq!(result.accepted.pos.x, px(500));
    assert_eq!(result.remaining_budget_px, 500.0);
}

#[test]
fn validate_normalizes_bad_facing() {
    let config = SyncConfig::default();
    let last = mov(vec3(0, 0, 0));
    let mut reported = mov(vec3(0, 0, 0));
    reported.facing = 5;
    let budget = 100.0;
    let result = validate_movement(&last, &reported, budget, config.bounds);
    assert!(result.corrected);
    assert_eq!(result.accepted.facing, 0);
}

#[test]
fn validate_clamps_to_bounds() {
    let config = SyncConfig {
        bounds: Some(SceneBounds {
            min_x: px(0),
            min_y: px(0),
            min_z: px(0),
            max_x: px(100),
            max_y: px(100),
            max_z: px(100),
        }),
        ..SyncConfig::default()
    };
    let last = mov(vec3(0, 0, 0));
    let reported = mov(vec3(500, 0, 0));
    // 预算充足（1000px）时不触发速度 clamp，但超出 max_x=100px 边界，应被 clamp。
    let budget = 1000.0;
    let result = validate_movement(&last, &reported, budget, config.bounds);
    assert!(result.corrected);
    assert_eq!(result.accepted.pos.x, px(100));
}

#[test]
fn validate_extreme_i32_axis_and_diagonal_deltas_stay_finite_and_budget_bounded() {
    // 修复前：先做 i32 相减再拓宽，debug 溢出 panic、release 回绕；各轴平方饱和后再相加仍会溢出。
    let config = validate_config();
    let cap = config.budget_cap_px();
    let extremes = [
        (
            TownVec3 {
                x: i32::MIN,
                y: i32::MIN,
                z: i32::MIN,
            },
            TownVec3 {
                x: i32::MAX,
                y: i32::MAX,
                z: i32::MAX,
            },
        ),
        (
            TownVec3 {
                x: i32::MAX,
                y: i32::MAX,
                z: i32::MAX,
            },
            TownVec3 {
                x: i32::MIN,
                y: i32::MIN,
                z: i32::MIN,
            },
        ),
        (
            TownVec3 {
                x: i32::MIN,
                y: i32::MAX,
                z: i32::MIN,
            },
            TownVec3 {
                x: i32::MAX,
                y: i32::MIN,
                z: i32::MAX,
            },
        ),
        (
            TownVec3 {
                x: i32::MIN,
                y: 0,
                z: 0,
            },
            TownVec3 {
                x: i32::MAX,
                y: 0,
                z: 0,
            },
        ),
        (
            TownVec3 {
                x: i32::MAX,
                y: 0,
                z: 0,
            },
            TownVec3 {
                x: i32::MIN,
                y: 0,
                z: 0,
            },
        ),
        (
            TownVec3 {
                x: 0,
                y: i32::MIN,
                z: 0,
            },
            TownVec3 {
                x: 0,
                y: i32::MAX,
                z: 0,
            },
        ),
        (
            TownVec3 {
                x: 0,
                y: 0,
                z: i32::MAX,
            },
            TownVec3 {
                x: 0,
                y: 0,
                z: i32::MIN,
            },
        ),
    ];
    for (from, to) in extremes {
        let last = mov(from.clone());
        let reported = mov(to);
        let budget = cap;
        let result = validate_movement(&last, &reported, budget, config.bounds);
        assert!(result.corrected);
        assert_eq!(result.remaining_budget_px, 0.0);
        let dist = displacement_px(&last.pos, &result.accepted.pos);
        assert!(dist.is_finite());
        assert!(dist <= f64::from(cap) + 0.01);
    }

    let last = mov(TownVec3 {
        x: i32::MAX - px(10),
        y: i32::MIN + px(10),
        z: 0,
    });
    let reported = mov(TownVec3 {
        x: i32::MAX - px(5),
        y: i32::MIN + px(15),
        z: 0,
    });
    let budget = cap;
    let result = validate_movement(&last, &reported, budget, config.bounds);
    assert!(!result.corrected);
    assert_eq!(result.accepted.pos, reported.pos);
    assert!(result.remaining_budget_px < cap);
    assert!(result.remaining_budget_px > 0.0);
}

#[test]
fn move_report_extreme_i32_delta_clamps_without_wrap_and_keeps_aoi() {
    // 修复前：完整 i32 端点差在校正重建时收窄，AOI 刷新也会踩到溢出路径。
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    let origin = TownVec3 {
        x: i32::MIN,
        y: i32::MIN,
        z: i32::MIN,
    };
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, origin.clone()));
    manager.enter_scene(
        7,
        1,
        enter_map(
            11,
            101,
            1001,
            TownVec3 {
                x: i32::MIN + px(1),
                y: i32::MIN,
                z: i32::MIN,
            },
        ),
    );
    let result = manager.move_report(
        10,
        report(
            TownVec3 {
                x: i32::MAX,
                y: i32::MAX,
                z: i32::MAX,
            },
            1,
        ),
    );
    assert!(result.correction.is_some());
    let pos = player_pos(&manager, 100);
    let dist = displacement_px(&origin, &pos);
    assert!(dist.is_finite());
    assert!(dist <= f64::from(validate_config().budget_cap_px()) + 0.01);
    assert!(manager.player_scenes.contains_key(&100));
    assert!(manager.player_scenes.contains_key(&101));
}

// ── 移动上报：位移预算（token bucket） ───────────────────

#[test]
fn move_report_burst_absorbs_bunched_reports() {
    let mut manager = SceneManager::new(validate_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));

    let base = Instant::now();
    // 注入 1 秒历史时间，使预算累积到上限（500px）。
    set_player_last_report(&mut manager, 100, base - std::time::Duration::from_secs(1));

    // 两次诚实上报几乎同时到达（~0 间隔）：预算吸收突发，均不应校正。
    let r1 = manager.move_report_at(10, report(vec3(55, 0, 0), 1), base);
    assert!(r1.correction.is_none());
    let r2 = manager.move_report_at(
        10,
        report(vec3(110, 0, 0), 2),
        base + std::time::Duration::from_millis(1),
    );
    assert!(r2.correction.is_none());
    assert_eq!(player_pos(&manager, 100), vec3(110, 0, 0));
}

#[test]
fn move_report_clamps_teleport_jump_to_budget() {
    let mut manager = SceneManager::new(validate_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));

    // 进入场景预算置满（500px）；传送级跳跃应被 clamp 到预算上限并校正。
    let result = manager.move_report(10, report(vec3(10000, 0, 0), 1));
    assert!(result.correction.is_some());
    let correction = result.correction.unwrap();
    assert_eq!(correction.client_seq, 1);
    assert_eq!(correction.pos, Some(vec3(500, 0, 0)));
    assert_eq!(player_pos(&manager, 100), vec3(500, 0, 0));
}

// ── 校正确认：丢弃在途上报 ───────────────────────────────

#[test]
fn move_report_drops_stale_ack_and_processes_acked() {
    let mut manager = SceneManager::new(validate_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));

    let base = Instant::now();
    // 传送级跳跃 → 校正到预算上限（500px），pending = seq 1。
    let r1 = manager.move_report_at(10, report(vec3(10000, 0, 0), 1), base);
    assert!(r1.correction.is_some());
    assert_eq!(player_pos(&manager, 100), vec3(500, 0, 0));

    // 在途报告（ack=0 < pending=1）应被丢弃：位置不变、无新校正、预算时间不推进。
    let r2 = manager.move_report_at(
        10,
        report(vec3(9000, 0, 0), 2),
        base + std::time::Duration::from_millis(10),
    );
    assert!(r2.correction.is_none());
    assert_eq!(player_pos(&manager, 100), vec3(500, 0, 0));

    // 1 秒后 ack 匹配 pending 的报告被正常处理（预算已恢复，小位移直接接受）。
    let r3 = manager.move_report_at(
        10,
        report_with_ack(vec3(600, 0, 0), 3, 1),
        base + std::time::Duration::from_secs(1),
    );
    assert!(r3.correction.is_none());
    assert_eq!(player_pos(&manager, 100), vec3(600, 0, 0));
}

// ── send-on-change 批处理 ───────────────────────────────

#[test]
fn tick_batches_only_changed_players() {
    let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 0)));

    // 首次 tick：两者都刚进入，应各自广播基线给对方。
    let pushes = manager.tick(1_000);
    // 玩家 100 与 101 各自收到一条 states 批次。
    assert_eq!(pushes.player_states.len(), 2);

    // 第二次 tick：无人变化，无广播。
    let pushes = manager.tick(2_000);
    assert!(pushes.player_states.is_empty());
}

// ── AOI 进入/离开 ───────────────────────────────────────

#[test]
fn batches_capture_recipient_entry_ids_and_keep_them_after_same_session_retry() {
    let session = BackendSession::new(backend_framework::service_id::SERVICE_ID_TOWN, 7);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    session.set_gateway_tx(sender);
    let shared = TownShared {
        session,
        instance_id: 7,
        manager: Mutex::new(SceneManager::new(aoi_config(), test_tables())),
    };
    let mut manager = shared.manager.lock().unwrap();
    let initial = manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), 10));
    assert_eq!(initial.response.enter_id, 10);
    let second = manager.enter_scene(7, 1, attempt(enter_map(11, 101, 1001, vec3(1, 0, 0)), 20));
    assert_eq!(second.response.enter_id, 20);
    assert_eq!(second.pushes.player_enter[0].1.enter_id, 10);
    let mut batches = vec![second.pushes, manager.tick(1)];
    for (session_id, player_id) in [(10, 100), (11, 101)] {
        batches.push(manager.update_appearance(
            1,
            TownUpdateAppearanceReq {
                session_id,
                player_id,
                appearance: Some(appearance(2, "updated")),
            },
        ));
    }
    let leaving = manager.move_report(
        11,
        TownMoveReport {
            enter_id: 20,
            ..report(vec3(20, 0, 0), 1)
        },
    );
    assert_eq!(leaving.pushes.player_leave.len(), 2);
    batches.push(leaving.pushes);
    batches.push(
        manager
            .move_report(
                11,
                TownMoveReport {
                    enter_id: 20,
                    ..report(vec3(1, 0, 0), 2)
                },
            )
            .pushes,
    );
    let retry = manager.enter_scene(7, 1, attempt(enter_map(11, 101, 1001, vec3(1, 0, 0)), 21));
    assert_eq!(retry.response.enter_id, 21);
    assert_eq!(
        manager.scenes[&manager.player_scenes[&101]].players[&101].enter_id,
        21
    );
    drop(manager);

    // 故意在重入后才发送之前生成的四类批次，旧离开通知也必须保持旧编号。
    for batch in batches {
        shared.send_pushes(batch);
    }
    let mut kinds = HashSet::new();
    while let Ok(data) = receiver.try_recv() {
        let mut bytes = data.as_ref().into();
        let frame = backend_framework::codec::try_extract_frame(&mut bytes)
            .unwrap()
            .unwrap();
        let (enter_id, kind) =
            match protocol::message_map::decode_message(u32::from(frame.msg_id), &frame.payload)
                .unwrap()
            {
                MessageType::TownScenePlayerEnterPush(push) => (push.enter_id, "enter"),
                MessageType::TownScenePlayerLeavePush(push) => (push.enter_id, "leave"),
                MessageType::TownScenePlayerAppearancePush(push) => (push.enter_id, "appearance"),
                MessageType::TownScenePlayerStatesPush(push) => (push.enter_id, "states"),
                _ => panic!("unexpected town push"),
            };
        assert_eq!(enter_id, if frame.session_id == 10 { 10 } else { 20 });
        kinds.insert((frame.session_id, kind));
    }
    assert_eq!(
        kinds,
        HashSet::from([
            (10, "enter"),
            (10, "leave"),
            (10, "appearance"),
            (10, "states"),
            (11, "enter"),
            (11, "leave"),
            (11, "appearance"),
            (11, "states"),
        ])
    );

    // 响应尚未交给客户端时，后续增量也能用同一新编号归属到这份快照。
    shared.move_report(
        11,
        TownMoveReport {
            enter_id: 21,
            ..report(vec3(2, 0, 0), 1)
        },
    );
    shared.move_report(
        10,
        TownMoveReport {
            enter_id: 10,
            ..report(vec3(1, 0, 0), 1)
        },
    );
    shared.tick();
    let mut saw_current = false;
    while let Ok(data) = receiver.try_recv() {
        let mut bytes = data.as_ref().into();
        let frame = backend_framework::codec::try_extract_frame(&mut bytes)
            .unwrap()
            .unwrap();
        if frame.session_id == 11 {
            let MessageType::TownScenePlayerStatesPush(push) =
                protocol::message_map::decode_message(u32::from(frame.msg_id), &frame.payload)
                    .unwrap()
            else {
                panic!("expected current state batch");
            };
            assert_eq!(push.enter_id, retry.response.enter_id);
            saw_current = true;
        }
    }
    assert!(saw_current);
}

#[test]
fn same_scene_retry_rejects_old_moves_before_budget_ack_or_state_changes() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    let old_correction = manager
        .move_report(10, report(vec3(10_000, 0, 0), 1))
        .correction
        .unwrap();
    assert_eq!(old_correction.enter_id, 1);
    let retry = manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), 2));
    assert_eq!(retry.response.enter_id, 2);
    manager.tick(1);
    let scene_id = manager.player_scenes[&100];
    let before = manager.scenes[&scene_id].players[&100].clone();
    let future = before.last_report_at + std::time::Duration::from_secs(2);
    for enter_id in [0, 1, 3] {
        let result = manager.move_report_at(
            10,
            TownMoveReport {
                enter_id,
                ..report_with_ack(vec3(10_000, 0, 0), 100, u32::MAX)
            },
            future,
        );
        assert!(result.correction.is_none());
        assert!(result.pushes.player_enter.is_empty() && result.pushes.player_leave.is_empty());
        let after = &manager.scenes[&scene_id].players[&100];
        assert_eq!(after.movement.to_proto(), before.movement.to_proto());
        assert_eq!(after.last_report_at, before.last_report_at);
        assert_eq!(after.move_budget_px, before.move_budget_px);
        assert_eq!(after.pending_correction_seq, before.pending_correction_seq);
        assert!(after.motion.pending.is_empty());
        assert_eq!(after.motion.seq, before.motion.seq);
    }
    let current = manager
        .move_report_at(
            10,
            TownMoveReport {
                enter_id: 2,
                ..report(vec3(10_000, 0, 0), 2)
            },
            future,
        )
        .correction
        .unwrap();
    assert_eq!((old_correction.enter_id, current.enter_id), (1, 2));
    let before = manager.scenes[&scene_id].players[&100].clone();
    manager.move_report_at(
        10,
        TownMoveReport {
            enter_id: 1,
            ..report_with_ack(vec3(0, 0, 0), 3, current.client_seq)
        },
        future + std::time::Duration::from_secs(2),
    );
    let after = &manager.scenes[&scene_id].players[&100];
    assert_eq!(after.pending_correction_seq, Some(current.client_seq));
    assert_eq!(after.move_budget_px, before.move_budget_px);
    assert_eq!(after.last_report_at, before.last_report_at);
}

#[test]
fn stale_enter_attempts_cannot_replace_a_newer_scene_even_after_explicit_leave() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1002, vec3(10, 0, 0)), 2));
    for enter_id in [0, 1, 2] {
        let result = manager.enter_scene(
            7,
            1,
            attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), enter_id),
        );
        assert_eq!(result.response.enter_id, enter_id);
        assert_eq!(result.response.code, if enter_id == 0 { 400 } else { 409 });
        assert!(result.pushes.player_enter.is_empty() && result.pushes.player_leave.is_empty());
        assert_eq!(player_pos(&manager, 100), vec3(10, 0, 0));
        assert!(manager.scenes_by_key.contains_key(&SceneKey::Map(1002)));
    }
    manager.leave_scene(
        1,
        TownLeaveSceneReq {
            session_id: 10,
            player_id: 100,
        },
    );
    assert!(manager.scenes.is_empty());
    assert_eq!(manager.attempts.len(), 1);
    let result = manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    assert_eq!((result.response.code, result.response.enter_id), (409, 1));
    assert!(manager.scenes.is_empty());

    // 失败尝试同样只占该会话的一条记录，不能让更旧请求随后复活。
    for enter_id in 3..=100 {
        let result = manager.enter_scene(
            7,
            1,
            attempt(enter_map(10, 100, 4242, vec3(0, 0, 0)), enter_id),
        );
        assert_eq!(
            (result.response.code, result.response.enter_id),
            (400, enter_id)
        );
        assert_eq!(manager.attempts.len(), 1);
    }
    manager.leave_session(10);
    assert_eq!(manager.attempts.len(), 0);
    assert_eq!(
        manager
            .enter_scene(7, 2, enter_map(10, 100, 1001, vec3(0, 0, 0)))
            .response
            .code,
        0
    );
    manager.leave_game_instance(2);
    assert_eq!(manager.attempts.len(), 0);
    assert!(manager.scenes.is_empty());
}

#[test]
fn corrected_aoi_crossing_sends_enter_then_leave_before_appearance_and_tick_states() {
    let session = BackendSession::new(backend_framework::service_id::SERVICE_ID_TOWN, 7);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    session.set_gateway_tx(tx);
    let shared = TownShared {
        session,
        instance_id: 7,
        manager: Mutex::new(SceneManager::new(aoi_config(), test_tables())),
    };
    for (sid, player, entry, x) in [(10, 100, 1, 0), (11, 101, 2, 5), (12, 102, 3, 505)] {
        let response = shared.enter_scene(
            1,
            attempt(enter_map(sid, player, 1001, vec3(x, 0, 0)), entry),
        );
        assert_eq!(response.code, 0);
    }
    // Flush initial subscriptions and baselines before the measured interval.
    shared.tick();
    while rx.try_recv().is_ok() {}

    // Full first-report budget clamps to 500 px, swapping exactly one neighbor each way.
    shared.move_report(10, report(vec3(800, 0, 0), 7));
    let updated = appearance(2, "updated");
    shared.update_appearance(
        1,
        TownUpdateAppearanceReq {
            session_id: 10,
            player_id: 100,
            appearance: Some(updated.clone()),
        },
    );
    shared.tick();

    let mut next = |sid| {
        let data = rx.try_recv().expect("missing town push");
        let mut bytes = data.as_ref().into();
        let frame = backend_framework::codec::try_extract_frame(&mut bytes)
            .unwrap()
            .unwrap();
        assert!(bytes.is_empty());
        assert_eq!((frame.session_id, frame.serial), (sid, 0));
        protocol::message_map::decode_message(frame.msg_id.into(), &frame.payload).unwrap()
    };
    let MessageType::TownTownPositionCorrectionPush(correction) = next(10) else {
        panic!("expected correction");
    };
    assert_eq!((correction.enter_id, correction.client_seq), (1, 7));
    assert_eq!(correction.pos, Some(vec3(500, 0, 0)));
    for (sid, entry, player, x) in [(12, 3, 100, 500), (10, 1, 102, 505)] {
        let MessageType::TownScenePlayerEnterPush(push) = next(sid) else {
            panic!("expected player enter");
        };
        let info = push.player.unwrap();
        assert_eq!((push.enter_id, info.player_id), (entry, player));
        assert_eq!(info.appearance, Some(appearance(1, "p")));
        assert_eq!(info.movement.unwrap().pos, Some(vec3(x, 0, 0)));
    }
    for (sid, entry, player) in [(11, 2, 100), (10, 1, 101)] {
        let MessageType::TownScenePlayerLeavePush(push) = next(sid) else {
            panic!("expected player leave");
        };
        assert_eq!((push.enter_id, push.player_id), (entry, player));
    }
    let MessageType::TownScenePlayerAppearancePush(push) = next(12) else {
        panic!("expected appearance");
    };
    assert_eq!((push.enter_id, push.player_id), (3, 100));
    assert_eq!(push.appearance, Some(updated));
    let MessageType::TownScenePlayerStatesPush(push) = next(12) else {
        panic!("expected states");
    };
    assert_eq!(push.enter_id, 3);
    assert_eq!(push.tick_ms, aoi_config().tick_ms);
    assert_eq!(push.players.len(), 1);
    assert_eq!(push.players[0].player_id, 100);
    assert_eq!(push.players[0].motion_seq, 2);
    assert!(push.players[0].reset_motion);
    assert_eq!(push.players[0].elapsed_frames, 0);
    assert_eq!(
        push.players[0].movement.as_ref().unwrap().pos,
        correction.pos
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn concurrent_moves_appearance_and_ticks_preserve_subscription_order_on_the_wire() {
    let session = BackendSession::new(backend_framework::service_id::SERVICE_ID_TOWN, 7);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    session.set_gateway_tx(sender);
    let shared = TownShared {
        session,
        instance_id: 7,
        manager: Mutex::new(SceneManager::new(
            SyncConfig {
                burst_seconds: 100.0,
                ..aoi_config()
            },
            test_tables(),
        )),
    };
    shared.enter_scene(1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    shared.enter_scene(1, enter_map(11, 101, 1001, vec3(30, 0, 0)));
    assert!(receiver.try_recv().is_err());

    let start = std::sync::Barrier::new(3);
    std::thread::scope(|scope| {
        for (session_id, player_id, offset) in [(10, 100, 0), (11, 101, 1)] {
            let shared = &shared;
            let start = &start;
            scope.spawn(move || {
                start.wait();
                for seq in 1..=256 {
                    // 每 30 个采样模拟经过一秒，保持并发压力并让全部上报通过速率门禁。
                    if seq % 30 == 1 {
                        let mut manager = shared.manager.lock().unwrap();
                        set_player_last_report(
                            &mut manager,
                            player_id,
                            Instant::now() - std::time::Duration::from_secs(1),
                        );
                    }
                    let x = if seq % 2 == 0 { 0 } else { 20 } + offset;
                    shared.move_report(session_id, report(vec3(x, 0, 0), seq));
                    if seq % 8 == 0 {
                        shared.update_appearance(
                            1,
                            TownUpdateAppearanceReq {
                                session_id,
                                player_id,
                                appearance: Some(appearance(1, "updated")),
                            },
                        );
                    }
                }
            });
        }
        let shared = &shared;
        let start = &start;
        scope.spawn(move || {
            start.wait();
            for _ in 0..64 {
                shared.tick();
            }
        });
    });

    let mut visible = HashMap::from([(10, HashSet::new()), (11, HashSet::new())]);
    let mut crossings = 0;
    while let Ok(data) = receiver.try_recv() {
        let mut bytes = data.as_ref().into();
        let frame = backend_framework::codec::try_extract_frame(&mut bytes)
            .unwrap()
            .unwrap();
        let known = visible.get_mut(&frame.session_id).unwrap();
        match protocol::message_map::decode_message(u32::from(frame.msg_id), &frame.payload)
            .unwrap()
        {
            MessageType::TownScenePlayerEnterPush(push) => {
                let info = push.player.unwrap();
                assert!(info.appearance.is_some() && info.movement.is_some());
                assert!(
                    known.insert(info.player_id),
                    "duplicate enter without leave"
                );
                crossings += 1;
            }
            MessageType::TownScenePlayerLeavePush(push) => {
                assert!(
                    known.remove(&push.player_id),
                    "leave without a matching enter"
                );
                crossings += 1;
            }
            MessageType::TownScenePlayerAppearancePush(push) => {
                assert!(
                    known.contains(&push.player_id),
                    "appearance outside subscription"
                );
            }
            MessageType::TownScenePlayerStatesPush(push) => {
                for entry in push.players {
                    assert!(
                        known.contains(&entry.player_id),
                        "state outside subscription"
                    );
                }
            }
            _ => panic!("unexpected town push"),
        }
    }
    assert!(crossings > 0);
    let manager = shared.manager.lock().unwrap();
    for id in [100, 101] {
        assert_eq!(
            manager.scenes[&manager.player_scenes[&id]].players[&id]
                .motion
                .seq,
            257
        );
    }
    assert_eq!(visible[&10], *player_neighbors(&manager, 100));
    assert_eq!(visible[&11], *player_neighbors(&manager, 101));
}

#[test]
fn aoi_snapshot_contains_self_and_only_subscribed_ground_neighbors() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(6, 1000, 8)));
    manager.enter_scene(7, 1, enter_map(12, 102, 1001, vec3(0, 0, 11)));
    let result = manager.enter_scene(7, 1, enter_map(13, 103, 1001, vec3(0, 500, 0)));

    assert_eq!(
        snapshot_ids(&result.response),
        HashSet::from([100, 101, 103])
    );
    assert_eq!(
        enter_pairs(&result.pushes),
        HashSet::from([(10, 103), (11, 103)])
    );
    assert_eq!(result.pushes.player_enter.len(), 2);
    let neighbor = result
        .response
        .players
        .iter()
        .find(|p| p.player_id == 101)
        .unwrap();
    assert_eq!(
        neighbor.movement.as_ref().unwrap().pos,
        Some(vec3(6, 1000, 8))
    );
    assert_eq!(neighbor.appearance, Some(appearance(1, "p")));
    assert_eq!(player_neighbors(&manager, 103), &HashSet::from([100, 101]));
    assert!(player_neighbors(&manager, 100).contains(&103));
    assert!(player_neighbors(&manager, 101).contains(&103));
    assert!(!player_neighbors(&manager, 102).contains(&103));
}

#[test]
fn scene_players_filters_only_subscribed_queries_and_keeps_sorted_rows_aligned() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    for (session_id, player_id, x, enter_id) in [(10, 102, 0, 4), (11, 100, 9, 7), (12, 101, 50, 2)]
    {
        let req = attempt(
            enter_map(session_id, player_id, 1001, vec3(x, 0, 0)),
            enter_id,
        );
        assert_eq!(manager.enter_scene(7, 1, req).response.code, 0);
    }
    // 近邻的最新尝试和当前入场编号不同，远处玩家的 id 排在近邻与请求者之间。
    let rejected = attempt(enter_map(11, 100, 4242, vec3(0, 0, 0)), 8);
    assert_eq!(manager.enter_scene(7, 1, rejected).response.code, 400);

    let query = |session_id, player_id, subscribed_only| {
        let req = scene_players_req(session_id, player_id, subscribed_only);
        let snapshot = manager.scene_players(1, req);
        assert_eq!(snapshot.code, 0);
        assert_eq!(snapshot.players.len(), snapshot.player_ids.len());
        for (info, &id) in snapshot.players.iter().zip(&snapshot.player_ids) {
            assert_eq!(info.player_id, id);
            assert_eq!(
                info.movement.as_ref().unwrap().pos,
                Some(player_pos(&manager, id))
            );
        }
        snapshot
    };
    let all = query(10, 102, false);
    assert_eq!(all.player_ids, [100, 101, 102]);
    assert_eq!(all.enter_ids, [8, 2, 4]);
    assert_eq!(all.accepted_enter_ids, [7, 2, 4]);
    assert_eq!(query(12, 101, false), all);

    let visible = query(10, 102, true);
    assert_eq!(visible.player_ids, [100, 102]);
    assert_eq!(visible.enter_ids, [8, 4]);
    assert_eq!(visible.accepted_enter_ids, [7, 4]);
    assert_eq!(query(11, 100, true), visible);
    let isolated = query(12, 101, true);
    assert_eq!(isolated.player_ids, [101]);
    assert_eq!(isolated.enter_ids, [2]);
    assert_eq!(isolated.accepted_enter_ids, [2]);
}

#[test]
fn scene_players_uses_live_subscriptions_across_aoi_hysteresis() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(9, 0, 0)));

    // 同为 11px，从近处移出时仍订阅，从退出半径外返回时尚未重新订阅。
    for (seq, x, subscribed) in [
        (1, 11, true),
        (2, 12, true),
        (3, 13, false),
        (4, 11, false),
        (5, 10, true),
    ] {
        let result = manager.move_report(11, report(vec3(x, 0, 0), seq));
        assert!(result.correction.is_none());
        let all = manager.scene_players(1, scene_players_req(10, 100, false));
        assert_eq!(all.player_ids, [100, 101]);
        let visible = manager.scene_players(1, scene_players_req(10, 100, true));
        if subscribed {
            assert_eq!(visible, all);
        } else {
            assert_eq!(visible.player_ids, [100]);
        }
    }
}

#[test]
fn scene_players_without_aoi_returns_the_whole_scene_for_both_scopes() {
    let mut manager = SceneManager::new(validate_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(1000, 0, 0)));
    manager.enter_scene(7, 1, enter_map(12, 102, 1002, vec3(0, 0, 0)));

    let all = manager.scene_players(1, scene_players_req(11, 101, false));
    assert_eq!(all.code, 0);
    assert_eq!(all.player_ids, [100, 101]);
    let visible = manager.scene_players(1, scene_players_req(11, 101, true));
    assert_eq!(visible, all);
}

#[test]
fn moving_player_discovers_stationary_neighbor_and_both_receive_complete_crossings() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(25, 0, 25)));
    manager.enter_scene(7, 1, enter_map(12, 102, 1001, vec3(100, 0, 100)));
    manager.tick(1);

    let result = manager.move_report(11, report(vec3(0, 0, 10), 1));
    assert!(result.correction.is_none());
    assert_eq!(
        enter_pairs(&result.pushes),
        HashSet::from([(10, 101), (11, 100)])
    );
    assert_eq!(result.pushes.player_enter.len(), 2);
    for (sid, push) in &result.pushes.player_enter {
        let info = push.player.as_ref().unwrap();
        assert_eq!(info.appearance, Some(appearance(1, "p")));
        assert_eq!(
            info.movement,
            Some(if *sid == 10 {
                report(vec3(0, 0, 10), 1).movement.unwrap()
            } else {
                mov(vec3(0, 0, 0)).to_proto()
            })
        );
    }
    assert_eq!(state_pairs(&manager.tick(2)), HashSet::from([(10, 101)]));
    assert_eq!(player_neighbors(&manager, 100), &HashSet::from([101]));
    assert_eq!(player_neighbors(&manager, 101), &HashSet::from([100]));

    let result = manager.move_report(11, report(vec3(0, 0, 13), 2));
    assert!(result.correction.is_none());
    assert_eq!(
        leave_pairs(&result.pushes),
        HashSet::from([(10, 101), (11, 100)])
    );
    assert!(result.pushes.player_enter.is_empty());
    assert!(player_neighbors(&manager, 100).is_empty());
    assert!(player_neighbors(&manager, 101).is_empty());
    assert!(manager.tick(3).player_states.is_empty());
}

#[test]
fn aoi_hysteresis_preserves_subscriptions_until_exit_and_requires_enter_to_resubscribe() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 9)));

    for (seq, z) in [10, 11, 12, 11, 10, 12].into_iter().enumerate() {
        let result = manager.move_report(11, report(vec3(0, 0, z), seq as u32 + 1));
        assert!(result.correction.is_none());
        assert!(result.pushes.player_enter.is_empty());
        assert!(result.pushes.player_leave.is_empty());
        assert_eq!(player_neighbors(&manager, 100), &HashSet::from([101]));
        assert_eq!(player_neighbors(&manager, 101), &HashSet::from([100]));
    }
    let result = manager.move_report(11, report(vec3(0, 0, 13), 7));
    assert_eq!(
        leave_pairs(&result.pushes),
        HashSet::from([(10, 101), (11, 100)])
    );
    let result = manager.move_report(11, report(vec3(0, 0, 11), 8));
    assert!(result.pushes.player_enter.is_empty());
    assert!(player_neighbors(&manager, 100).is_empty());
    let result = manager.move_report(11, report(vec3(0, 0, 10), 9));
    assert_eq!(
        enter_pairs(&result.pushes),
        HashSet::from([(10, 101), (11, 100)])
    );
}

#[test]
fn invalid_weapon_does_not_replace_accepted_appearance_or_broadcast() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    let mut enter = enter_map(10, 100, 1001, vec3(0, 0, 0));
    enter.appearance.as_mut().unwrap().current_weapon_id = Some(3001);
    assert_eq!(manager.enter_scene(7, 1, enter.clone()).response.code, 0);
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 1)));
    for invalid in [
        None,
        Some(TownAppearance::default()),
        Some(TownAppearance {
            current_weapon_id: Some(-1),
            ..Default::default()
        }),
    ] {
        enter.enter_id += 1;
        enter.appearance = invalid.clone();
        assert_eq!(manager.enter_scene(7, 1, enter.clone()).response.code, 400);
        let pushes = manager.update_appearance(
            1,
            TownUpdateAppearanceReq {
                session_id: 10,
                player_id: 100,
                appearance: invalid,
            },
        );
        assert!(pushes.player_appearance.is_empty());
        assert_eq!(
            manager.scenes[&manager.player_scenes[&100]].players[&100]
                .appearance
                .current_weapon_id,
            Some(3001)
        );
    }
    let pushes = manager.update_appearance(
        1,
        TownUpdateAppearanceReq {
            session_id: 10,
            player_id: 100,
            appearance: Some(appearance(1, "p")),
        },
    );
    assert_eq!(
        pushes.player_appearance[0]
            .1
            .appearance
            .as_ref()
            .unwrap()
            .current_weapon_id,
        Some(0)
    );
}

#[test]
fn appearance_and_tick_use_the_same_interest_including_hysteresis() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 9)));
    manager.enter_scene(7, 1, enter_map(12, 102, 1001, vec3(0, 0, 100)));
    manager.enter_scene(7, 1, enter_map(13, 103, 1002, vec3(0, 0, 0)));
    assert_eq!(
        state_pairs(&manager.tick(1)),
        HashSet::from([(10, 101), (11, 100)])
    );

    manager.move_report(11, report(vec3(0, 0, 11), 1));
    let updated = appearance(2, "updated");
    let pushes = manager.update_appearance(
        1,
        TownUpdateAppearanceReq {
            session_id: 11,
            player_id: 101,
            appearance: Some(updated.clone()),
        },
    );
    assert_eq!(
        pushes.player_appearance,
        vec![(
            10,
            ScenePlayerAppearancePush {
                enter_id: 1,
                player_id: 101,
                appearance: Some(updated.clone()),
            }
        )]
    );
    assert_eq!(state_pairs(&manager.tick(2)), HashSet::from([(10, 101)]));

    manager.move_report(11, report(vec3(0, 0, 13), 2));
    assert!(manager.tick(3).player_states.is_empty());
    assert!(
        manager
            .update_appearance(
                1,
                TownUpdateAppearanceReq {
                    session_id: 11,
                    player_id: 101,
                    appearance: Some(updated.clone()),
                }
            )
            .player_appearance
            .is_empty()
    );

    // 未订阅期间的外观也必须出现在下一次进入快照里。
    let result = manager.move_report(11, report(vec3(0, 0, 10), 3));
    assert_eq!(
        result
            .pushes
            .player_enter
            .iter()
            .find(|(sid, _)| *sid == 10)
            .unwrap()
            .1
            .player
            .as_ref()
            .unwrap()
            .appearance,
        Some(updated)
    );
}

#[test]
fn aoi_movement_across_negative_grid_cells_updates_both_sides() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(-15, 0, -15)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(6, 0, 6)));
    let result = manager.move_report(11, report(vec3(-9, 0, -9), 1));
    assert!(result.correction.is_none());
    assert_eq!(
        enter_pairs(&result.pushes),
        HashSet::from([(10, 101), (11, 100)])
    );
    let result = manager.move_report(11, report(vec3(-30, 0, -30), 2));
    assert_eq!(
        leave_pairs(&result.pushes),
        HashSet::from([(10, 101), (11, 100)])
    );
    let result = manager.move_report(11, report(vec3(-18, 0, -18), 3));
    assert_eq!(
        enter_pairs(&result.pushes),
        HashSet::from([(10, 101), (11, 100)])
    );
}

#[test]
fn aoi_enter_handles_full_protocol_coordinate_range() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(
        7,
        1,
        enter_map(
            10,
            100,
            1001,
            TownVec3 {
                x: i32::MIN,
                y: 0,
                z: i32::MIN,
            },
        ),
    );
    let result = manager.enter_scene(
        7,
        1,
        enter_map(
            11,
            101,
            1001,
            TownVec3 {
                x: i32::MAX,
                y: 0,
                z: i32::MAX,
            },
        ),
    );
    assert_eq!(snapshot_ids(&result.response), HashSet::from([101]));
    assert!(result.pushes.player_enter.is_empty());
}

#[test]
fn aoi_reentry_moves_subscriptions_and_disconnect_removes_grid_membership() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 1)));
    manager.enter_scene(7, 3, enter_map(12, 102, 1001, vec3(0, 0, 100)));
    let mut req = enter_map(21, 101, 1001, vec3(0, 0, 99));
    req.appearance = Some(appearance(2, "reentered"));
    let result = manager.enter_scene(7, 2, req);
    assert_eq!(snapshot_ids(&result.response), HashSet::from([101, 102]));
    assert_eq!(leave_pairs(&result.pushes), HashSet::from([(10, 101)]));
    assert_eq!(enter_pairs(&result.pushes), HashSet::from([(12, 101)]));
    assert_eq!(
        result.pushes.player_enter[0]
            .1
            .player
            .as_ref()
            .unwrap()
            .appearance,
        Some(appearance(2, "reentered"))
    );
    assert!(player_neighbors(&manager, 100).is_empty());
    assert_eq!(player_neighbors(&manager, 102), &HashSet::from([101]));
    assert!(!manager.session_players.contains_key(&11));
    assert_eq!(manager.session_players.get(&21), Some(&101));
    assert!(manager.leave_session(11).player_leave.is_empty());
    manager.leave_game_instance(1);
    assert!(manager.player_scenes.contains_key(&101));
    assert_eq!(
        leave_pairs(&manager.leave_session(21)),
        HashSet::from([(12, 101)])
    );
    assert!(player_neighbors(&manager, 102).is_empty());

    let result = manager.enter_scene(7, 3, enter_map(13, 103, 1001, vec3(0, 0, 99)));
    assert_eq!(snapshot_ids(&result.response), HashSet::from([102, 103]));
    assert_eq!(enter_pairs(&result.pushes), HashSet::from([(12, 103)]));
    assert_eq!(
        leave_pairs(&manager.leave_session(12)),
        HashSet::from([(13, 102)])
    );
    manager.leave_session(13);
    assert!(manager.scenes.is_empty());
    assert!(manager.scenes_by_key.is_empty());
    assert!(manager.session_players.is_empty());
    assert!(manager.player_scenes.is_empty());
}

#[test]
fn aoi_reentry_keeps_hysteresis_and_refreshes_retained_neighbors_appearance() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 5)));
    let mut req = enter_map(20, 100, 1001, vec3(0, 0, -6));
    req.appearance = Some(appearance(3, "new appearance"));
    let result = manager.enter_scene(7, 2, req);
    assert_eq!(snapshot_ids(&result.response), HashSet::from([100, 101]));
    assert!(result.pushes.player_enter.is_empty());
    assert!(result.pushes.player_leave.is_empty());
    assert_eq!(
        result.pushes.player_appearance,
        vec![(
            11,
            ScenePlayerAppearancePush {
                enter_id: 1,
                player_id: 100,
                appearance: Some(appearance(3, "new appearance")),
            }
        )]
    );
    assert!(manager.leave_session(10).player_leave.is_empty());
    assert_eq!(
        state_pairs(&manager.tick(1)),
        HashSet::from([(20, 101), (11, 100)])
    );
}

#[test]
fn reentry_on_another_players_session_removes_the_old_player_symmetrically() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(1, 0, 0)));
    manager.enter_scene(7, 1, enter_map(12, 102, 1001, vec3(2, 0, 0)));
    let result = manager.enter_scene(7, 2, attempt(enter_map(11, 100, 1001, vec3(0, 0, 0)), 2));
    assert_eq!(snapshot_ids(&result.response), HashSet::from([100, 102]));
    assert_eq!(
        leave_pairs(&result.pushes),
        HashSet::from([(10, 101), (12, 101)])
    );
    assert_eq!(
        manager.session_players,
        HashMap::from([(11, 100), (12, 102)])
    );
    assert!(!manager.player_scenes.contains_key(&101));
    assert_eq!(player_neighbors(&manager, 100), &HashSet::from([102]));
    assert_eq!(player_neighbors(&manager, 102), &HashSet::from([100]));
    assert_eq!(
        leave_pairs(&manager.leave_session(11)),
        HashSet::from([(12, 100)])
    );
}

#[test]
fn aoi_scene_change_notifies_only_old_and_new_subscribers() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(1, 0, 0)));
    manager.enter_scene(7, 1, enter_map(12, 102, 1002, vec3(100, 0, 0)));
    let result = manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1002, vec3(101, 0, 0)), 2));
    assert_eq!(snapshot_ids(&result.response), HashSet::from([100, 102]));
    assert_eq!(leave_pairs(&result.pushes), HashSet::from([(11, 100)]));
    assert_eq!(enter_pairs(&result.pushes), HashSet::from([(12, 100)]));
    assert!(player_neighbors(&manager, 101).is_empty());
    assert_eq!(player_neighbors(&manager, 102), &HashSet::from([100]));
    let result = manager.leave_scene(
        1,
        TownLeaveSceneReq {
            session_id: 10,
            player_id: 100,
        },
    );
    assert_eq!(result.response.code, 0);
    assert_eq!(leave_pairs(&result.pushes), HashSet::from([(12, 100)]));
    assert!(player_neighbors(&manager, 102).is_empty());
    manager.leave_game_instance(1);
    assert!(manager.scenes.is_empty());
}

#[test]
fn disabled_aoi_preserves_scene_broadcasts_without_grid_or_neighbor_storage() {
    let mut manager = SceneManager::new(validate_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(-1000, 0, -1000)));
    let result = manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 0)));
    assert_eq!(snapshot_ids(&result.response), HashSet::from([100, 101]));
    assert_eq!(enter_pairs(&result.pushes), HashSet::from([(10, 101)]));
    let result = manager.enter_scene(7, 1, enter_map(12, 102, 1001, vec3(1000, 0, 1000)));
    assert_eq!(
        snapshot_ids(&result.response),
        HashSet::from([100, 101, 102])
    );
    assert_eq!(
        enter_pairs(&result.pushes),
        HashSet::from([(10, 102), (11, 102)])
    );
    manager.enter_scene(7, 1, enter_map(13, 103, 1002, vec3(0, 0, 0)));
    assert_eq!(
        state_pairs(&manager.tick(1)),
        HashSet::from([
            (10, 101),
            (10, 102),
            (11, 100),
            (11, 102),
            (12, 100),
            (12, 101),
        ])
    );
    let result = manager.move_report(10, report(vec3(-999, 0, -1000), 1));
    assert!(result.correction.is_none());
    assert!(result.pushes.player_enter.is_empty());
    assert!(result.pushes.player_leave.is_empty());
    assert_eq!(
        state_pairs(&manager.tick(2)),
        HashSet::from([(11, 100), (12, 100)])
    );
    let pushes = manager.update_appearance(
        1,
        TownUpdateAppearanceReq {
            session_id: 11,
            player_id: 101,
            appearance: Some(appearance(2, "updated")),
        },
    );
    assert_eq!(
        pushes
            .player_appearance
            .iter()
            .map(|(sid, _)| *sid)
            .collect::<HashSet<_>>(),
        HashSet::from([10, 12])
    );
    let pushes = manager.leave_session(11);
    assert_eq!(leave_pairs(&pushes), HashSet::from([(10, 101), (12, 101)]));
    for scene in manager.scenes.values() {
        assert!(scene.grid.is_none());
        for player in scene.players.values() {
            assert!(player.neighbors.is_empty());
            assert_eq!(player.neighbors.capacity(), 0);
        }
    }
    manager.leave_game_instance(1);
    assert!(manager.scenes.is_empty());
}

#[test]
fn aoi_move_into_radius_sends_enter_push() {
    let mut manager = SceneManager::new(
        SyncConfig {
            aoi_radius: 10.0,
            aoi_leave_radius: 12.0,
            ..SyncConfig::default()
        },
        test_tables(),
    );
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    // 101 出生在 20px 外（>10px），初始不在 100 的 AOI 内。
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(20, 0, 0)));

    let result = manager.move_report(11, report(vec3(1, 0, 0), 2));
    assert!(
        result.correction.is_none(),
        "move should be within speed limit"
    );
    // 101 进入 100 的 AOI：100 收到 101 的进入推送。
    assert!(result.pushes.player_enter.iter().any(|(sid, _)| *sid == 10));
}

#[test]
fn aoi_move_out_of_radius_sends_leave_push() {
    let mut manager = SceneManager::new(
        SyncConfig {
            aoi_radius: 10.0,
            aoi_leave_radius: 12.0,
            ..SyncConfig::default()
        },
        test_tables(),
    );
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    // 101 出生在 100 附近（AOI 内）。
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(1, 0, 0)));

    let result = manager.move_report(11, report(vec3(20, 0, 0), 2));
    // 101 离开 100 的 AOI：100 收到 101 的离开推送。
    assert!(
        result
            .pushes
            .player_leave
            .iter()
            .any(|(sid, push)| *sid == 10 && push.player_id == 101)
    );
}

// ── 传送门换图：进入新场景重置校验基线 ────────────────────

#[test]
fn enter_scene_teleport_resets_validation_baseline() {
    let mut manager = SceneManager::new(validate_config(), test_tables());
    // 玩家先进入场景 A，出生在原点。
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));

    // 传送到场景 B，出生点远在 (10000, 0, 0)。
    let result = manager.enter_scene(
        7,
        1,
        attempt(enter_map(10, 100, 1002, vec3(10000, 0, 0)), 2),
    );
    assert_eq!(result.response.code, 0);
    assert_eq!(result.response.scene.as_ref().map(|s| s.map_id), Some(1002));

    // 上报出生点附近的位置：若基线未重置到出生点（仍停留在旧场景原点），10500px
    // 会因超预算被校正；重置后预算置满（500px），500px 位移在预算内，不应校正。
    let move_result = manager.move_report(
        10,
        TownMoveReport {
            enter_id: 2,
            ..report(vec3(10500, 0, 0), 1)
        },
    );
    assert!(
        move_result.correction.is_none(),
        "teleport must reset the validation baseline so nearby movement is accepted"
    );

    // 场景 A 已移除该玩家。
    if let Some(scene_a_id) = manager.scenes_by_key.get(&SceneKey::Map(1001)).copied() {
        assert!(
            !manager
                .scenes
                .get(&scene_a_id)
                .unwrap()
                .players
                .contains_key(&100)
        );
    }
}

// ── 进入校验与场景回收 ───────────────────────────────────

#[test]
fn game_offline_removes_only_its_players_and_reclaims_empty_scenes() {
    let mut manager = SceneManager::new(
        SyncConfig {
            aoi_radius: 10.0,
            aoi_leave_radius: 12.0,
            ..SyncConfig::default()
        },
        test_tables(),
    );
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 2, enter_map(11, 101, 1001, vec3(1, 0, 0)));
    manager.enter_scene(7, 2, enter_map(12, 102, 1001, vec3(100, 0, 0)));
    manager.enter_scene(7, 1, enter_map(13, 103, 1002, vec3(0, 0, 0)));

    let pushes = manager.leave_game_instance(1);

    assert_eq!(leave_pairs(&pushes), HashSet::from([(11, 100)]));
    assert!(!manager.player_scenes.contains_key(&100));
    assert!(!manager.player_scenes.contains_key(&103));
    assert!(!manager.session_players.contains_key(&10));
    assert!(!manager.session_players.contains_key(&13));
    assert_eq!(manager.session_players.len(), 2);
    assert_eq!(manager.scenes.len(), 1);
    assert!(!manager.scenes_by_key.contains_key(&SceneKey::Map(1002)));
    let scene = manager.scenes.values().next().unwrap();
    assert_eq!(scene.players.len(), 2);
    assert!(scene.players.values().all(|p| !p.neighbors.contains(&100)));
    assert!(manager.leave_game_instance(1).player_leave.is_empty());

    manager.leave_game_instance(2);
    assert!(manager.scenes.is_empty());
    assert!(manager.scenes_by_key.is_empty());
    assert!(manager.player_scenes.is_empty());
    assert!(manager.session_players.is_empty());
}

#[test]
fn reenter_updates_game_owner_in_same_scene_and_after_scene_change() {
    let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 2, enter_map(11, 100, 1001, vec3(1, 0, 0)));
    manager.leave_game_instance(1);
    assert!(manager.player_scenes.contains_key(&100));
    assert_eq!(manager.session_players.get(&11), Some(&100));
    assert!(!manager.session_players.contains_key(&10));

    manager.enter_scene(7, 3, enter_map(12, 100, 1002, vec3(0, 0, 0)));
    manager.leave_game_instance(2);
    assert!(manager.player_scenes.contains_key(&100));
    manager.leave_game_instance(3);
    assert!(manager.scenes.is_empty());
}

#[test]
fn enter_unknown_map_is_rejected() {
    let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
    let result = manager.enter_scene(7, 1, enter_map(10, 100, 4242, vec3(0, 0, 0)));
    assert_eq!(result.response.code, 400);
    assert!(manager.scenes.is_empty());
    assert_eq!(manager.attempts.latest(10).unwrap().enter_id, 1);
    assert_eq!(manager.attempts.latest(10).unwrap().game_instance_id, 1);
}

#[test]
fn gateway_clear_drops_subscriptions_and_rejected_only_attempts() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    for id in [10, 11] {
        let req = enter_map(id, i64::from(id), 1001, vec3(0, 0, 0));
        assert_eq!(manager.enter_scene(1, 2, req).response.code, 0);
    }
    assert!(player_neighbors(&manager, 10).contains(&11));
    let invalid = enter_map(12, 12, 9999, vec3(0, 0, 0));
    assert_eq!(manager.enter_scene(1, 2, invalid).response.code, 400);
    manager.clear();
    assert!(manager.scenes.is_empty());
    assert!(manager.scenes_by_key.is_empty());
    assert!(manager.player_scenes.is_empty());
    assert!(manager.session_players.is_empty());
    assert_eq!(manager.attempts.len(), 0);
}

#[test]
fn rejected_max_attempt_blocks_replay_until_session_disconnect() {
    let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
    let valid = enter_map(10, 100, 1001, vec3(0, 0, 0));
    let mut invalid = attempt(valid.clone(), u64::MAX);
    invalid.movement.as_mut().unwrap().state = "x".repeat(MAX_STATE_BYTES + 1);
    assert_eq!(manager.enter_scene(1, 2, invalid).response.code, 400);
    let snapshot = manager.scene_players(2, scene_players_req(10, 100, false));
    assert_eq!(snapshot.enter_ids, [u64::MAX]);
    assert_eq!(snapshot.accepted_enter_ids, [0]);
    for id in [u64::MAX, 1] {
        let replay = manager.enter_scene(1, 2, attempt(valid.clone(), id));
        assert_eq!(replay.response.code, 409);
    }
    manager.leave_session(10);
    assert_eq!(manager.enter_scene(1, 3, valid).response.code, 0);
}

#[test]
fn rejected_enter_consumes_high_water_without_transferring_presence_owner() {
    // 修复前：sid10/player100/game1/id1 成功后，game2/id2 无效地图仍改写 attempt 所有者；
    // game2 下线清掉高水位却留下 game1 玩家，scene_players 按 session 索引 attempt 会 panic。
    let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
    assert_eq!(
        manager
            .enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)))
            .response
            .code,
        0
    );
    let snap = manager.scene_players(1, scene_players_req(10, 100, false));
    assert_eq!(snap.code, 0);
    assert_eq!(snap.enter_ids, vec![1]);
    assert_eq!(snap.accepted_enter_ids, vec![1]);

    let rejected = manager.enter_scene(7, 2, attempt(enter_map(10, 100, 4242, vec3(0, 0, 0)), 2));
    assert_eq!(rejected.response.code, 400);
    let snap = manager.scene_players(1, scene_players_req(10, 100, false));
    assert_eq!(snap.code, 0);
    assert_eq!(snap.enter_ids, vec![2]);
    assert_eq!(snap.accepted_enter_ids, vec![1]);
    assert_eq!(snap.player_ids, vec![100]);
    for subscribed_only in [false, true] {
        let foreign = manager.scene_players(2, scene_players_req(10, 100, subscribed_only));
        assert_eq!(foreign.code, 403);
    }

    let rejected_person =
        manager.enter_scene(7, 2, attempt(enter_map(10, 101, 4242, vec3(0, 0, 0)), 3));
    assert_eq!(rejected_person.response.code, 400);
    assert_eq!(manager.session_players.get(&10), Some(&100));
    let snap = manager.scene_players(1, scene_players_req(10, 100, false));
    assert_eq!(snap.enter_ids, vec![3]);
    assert_eq!(snap.accepted_enter_ids, vec![1]);

    manager.leave_game_instance(2);
    assert!(manager.player_scenes.contains_key(&100));
    let snap = manager.scene_players(1, scene_players_req(10, 100, false));
    assert_eq!(snap.code, 0);
    assert_eq!(snap.enter_ids, vec![3]);
    assert_eq!(snap.accepted_enter_ids, vec![1]);

    assert_eq!(
        manager
            .enter_scene(7, 2, attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), 4),)
            .response
            .code,
        0
    );
    manager.leave_game_instance(1);
    assert!(manager.player_scenes.contains_key(&100));
    let snap = manager.scene_players(2, scene_players_req(10, 100, false));
    assert_eq!(snap.code, 0);
    assert_eq!(snap.enter_ids, vec![4]);
    assert_eq!(snap.accepted_enter_ids, vec![4]);
    manager.leave_game_instance(2);
    assert!(manager.scenes.is_empty());
    assert_eq!(manager.attempts.len(), 0);

    let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 2, attempt(enter_map(10, 100, 4242, vec3(0, 0, 0)), 2));
    manager.leave_game_instance(1);
    assert!(!manager.player_scenes.contains_key(&100));
    assert_eq!(manager.attempts.len(), 0);
    let absent = manager.scene_players(1, scene_players_req(10, 100, false));
    assert_eq!(absent.code, 0);
    assert!(absent.scene.is_none());
    assert_eq!(absent.enter_ids, vec![0]);
    assert_eq!(absent.accepted_enter_ids, vec![0]);
    let absent = manager.scene_players(2, scene_players_req(10, 100, false));
    assert_eq!(absent.code, 0);
    assert!(absent.scene.is_none());
    assert_eq!(absent.enter_ids, vec![0]);
    assert_eq!(absent.accepted_enter_ids, vec![0]);
}

#[test]
fn rejected_enter_without_presence_keeps_previous_attempt_owner() {
    // 无在场时拒绝尝试仍消耗编号，但保留上次尝试来源；首次无效记录请求来源。
    let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
    assert_eq!(
        manager
            .enter_scene(7, 2, enter_map(10, 100, 4242, vec3(0, 0, 0)))
            .response
            .code,
        400
    );
    assert_eq!(manager.attempts.latest(10).unwrap().enter_id, 1);
    assert_eq!(manager.attempts.latest(10).unwrap().game_instance_id, 2);

    assert_eq!(
        manager
            .enter_scene(7, 2, attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), 2),)
            .response
            .code,
        0
    );
    assert_eq!(
        manager
            .leave_scene(
                2,
                TownLeaveSceneReq {
                    session_id: 10,
                    player_id: 100,
                },
            )
            .response
            .code,
        0
    );
    assert!(!manager.player_scenes.contains_key(&100));
    assert_eq!(manager.attempts.latest(10).unwrap().game_instance_id, 2);

    assert_eq!(
        manager
            .enter_scene(7, 1, attempt(enter_map(10, 100, 4242, vec3(0, 0, 0)), 3),)
            .response
            .code,
        400
    );
    assert_eq!(manager.attempts.latest(10).unwrap().enter_id, 3);
    assert_eq!(manager.attempts.latest(10).unwrap().game_instance_id, 2);
    for subscribed_only in [false, true] {
        let req = scene_players_req(10, 100, subscribed_only);
        assert_eq!(manager.scene_players(1, req.clone()).code, 403);
        let absent = manager.scene_players(2, req);
        assert_eq!(absent.code, 0);
        assert!(absent.scene.is_none());
        assert!(absent.players.is_empty());
        assert_eq!(absent.player_ids, [100]);
        assert_eq!(absent.enter_ids, [3]);
        assert_eq!(absent.accepted_enter_ids, [0]);
    }
    manager.leave_game_instance(1);
    assert_eq!(manager.attempts.latest(10).unwrap().game_instance_id, 2);
    manager.leave_game_instance(2);
    assert_eq!(manager.attempts.len(), 0);
}

#[test]
fn leave_and_appearance_require_owning_game_instance() {
    // 修复前：leave/appearance 不校验 game instance，外源可移除或改写另一实例的在场。
    let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 0)));

    let result = manager.leave_scene(
        2,
        TownLeaveSceneReq {
            session_id: 10,
            player_id: 100,
        },
    );
    assert_eq!(result.response.code, 403);
    assert!(result.pushes.player_leave.is_empty());
    assert!(manager.player_scenes.contains_key(&100));

    let pushes = manager.update_appearance(
        2,
        TownUpdateAppearanceReq {
            session_id: 10,
            player_id: 100,
            appearance: Some(appearance(9, "hijack")),
        },
    );
    assert!(pushes.player_appearance.is_empty());
    assert_eq!(
        manager.scenes[&manager.player_scenes[&100]].players[&100].appearance,
        appearance(1, "p")
    );

    let pushes = manager.update_appearance(
        1,
        TownUpdateAppearanceReq {
            session_id: 10,
            player_id: 100,
            appearance: Some(appearance(2, "updated")),
        },
    );
    assert_eq!(pushes.player_appearance.len(), 1);
    assert_eq!(
        manager.scenes[&manager.player_scenes[&100]].players[&100].appearance,
        appearance(2, "updated")
    );

    let absent = manager.leave_scene(
        2,
        TownLeaveSceneReq {
            session_id: 99,
            player_id: 999,
        },
    );
    assert_eq!(absent.response.code, 0);
    assert!(absent.pushes.player_leave.is_empty());

    let result = manager.leave_scene(
        1,
        TownLeaveSceneReq {
            session_id: 10,
            player_id: 100,
        },
    );
    assert_eq!(result.response.code, 0);
    assert!(!manager.player_scenes.contains_key(&100));
    assert!(manager.player_scenes.contains_key(&101));
    assert_eq!(
        manager
            .leave_scene(
                1,
                TownLeaveSceneReq {
                    session_id: 10,
                    player_id: 100,
                },
            )
            .response
            .code,
        0
    );
}

#[test]
fn enter_home_only_for_owner() {
    let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
    let mut req = enter_map(10, 100, 0, vec3(0, 0, 0));
    req.r#type = SceneEnterType::Home as i32;
    req.owner_uid = 200;
    assert_eq!(manager.enter_scene(7, 1, req.clone()).response.code, 400);

    req.owner_uid = 100;
    req.enter_id = 2;
    assert_eq!(manager.enter_scene(7, 1, req).response.code, 0);
}

#[test]
fn empty_scenes_are_removed() {
    let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 0)));
    // 100 换图：1001 仍有 101，不回收。
    manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1002, vec3(0, 0, 0)), 2));
    assert_eq!(manager.scenes.len(), 2);

    manager.leave_session(11);
    assert_eq!(manager.scenes.len(), 1);
    assert!(!manager.scenes_by_key.contains_key(&SceneKey::Map(1001)));

    manager.leave_session(10);
    assert!(manager.scenes.is_empty());
    assert!(manager.scenes_by_key.is_empty());
}

#[test]
fn session_switching_player_into_same_scene_keeps_scene() {
    let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
    // 同一 session 换成另一玩家进入同一地图：旧玩家移除会让场景变空，目标场景须重新创建。
    let result = manager.enter_scene(7, 1, attempt(enter_map(10, 101, 1001, vec3(0, 0, 0)), 2));
    assert_eq!(result.response.code, 0);
    assert_eq!(result.response.players.len(), 1);
}

#[test]
fn oversized_state_or_bad_velocity_is_rejected() {
    let mut manager = SceneManager::new(validate_config(), test_tables());
    let mut req = enter_map(10, 100, 1001, vec3(0, 0, 0));
    req.movement.as_mut().unwrap().state = "x".repeat(MAX_STATE_BYTES + 1);
    assert_eq!(manager.enter_scene(7, 1, req).response.code, 400);

    manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), 2));
    let mut r = report(vec3(10, 0, 0), 1);
    r.enter_id = 2;
    r.movement.as_mut().unwrap().vel = Some(TownVel {
        x: f32::NAN,
        y: 0.0,
        z: 0.0,
    });
    manager.move_report(10, r);
    assert_eq!(player_pos(&manager, 100), vec3(0, 0, 0));

    let mut r = report(vec3(10, 0, 0), 2);
    r.enter_id = 2;
    r.movement.as_mut().unwrap().vel = Some(TownVel {
        x: 1.0e6,
        y: 0.0,
        z: 0.0,
    });
    manager.move_report(10, r);
    assert_eq!(player_pos(&manager, 100), vec3(0, 0, 0));

    let mut r = report(vec3(10, 0, 0), 3);
    r.enter_id = 2;
    r.movement.as_mut().unwrap().state = "x".repeat(MAX_STATE_BYTES + 1);
    manager.move_report(10, r);
    assert_eq!(player_pos(&manager, 100), vec3(0, 0, 0));

    manager.move_report(
        10,
        TownMoveReport {
            enter_id: 2,
            ..report(vec3(10, 0, 0), 4)
        },
    );
    assert_eq!(player_pos(&manager, 100), vec3(10, 0, 0));
}
