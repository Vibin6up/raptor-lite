//! The fiat price lookup behind Home's fiat line and the Send form's (P6-X39).
//!
//! One lookup reads the wallet's price setting (Settings → Services) and, when
//! lookups are on, asks for the price ([`core_price_reply`]: `Core::fiat_price`,
//! CoinGecko, cached 5 minutes inside Core). The app VM runs it on a Core lane
//! and keeps the answer as a [`PriceReply`]: "lookups off" hides the line,
//! "on but no price" shows the `≈ —` placeholder and its tip, a price shows the
//! figure, and a setting that could not be read shows no line.
//!
//! The lookup is a seam ([`PriceSource`], swapped with
//! `AppVm::set_price_source`): the GUI tests and the ui-shots install a fake
//! source, so none of them touches the network. A test fake keeps the real
//! setting read by building on [`price_reply_with`].

use std::sync::Arc;

use rl_core::api::{Core, FiatPrice};
use tokio::runtime::Runtime;

/// One price lookup's answer: whether the wallet's price lookups are on, and
/// the price when one came back (`None` while on: the server could not be
/// reached, it refused, or it answered nonsense: Home shows `≈ —`).
#[derive(Debug, Clone, PartialEq)]
pub struct PriceReply {
    /// The wallet's price setting was read. `false` (review C4): the read
    /// failed or the Core call was lost, so it is not known whether lookups
    /// are on — no line shows (a placeholder would say "trying again" to a
    /// user who has lookups off) and the Send form drops its price.
    pub known: bool,
    /// Settings → Services "Fiat price" is on.
    pub lookups_on: bool,
    /// The price in the wallet's currency (only while `lookups_on`).
    pub price: Option<FiatPrice>,
}

impl PriceReply {
    /// Lookups on, no price: what a failed lookup answers.
    #[must_use]
    pub const fn unavailable() -> Self {
        Self {
            known: true,
            lookups_on: true,
            price: None,
        }
    }

    /// Lookups off (no request was made): the fiat lines hide.
    #[must_use]
    pub const fn off() -> Self {
        Self {
            known: true,
            lookups_on: false,
            price: None,
        }
    }

    /// The setting could not be read (no wallet open, a lost Core call): no
    /// request was made and no line shows; the lookup is tried again later.
    #[must_use]
    pub const fn unknown() -> Self {
        Self {
            known: false,
            lookups_on: false,
            price: None,
        }
    }
}

/// A price lookup run on a Core lane (production: [`core_price_reply`]).
pub type PriceSource = Arc<dyn Fn(&Core, &Runtime) -> PriceReply + Send + Sync>;

/// The production source: the wallet's setting, then `Core::fiat_price`.
#[must_use]
pub fn core_price_source() -> PriceSource {
    Arc::new(core_price_reply)
}

/// The production lookup: [`price_reply_with`] over `Core::fiat_price` (Core
/// reads the currency itself, and gates the request on the same setting).
pub fn core_price_reply(core: &Core, rt: &Runtime) -> PriceReply {
    price_reply_with(core, rt, |core, rt, _currency| {
        rt.block_on(core.fiat_price())
    })
}

/// Read the wallet's price setting, then call `fetch` with the wallet's
/// currency only when lookups are on (off: no lookup at all, the line hides).
/// A settings read that fails (no wallet open) answers [`PriceReply::unknown`]:
/// no lookup and no line (review C4: the `≈ —` placeholder and its "Trying
/// again" tip would be wrong for a user whose lookups are off).
pub fn price_reply_with(
    core: &Core,
    rt: &Runtime,
    fetch: impl FnOnce(&Core, &Runtime, &str) -> Option<FiatPrice>,
) -> PriceReply {
    match rt.block_on(core.settings()) {
        Ok(s) if !s.services.fiat_price => PriceReply::off(),
        Ok(s) => PriceReply {
            known: true,
            lookups_on: true,
            price: fetch(core, rt, &s.services.fiat_currency),
        },
        Err(_) => PriceReply::unknown(),
    }
}
