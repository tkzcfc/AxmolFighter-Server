use super::*;
use crate::scene::motion::{BURST_REPORTS, MAX_PENDING_SAMPLES};
use std::time::Duration;

#[test]
fn state_packets_count_backend_header_and_keep_full_runs_at_exact_wire_limit() {
    use backend_framework::codec::{
        BACKEND_HEADER_SIZE, MAX_PACKET_SIZE, encode_frame, try_extract_frame,
    };
    use protocol::message_map::{decode_message, encode_message};

    // 入场编号 127/128 的 varint 相差一个字节。同样的连续段，前者恰好满包，后者必须提前分包。
    let mut exact = StatePacket::new(127, 100);
    let mut over = StatePacket::new(128, 100);
    let mut pose = mov(vec3(0, 0, 0));
    pose.state = "x".repeat(MAX_STATE_BYTES);
    let run = |id| {
        let mut stream = MotionStream::enter(id, 0, &pose).unwrap();
        for seq in 2..=MAX_PENDING_SAMPLES as u64 {
            stream.enqueue(id, &pose, seq, 1);
        }
        stream
    };
    let mut first = run(200);
    let run_size = first.stamp_batch(1);
    // 两个逐字段 1-byte varint 的 uint64 各占 2 字节。使用相同宽度的玩家编号，
    // 将最后两段的状态名缩短以精确填满剩余空间，不伪造长度或追加协议外填充。
    let available = MAX_PACKET_SIZE as usize - BACKEND_HEADER_SIZE - 4;
    let count = available.div_ceil(run_size);
    let mut trim = count * run_size - available;
    let mut split = Vec::new();
    for index in 0..count {
        let mut stream = run(200 + index as i64);
        if index >= count - 2 {
            for sample in &mut stream.pending {
                let remove = trim.min(MAX_STATE_BYTES - 1);
                sample
                    .movement
                    .as_mut()
                    .unwrap()
                    .state
                    .truncate(MAX_STATE_BYTES - remove);
                trim -= remove;
            }
        }
        let size = stream.stamp_batch(1);
        assert!(exact.append(&stream.pending, size).is_none());
        if let Some(full) = over.append(&stream.pending, size) {
            assert_eq!(index, count - 1);
            split.push(full);
        }
    }
    assert_eq!(trim, 0);
    split.push(over.push);
    assert_eq!(split.len(), 2);
    assert_eq!(split[0].players.len(), (count - 1) * MAX_PENDING_SAMPLES);
    assert_eq!(split[1].players.len(), MAX_PENDING_SAMPLES);
    let mut received = Vec::new();
    for packet in split {
        let (id, payload) =
            encode_message(&MessageType::TownScenePlayerStatesPush(packet)).unwrap();
        assert_eq!(id, 30004);
        let bytes = encode_frame(0, id as u16, 0, 11, &payload).unwrap();
        assert!(bytes.len() <= MAX_PACKET_SIZE as usize);
        let mut buf = bytes.as_ref().into();
        let frame = try_extract_frame(&mut buf).unwrap().unwrap();
        assert!(buf.is_empty());
        let MessageType::TownScenePlayerStatesPush(decoded) =
            decode_message(id, &frame.payload).unwrap()
        else {
            panic!("expected states");
        };
        assert_eq!((decoded.enter_id, decoded.tick_ms), (128, 100));
        received.extend(decoded.players);
    }
    assert_eq!(received, exact.push.players);
    let (_, payload) = encode_message(&MessageType::TownScenePlayerStatesPush(exact.push)).unwrap();
    let bytes = encode_frame(0, 30004, 0, 12, &payload).unwrap();
    assert_eq!(bytes.len(), MAX_PACKET_SIZE as usize);
    let mut buf = bytes.as_ref().into();
    assert_eq!(try_extract_frame(&mut buf).unwrap().unwrap().session_id, 12);
    assert!(buf.is_empty());
}

