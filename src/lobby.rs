//! The lobby: one encrypted TCP connection per player, and the remote tasks the game calls over it. A task is a service's number and
//! its own. These are answered here, and a [`Game`] answers the rest, or any of them its own way:
//!
//! | Service/task | |
//! | --- | --- |
//! | 6/14 | a message to another player: party invites, join requests and their answers |
//! | 12/6, 12/9 | the server's time; the names of players who are online |
//! | 29/1, 29/4 | small data that players keep for others, while the server runs |
//! | 68/3, 68/4, 68/5 | presence: set, and asked for |

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::channel::{self, Derived, Keys};
use crate::flood::{Flood, Kind, Mode, Verdict, Who};
use crate::log;
use crate::ticket::{self, Player, Tickets};
use crate::wire::{self, Reader, Writer};

const HANDSHAKE: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(30 * 60);
const WRITE: Duration = Duration::from_secs(15);
const MAX_FRAME: u32 = 1 << 20;
const MAX_STORED: usize = 64 << 10;
const MAX_MESSAGE: usize = 4096;
/// Most ids read from one request.
pub const MAX_IDS: usize = 512;
const PUSH_MESSAGE: u32 = 21;

/// Who is asking: the lobby connection and the player.
#[derive(Clone, Copy, Debug)]
pub struct Caller {
    pub conn: u64,
    pub id: u64,
}

/// What one title asks for that isn't the protocol's: its leaderboards, its files, the attributes of its games. Nothing here may block for
/// long. The lobby's own state isn't locked meanwhile: ask it who is here, or [`push`](Lobby::push) something to another player.
pub trait Game: Sized + Send + Sync + 'static {
    /// A player's connection was let in. They are online right after this.
    fn joined(&self, _lobby: &Lobby<Self>, _who: Caller, _player: &Player) {}

    /// It ended, and they are no longer online with it.
    fn left(&self, _lobby: &Lobby<Self>, _who: Caller) {}

    /// The answer to a remote task, made with [`wire::rows`], [`wire::empty`] or [`wire::fail`], and what the log says of it. Asked before the
    /// lobby's own. None: the lobby answers, and what it doesn't know gets an empty answer, as a task without any ends the whole session.
    fn task(&self, lobby: &Lobby<Self>, who: Caller, player: &Player, service: u8, task: u8, args: &mut Reader) -> Option<(Vec<u8>, String)>;
}

/// Somebody who is online.
#[derive(Clone, Debug, PartialEq)]
pub struct Here {
    pub conn: u64,
    pub ip: IpAddr,
    pub player: Player,
    /// What their game last said of itself, as it packs it.
    pub presence: Option<Vec<u8>>,
}

/// The next connection's number: one of its own for each in this program, whichever lobby it is in. Games only get it back.
static NEXT: AtomicU64 = AtomicU64::new(0xD300_0000_0000);

/// What waits to be written to a player.
enum Out {
    Sealed(u8, Vec<u8>),
    KeepAlive,
    /// Ends the connection.
    End,
}

struct Online {
    player: Player,
    ip: IpAddr,
    out: mpsc::Sender<Out>,
}

struct Presence {
    platform: String,
    flag: u8,
    data: Vec<u8>,
}

#[derive(Default)]
struct State {
    online: HashMap<u64, Online>,
    /// (player, context): kept while the server runs.
    user_data: HashMap<(u64, String), Vec<u8>>,
    presence: HashMap<u64, Presence>,
}

/// The players of one title.
pub struct Lobby<G> {
    pub tickets: Tickets,
    pub game: G,
    state: Mutex<State>,
    pub flood: Flood,
}

impl<G: Game> Lobby<G> {
    pub fn new(title: u32, game: G, flood: Mode) -> Self {
        Lobby { tickets: Tickets::new(title), game, state: Mutex::default(), flood: Flood::new(flood) }
    }

    /// Counts one request of a signed-in player. Err: it is refused, for this reason, and true if the player was kicked.
    pub fn count(&self, player: &Player, ip: IpAddr, kind: Kind) -> Result<(), (String, bool)> {
        match self.flood.count(Who::Player { id: player.id, account: player.account }, kind, || format!("name {:?}, address {ip}", player.name)) {
            Verdict::Serve => Ok(()),
            Verdict::Refuse(why) => Err((why, false)),
            Verdict::Kick(why) => {
                self.expel(player.account);
                Err((why, true))
            }
        }
    }

