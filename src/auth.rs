//! Sign-in (auth3): one JSON request over HTTPS, answered with a ticket.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::Value;

use crate::ticket::{Player, Tickets};

pub struct SignIn {
    /// The account token the game was given, passed on whole. Who it belongs to is the server program's to say.
    pub token: String,
    task: i64,
    iv_seed: String,
}

/// The game sends its numbers as strings.
fn number(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

/// Reads the request of a game with this title id ([`Tickets::title`]). Another game's is refused.
pub fn parse(body: &[u8], title: u32) -> Result<SignIn, &'static str> {
    let v: Value = serde_json::from_slice(body).map_err(|_| "not JSON")?;
    if number(&v["title_id"]) != Some(title as i64) {
        return Err("another game");
    }
    let extra: Value = match &v["extra_data"] {
        Value::String(s) => serde_json::from_str(s).map_err(|_| "extra_data is not JSON")?,
        other => other.clone(),
    };
    Ok(SignIn {
        token: extra["token"].as_str().ok_or("no token")?.to_string(),
        task: number(&v["auth_task"]).ok_or("no auth_task")?,
        iv_seed: number(&v["iv_seed"]).unwrap_or(0).to_string(),
    })
}

/// The reply that admits the player, or None when there are too many. The game reads the fields in this order. `extended_data` is a word
/// that it gets back with it.
pub fn admit(req: &SignIn, player: Player, tickets: &Tickets, extended_data: &str) -> Option<String> {
    let ticket = STANDARD.encode(tickets.issue(player)?);
    let extra = format!(r#"{{"nso_subscription_status":"1","extended_data":{}}}"#, Value::from(extended_data));
    Some(format!(
        r#"{{"auth_task":"{}","code":"700","iv_seed":"{}","client_ticket":"{ticket}","server_ticket":"{ticket}","extra_data":{}}}"#,
        req.task.wrapping_add(1),
        req.iv_seed,
        Value::from(extra)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_in() {
        let body = serde_json::json!({"auth_task":"78","iv_seed":"123","title_id":"4242",
            "extra_data": serde_json::json!({"token": "a.b.c", "username": "x"}).to_string()});
        let body = body.to_string();
        assert_eq!(parse(body.as_bytes(), 4243).err(), Some("another game"));
        let req = parse(body.as_bytes(), 4242).unwrap();
        assert_eq!(req.token, "a.b.c");
        let p = Player { uid: String::new(), id: 255, account: 255, name: "Ana".into() };
        let tickets = Tickets::new(4242);
        let reply = admit(&req, p.clone(), &tickets, "examplemp").unwrap();
        assert!(reply.starts_with(r#"{"auth_task":"79","code":"700","iv_seed":"123","client_ticket":""#));
        assert!(reply.ends_with(r#","extra_data":"{\"nso_subscription_status\":\"1\",\"extended_data\":\"examplemp\"}"}"#), "{reply}");
        let v: Value = serde_json::from_str(&reply).unwrap();
        let t = STANDARD.decode(v["server_ticket"].as_str().unwrap()).unwrap();
        assert_eq!(tickets.find(&t.try_into().unwrap()), Some(p));
    }
}