fn pair() -> SceneManager {
    let mut manager = SceneManager::new(validate_config(), test_tables());
    for (session, id) in [(10, 100), (11, 101)] {
        let result = manager.enter_scene(7, 1, enter_map(session, id, 1001, vec3(0, 0, 0)));
        assert_eq!(result.response.code, 0);
        assert_eq!(result.response.players[0].motion_seq, 1);
    }
    let initial = manager.tick(50);
    assert_eq!(initial.player_states.len(), 2);
    for (session, push) in initial.player_states {
        let id = match session {
            10 => 101,
            11 => 100,
            _ => panic!("unexpected receiver"),
        };
        assert_eq!(push.players.len(), 1);
        assert_eq!(push.players[0].player_id, id);
        assert_sample(&push.players[0], 1, 0, 0, false);
    }
    manager
}

fn sender(manager: &SceneManager) -> &Player {
    &manager.scenes[&manager.player_scenes[&100]].players[&100]
}

fn take(manager: &mut SceneManager, time: u64) -> Vec<TownStateEntry> {
    let mut pushes = manager.tick(time);
    assert_eq!(pushes.player_states.len(), 1);
    let (session, push) = pushes.player_states.pop().unwrap();
    assert_eq!((session, push.enter_id), (11, 1));
    assert_eq!(push.tick_ms, manager.config.tick_ms);
    for entry in &push.players {
        assert_eq!(entry.server_time_ms, time);
        assert_eq!(entry.player_id, 100);
    }
    push.players
}

fn assert_sample(entry: &TownStateEntry, seq: u64, frames: u32, x: i32, moving: bool) {
    assert_eq!(entry.motion_seq, seq);
    assert_eq!(entry.elapsed_frames, frames);
    assert_eq!(entry.reset_motion, frames == 0);
    let movement = entry.movement.as_ref().unwrap();
    assert_eq!(movement.pos, Some(vec3(x, 0, 0)));
    assert_eq!(movement.moving, moving);
    assert_eq!(movement.state, if moving { "walk" } else { "idle" });
}

fn stop(x: i32, seq: u32) -> TownMoveReport {
    TownMoveReport {
        movement: Some(mov(vec3(x, 0, 0)).to_proto()),
        ..report(vec3(x, 0, 0), seq)
    }
}

#[test]
fn first_tick_baseline_is_already_in_the_subscription_but_start_and_stop_are_new() {
    for observer_first in [false, true] {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        let actor = enter_map(10, 100, 1001, vec3(0, 0, 0));
        let observer = enter_map(11, 101, 1001, vec3(0, 0, 0));
        let baseline = if observer_first {
            manager.enter_scene(7, 1, observer);
            let join = manager.enter_scene(7, 1, actor);
            assert_eq!(join.pushes.player_enter.len(), 1);
            let (sid, push) = &join.pushes.player_enter[0];
            assert_eq!(*sid, 11);
            assert_eq!(push.player.as_ref().unwrap().player_id, 100);
            push.player.as_ref().unwrap().motion_seq
        } else {
            manager.enter_scene(7, 1, actor);
            let join = manager.enter_scene(7, 1, observer);
            assert_eq!(join.response.players.len(), 2);
            join.response
                .players
                .iter()
                .find(|p| p.player_id == 100)
                .unwrap()
                .motion_seq
        };
        assert_eq!(baseline, 1);
        let mut start = report(vec3(1, 0, 0), 1);
        start.sample_frame = u64::MAX - 1;
        let mut halt = stop(1, 2);
        halt.sample_frame = u64::MAX;
        manager.move_report(10, start);
        manager.move_report(10, halt);
        let batch = manager.tick(100);
        assert_eq!(batch.player_states.len(), 2);
        let entries = &batch
            .player_states
            .iter()
            .find(|(id, _)| *id == 11)
            .unwrap()
            .1
            .players;
        assert_eq!(entries.len(), 3);
        assert_sample(&entries[0], baseline, 0, 0, false);
        // 观察端先过滤快照已覆盖的序号，再应用 reset 和普通采样。
        let mut suffix = entries.iter().filter(|sample| sample.motion_seq > baseline);
        assert_sample(suffix.next().unwrap(), 2, 1, 1, true);
        assert_sample(suffix.next().unwrap(), 3, 1, 1, false);
        assert!(suffix.next().is_none());
        assert!(manager.tick(200).player_states.is_empty());
    }
}

