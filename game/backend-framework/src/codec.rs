use bytes::{Buf, BufMut, Bytes, BytesMut};

// 两种线上帧共享 len(4)、cmd(1)、msg_id(2)、serial(4)、compression(1)。
pub(crate) const COMPRESSION_OFFSET: usize = 4 + 1 + 2 + 4;
const COMPRESSION_NONE: u8 = 0;
pub const CLIENT_HEADER_SIZE: usize = COMPRESSION_OFFSET + 1;
pub const BACKEND_HEADER_SIZE: usize = CLIENT_HEADER_SIZE + 4;
// 最大包长度限制
pub const MAX_PACKET_SIZE: u32 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ClientFrame {
    pub cmd: u8,
    pub msg_id: u16,
    pub serial: i32,
    pub payload: Bytes,
}

#[derive(Debug, Clone)]
pub struct BackendFrame {
    pub cmd: u8,
    pub msg_id: u16,
    pub serial: i32,
    pub session_id: u32,
    pub payload: Bytes,
}

struct FramePrefix {
    cmd: u8,
    msg_id: u16,
    serial: i32,
}

// SessionDelegate 的拆帧和分发之间只传 Bytes，保留校验后的完整线上帧。
fn try_split_wire(buf: &mut BytesMut, header_size: usize) -> anyhow::Result<Option<Bytes>> {
    // 长度已非法时立即拒绝，不能等下一帧的字节补足本帧头。
    if buf.len() < size_of::<u32>() {
        return Ok(None);
    }

    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if len < header_size as u32 {
        anyhow::bail!("invalid frame: len {len} < header size {header_size}");
    }
    if len > MAX_PACKET_SIZE {
        anyhow::bail!("frame too large: {len} bytes");
    }
    if buf.len() <= COMPRESSION_OFFSET {
        return Ok(None);
    }
    let compression = buf[COMPRESSION_OFFSET];
    if compression != COMPRESSION_NONE {
        anyhow::bail!("unsupported frame compression type: {compression}");
    }
    let len = len as usize;
    if buf.len() < len {
        return Ok(None);
    }
    Ok(Some(buf.split_to(len).freeze()))
}

fn decode_prefix(wire: &mut Bytes, header_size: usize) -> anyhow::Result<FramePrefix> {
    anyhow::ensure!(wire.len() >= header_size, "incomplete frame header");
    wire.advance(size_of::<u32>());
    let prefix = FramePrefix {
        cmd: wire.get_u8(),
        msg_id: wire.get_u16(),
        serial: wire.get_i32(),
    };
    wire.advance(size_of::<u8>()); // compression 已在拆帧时校验
    Ok(prefix)
}

impl ClientFrame {
    pub fn try_split_wire(buf: &mut BytesMut) -> anyhow::Result<Option<Bytes>> {
        try_split_wire(buf, CLIENT_HEADER_SIZE)
    }

    /// 仅接收 Self::try_split_wire 返回的单帧，载荷与收包缓冲区共享内存。
    pub fn from_validated_wire(mut wire: Bytes) -> anyhow::Result<Self> {
        let prefix = decode_prefix(&mut wire, CLIENT_HEADER_SIZE)?;
        Ok(Self {
            cmd: prefix.cmd,
            msg_id: prefix.msg_id,
            serial: prefix.serial,
            payload: wire,
        })
    }
}

impl BackendFrame {
    pub fn try_split_wire(buf: &mut BytesMut) -> anyhow::Result<Option<Bytes>> {
        try_split_wire(buf, BACKEND_HEADER_SIZE)
    }

    /// 仅接收 Self::try_split_wire 返回的单帧，载荷与收包缓冲区共享内存。
    pub fn from_validated_wire(mut wire: Bytes) -> anyhow::Result<Self> {
        let prefix = decode_prefix(&mut wire, BACKEND_HEADER_SIZE)?;
        Ok(Self {
            cmd: prefix.cmd,
            msg_id: prefix.msg_id,
            serial: prefix.serial,
            session_id: wire.get_u32(),
            payload: wire,
        })
    }
}

pub fn try_extract_client_frame(buf: &mut BytesMut) -> anyhow::Result<Option<ClientFrame>> {
    ClientFrame::try_split_wire(buf)?
        .map(ClientFrame::from_validated_wire)
        .transpose()
}

