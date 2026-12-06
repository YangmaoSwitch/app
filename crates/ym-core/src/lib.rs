//! YangmaoSwitch core.
//!
//! * [`catalog`] – types for the public quota catalog.
//! * [`limits`] – turns catalog quotas into enforceable local limits.
//! * [`ledger`] – local SQLite usage ledger.
//! * [`accounts`] – the user's own accounts (keys live in the OS keychain, not here).
//! * [`gateway`] – local OpenAI-compatible gateway that enforces the limits.
//! * [`oauth`] – OAuth PKCE (loopback) helpers.
//! * [`routing`] – model routes from the model square data (`auto` and cross-provider names).
//! * [`quota`] – providers' own "how much is left" endpoints, one parser per provider.

pub mod accounts;
pub mod catalog;
pub mod gateway;
pub mod ledger;
pub mod limits;
pub mod oauth;
pub mod quota;
pub mod routing;
