use bytes::Bytes;
use protocol::message_map::{MessageType, encode_message};

use crate::frame_cmd::{BACKEND_CMD_CONTROL, CMD_GATEWAY_MESSAGE};

pub use backend_framework::codec::{
    BackendFrame, ClientFrame, encode_client_frame, encode_frame as encode_backend_frame,
    response_serial,
};
#[cfg(test)]
pub use backend_framework::codec::{
    try_extract_client_frame, try_extract_frame as try_extract_backend_frame,
};

pub fn encode_control_frame(
    message: MessageType,
    serial: i32,
    session_id: u32,
) -> anyhow::Result<Bytes> {
    let (id, payload) = encode_message(&message)
        .ok_or_else(|| anyhow::anyhow!("failed to encode backend control message"))?;
    encode_backend_frame(BACKEND_CMD_CONTROL, id as u16, serial, session_id, &payload)
}

pub fn encode_gateway_message(message: MessageType, serial: i32) -> anyhow::Result<Bytes> {
    let (id, payload) = encode_message(&message)
        .ok_or_else(|| anyhow::anyhow!("failed to encode gateway message"))?;
    encode_client_frame(CMD_GATEWAY_MESSAGE, id as u16, serial, &payload)
}