    /// Counts one request from before sign-in, or over UDP: who is the address it came from.
    pub fn count_address(&self, who: Who, ip: IpAddr, kind: Kind) -> Result<(), String> {
        let shown = || {
            let s = self.state.lock().unwrap();
            let mut here: Vec<&str> = s.online.values().filter(|o| o.ip == ip).map(|o| o.player.name.as_str()).collect();
            here.sort_unstable();
            here.dedup();
            format!("address {ip}, players there now: {here:?}")
        };
        match self.flood.count(who, kind, shown) {
            Verdict::Serve => Ok(()),
            Verdict::Refuse(why) | Verdict::Kick(why) => Err(why),
        }
    }

    /// Whether a connected player has this address.
    pub fn knows(&self, ip: IpAddr) -> bool {
        self.state.lock().unwrap().online.values().any(|o| o.ip == ip)
    }

    /// Whether a player's presence is here: until then a game that is told of them asks for it without a pause.
    pub fn present(&self, id: u64) -> bool {
        self.state.lock().unwrap().presence.contains_key(&id)
    }

    /// Everybody online, once for each connection.
    pub fn here(&self) -> Vec<Here> {
        let s = self.state.lock().unwrap();
        let here = |(conn, o): (&u64, &Online)| {
            let presence = s.presence.get(&o.player.id).map(|p| p.data.clone());
            Here { conn: *conn, ip: o.ip, player: o.player.clone(), presence }
        };
        s.online.iter().map(here).collect()
    }

    /// The accounts connected now.
    pub fn accounts(&self) -> HashSet<u64> {
        self.state.lock().unwrap().online.values().map(|o| o.player.account).collect()
    }

    /// Sends a player what their game didn't ask for: a push begins with its number (u32), and the rest depends on that. Whether they are here.
    pub fn push(&self, to: u64, message: &Writer) -> bool {
        push(&self.state.lock().unwrap(), to, message)
    }

    /// Ends an account's connections and tickets.
    pub fn expel(&self, account: u64) {
        self.tickets.revoke(account);
        for o in self.state.lock().unwrap().online.values().filter(|o| o.player.account == account) {
            let _ = o.out.try_send(Out::End);
        }
    }

    pub async fn serve(self: Arc<Self>, stream: TcpStream, ip: IpAddr) {
        if let Err(why) = self.count_address(Who::Address(ip), ip, Kind::Connect) {
            return log!("lobby: refused: {why}");
        }
        let conn = NEXT.fetch_add(1, Ordering::Relaxed);
        let _ = stream.set_nodelay(true);
        let (mut rd, mut wr) = stream.into_split();
        let (d, player, ticket) = match timeout(HANDSHAKE, self.handshake(&mut rd, &mut wr, conn)).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return log!("lobby: refused: {e}"),
            Err(_) => return log!("lobby: refused: no handshake in time"),
        };
        let name = player.name.clone();
        log!("lobby: {name} connected");
        let who = Caller { conn, id: player.id };
        self.game.joined(&self, who, &player);

        let (out, queue) = mpsc::channel(256);
        self.state.lock().unwrap().online.insert(conn, Online { player: player.clone(), ip, out: out.clone() });
        // (put out since the handshake: not among the connections that ended then)
        if self.tickets.find(&ticket).is_none() {
            let _ = out.try_send(Out::End);
        }
        let writer = tokio::spawn(write_loop(wr, d.from_server.clone(), queue));
        let why = tokio::select! {
            why = self.read_loop(&mut rd, &d.from_client, who, &player, ip, &out) => why,
            _ = out.closed() => "the connection could not be written to".into(),
        };
        writer.abort();

