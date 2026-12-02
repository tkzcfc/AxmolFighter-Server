use bytes::{Buf, BufMut, Bytes, BytesMut};

// 帧头部长度: len(4) + cmd(1) + msg_id(2) + serial(4) + session_id(4) = 15
pub const BACKEND_HEADER_SIZE: usize = 15;
// 最大包长度限制
pub const MAX_PACKET_SIZE: u32 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct BackendFrame {
    pub cmd: u8,
    pub msg_id: u16,
    pub serial: i32,
    pub session_id: u32,
    pub payload: Bytes,
}

pub fn try_extract_frame(buf: &mut BytesMut) -> anyhow::Result<Option<BackendFrame>> {
    if buf.len() < BACKEND_HEADER_SIZE {
        return Ok(None);
    }

    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len < BACKEND_HEADER_SIZE {
        anyhow::bail!("invalid frame: len {} < header size", len);
    }
    if len as u32 > MAX_PACKET_SIZE {
        anyhow::bail!("frame too large: {} bytes", len);
    }
    if buf.len() < len {
        return Ok(None);
    }

    let mut frame_data = buf.split_to(len);
    frame_data.advance(4);
    let cmd = frame_data.get_u8();
    let msg_id = frame_data.get_u16();
    let serial = frame_data.get_i32();
    let session_id = frame_data.get_u32();
    let payload = frame_data.freeze();

    Ok(Some(BackendFrame {
        cmd,
        msg_id,
        serial,
        session_id,
        payload,
    }))
}

/// 请求 serial(-id) 对应的响应 serial(+id)。
/// 只有 serial<0 才是请求；i32::MIN 取反会溢出，没有合法的响应 serial，视为非法请求。
pub fn response_serial(request_serial: i32) -> Option<i32> {
    if request_serial < 0 {
        request_serial.checked_neg()
    } else {
        None
    }
}

pub fn encode_frame(cmd: u8, msg_id: u16, serial: i32, session_id: u32, payload: &[u8]) -> Bytes {
    let total_len = BACKEND_HEADER_SIZE + payload.len();
    let mut buf = BytesMut::with_capacity(total_len);
    buf.put_u32(total_len as u32);
    buf.put_u8(cmd);
    buf.put_u16(msg_id);
    buf.put_i32(serial);
    buf.put_u32(session_id);
    buf.put_slice(payload);
    buf.freeze()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_serial_only_for_valid_requests() {
        assert_eq!(response_serial(-5), Some(5));
        assert_eq!(response_serial(-i32::MAX), Some(i32::MAX));
        assert_eq!(response_serial(i32::MIN), None);
        assert_eq!(response_serial(0), None);
        assert_eq!(response_serial(5), None);
    }
}
