//! Price-feed port. Adapters fetch quotes. Domains only see this contract.

#![forbid(unsafe_code)]

/// One quote in atomic units. No floating point.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceTick {
    /// Asset symbol or id, as the feed named it.
    pub asset_id: String,
    /// Price of one whole asset, in atomic quote units.
    pub price_atomic: u128,
    /// Decimal places of `price_atomic`.
    pub decimals: u8,
    /// Feed name, for the journal. Not a secret.
    pub source: String,
}

/// Why a quote could not be read or parsed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PriceError {
    /// The feed rejected the asset id or the document.
    Refused(&'static str),
    /// The feed could not be reached or the body was not a quote.
    Unavailable(String),
}

/// A price source. Implementations must not invent a price when the feed fails.
pub trait PriceFeed: Send + Sync {
    /// Latest quote for `asset_id`.
    fn quote(&self, asset_id: &str) -> Result<PriceTick, PriceError>;
}