pub fn try_extract_frame(buf: &mut BytesMut) -> anyhow::Result<Option<BackendFrame>> {
    BackendFrame::try_split_wire(buf)?
        .map(BackendFrame::from_validated_wire)
        .transpose()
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

pub fn encode_client_frame(
    cmd: u8,
    msg_id: u16,
    serial: i32,
    payload: &[u8],
) -> anyhow::Result<Bytes> {
    let mut buf = encode_frame_prefix(CLIENT_HEADER_SIZE, payload.len(), cmd, msg_id, serial)?;
    buf.put_slice(payload);
    Ok(buf.freeze())
}

pub fn encode_frame(
    cmd: u8,
    msg_id: u16,
    serial: i32,
    session_id: u32,
    payload: &[u8],
) -> anyhow::Result<Bytes> {
    let mut buf = encode_frame_prefix(BACKEND_HEADER_SIZE, payload.len(), cmd, msg_id, serial)?;
    buf.put_u32(session_id);
    buf.put_slice(payload);
    Ok(buf.freeze())
}

fn encode_frame_prefix(
    header_size: usize,
    payload_len: usize,
    cmd: u8,
    msg_id: u16,
    serial: i32,
) -> anyhow::Result<BytesMut> {
    // 内层帧合法也不代表转发封套能装下。每层都在加头、窄化和分配前检查。
    if payload_len > MAX_PACKET_SIZE as usize - header_size {
        anyhow::bail!("frame too large: {payload_len} payload bytes + {header_size} header bytes");
    }
    let total_len = header_size + payload_len;
    let mut buf = BytesMut::with_capacity(total_len);
    buf.put_u32(total_len as u32);
    buf.put_u8(cmd);
    buf.put_u16(msg_id);
    buf.put_i32(serial);
    buf.put_u8(COMPRESSION_NONE);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT_FRAME: &[u8] = &[
        0, 0, 0, 15, 1, 0xab, 0xcd, 0xff, 0xff, 0xff, 0xfe, 0, 0, 0x11, 0xff,
    ];
    const BACKEND_FRAME: &[u8] = &[
        0, 0, 0, 18, 0x65, 0x12, 0x34, 0xff, 0xff, 0xff, 0xfe, 0, 1, 2, 3, 4, 0xaa, 0xbb,
    ];

    #[test]
    fn client_frame_matches_wire_format() {
        assert_eq!(
            encode_client_frame(1, 0xabcd, -2, &[0, 0x11, 0xff]).unwrap(),
            CLIENT_FRAME
        );
        let mut buf = BytesMut::from(CLIENT_FRAME);
        let frame = try_extract_client_frame(&mut buf).unwrap().unwrap();
        assert_eq!((frame.cmd, frame.msg_id, frame.serial), (1, 0xabcd, -2));
        assert_eq!(frame.payload.as_ref(), &[0, 0x11, 0xff]);
        assert!(buf.is_empty());
    }

    #[test]
    fn backend_frame_matches_wire_format() {
        assert_eq!(
            encode_frame(0x65, 0x1234, -2, 0x01020304, &[0xaa, 0xbb]).unwrap(),
            BACKEND_FRAME
        );
        let mut buf = BytesMut::from(BACKEND_FRAME);
        let frame = try_extract_frame(&mut buf).unwrap().unwrap();
        assert_eq!((frame.cmd, frame.msg_id, frame.serial), (0x65, 0x1234, -2));
        assert_eq!(frame.session_id, 0x01020304);
        assert_eq!(frame.payload.as_ref(), &[0xaa, 0xbb]);
        assert!(buf.is_empty());
    }

    type DecodePayload = fn(&mut BytesMut) -> anyhow::Result<Option<Bytes>>;

    fn wire_cases() -> [(&'static [u8], DecodePayload, usize); 2] {
        [
            (
                CLIENT_FRAME,
                |buf| Ok(try_extract_client_frame(buf)?.map(|frame| frame.payload)),
                CLIENT_HEADER_SIZE,
            ),
            (
                BACKEND_FRAME,
                |buf| Ok(try_extract_frame(buf)?.map(|frame| frame.payload)),
                BACKEND_HEADER_SIZE,
            ),
        ]
    }

    #[test]
    fn frame_waits_for_fragments_and_consumes_one_frame_at_a_time() {
        for (wire, decode, header_size) in wire_cases() {
            for split in 0..wire.len() {
                let mut buf = BytesMut::from(&wire[..split]);
                assert!(decode(&mut buf).unwrap().is_none());
                assert_eq!(buf.as_ref(), &wire[..split]);

                buf.extend_from_slice(&wire[split..]);
                buf.extend_from_slice(wire);
                assert_eq!(
                    decode(&mut buf).unwrap().unwrap().as_ref(),
                    &wire[header_size..]
                );
                assert_eq!(buf.as_ref(), wire);
                assert_eq!(
                    decode(&mut buf).unwrap().unwrap().as_ref(),
                    &wire[header_size..]
                );
                assert!(buf.is_empty());
            }
        }
    }

    #[test]
    fn coalesced_payloads_share_the_receive_buffer_after_decode() {
        for (wire, decode, header_size) in wire_cases() {
            let mut buf = BytesMut::from(wire);
            buf.extend_from_slice(wire);
            let first_payload = buf[header_size..].as_ptr();
            let second_payload = buf[wire.len() + header_size..].as_ptr();
            let first = decode(&mut buf).unwrap().unwrap();
            let second = decode(&mut buf).unwrap().unwrap();
            assert!(buf.is_empty());
            assert_eq!(first.as_ptr(), first_payload);
            assert_eq!(second.as_ptr(), second_payload);
            assert_eq!(first.as_ref(), &wire[header_size..]);
            assert_eq!(second, first);
        }
    }

    #[test]
    fn invalid_length_is_rejected_as_soon_as_the_prefix_arrives() {
        for (_, decode, header_size) in wire_cases() {
            for length in [0, header_size as u32 - 1, MAX_PACKET_SIZE + 1] {
                let prefix = length.to_be_bytes();
                let mut buf = BytesMut::from(&prefix[..3]);
                assert!(decode(&mut buf).unwrap().is_none());
                buf.extend_from_slice(&prefix[3..]);
                assert!(decode(&mut buf).is_err());
                assert_eq!(buf.as_ref(), prefix);
            }
        }
    }

    #[test]
    fn frame_rejects_unknown_compression_before_waiting_for_payload() {
        for (wire, decode, _) in wire_cases() {
            for compression in [1, 255] {
                let mut buf = BytesMut::from(&wire[..COMPRESSION_OFFSET]);
                assert!(decode(&mut buf).unwrap().is_none());
                buf.put_u8(compression);
                let err = decode(&mut buf).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!("unsupported frame compression type: {compression}")
                );
                assert_eq!(buf.len(), COMPRESSION_OFFSET + 1);
            }
        }
    }

    #[test]
    fn encoders_accept_exactly_one_full_frame_and_reject_one_byte_more() {
        let max = MAX_PACKET_SIZE as usize;
        let payload = vec![0x5a; max - CLIENT_HEADER_SIZE + 1];
        let client_limit = max - CLIENT_HEADER_SIZE;
        let backend_limit = max - BACKEND_HEADER_SIZE;
        let client = encode_client_frame(2, 2, 0, &payload[..client_limit]).unwrap();
        let backend = encode_frame(101, 200, -3, 42, &payload[..backend_limit]).unwrap();
        for frame in [client, backend] {
            assert_eq!(frame.len(), max);
            assert_eq!(&frame[..4], &MAX_PACKET_SIZE.to_be_bytes());
        }
        assert!(encode_client_frame(2, 2, 0, &payload).is_err());
        assert!(encode_frame(101, 200, -3, 42, &payload[..backend_limit + 1]).is_err());
        assert!(encode_frame_prefix(BACKEND_HEADER_SIZE, usize::MAX, 101, 200, -3).is_err());
    }

    #[test]
    fn frame_checks_header_and_maximum_lengths() {
        for (wire, decode, header_size) in wire_cases() {
            let mut buf = BytesMut::from(&wire[..header_size]);
            buf[..4].copy_from_slice(&((header_size - 1) as u32).to_be_bytes());
            assert!(
                decode(&mut buf)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid frame")
            );

            buf[..4].copy_from_slice(&(header_size as u32).to_be_bytes());
            assert!(decode(&mut buf).unwrap().unwrap().is_empty());

            buf.resize(MAX_PACKET_SIZE as usize, 0);
            buf[..header_size].copy_from_slice(&wire[..header_size]);
            buf[..4].copy_from_slice(&MAX_PACKET_SIZE.to_be_bytes());
            assert_eq!(
                decode(&mut buf).unwrap().unwrap().len(),
                MAX_PACKET_SIZE as usize - header_size
            );

            let mut buf = BytesMut::from(&wire[..header_size]);
            buf[..4].copy_from_slice(&(MAX_PACKET_SIZE + 1).to_be_bytes());
            assert!(
                decode(&mut buf)
                    .unwrap_err()
                    .to_string()
                    .contains("frame too large")
            );
        }
    }

    #[test]
    fn response_serial_only_for_valid_requests() {
        assert_eq!(response_serial(-5), Some(5));
        assert_eq!(response_serial(-i32::MAX), Some(i32::MAX));
        assert_eq!(response_serial(i32::MIN), None);
        assert_eq!(response_serial(0), None);
        assert_eq!(response_serial(5), None);
    }
}