#[test]
fn motion_sequence_exhaustion_cannot_wrap_ack_or_move_members_between_rooms() {
    let mut manager = pair();
    let scene_id = manager.player_scenes[&100];
    let scene = manager.scenes.get_mut(&scene_id).unwrap();
    scene.players.get_mut(&100).unwrap().motion.seq = u64::MAX - 1;
    let base = Instant::now();
    let corrected = manager.move_report_at(10, report(vec3(999, 0, 0), 1), base);
    assert_eq!(corrected.correction.unwrap().client_seq, 1);
    let samples = take(&mut manager, 100);
    assert_eq!(samples.len(), 1);
    assert_sample(&samples[0], u64::MAX, 0, 500, true);
    let before = sender(&manager).clone();
    let rejected = manager.move_report_at(
        10,
        report_with_ack(vec3(510, 0, 0), 2, 1),
        base + Duration::from_secs(1),
    );
    assert!(rejected.correction.is_none());
    assert_eq!(sender(&manager).pending_correction_seq, Some(1));
    assert_eq!(sender(&manager).motion.seq, u64::MAX);
    assert_eq!(sender(&manager).last_report_at, before.last_report_at);
    assert_eq!(sender(&manager).move_budget_px, before.move_budget_px);
    assert_eq!(sender(&manager).movement, before.movement);
    for (session, enter_id, map) in [(10, 2, 1001), (10, 3, 1002), (11, 2, 1002)] {
        let result = manager.enter_scene(
            7,
            1,
            attempt(enter_map(session, 100, map, vec3(2, 0, 0)), enter_id),
        );
        assert_eq!(result.response.code, 409);
        assert!(result.pushes.player_enter.is_empty() && result.pushes.player_leave.is_empty());
        assert_eq!(manager.scenes.len(), 1);
        assert_eq!(manager.scenes[&scene_id].players.len(), 2);
        assert_eq!(
            manager.session_players,
            HashMap::from([(10, 100), (11, 101)])
        );
        assert_eq!(sender(&manager).enter_id, 1);
    }
    assert!(manager.tick(200).player_states.is_empty());
}

#[test]
fn one_to_six_steps_and_stop_survive_every_tick_split() {
    for steps in 1..=6_u32 {
        for split in 0..=steps {
            let mut manager = pair();
            let base = Instant::now();
            let mut samples = Vec::new();
            for step in 1..=steps {
                let mut r = report(vec3(step as i32, 0, 0), step);
                r.client_time_ms = u64::MAX - u64::from(step);
                assert!(manager.move_report_at(10, r, base).correction.is_none());
                if step == split {
                    samples = take(&mut manager, 100);
                    assert_eq!(samples.len(), split as usize);
                }
            }
            let result = manager.move_report_at(10, stop(steps as i32, steps + 1), base);
            assert!(result.correction.is_none());
            samples.extend(take(&mut manager, 200));
            assert_eq!(samples.len(), steps as usize + 1);
            for step in 1..=steps {
                assert_sample(
                    &samples[step as usize - 1],
                    u64::from(step) + 1,
                    1,
                    step as i32,
                    true,
                );
            }
            assert_sample(
                samples.last().unwrap(),
                u64::from(steps) + 2,
                1,
                steps as i32,
                false,
            );
            assert!(manager.tick(300).player_states.is_empty());
        }
    }
}

