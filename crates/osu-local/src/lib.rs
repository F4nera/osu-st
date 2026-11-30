//! `osu-local`: the local osu! server / gateway used by osu!ST.
//!
//! In gateway mode every request is mapped by `Host` to a profile and then
//! forwarded to the selected remote server. osu!direct requests are answered
//! locally through the official osu! API v2 and beatmap mirrors.

pub mod bancho;
pub mod chat;
pub mod direct;
pub mod logging;
pub mod meta;
pub mod osu_api;
pub mod packet;
pub mod pp;
pub mod proxy;
pub mod runtime;
pub mod scores;
pub mod state;

pub use runtime::RuntimeConfig;
pub use state::AppState;
