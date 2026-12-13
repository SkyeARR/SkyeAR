//! Bot surface the desk can query. Methods that are not implemented return not_implemented.
//!
//! Posture: Query surface. Methods that are not implemented return not_implemented. This is not a running bot and it does not send.
#![forbid(unsafe_code)]

pub mod bot_port;

pub use bot_port::VERSION;
pub use bot_port::DEFAULT_BOT_NAME;
pub use bot_port::DEFAULT_NATIVE_SYMBOL;
pub use bot_port::DEFAULT_DECIMALS;
pub use bot_port::ChainProfile;
pub use bot_port::BotPortError;
pub use bot_port::Value;
pub use bot_port::Journal;
pub use bot_port::JournalEvent;
pub use bot_port::BotMetadata;
pub use bot_port::BotStats;
pub use bot_port::BotStatus;