#[test]
fn zero_distance_steps_reversal_and_stop_keep_edges_but_idle_is_silent() {
    let mut manager = pair();
    manager.move_report(10, stop(0, 1));
    assert!(manager.tick(100).player_states.is_empty());
    manager.move_report(10, report(vec3(0, 0, 0), 2));
    manager.move_report(10, report(vec3(0, 0, 0), 3));
    manager.move_report(10, report(vec3(1, 0, 0), 4));
    let mut reverse = report(vec3(0, 0, 0), 5);
    reverse.movement.as_mut().unwrap().facing = 0;
    manager.move_report(10, reverse);
    manager.move_report(10, stop(0, 6));
    manager.move_report(10, stop(0, 7));
    let samples = take(&mut manager, 200);
    assert_eq!(samples.len(), 5);
    for (i, x) in [0, 0, 1, 0, 0].into_iter().enumerate() {
        assert_sample(&samples[i], i as u64 + 2, 1, x, i != 4);
        assert_eq!(
            samples[i].movement.as_ref().unwrap().facing,
            if i == 3 { 0 } else { 1 }
        );
    }
    assert!(manager.tick(300).player_states.is_empty());
}

#[test]
fn source_delta_controls_only_playback_and_a_gap_while_moving_resets() {
    let mut manager = pair();
    let base = Instant::now();
    for (seq, frame, x) in [(1, 500, 10), (2, 503, 20), (3, 533, 30)] {
        let mut r = report(vec3(x, 0, 0), seq);
        r.sample_frame = frame;
        r.client_time_ms = u64::MAX;
        manager.move_report_at(10, r, base);
    }
    let samples = take(&mut manager, 100);
    assert_eq!(samples.len(), 3);
    assert_sample(&samples[0], 2, 1, 10, true);
    assert_sample(&samples[1], 3, 3, 20, true);
    assert_sample(&samples[2], 4, 30, 30, true);
    assert_eq!(sender(&manager).move_budget_px, 470.0);

    for (seq, frame, x) in [(4, 534, 40), (5, 565, 50)] {
        let mut r = report(vec3(x, 0, 0), seq);
        r.sample_frame = frame;
        manager.move_report_at(10, r, base);
    }
    let mut halt = stop(50, 6);
    halt.sample_frame = 566;
    manager.move_report_at(10, halt, base);
    let mut start = report(vec3(51, 0, 0), 7);
    start.sample_frame = u64::MAX;
    manager.move_report_at(10, start, base);
    let samples = take(&mut manager, 200);
    assert_eq!(samples.len(), 3);
    assert_sample(&samples[0], 6, 0, 50, true);
    assert_sample(&samples[1], 7, 1, 50, false);
    assert_sample(&samples[2], 8, 1, 51, true);
    assert_eq!(sender(&manager).move_budget_px, 449.0);
}

