#![forbid(unsafe_code)]

pub mod app;
mod builder;
pub use builder::*;
pub mod data_storage;
pub mod http_exchange;
pub mod http_request;
#[doc(hidden)]
pub mod loop_bridge;
pub mod server;
pub mod ws_message;
pub mod ws_session;
pub mod ws_upgrade;

pub use http_exchange::{BodyStream, HttpError, HttpExchange};
pub use server::{ServerError, ServerHandle, ServerHarness};
pub use ws_message::WsMessage;
pub use ws_session::{WebSocketSession, WsError, WsReceiver, WsRouteSettings, WsSender};
pub use ws_upgrade::WsUpgrade;

pub mod uwebsockets_rs {
    pub use uwebsockets_rs::listen_socket::ListenSocket;
    pub use uwebsockets_rs::us_socket_context_options::UsSocketContextOptions;
    pub use uwebsockets_rs::websocket::Opcode;
    pub use uwebsockets_rs::websocket_behavior::CompressOptions;
    pub use uwebsockets_rs::UwsError;
}
