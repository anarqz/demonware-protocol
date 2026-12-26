//! A DemonWare server, for a multiplayer mod's own server: sign-in ([`auth`]), the encrypted lobby and the remote tasks games call over it
//! ([`lobby`]), and NAT discovery ([`nat`]). It knows no game: what one title asks for beyond that, its [`Game`] answers.
//!
//! After the protocol notes and code of OpenPak's Demonware server (https://github.com/openpak/demonware, AGPL-3.0). See NOTICE.md.

pub mod auth;
mod channel;
pub mod flood;
pub mod lobby;
pub mod nat;
pub mod ticket;
pub mod wire;

pub use lobby::{Caller, Game, Lobby};
pub use ticket::{Player, Tickets};

/// A line of the log, with the time (UTC).
#[macro_export]
macro_rules! log {
    ($($a:tt)*) => {{
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() % 86400;
        println!("{:02}:{:02}:{:02} {}", t / 3600, t / 60 % 60, t % 60, format_args!($($a)*))
    }};
}
