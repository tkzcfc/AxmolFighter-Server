use super::{AcceptedMovement, ScenePlayerStatesPush, TownStateEntry};
use backend_framework::codec::{BACKEND_HEADER_SIZE, MAX_PACKET_SIZE};
use protocol::message_map::{MessageType, get_message_size};
use std::time::Duration;

// 30 Hz 连续移动允许一秒内的帧差。超出范围不能把缺失轨迹当成匀速移动。
const SAMPLE_HZ: u64 = 30;
pub(super) const MAX_PENDING_SAMPLES: usize = 32;
// 一名玩家的完整队列必须能单独成包。除状态名外，192 字节覆盖向量、各字段及嵌套标签；
// 两个 uint64 批次字段各至多 11 字节。实际分包按生成协议的 encoded_len，不按估值。
const _: () = assert!(
    BACKEND_HEADER_SIZE + 22 + MAX_PENDING_SAMPLES * (crate::rules::MAX_STATE_BYTES + 192)
        <= MAX_PACKET_SIZE as usize
);
// 位移预算无法约束原地转向或零位移上报。另按服务端时间限流，容纳网络合包与追帧。
const REPORT_COST: u64 = 1_000_000_000;
pub(super) const BURST_REPORTS: u64 = 2 * SAMPLE_HZ;
// 普通移动打满突发额度后，仍可提交一次停步和校正确认，避免静止后再无上报。
const EDGE_RESERVE: u64 = 2 * REPORT_COST;
const CREDIT_CAP: u64 = BURST_REPORTS * REPORT_COST + EDGE_RESERVE;

// repeated 消息逐条编码，无整段长度前缀。只对每个发送者的连续样本计算一次大小，
// 对每个接收者的独立包再计入它自己的入场编号、周期和后端帧头。
fn encoded_size(push: ScenePlayerStatesPush) -> (ScenePlayerStatesPush, usize) {
    let message = MessageType::TownScenePlayerStatesPush(push);
    let size = get_message_size(&message);
    let MessageType::TownScenePlayerStatesPush(push) = message else {
        unreachable!()
    };
    (push, size)
}

pub(super) struct StatePacket {
    pub(super) push: ScenePlayerStatesPush,
    header_bytes: usize,
    bytes: usize,
}

impl StatePacket {
    pub(super) fn new(enter_id: u64, tick_ms: u64) -> Self {
        let (push, size) = encoded_size(ScenePlayerStatesPush {
            enter_id,
            tick_ms,
            players: Vec::new(),
        });
        let header_bytes = BACKEND_HEADER_SIZE + size;
        Self {
            push,
            header_bytes,
            bytes: header_bytes,
        }
    }

    pub(super) fn append(
        &mut self,
        samples: &[TownStateEntry],
        size: usize,
    ) -> Option<ScenePlayerStatesPush> {
        let full = if self.bytes + size > MAX_PACKET_SIZE as usize {
            self.bytes = self.header_bytes;
            Some(ScenePlayerStatesPush {
                enter_id: self.push.enter_id,
                tick_ms: self.push.tick_ms,
                players: std::mem::take(&mut self.push.players),
            })
        } else {
            None
        };
        self.push.players.extend_from_slice(samples);
        self.bytes += size;
        full
    }
}

#[derive(Clone)]
pub(super) struct MotionStream {
    pub(super) seq: u64,
    pub(super) pending: Vec<TownStateEntry>,
    client_seq: u32,
    sample_frame: u64,
    credits: u64,
}

impl MotionStream {
    pub(super) fn stamp_batch(&mut self, server_time_ms: u64) -> usize {
        for entry in &mut self.pending {
            entry.server_time_ms = server_time_ms;
        }
        let (entries, size) = encoded_size(ScenePlayerStatesPush {
            players: std::mem::take(&mut self.pending),
            ..Default::default()
        });
        self.pending = entries.players;
        size
    }

    pub(super) fn enter(
        player_id: i64,
        previous_seq: u64,
        movement: &AcceptedMovement,
    ) -> Option<Self> {
        let seq = previous_seq.checked_add(1)?;
        let mut stream = Self {
            seq,
            pending: Vec::new(),
            client_seq: 0,
            sample_frame: 0,
            credits: CREDIT_CAP,
        };
        stream.enqueue(player_id, movement, seq, 0);
        Some(stream)
    }

    // 仅在入场、字段及校正确认门禁通过后调用。拒绝时两个水位和令牌均不变。
    pub(super) fn accept_report(
        &mut self,
        client_seq: u32,
        sample_frame: u64,
        server_elapsed: Duration,
        was_moving: bool,
        stop_or_ack: bool,
    ) -> Option<(u64, u32)> {
        if client_seq <= self.client_seq || sample_frame <= self.sample_frame {
            return None;
        }
        // 无法发布下一条权威样本时，不能先扣令牌、修改源帧水位或确认校正。
        let next_seq = self.seq.checked_add(1)?;
        let refill =
            (server_elapsed.as_nanos() * u128::from(SAMPLE_HZ)).min(u128::from(CREDIT_CAP));
        let remaining = (self.credits + refill as u64)
            .min(CREDIT_CAP)
            .checked_sub(REPORT_COST)?;
        if !stop_or_ack && remaining < EDGE_RESERVE {
            return None;
        }
        self.credits = remaining;

        // 静止期不采样，起步只占当前帧，不能把等待时间算入第一步。
        let delta = sample_frame - self.sample_frame;
        let frames = if self.sample_frame == 0 || !was_moving {
            1
        } else if delta <= SAMPLE_HZ {
            delta as u32
        } else {
            0
        };
        self.client_seq = client_seq;
        self.sample_frame = sample_frame;
        Some((next_seq, frames))
    }

    pub(super) fn enqueue(
        &mut self,
        player_id: i64,
        movement: &AcceptedMovement,
        seq: u64,
        frames: u32,
    ) {
        let reset_motion = frames == 0 || self.pending.len() == MAX_PENDING_SAMPLES;
        if reset_motion {
            self.pending.clear();
        }
        self.seq = seq;
        self.pending.push(TownStateEntry {
            player_id,
            motion_seq: self.seq,
            elapsed_frames: if reset_motion { 0 } else { frames },
            reset_motion,
            movement: Some(movement.to_proto()),
            // 由广播批次统一赋值，不能使用客户端时间或接收时刻。
            server_time_ms: 0,
        });
    }
}