        let mut s = self.state.lock().unwrap();
        s.online.remove(&conn);
        if !s.online.values().any(|o| o.player.id == player.id) {
            s.presence.remove(&player.id);
        }
        drop(s);
        self.game.left(&self, who);
        log!("lobby: {name} left: {why}");
    }

    async fn handshake(
        &self,
        rd: &mut (impl AsyncReadExt + Unpin),
        wr: &mut (impl AsyncWriteExt + Unpin),
        conn: u64,
    ) -> Result<(Derived, Player, [u8; ticket::SIZE]), String> {
        let io = |e: std::io::Error| e.to_string();
        // Hello: u32 200, 200, 210, 220, the largest frame, then 8 random bytes
        let mut hello = [0u8; 28];
        rd.read_exact(&mut hello).await.map_err(io)?;
        let versions: Vec<u32> = hello[..16].chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        if versions != [200, 200, 210, 220] {
            return Err(format!("unknown versions {versions:?}"));
        }
        let mut greeting = 220u32.to_le_bytes().to_vec();
        greeting.extend(conn.to_le_bytes());
        greeting.extend(rand::random::<[u8; 8]>());
        let greeting = channel::frame(channel::MSG_HELLO, &greeting);
        wr.write_all(&greeting).await.map_err(io)?;

        let f = loop {
            if let Some(f) = read_frame(rd).await? {
                break f;
            }
        };
        if f[5] != channel::MSG_AUTH || f.len() < 6 + 8 {
            return Err(format!("message {:#x} instead of a ticket", f[5]));
        }
        let (message, tag) = f.split_at(f.len() - 8);
        let proven = ticket::locate(&message[6..]).and_then(|t| {
            let player = self.tickets.find(&t)?;
            let mut transcript = hello[8..].to_vec();
            transcript.extend(&greeting);
            transcript.extend(message);
            let d = channel::derive(&transcript, ticket::lobby_key(&t));
            channel::same(&d.tag, tag).then_some((d, player, t))
        });
        let Some((d, player, t)) = proven else {
            let _ = wr.write_all(&channel::frame(channel::MSG_AUTH_FAIL, &1u32.to_le_bytes())).await;
            return Err("no valid ticket".into());
        };
        wr.write_all(&channel::frame(channel::MSG_AUTH_OK, &d.check)).await.map_err(io)?;
        Ok((d, player, t))
    }

    async fn read_loop(
        &self,
        rd: &mut (impl AsyncReadExt + Unpin),
        keys: &Keys,
        who: Caller,
        player: &Player,
        ip: IpAddr,
        out: &mpsc::Sender<Out>,
    ) -> String {
        loop {
            let f = match timeout(IDLE, read_frame(rd)).await {
                Err(_) => return "idle".into(),
                Ok(Err(e)) => return e,
                Ok(Ok(None)) => {
                    match self.count(player, ip, Kind::KeepAlive) {
                        Ok(()) => {}
                        Err((_, true)) => return "kicked for flooding".into(),
                        Err((_, false)) => continue,
                    }
                    if out.send(Out::KeepAlive).await.is_err() {
                        return "closed".into();
                    }
                    continue;
                }
                Ok(Ok(Some(f))) => f,
            };
            let sealed = f[5] == channel::MSG_SEALED;
            let opened = if sealed { channel::open(keys, &f) } else { None };
            let kind = match &opened {
                Some((channel::INNER_TASK, p)) if p.len() >= 3 && p[1] == wire::T_U8 => Kind::Task(p[0], p[2]),
                _ => Kind::OtherMessage,
            };
            match self.count(player, ip, kind) {
                Ok(()) => {}
                Err((_, true)) => return "kicked for flooding".into(),
                // (every task gets an answer, see below)
                Err((_, false)) => {
                    if matches!(opened, Some((channel::INNER_TASK, _))) && out.send(Out::Sealed(channel::INNER_REPLY, wire::fail())).await.is_err() {
                        return "closed".into();
                    }
                    continue;
                }
            }
            if !sealed {
                log!("lobby: {}: clear message {:#x} ignored", player.name, f[5]);
                continue;
            }
            let Some((inner, p)) = opened else { return "a message failed its check".into() };
            if inner != channel::INNER_TASK {
                log!("lobby: {}: inner message {inner:#x} ignored", player.name);
                continue;
            }
            let reply = match p.as_slice() {
                [service, wire::T_U8, task, args @ ..] => {
                    self.task(who, player, *service, *task, args)
                }
                _ => {
                    log!("lobby: {}: unreadable task of {} bytes", player.name, p.len());
                    wire::fail()
                }
            };
            if out.send(Out::Sealed(channel::INNER_REPLY, reply)).await.is_err() {
                return "closed".into();
            }
        }
    }

    /// Every task gets an answer: one left open ends the game's whole session.
    fn task(&self, who: Caller, player: &Player, service: u8, task: u8, args: &[u8]) -> Vec<u8> {
        let own = self.game.task(self, who, player, service, task, &mut Reader::new(args));
        let (reply, note) = own.unwrap_or_else(|| self.answer(who, player, service, task, args));
        log!("lobby: {}: task {service}/{task}: {note}", player.name);
        reply
    }

    fn answer(&self, who: Caller, player: &Player, service: u8, task: u8, args: &[u8]) -> (Vec<u8>, String) {
        let r = &mut Reader::new(args);
        let mut s = self.state.lock().unwrap();
        match (service, task) {
            (6, 14) => send_message(&s, player, r),
            (12, 6) => {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as u32;
                let mut w = Writer::default();
                w.u32(now);
                (wire::rows(task, 1, &w), "server time".into())
            }
            (12, 9) => {
                let ids = r.u64_list(MAX_IDS);
                let (mut w, mut n) = (Writer::default(), 0);
                for id in &ids {
                    if let Some(o) = s.online.values().find(|o| o.player.id == *id) {
                        w.u64(*id).string(&o.player.name);
                        n += 1;
                    }
                }
                (wire::rows(task, n, &w), format!("names: {n} of {} online", ids.len()))
            }
            (29, 1) => match (r.string(), r.blob()) {
                (Some(context), Some(data)) if data.len() <= MAX_STORED && context.len() <= 64 => {
                    let note = format!("user data {context}: {} bytes", data.len());
                    let mine = s.user_data.keys().filter(|k| k.0 == who.id).count();
                    let key = (who.id, context);
                    if mine < 16 || s.user_data.contains_key(&key) {
                        s.user_data.insert(key, data);
                        (wire::empty(task), note)
                    } else {
                        (wire::fail(), "user data: too many".into())
                    }
                }
                _ => (wire::fail(), "user data: unreadable".into()),
            },
            (29, 4) => {
                let context = r.string().unwrap_or_default();
                let _ = r.bool();
                let (mut w, mut n) = (Writer::default(), 0);
                for id in r.u64_list(MAX_IDS) {
                    if let Some(d) = s.user_data.get(&(id, context.clone())) {
                        w.u64(id).blob(d);
                        n += 1;
                    }
                }
                (wire::rows(task, n, &w), format!("user data {context:?} asked: {n}"))
            }
            (68, 3) => (wire::empty(task), set_presence(&mut s, who.id, r).unwrap_or("presence: unreadable").into()),
            (68, 4 | 5) => {
                let (mut w, mut n) = (Writer::default(), 0);
                let _ = r.string();
                let asked = r.u32().unwrap_or(0).min(MAX_IDS as u32);
                for _ in 0..asked {
                    let (Some(id), Some(_)) = (r.u64(), r.string()) else { break };
                    if let Some(p) = s.presence.get(&if id == 0 { who.id } else { id }) {
                        w.u64(id).string(&p.platform).u8(p.flag).blob(&p.data);
                        n += 1;
                    }
                }
                (wire::rows(task, n, &w), format!("presence asked: {n} of {asked}"))
            }
            _ => (wire::empty(task), format!("not known, answered empty; args {}", wire::describe(args))),
        }
    }
}

