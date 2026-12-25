//! Host pricing: turns a host's rate cards into an exact charge in the chosen
//! asset. All arithmetic is integer.

mod fx;
mod rates;

pub use fx::{FxConfig, FxOracle, FxStrategy};
pub use rates::{quote_price, Demand, Discount, OfferPricing, Price, QuoteContext, ScheduleRule};
