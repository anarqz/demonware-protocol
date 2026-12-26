//! UDP: tells a game its public address, introduces a joining player to a host, and, where a mod asks for it, passes packets
//! between players whose routers will not let them reach each other.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

use crate::flood::{Kind, Who};
use crate::lobby::{Game, Lobby};
use crate::log;

fn put(out: &mut Vec<u8>, a: SocketAddrV4) {
    out.extend(a.ip().octets());
    out.extend(a.port().to_le_bytes());
}

fn get(b: &[u8]) -> Option<SocketAddrV4> {
    let ip = Ipv4Addr::new(b[0], b[1], b[2], b[3]);
    let port = u16::from_le_bytes([b[4], b[5]]);
    (port != 0 && ip != Ipv4Addr::new(0, 255, 0, 255)).then_some(SocketAddrV4::new(ip, port))
}

/// What starts a packet to be relayed. This is no part of the protocol: a mod wraps its game's packets so, four bytes of its own choice,
/// then the receiver's address (IPv4, then the port, low byte first), then the packet. The receiver's mod gets it with the sender's address there.
/// Begin it with a letter: the protocol's own packets begin with 10, 20 and 30.
pub type Mark = [u8; 4];
/// A relayed packet's header, and the largest packet passed on.
const HEAD: usize = 10;
const MAX_RELAYED: usize = 1500;
/// What one player may send through the server, in bytes a second.
const RATE: usize = 96 << 10;

/// How much each player has sent through the server this second.
#[derive(Default)]
struct Budget {
    second: Option<Instant>,
    used: HashMap<SocketAddrV4, usize>,
}

impl Budget {
    fn spend(&mut self, from: SocketAddrV4, n: usize, now: Instant) -> bool {
        if self.second.is_none_or(|s| now.duration_since(s) >= Duration::from_secs(1)) {
            (self.second, self.used) = (Some(now), HashMap::new());
        }
        let used = self.used.entry(from).or_default();
        *used += n;
        *used <= RATE
    }
}

/// The answer to one packet, and who gets it. knows: whether a connected player has an address.
fn answer(p: &[u8], from: SocketAddrV4, own: SocketAddrV4, relay: Option<Mark>, knows: impl Fn(IpAddr) -> bool) -> Option<(Vec<u8>, SocketAddrV4)> {
    match p {
        [30, _, _, ..] => {
            let mut r = vec![31, 2, 0];
            put(&mut r, from);
            Some((r, from))
        }
        [20, _, _, ..] => {
            let mut r = vec![21, 2, 0];
            put(&mut r, from);
            put(&mut r, own);
            Some((r, from))
        }
        // An introduction, passed on to the host. Only between players, or it could be used to send packets anywhere.
        [0x0A, ..] if p.len() == 29 => {
            let to = get(&p[23..])?;
            (knows((*from.ip()).into()) && knows((*to.ip()).into())).then(|| {
                let mut r = p.to_vec();
                r[0] = 0x0B;
                (r, to)
            })
        }
        // Passed on between players, with the sender's address in place of the receiver's. Empty: a keep-alive.
        [a, b, c, d, ..] if relay == Some([*a, *b, *c, *d]) && p.len() > HEAD && p.len() <= MAX_RELAYED + HEAD => {
            let to = get(&p[4..10])?;
            (to != from && knows((*from.ip()).into()) && knows((*to.ip()).into())).then(|| {
                let mut r = Vec::with_capacity(p.len());
                r.extend([a, b, c, d]);
                put(&mut r, from);
                r.extend(&p[HEAD..]);
                (r, to)
            })
        }
        _ => None,
    }
}

/// Runs for good. `own`: the address games know this server by. `relay`: None relays nothing.
pub async fn serve<G: Game>(socket: UdpSocket, own: SocketAddrV4, lobby: &Lobby<G>, relay: Option<Mark>) {
    let (mut buf, mut budget, mut relaying) = ([0u8; 2048], Budget::default(), HashMap::<SocketAddrV4, SocketAddrV4>::new());
    loop {
        // (Windows reports an unreachable earlier destination here: not an error of this socket)
        let Ok((n, SocketAddr::V4(from))) = socket.recv_from(&mut buf).await else { continue };
        let Some((r, to)) = answer(&buf[..n], from, own, relay, |ip| lobby.knows(ip)) else { continue };
        if relay.is_some_and(|m| r.starts_with(&m)) {
            if !budget.spend(from, n, Instant::now()) {
                continue;
            }
            if relaying.len() > 4096 {
                relaying.clear();
            }
            if relaying.insert(from, to) != Some(to) {
                log!("nat: relaying for a player");
            }
        } else {
            // (relayed packets are the game's own traffic, not requests: they have their budget)
            let kind = if r[0] == 0x0B { Kind::Introduction } else { Kind::Probe };
            let ip = IpAddr::from(*from.ip());
            if lobby.count_address(Who::Udp(ip), ip, kind).is_err() {
                continue;
            }
        }
        if r[0] == 0x0B {
            log!("nat: introduced a player to a host");
        }
        let _ = socket.send_to(&r, to).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_and_introductions() {
        let from: SocketAddrV4 = "192.168.1.5:3074".parse().unwrap();
        let own: SocketAddrV4 = "192.168.1.2:3075".parse().unwrap();
        let (r, to) = answer(&[30, 3, 0], from, own, Some(*b"EXR1"), |_| false).unwrap();
        assert_eq!((r, to), (vec![31, 2, 0, 192, 168, 1, 5, 2, 12], from));
        assert_eq!(answer(&[20, 2, 0, 0], from, own, Some(*b"EXR1"), |_| false).unwrap().0.len(), 15);
        let mut p = vec![0x0A; 29];
        p[23..].copy_from_slice(&[10, 0, 0, 9, 2, 12]);
        assert_eq!(answer(&p, from, own, Some(*b"EXR1"), |_| false), None);
        let (r, to) = answer(&p, from, own, Some(*b"EXR1"), |_| true).unwrap();
        assert_eq!((r[0], &r[1..], to), (0x0B, &p[1..], "10.0.0.9:3074".parse().unwrap()));
    }

    #[test]
    fn relayed() {
        let from: SocketAddrV4 = "198.51.100.5:3074".parse().unwrap();
        let own: SocketAddrV4 = "192.0.2.1:8461".parse().unwrap();
        let mut p = b"EXR1".to_vec();
        p.extend([203, 0, 113, 9, 0x02, 0x0C]);
        p.extend(b"game");
        assert_eq!(answer(&p, from, own, Some(*b"EXR1"), |_| false), None, "only between players");
        let (r, to) = answer(&p, from, own, Some(*b"EXR1"), |_| true).unwrap();
        assert_eq!(to, "203.0.113.9:3074".parse().unwrap());
        assert_eq!(r, [&b"EXR1"[..], &[198, 51, 100, 5, 0x02, 0x0C], b"game"].concat());
        assert_eq!(answer(&p, from, own, None, |_| true), None, "a server that relays nothing");
        assert_eq!(answer(&p[..10], from, own, Some(*b"EXR1"), |_| true), None, "a keep-alive");
        let mut b = Budget::default();
        let now = Instant::now();
        assert!(b.spend(from, RATE, now) && !b.spend(from, 1, now) && b.spend(own, 1, now));
        assert!(b.spend(from, 1, now + Duration::from_secs(1)));
    }
}
