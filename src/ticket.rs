//! The tickets sign-in hands out. The lobby accepts only these, byte for byte.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SIZE: usize = 128;
/// In front, it tells the game that the ticket is not encrypted.
const MAGIC: [u8; 4] = 0xEFBD_ADDEu32.to_le_bytes();
const TTL: Duration = Duration::from_secs(12 * 3600);
const MAX_LIVE: usize = 20_000;

#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    /// The account's id where the server program knows it from; empty for a guest of it.
    pub uid: String,
    /// The number the game knows the player by: friends, parties and tickets all use it.
    pub id: u64,
    /// The id of the account's owner: the player's own, but for guests who play on it beside them. When an account may no longer
    /// play, neither may its guests.
    pub account: u64,
    pub name: String,
}

struct Live {
    ticket: [u8; SIZE],
    player: Player,
    until: Instant,
}

/// The tickets of one title.
pub struct Tickets {
    title: u32,
    live: Mutex<HashMap<[u8; 16], Live>>,
}

fn key(t: &[u8; SIZE]) -> [u8; 16] {
    t[33..49].try_into().unwrap()
}

pub fn lobby_key(t: &[u8; SIZE]) -> &[u8] {
    &t[97..121]
}

impl Tickets {
    pub fn new(title: u32) -> Self {
        Tickets { title, live: Mutex::default() }
    }

    /// The title id of the game they are for.
    pub fn title(&self) -> u32 {
        self.title
    }

    pub fn issue(&self, player: Player) -> Option<[u8; SIZE]> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let mut t = [0u8; SIZE];
        t[..4].copy_from_slice(&MAGIC);
        t[4] = 1;
        t[5..9].copy_from_slice(&self.title.to_le_bytes());
        t[13..17].copy_from_slice(&(now as u32).to_le_bytes());
        // The player's id. Sources disagree on which of the two fields the game reads it from, so both hold it.
        t[17..25].copy_from_slice(&player.id.to_le_bytes());
        t[25..33].copy_from_slice(&player.id.to_le_bytes());
        let secret: [u8; 64] = std::array::from_fn(|_| rand::random());
        t[33..97].copy_from_slice(&secret);
        t[97..121].copy_from_slice(&secret[..24]);
        let mut live = self.live.lock().unwrap();
        live.retain(|_, l| l.until > Instant::now());
        if live.len() >= MAX_LIVE {
            return None;
        }
        live.insert(key(&t), Live { ticket: t, player, until: Instant::now() + TTL });
        Some(t)
    }

    /// An account that may no longer play: its tickets, and its guests', end.
    pub fn revoke(&self, account: u64) {
        self.live.lock().unwrap().retain(|_, l| l.player.account != account);
    }

    pub fn find(&self, t: &[u8; SIZE]) -> Option<Player> {
        let live = self.live.lock().unwrap();
        let l = live.get(&key(t))?;
        (l.until > Instant::now() && crate::channel::same(&l.ticket, t)).then(|| l.player.clone())
    }
}

/// The ticket inside the client's lobby message. The fields before it are packed by bits, so it can start at any bit.
pub fn locate(b: &[u8]) -> Option<[u8; SIZE]> {
    let byte = |bit: usize| -> u8 {
        let (i, s) = (bit / 8, bit % 8);
        let hi = b.get(i + 1).copied().unwrap_or(0);
        ((b[i] as u16 | (hi as u16) << 8) >> s) as u8
    };
    let last = (b.len() * 8).checked_sub(SIZE * 8)?;
    (0..=last)
        .find(|&at| (0..4).all(|k| byte(at + 8 * k) == MAGIC[k]))
        .map(|at| std::array::from_fn(|k| byte(at + 8 * k)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn located_at_any_bit() {
        let tickets = Tickets::new(4242);
        let p = Player { uid: String::new(), id: 42, account: 40, name: "A".into() };
        let t = tickets.issue(p.clone()).unwrap();
        for shift in 0..8 {
            let mut b = vec![0u8; 9 + SIZE + 1];
            for (i, v) in t.iter().enumerate() {
                let w = (*v as u16) << shift;
                b[9 + i] |= w as u8;
                b[10 + i] |= (w >> 8) as u8;
            }
            let got = locate(&b).unwrap();
            assert_eq!(tickets.find(&got), Some(p.clone()), "shift {shift}");
        }
        let mut forged = t;
        forged[100] ^= 1;
        assert_eq!(tickets.find(&forged), None);
        assert_eq!(locate(&[0; 20]), None);
        assert_eq!(u32::from_le_bytes(t[5..9].try_into().unwrap()), 4242);
        tickets.revoke(42);
        assert!(tickets.find(&t).is_some());
        tickets.revoke(40);
        assert_eq!(tickets.find(&t), None, "a guest goes with the account");
    }
}
