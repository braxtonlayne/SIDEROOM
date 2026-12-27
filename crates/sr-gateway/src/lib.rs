//! sr-gateway: WebSocket gateway protocol (FND-API-006). See docs/02-architecture.md
//! section 4.2 and docs/05-api-and-gateway.md section 6.
//!
//! * [`Gateway`] holds sessions, per-guild subscriber sets and presence/typing,
//!   and fans out `sr-events` domain events with per-recipient permission checks.
//! * [`run_connection`] is the transport-agnostic protocol state machine.
//! * [`gateway_handler`] / [`routes`] adapt it to an axum WebSocket upgrade.
//! * [`Authenticator`] and [`GuildDirectory`] decouple it from auth and the DB.

mod channel_sync;
pub mod compress;
pub mod conn;
pub mod guest;
pub mod hub;
mod lists;
pub mod member_list;
mod members_request;
pub mod presence;
pub mod protocol;
mod resync;
mod session;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod traits;
pub mod voice;
mod voice_call;
mod voice_e2ee;
mod voice_sound;
mod voice_stage;
mod voice_status;
mod voice_stream;
mod voice_timer;
pub mod ws;

pub use compress::Compression;
pub use conn::{ConnectParams, Frame, run_connection};
pub use hub::{Gateway, GatewayConfig, LARGE_THRESHOLD_DEFAULT, LARGE_THRESHOLD_MAX};
pub use protocol::{Identify, Payload, PresenceUpdate, Resume, close, intents, op};
pub use session::SessionHandle;
pub use traits::{
    AuthError, AuthedUser, Authenticator, ChannelView, ChannelViews, GuildDirectory, MemberRequest,
    OpHandler, RequestedMembers,
};
pub use voice::{
    JoinDenied, ModAction, ModError, ModOutcome, ModPatch, VoiceChannelInfo, VoiceChannelKind,
    VoiceConfig, VoiceGuildInfo, VoiceLimits, VoiceState, allowance_ok, is_stage_moderator,
};
pub use voice_call::{CallError, CallHooks, CallSummary, RING_TIMEOUT};
pub use voice_sound::{SoundPlay, SoundPlayError};
pub use voice_stage::{SelfStagePatch, StageError, StageInstance};
pub use voice_status::{ChannelStatus, MAX_STATUS_CHARS, StatusError};
pub use voice_stream::{PreviewError, stream_key};
pub use ws::{GatewayQuery, MAX_MESSAGE, PeerIp, SESSION_COOKIE, gateway_handler, routes};

#[cfg(test)]
mod guest_tests;
#[cfg(test)]
mod limits_tests;
#[cfg(test)]
mod members_request_tests;
#[cfg(test)]
mod memory_budget_tests;
#[cfg(test)]
mod resync_tests;
#[cfg(test)]
mod session_revoke_tests;
#[cfg(test)]
mod staff_flag_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod voice_tests;