fn push(s: &State, to: u64, message: &Writer) -> bool {
    s.online.values().any(|o| o.player.id == to && o.out.try_send(Out::Sealed(channel::INNER_PUSH, message.0.clone())).is_ok())
}

/// Party invites, join requests and their answers.
fn send_message(s: &State, from: &Player, r: &mut Reader) -> (Vec<u8>, String) {
    let (Some(to), Some(data)) = (r.u64(), r.blob()) else { return (wire::fail(), "message: unreadable".into()) };
    if data.len() > MAX_MESSAGE {
        return (wire::fail(), "message: too long".into());
    }
    let mut w = Writer::default();
    w.u32(PUSH_MESSAGE).u64(from.id).string(&from.name).blob(&data);
    let sent = to != from.id && push(s, to, &w);
    (wire::empty(14), format!("message of {} bytes, delivered: {sent}", data.len()))
}

fn set_presence(s: &mut State, me: u64, r: &mut Reader) -> Option<&'static str> {
    r.string()?;
    let id = r.u64()?;
    let p = Presence { platform: r.string()?, flag: r.u8()?, data: r.blob()? };
    if (id != 0 && id != me) || p.data.len() > 16 << 10 || p.platform.len() > 64 {
        return Some("presence: refused");
    }
    s.presence.insert(me, p);
    Some("presence set")
}

