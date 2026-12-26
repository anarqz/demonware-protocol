# demonware-protocol

A server for DemonWare, the online service that many Activision games sign in to, for a multiplayer mod's own server. It is a Rust
library: it knows no game, no accounts and no network of servers. The program that uses it brings those.

| Module | What it does |
| --- | --- |
| `auth`, `ticket` | sign-in: one JSON request over HTTPS (which your program serves), answered with a ticket |
| `lobby` | the encrypted TCP connection of each player, and the remote tasks games call over it: messages, names, small stored data, presence, the time |
| `nat` | over UDP: tells a game its public address, introduces a joining player to a host, and relays for those who can't reach each other |
| `wire` | the typed values that tasks are made of |
| `flood` | what one player, or one address, may ask |

**What was tried.** One title so far, Diablo III on the Switch and as a recompilation: this was written for the server of [Diablo3MP](https://github.com/anarqz/Diablo3MP). Other
titles may shake hands, derive their keys or number their services another way.

## Using it

```toml
demonware = { git = "https://github.com/anarqz/demonware-protocol", rev = "<commit>" }
```

```rust
use demonware::{flood::Mode, wire::{self, Reader}, Caller, Game, Lobby, Player};

struct MyGame { /* its scores, its files, its open games */ }

impl Game for MyGame {
    /// What only this title asks for. None: the lobby answers what it knows, and the rest with nothing.
    fn task(&self, lobby: &Lobby<Self>, who: Caller, player: &Player, service: u8, task: u8, args: &mut Reader) -> Option<(Vec<u8>, String)> {
        match (service, task) {
            (4, 1) => Some((wire::empty(task), "a score".into())),
            _ => None,
        }
    }
}

let lobby = Arc::new(Lobby::new(TITLE_ID, MyGame { .. }, Mode::Watch));
```

- **Sign-in.** The game sends `POST /auth/` over TLS, to a certificate your mod makes it trust. `auth::parse(body, TITLE_ID)` reads the body, and `token` in it is for you to
  check: who is this? A `Player` has the number the game knows them by, and their account's. Ask `lobby.flood.timed_out(Who::Player { id, account })` first, or a player who was kicked
  comes straight back. Then the text from `auth::admit(&request, player, &lobby.tickets, extra_data)` is the answer: status 200, `application/json`.
  `lobby.count_address(Who::Address(ip), ip, Kind::SignIn)` before all that keeps one address from asking without end.
- **Lobby.** `lobby.clone().serve(stream, ip)` for every TCP connection. `lobby.expel(account)` ends somebody's play, `lobby.here()` says who is online, and
  `lobby.push(id, &message)` tells a player something their game didn't ask for.
- **NAT.** On the same port number as the lobby, but over UDP, in the title that was tried: `nat::serve(socket, address, &lobby, None)`, or with four bytes that your mod marks its relayed packets with.
- **One title each.** A server for several has a `Lobby` for each.
- **Call `lobby.flood.sweep()` every few seconds.** Players who flood the server are only logged with `Mode::Watch`, and kicked with `Mode::Enforce`.

The log goes to standard output (`demonware::log!`).

    cargo test

## Rules

- No game data, decompiler output, symbol tables or reverse-engineering notes in this repository: code only.
- Nothing here contacts the official servers of a game or its publisher.
- Not affiliated with, endorsed by or connected to Demonware, Activision, Blizzard Entertainment or Nintendo. Names are used only to say what this
  software works with.

License: GNU AGPL, version 3 only (`LICENSE`), as OpenPak's server that it comes from (`NOTICE.md`). A server whose code you changed must offer its source to its
players. It is for servers: a mod that is loaded into a game under the GPL, version 2 only, can't contain it.
