// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A small Nostr relay (NIP-01) for tests: CI's Nostr end-to-end run points
//! nodes at it instead of public relays. It keeps events in memory, the
//! newest per author, kind and `d` tag for addressable kinds (NIP-01,
//! 30000 to 39999), answers `EVENT` with `OK` and `REQ` with the matching
//! events and `EOSE`. It checks no signature: the nodes reading from it check
//! every event themselves. Not for production.

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

/// The most events kept; the oldest go first.
const MAX_EVENTS: usize = 10_000;

/// The events the relay holds.
#[derive(Default)]
pub struct Store {
    events: Mutex<Vec<Value>>,
}

impl Store {
    /// Keeps `event`, replacing an older one of the same author, kind and
    /// `d` tag when the kind is addressable. Returns the event's id.
    pub fn insert(&self, event: Value) -> Result<String, String> {
        let id = event["id"]
            .as_str()
            .ok_or("an event without an id")?
            .to_string();
        let kind = event["kind"].as_u64().ok_or("an event without a kind")?;
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if (30_000..40_000).contains(&kind) {
            events.retain(|known| {
                known["pubkey"] != event["pubkey"]
                    || known["kind"] != event["kind"]
                    || tag_value(known, "d") != tag_value(&event, "d")
            });
        }
        events.retain(|known| known["id"] != event["id"]);
        events.push(event);
        if events.len() > MAX_EVENTS {
            events.remove(0);
        }
        Ok(id)
    }

    /// The events `filter` matches, newest first, at most its `limit`.
    pub fn matching(&self, filter: &Value) -> Vec<Value> {
        let events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        let mut found: Vec<Value> = events
            .iter()
            .filter(|event| matches(filter, event))
            .cloned()
            .collect();
        found.sort_by_key(|event| std::cmp::Reverse(event["created_at"].as_u64().unwrap_or(0)));
        if let Some(limit) = filter["limit"].as_u64() {
            found.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        }
        found
    }

    pub fn len(&self) -> usize {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The first value of an event's tag `name`.
fn tag_value<'a>(event: &'a Value, name: &str) -> Option<&'a str> {
    event["tags"].as_array()?.iter().find_map(|tag| {
        let tag = tag.as_array()?;
        (tag.first()?.as_str()? == name).then(|| tag.get(1)?.as_str())?
    })
}

/// Whether `event` meets `filter`: its `ids`, `authors`, `kinds`, `#<tag>`,
/// `since` and `until`, each when given.
fn matches(filter: &Value, event: &Value) -> bool {
    let listed = |field: &str, value: &Value| {
        filter[field]
            .as_array()
            .is_none_or(|allowed| allowed.contains(value))
    };
    if !listed("ids", &event["id"])
        || !listed("authors", &event["pubkey"])
        || !listed("kinds", &event["kind"])
    {
        return false;
    }
    let created = event["created_at"].as_u64().unwrap_or(0);
    if filter["since"]
        .as_u64()
        .is_some_and(|since| created < since)
        || filter["until"]
            .as_u64()
            .is_some_and(|until| created > until)
    {
        return false;
    }
    filter.as_object().is_none_or(|fields| {
        fields.iter().all(|(field, allowed)| {
            let Some(tag) = field.strip_prefix('#') else {
                return true;
            };
            let Some(allowed) = allowed.as_array() else {
                return true;
            };
            event["tags"].as_array().is_some_and(|tags| {
                tags.iter().any(|entry| {
                    entry.get(0).and_then(Value::as_str) == Some(tag)
                        && entry.get(1).is_some_and(|value| allowed.contains(value))
                })
            })
        })
    })
}

/// Serves clients on `listener` until it fails.
pub async fn serve(listener: TcpListener, store: Arc<Store>) -> std::io::Result<()> {
    loop {
        let (stream, from) = listener.accept().await?;
        let store = Arc::clone(&store);
        tokio::spawn(async move {
            if let Err(error) = serve_client(stream, &store).await {
                eprintln!("nostr_relay: client {from}: {error}");
            }
        });
    }
}

/// Answers one client until it closes.
async fn serve_client(stream: TcpStream, store: &Store) -> Result<(), String> {
    let mut socket = tokio_tungstenite::accept_async(stream)
        .await
        .map_err(|error| error.to_string())?;
    while let Some(message) = socket.next().await {
        let text = match message.map_err(|error| error.to_string())? {
            Message::Text(text) => text,
            Message::Close(_) => break,
            _ => continue,
        };
        for reply in answer(store, &text) {
            socket
                .send(Message::Text(reply.into()))
                .await
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// The relay's replies to one client message.
pub fn answer(store: &Store, text: &str) -> Vec<String> {
    let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(text) else {
        return vec![json!(["NOTICE", "not a JSON array"]).to_string()];
    };
    match parts.first().and_then(Value::as_str) {
        Some("EVENT") => {
            let event = parts.get(1).cloned().unwrap_or(Value::Null);
            match store.insert(event.clone()) {
                Ok(id) => {
                    println!(
                        "nostr_relay: EVENT {id} kind {} d {:?} from {}",
                        event["kind"],
                        tag_value(&event, "d"),
                        event["pubkey"]
                    );
                    vec![json!(["OK", id, true, ""]).to_string()]
                }
                Err(error) => {
                    vec![json!(["OK", "", false, format!("invalid: {error}")]).to_string()]
                }
            }
        }
        Some("REQ") => {
            let subscription = parts.get(1).cloned().unwrap_or(Value::Null);
            let mut replies = Vec::new();
            for filter in parts.iter().skip(2) {
                for event in store.matching(filter) {
                    replies.push(json!(["EVENT", subscription, event]).to_string());
                }
            }
            println!(
                "nostr_relay: REQ {subscription} answered with {} events",
                replies.len()
            );
            replies.push(json!(["EOSE", subscription]).to_string());
            replies
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str, pubkey: &str, d: &str, created_at: u64) -> Value {
        json!({
            "id": id, "pubkey": pubkey, "created_at": created_at, "kind": 30078,
            "tags": [["d", d], ["addr", "/ip4/127.0.0.1/tcp/1"]], "content": "", "sig": ""
        })
    }

    /// A newer addressable event of one author and `d` tag replaces the
    /// older; a `REQ` gets the events its filter matches, then `EOSE`.
    #[test]
    fn the_newest_announcement_is_kept_and_served() {
        let store = Store::default();
        for (id, pubkey, d, at) in [
            ("a", "p1", "x", 1),
            ("b", "p1", "x", 2),
            ("c", "p2", "x", 3),
            ("d", "p2", "y", 4),
        ] {
            let reply = answer(
                &store,
                &json!(["EVENT", event(id, pubkey, d, at)]).to_string(),
            );
            assert_eq!(reply, vec![json!(["OK", id, true, ""]).to_string()]);
        }
        assert_eq!(store.len(), 3);

        let replies = answer(
            &store,
            &json!(["REQ", "s", {"kinds": [30078], "#d": ["x"], "since": 2}]).to_string(),
        );
        let ids: Vec<Value> = replies
            .iter()
            .map(|reply| serde_json::from_str::<Value>(reply).unwrap())
            .filter(|reply| reply[0] == "EVENT")
            .map(|reply| reply[2]["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!("c"), json!("b")]);
        assert_eq!(replies.last().unwrap(), &json!(["EOSE", "s"]).to_string());

        let none = answer(&store, &json!(["REQ", "t", {"kinds": [1]}]).to_string());
        assert_eq!(none, vec![json!(["EOSE", "t"]).to_string()]);
    }
}