async fn write_loop(mut wr: impl AsyncWriteExt + Unpin, keys: Keys, mut queue: mpsc::Receiver<Out>) {
    let mut seq = 0u32;
    while let Some(m) = queue.recv().await {
        let f = match m {
            Out::End => return,
            Out::KeepAlive => vec![0; 4],
            Out::Sealed(inner, p) => {
                seq = seq.wrapping_add(1);
                channel::seal(&keys, seq, inner, &p)
            }
        };
        if !matches!(timeout(WRITE, wr.write_all(&f)).await, Ok(Ok(()))) {
            return;
        }
    }
}

/// A whole frame with its length, or None for a keepalive.
async fn read_frame(rd: &mut (impl AsyncReadExt + Unpin)) -> Result<Option<Vec<u8>>, String> {
    let mut head = [0u8; 4];
    rd.read_exact(&mut head).await.map_err(|e| e.to_string())?;
    let n = u32::from_le_bytes(head);
    if n == 0 {
        return Ok(None);
    }
    if !(2..=MAX_FRAME).contains(&n) {
        return Err(format!("a frame of {n} bytes"));
    }
    let mut f = head.to_vec();
    f.resize(4 + n as usize, 0);
    rd.read_exact(&mut f[4..]).await.map_err(|e| e.to_string())?;
    if f[4] != channel::MARK {
        return Err("a frame without its mark".into());
    }
    Ok(Some(f))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// A title with a service of its own, and an answer of its own to one of the lobby's.
    #[derive(Default)]
    struct Example(Mutex<Vec<String>>);

    impl Game for Example {
        fn joined(&self, _: &Lobby<Self>, who: Caller, player: &Player) {
            self.0.lock().unwrap().push(format!("{} in {}", player.name, who.id));
        }
        fn left(&self, _: &Lobby<Self>, who: Caller) {
            self.0.lock().unwrap().push(format!("{} out", who.id));
        }
        fn task(&self, lobby: &Lobby<Self>, who: Caller, _: &Player, service: u8, task: u8, args: &mut Reader) -> Option<(Vec<u8>, String)> {
            match (service, task) {
                (50, 1) => {
                    let mut w = Writer::default();
                    w.u32(args.u32()? + 1);
                    Some((wire::rows(task, 1, &w), "one more".into()))
                }
                (12, 9) => Some((wire::fail(), "no names here".into())),
                (50, 2) => Some((wire::fail(), format!("told: {}", lobby.push(who.id, Writer::default().u32(77))))),
                _ => None,
            }
        }
    }

    /// Plays the game's side of the handshake, then asks for the server time.
    #[tokio::test]
    async fn a_client_connects() {
        let lobby = Arc::new(Lobby::new(4242, Example::default(), Mode::Enforce));
        let t = lobby.tickets.issue(Player { uid: String::new(), id: 5, account: 4, name: "Ana".into() }).unwrap();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let server = lobby.clone();
        tokio::spawn(async move {
            loop {
                let (s, a) = l.accept().await.unwrap();
                tokio::spawn(server.clone().serve(s, a.ip()));
            }
        });

        for good in [true, false] {
            let mut c = TcpStream::connect(addr).await.unwrap();
            let mut hello: Vec<u8> = [200u32, 200, 210, 220, 0x1FFFFF].iter().flat_map(|v| v.to_le_bytes()).collect();
            hello.extend([3; 8]);
            c.write_all(&hello).await.unwrap();
            let greeting = read_frame(&mut c).await.unwrap().unwrap();
            assert_eq!(greeting[5], channel::MSG_HELLO);
            let mut body = vec![0; 8];
            body.extend(t);
            body.extend([0; 8]);
            let mut f = channel::frame(channel::MSG_AUTH, &body);
            let end = f.len() - 8;
            let mut transcript = hello[8..].to_vec();
            transcript.extend(&greeting);
            transcript.extend(&f[..end]);
            let d = channel::derive(&transcript, if good { ticket::lobby_key(&t) } else { &[0; 24] });
            f[end..].copy_from_slice(&d.tag);
            c.write_all(&f).await.unwrap();
            let answer = read_frame(&mut c).await.unwrap().unwrap();
            if !good {
                assert_eq!(answer[5], channel::MSG_AUTH_FAIL);
                continue;
            }
            assert_eq!((answer[5], &answer[6..]), (channel::MSG_AUTH_OK, &d.check[..]));
            c.write_all(&channel::seal(&d.from_client, 1, channel::INNER_TASK, &[12, wire::T_U8, 6, 0])).await.unwrap();
            let reply = read_frame(&mut c).await.unwrap().unwrap();
            let (inner, p) = channel::open(&d.from_server, &reply).unwrap();
            assert_eq!(inner, channel::INNER_REPLY);
            let mut r = Reader::new(&p);
            assert_eq!((r.u64().is_some(), r.u32(), r.u8(), r.u32(), r.u32()), (true, Some(0), Some(6), Some(1), Some(1)));
            assert!(r.u32().unwrap() > 1_700_000_000);
            assert_eq!(lobby.accounts(), HashSet::from([4]));
            assert!(!lobby.present(5) && lobby.here()[0].presence.is_none());
            // Asks for more: the game's own service, its own answer to one of the lobby's, one nobody knows, and presence.
            let mut seq = 1;
            let mut said = Vec::new();
            for (service, task, args) in [
                (50u8, 1u8, Writer::default().u32(41).0.clone()),
                (50, 1, vec![]),
                (12, 9, vec![]),
                (99, 7, vec![]),
                (68, 3, Writer::default().string("x").u64(0).string("pc").u8(1).blob(b"here").0.clone()),
            ] {
                seq += 1;
                let ask = [vec![service, wire::T_U8, task], args].concat();
                c.write_all(&channel::seal(&d.from_client, seq, channel::INNER_TASK, &ask)).await.unwrap();
                let (_, p) = channel::open(&d.from_server, &read_frame(&mut c).await.unwrap().unwrap()).unwrap();
                let mut r = Reader::new(&p);
                r.u64();
                said.push((r.u32(), r.u8(), r.u32(), r.u32().and_then(|_| r.u32())));
            }
            let (ok, none) = (Some(0), Some(0));
            assert_eq!(said, [
                (ok, Some(1), Some(1), Some(42)),
                (ok, Some(1), none, None),
                (Some(1), None, None, None),
                (ok, Some(7), none, None),
                (ok, Some(3), none, None),
            ]);
            // The game pushes something to a player while it answers.
            c.write_all(&channel::seal(&d.from_client, 50, channel::INNER_TASK, &[50, wire::T_U8, 2])).await.unwrap();
            let (kind, p) = channel::open(&d.from_server, &read_frame(&mut c).await.unwrap().unwrap()).unwrap();
            assert_eq!((kind, Reader::new(&p).u32()), (channel::INNER_PUSH, Some(77)));
            let (kind, _) = channel::open(&d.from_server, &read_frame(&mut c).await.unwrap().unwrap()).unwrap();
            assert!(kind == channel::INNER_REPLY && !lobby.push(6, &Writer::default()));
            assert!(lobby.present(5) && lobby.here()[0].presence.as_deref() == Some(b"here"));
            // A burst over the budget: each task still gets an answer, the ones too many a refusal.
            for i in 0..400 {
                c.write_all(&channel::seal(&d.from_client, 100 + i, channel::INNER_TASK, &[12, wire::T_U8, 6, 0])).await.unwrap();
            }
            let mut refused = 0;
            for _ in 0..400 {
                let (_, p) = channel::open(&d.from_server, &read_frame(&mut c).await.unwrap().unwrap()).unwrap();
                let mut r = Reader::new(&p);
                refused += (r.u64().is_some() && r.u32() == Some(1)) as usize;
            }
            assert!((50..=107).contains(&refused), "{refused}");
            lobby.expel(5);
            assert!(lobby.tickets.find(&t).is_some(), "that is no account");
            lobby.expel(4);
            assert!(read_frame(&mut c).await.is_err());
            assert_eq!(lobby.tickets.find(&t), None);
            while !lobby.here().is_empty() || lobby.game.0.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(*lobby.game.0.lock().unwrap(), ["Ana in 5", "5 out"]);
        }
    }
}