#[test]
fn invalid_samples_cannot_ack_replenish_or_advance_either_watermark() {
    let mut manager = pair();
    let base = Instant::now();
    for (seq, frame) in [(0, 1), (1, 0)] {
        let mut invalid = report(vec3(800, 0, 0), seq);
        invalid.sample_frame = frame;
        assert!(
            manager
                .move_report_at(10, invalid, base)
                .correction
                .is_none()
        );
        assert_eq!(sender(&manager).motion.seq, 1);
        assert_eq!(sender(&manager).move_budget_px, 500.0);
    }
    manager.move_report_at(10, report(vec3(10, 0, 0), 1), base);
    let correction = manager
        .move_report_at(10, report(vec3(900, 0, 0), 3), base)
        .correction
        .unwrap();
    assert_eq!(correction.client_seq, 3);
    assert_eq!(correction.pos, Some(vec3(500, 0, 0)));
    let before = sender(&manager).clone();
    assert_eq!(before.move_budget_px, 0.0);
    assert_eq!(before.pending_correction_seq, Some(3));
    assert_eq!(before.motion.pending.len(), 1);
    assert_sample(&before.motion.pending[0], 3, 0, 500, true);
    let later = base + Duration::from_secs(1);
    for (seq, frame, ack) in [
        (4, 0, 3),
        (4, 3, 3),
        (4, 2, 3),
        (3, 4, 3),
        (2, 4, 3),
        (4, 4, 0),
        (4, 4, 4),
    ] {
        let mut bad = report_with_ack(vec3(550, 0, 0), seq, ack);
        bad.sample_frame = frame;
        let result = manager.move_report_at(10, bad, later);
        assert!(result.correction.is_none());
        let after = sender(&manager);
        assert_eq!(after.last_report_at, base);
        assert_eq!(after.move_budget_px, 0.0);
        assert_eq!(after.pending_correction_seq, Some(3));
        assert_eq!(after.movement, before.movement);
        assert_eq!(after.motion.pending, before.motion.pending);
    }
    let mut invalid = report_with_ack(vec3(500, 0, 0), 4, 3);
    let mut missing_pos = invalid.clone();
    missing_pos.movement.as_mut().unwrap().pos = None;
    let mut missing_movement = invalid.clone();
    missing_movement.movement = None;
    invalid.movement.as_mut().unwrap().vel.as_mut().unwrap().x = f32::NAN;
    for ack in [invalid, missing_pos, missing_movement] {
        manager.move_report_at(10, ack, later);
        assert_eq!(sender(&manager).pending_correction_seq, Some(3));
        assert_eq!(sender(&manager).last_report_at, base);
        assert_eq!(sender(&manager).move_budget_px, 0.0);
        assert_eq!(sender(&manager).motion.pending, before.motion.pending);
    }
    manager.move_report_at(10, report_with_ack(vec3(550, 0, 0), 4, 3), later);
    assert_eq!(sender(&manager).pending_correction_seq, None);
    assert_eq!(sender(&manager).move_budget_px, 450.0);
    let samples = take(&mut manager, 100);
    assert_eq!(samples.len(), 2);
    assert_sample(&samples[0], 3, 0, 500, true);
    assert_sample(&samples[1], 4, 1, 550, true);
}

#[test]
fn idle_correction_ack_commits_without_rebroadcasting_stationary_pose() {
    let mut manager = pair();
    let base = Instant::now();
    let correction = manager
        .move_report_at(10, stop(800, 1), base)
        .correction
        .unwrap();
    let mut ack = stop(500, 2);
    ack.ack_correction_seq = correction.client_seq;
    manager.move_report_at(10, ack, base + Duration::from_millis(100));
    assert_eq!(sender(&manager).pending_correction_seq, None);
    assert_eq!(sender(&manager).move_budget_px, 100.0);
    let samples = take(&mut manager, 100);
    assert_eq!(samples.len(), 1);
    assert_sample(&samples[0], 2, 0, 500, false);
    assert!(manager.tick(200).player_states.is_empty());
}

#[test]
fn overflow_rebases_once_then_preserves_following_steps_and_limits_zero_distance_rate() {
    let mut manager = pair();
    let base = Instant::now();
    let cap = MAX_PENDING_SAMPLES as u32;
    for seq in 1..=cap + 2 {
        manager.move_report_at(10, report(vec3(seq as i32, 0, 0), seq), base);
        assert!(sender(&manager).motion.pending.len() <= MAX_PENDING_SAMPLES);
    }
    let samples = take(&mut manager, 100);
    assert_eq!(samples.len(), 2);
    assert_sample(&samples[0], u64::from(cap) + 2, 0, cap as i32 + 1, true);
    assert_sample(&samples[1], u64::from(cap) + 3, 1, cap as i32 + 2, true);
    let x = cap as i32 + 2;
    for seq in cap + 3..=BURST_REPORTS as u32 {
        manager.move_report_at(10, report(vec3(x, 0, 0), seq), base);
    }
    let blocked = BURST_REPORTS as u32 + 1;
    manager.move_report_at(10, report(vec3(x + 1, 0, 0), blocked), base);
    assert_eq!(sender(&manager).motion.seq, BURST_REPORTS + 1);
    assert!(sender(&manager).movement.moving);
    assert_eq!(sender(&manager).last_report_at, base);
    manager.move_report_at(10, stop(x, blocked), base);
    assert_eq!(sender(&manager).motion.seq, BURST_REPORTS + 2);
    assert!(!sender(&manager).movement.moving);
    manager.move_report_at(
        10,
        report(vec3(x, 0, 0), blocked + 1),
        base + Duration::from_millis(67),
    );
    assert_eq!(sender(&manager).motion.seq, BURST_REPORTS + 3);
    assert!(sender(&manager).movement.moving);
}

