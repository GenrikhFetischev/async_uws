use uwebsockets_rs::websocket::Opcode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsMessage {
    Message(Vec<u8>, Opcode),
    Fragmented(Vec<u8>, Opcode, usize),
    Ping(Option<Vec<u8>>),
    Pong(Option<Vec<u8>>),
    Close(i32, Option<String>),
}

impl WsMessage {
    pub(crate) fn payload_len(&self) -> usize {
        match self {
            Self::Message(data, _) | Self::Fragmented(data, ..) => data.len(),
            Self::Ping(data) | Self::Pong(data) => data.as_ref().map_or(0, Vec::len),
            Self::Close(_, reason) => reason.as_ref().map_or(0, String::len),
        }
    }
    pub fn is_fragmented(&self) -> bool {
        matches!(self, WsMessage::Fragmented(_, _, _))
    }

    pub fn is_msg(&self) -> bool {
        matches!(self, WsMessage::Message(_, _))
    }

    pub fn is_ping(&self) -> bool {
        matches!(self, WsMessage::Ping(_))
    }

    pub fn is_pong(&self) -> bool {
        matches!(self, WsMessage::Pong(_))
    }

    pub fn is_close(&self) -> bool {
        matches!(self, WsMessage::Close(_, _))
    }

    pub fn new_fragmented(payload: Vec<u8>, opcode: Opcode, chunk_size: usize) -> Self {
        WsMessage::Fragmented(payload, opcode, chunk_size)
    }
}

impl From<String> for WsMessage {
    fn from(value: String) -> Self {
        WsMessage::Message(value.into_bytes(), Opcode::Text)
    }
}

impl From<&str> for WsMessage {
    fn from(value: &str) -> Self {
        WsMessage::Message(value.as_bytes().to_vec(), Opcode::Text)
    }
}

impl From<Vec<u8>> for WsMessage {
    fn from(value: Vec<u8>) -> Self {
        WsMessage::Message(value, Opcode::Binary)
    }
}

impl From<&[u8]> for WsMessage {
    fn from(value: &[u8]) -> Self {
        WsMessage::Message(value.to_vec(), Opcode::Binary)
    }
}