#[test]
fn retry_and_return_discard_old_samples_restart_source_and_continue_motion_sequence() {
    let mut manager = pair();
    manager.move_report(10, report(vec3(10, 0, 0), 42));
    let retry = manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1001, vec3(20, 0, 0)), 2));
    assert_eq!(retry.response.players[0].motion_seq, 3);
    let mut current = report(vec3(21, 0, 0), 1);
    current.enter_id = 2;
    manager.move_report(10, current);
    let samples = take(&mut manager, 100);
    assert_eq!(samples.len(), 2);
    assert_sample(&samples[0], 3, 0, 20, false);
    assert_sample(&samples[1], 4, 1, 21, true);

    manager.leave_scene(
        1,
        TownLeaveSceneReq {
            session_id: 10,
            player_id: 100,
        },
    );
    let rejected = manager.enter_scene(7, 1, attempt(enter_map(10, 100, 4242, vec3(0, 0, 0)), 3));
    assert_eq!(rejected.response.code, 400);
    let returned = manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1001, vec3(30, 0, 0)), 4));
    assert_eq!(returned.response.players[0].motion_seq, 5);
    assert_eq!(
        returned.pushes.player_enter[0]
            .1
            .player
            .as_ref()
            .unwrap()
            .motion_seq,
        5
    );
    let samples = take(&mut manager, 200);
    assert_eq!(samples.len(), 1);
    assert_sample(&samples[0], 5, 0, 30, false);
}

#[test]
fn aoi_and_join_snapshots_mark_the_exact_pending_prefix_to_skip() {
    let mut manager = SceneManager::new(aoi_config(), test_tables());
    manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(20, 0, 0)));
    manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 0)));
    manager.tick(50);
    manager.move_report(10, report(vec3(15, 0, 0), 1));
    let crossing = manager.move_report(10, report(vec3(10, 0, 0), 2));
    let info = crossing
        .pushes
        .player_enter
        .iter()
        .find(|(sid, _)| *sid == 11)
        .unwrap()
        .1
        .player
        .as_ref()
        .unwrap();
    assert_eq!((info.player_id, info.motion_seq), (100, 3));
    assert_eq!(info.movement.as_ref().unwrap().pos, Some(vec3(10, 0, 0)));
    manager.move_report(10, report(vec3(9, 0, 0), 3));
    let joining = manager.enter_scene(7, 1, enter_map(12, 102, 1001, vec3(5, 0, 0)));
    let snapshot = joining
        .response
        .players
        .iter()
        .find(|p| p.player_id == 100)
        .unwrap();
    assert_eq!(snapshot.motion_seq, 4);
    assert_eq!(snapshot.movement.as_ref().unwrap().pos, Some(vec3(9, 0, 0)));
    manager.move_report(10, stop(9, 4));
    let batch = manager.tick(100);
    for (sid, baseline, expected) in [
        (11, info.motion_seq, vec![4, 5]),
        (12, snapshot.motion_seq, vec![5]),
    ] {
        let push = &batch
            .player_states
            .iter()
            .find(|(id, _)| *id == sid)
            .unwrap()
            .1;
        let new: Vec<_> = push
            .players
            .iter()
            .filter(|entry| entry.player_id == 100 && entry.motion_seq > baseline)
            .map(|entry| entry.motion_seq)
            .collect();
        assert_eq!(new, expected);
    }
}
