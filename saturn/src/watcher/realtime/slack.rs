use super::{connect, slack_open, Event, Session, Socket};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{sync::mpsc::Sender, time::timeout};
use tokio_tungstenite::tungstenite::Message;
use url::Url;

const INVALID: &str = "Invalid Slack Socket Mode response";
const CLOSED: &str = "Slack Socket Mode connection lost";
const FULL: &str = "Slack event queue unavailable";

fn endpoint(response: Value) -> Result<Url, String> {
    if response["ok"] != true {
        return Err("Slack: check Socket Mode and the app token with connections:write".into());
    }
    let url = Url::parse(response["url"].as_str().ok_or(INVALID)?).map_err(|_| INVALID)?;
    let label = url
        .host_str()
        .and_then(|h| h.strip_suffix(".slack.com"))
        .ok_or(INVALID)?;
    if url.scheme() != "wss"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !(label == "wss" || (label.starts_with("wss-") && !label.contains('.')))
        || url.path() != "/link/"
        || !url
            .query_pairs()
            .any(|(k, v)| k == "ticket" && !v.is_empty())
    {
        return Err(INVALID.into());
    }
    Ok(url)
}

pub(super) async fn run(ctx: &Session<'_>, tx: Sender<Event>) -> Result<(), String> {
    let (team, bot) = ctx.slack.as_ref().ok_or("Missing Slack bot identity")?;
    if !valid_id(team, "T") || !valid_id(bot, "UW") {
        return Err("Invalid Slack bot identity".into());
    }
    let app = ctx.app.ok_or("Missing Slack app token")?;
    let url = endpoint(slack_open(app).await?)?;
    let socket = connect(url.as_str()).await?;
    listen(socket, team, bot, tx).await
}

pub(super) fn valid_id(id: &str, prefixes: &str) -> bool {
    (2..=32).contains(&id.len())
        && prefixes.as_bytes().contains(&id.as_bytes()[0])
        && id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn selected(envelope: &Value, team: &str, bot: &str) -> bool {
    let payload = &envelope["payload"];
    let event = &payload["event"];
    // Authorization identifies the installation, not the sender.
    envelope["type"] == "events_api"
        && payload["type"] == "event_callback"
        && payload["team_id"] == team
        && payload.get("context_team_id").is_none_or(|t| t == team)
        && payload
            .get("is_ext_shared_channel")
            .is_none_or(|v| v == false)
        && payload["authorizations"].as_array().is_some_and(|auths| {
            auths
                .iter()
                .any(|a| a["team_id"] == team && a["user_id"] == bot && a["is_bot"] == true)
        })
        && event["type"] == "message"
        && event["channel_type"] == "im"
        && event["channel"]
            .as_str()
            .is_some_and(|id| valid_id(id, "D"))
        && event["user"]
            .as_str()
            .is_some_and(|id| valid_id(id, "UW") && id != bot && id != "USLACKBOT")
        && ["team", "user_team", "source_team"]
            .iter()
            .all(|key| event.get(*key).is_none_or(|t| t == team))
        && ["subtype", "bot_id", "bot_profile", "app_id"]
            .iter()
            .all(|key| event[*key].is_null())
        && event.get("hidden").is_none_or(|v| v == false)
        && event["text"].as_str().is_some_and(|s| !s.trim().is_empty())
        && thread(event).is_some()
}

pub(super) fn thread(event: &Value) -> Option<&str> {
    use crate::tools::mcp_catalog::slack::timestamp;
    let ts = event["ts"].as_str().filter(|t| timestamp(t))?;
    match event.get("thread_ts") {
        None => Some(ts),
        Some(root) => root.as_str().filter(|t| timestamp(t) && *t <= ts),
    }
}

async fn write(socket: &mut Socket, frame: Message) -> Result<(), String> {
    timeout(Duration::from_secs(2), socket.send(frame))
        .await
        .map_err(|_| CLOSED)?
        .map_err(|_| CLOSED.into())
}

async fn listen(
    mut socket: Socket,
    team: &str,
    bot: &str,
    tx: Sender<Event>,
) -> Result<(), String> {
    let mut ready = false;
    loop {
        let frame = match timeout(
            Duration::from_secs(if ready { 30 } else { 10 }),
            socket.next(),
        )
        .await
        {
            Ok(frame) => frame,
            Err(_) if ready => {
                write(&mut socket, Message::Ping(Default::default())).await?;
                timeout(Duration::from_secs(10), socket.next())
                    .await
                    .map_err(|_| CLOSED)?
            }
            Err(_) => return Err(CLOSED.into()),
        };
        let text = match frame {
            Some(Ok(Message::Text(text))) => text,
            // Reading again flushes tungstenite's automatic pong.
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => return Err(CLOSED.into()),
        };
        let mut envelope: Value = serde_json::from_str(&text).map_err(|_| INVALID)?;
        match envelope["type"].as_str() {
            Some("hello") if !ready => {
                tx.try_send(Event::Ready).map_err(|_| FULL)?;
                ready = true;
                continue;
            }
            Some("disconnect") => return Err(CLOSED.into()),
            Some(_) if ready => (),
            _ => return Err(INVALID.into()),
        }
        let id = envelope["envelope_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?;
        let ack = json!({"envelope_id":id}).to_string();
        if selected(&envelope, team, bot) {
            tx.try_send(Event::Message(envelope["payload"]["event"].take()))
                .map_err(|_| FULL)?;
        }
        write(&mut socket, Message::Text(ack.into())).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use tokio::{
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };
    use tokio_tungstenite::{accept_async, client_async, MaybeTlsStream, WebSocketStream};

    const TEAM: &str = "T0123456789";
    const BOT: &str = "U0987654321";
    const DM: &str = "D0123456789";

    #[test]
    fn only_slack_socket_tickets_are_accepted() {
        for host in ["wss.slack.com", "wss-primary.slack.com"] {
            let url = format!("wss://{host}/link/?ticket=synthetic&app_id=1234");
            assert_eq!(
                endpoint(json!({"ok":true,"url":url})).unwrap().as_str(),
                url
            );
        }
        for url in [
            "ws://wss.slack.com/link/?ticket=secret",
            "wss://wss.slack.com.example/link/?ticket=secret",
            "wss://wss-nested.example.slack.com/link/?ticket=secret",
            "wss://secret@wss.slack.com/link/?ticket=secret",
            "wss://wss.slack.com/link/",
        ] {
            assert_eq!(endpoint(json!({"ok":true,"url":url})).unwrap_err(), INVALID);
        }
        assert!(endpoint(json!({"ok":false,"error":"invalid_auth"})).is_err());
    }

    fn envelope(id: &str, channel: &str) -> Value {
        json!({"type":"events_api","envelope_id":id,"accepts_response_payload":false,
            "payload":{"type":"event_callback","team_id":TEAM,"event_id":"Ev12345",
                "authorizations":[{"team_id":TEAM,"user_id":BOT,"is_bot":true,"is_enterprise_install":false}],
                "event":{"type":"message","user":"U1234567890","text":"hi","ts":"1710000001.000001",
                    "channel_type":"im","channel":channel}}})
    }

    proptest! {
        #[test]
        fn human_dms_are_authenticated_by_installation_not_conversation(
            root in 0..2_000_000u32,
            channel in "D[A-Z0-9]{1,31}", user in "[UW][A-Z0-9]{1,31}",
            team in prop_oneof![Just(TEAM.to_string()), "T[A-Z0-9]{1,31}"],
            bot in prop_oneof![Just(BOT.to_string()), "U[A-Z0-9]{1,31}"],
        ) {
            let mut msg = envelope("123", &channel);
            msg["payload"]["event"]["thread_ts"]=json!(format!("171000000{}.{:06}", root/1_000_000,root%1_000_000));
            msg["payload"]["event"]["user"] = json!(user);
            msg["payload"]["team_id"] = json!(team);
            msg["payload"]["authorizations"][0]["user_id"] = json!(bot);
            prop_assert_eq!(selected(&msg, TEAM, BOT), root<=1_000_001 && team == TEAM && bot == BOT && user != BOT && user != "USLACKBOT");
        }
    }

    #[test]
    fn slack_rejects_unverified_installations_and_nonhuman_or_foreign_messages() {
        for (path, value) in [
            ("/team_id", Value::Null),
            ("/authorizations", json!([])),
            ("/authorizations/0/team_id", json!("TOTHER")),
            ("/authorizations/0/is_bot", json!(false)),
            ("/event/user", json!(BOT)),
            ("/event/user", json!("USLACKBOT")),
            ("/event/user", json!("Uevil")),
            ("/event/channel_type", json!("channel")),
            ("/event/channel", json!("C123")),
            ("/event/ts", json!("not-a-timestamp")),
        ] {
            let mut msg = envelope("123", DM);
            *msg["payload"].pointer_mut(path).unwrap() = value;
            assert!(!selected(&msg, TEAM, BOT), "{path}");
        }
        for (key, value) in [
            ("team", json!("TOTHER")),
            ("bot_id", json!("B123")),
            ("thread_ts", json!("1710000002.000001")),
            ("subtype", json!("message_changed")),
        ] {
            let mut msg = envelope("123", DM);
            msg["payload"]["event"][key] = value;
            assert!(!selected(&msg, TEAM, BOT), "{key}");
        }
    }

    async fn pair() -> (Socket, WebSocketStream<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = async {
            let stream = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            client_async("ws://localhost/link/", MaybeTlsStream::Plain(stream))
                .await
                .unwrap()
                .0
        };
        let server = async {
            accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap()
        };
        tokio::join!(client, server)
    }

    fn text(v: Value) -> Message {
        Message::Text(v.to_string().into())
    }

    #[tokio::test]
    async fn slack_acks_foreign_events_but_forwards_only_authenticated_dms_including_pairing() {
        let (socket, mut slack) = pair().await;
        let (tx, mut rx) = mpsc::channel(4);
        let mut pairing = envelope("pairing", "D9876543210");
        pairing["payload"]["event"]["text"] = json!("saturn-0123456789abcdef0123456789abcdef");
        pairing["payload"]["event"]["user"] = json!("W123");
        let peer = async {
            slack
                .send(text(json!({"type":"hello","num_connections":1})))
                .await
                .unwrap();
            slack.send(Message::Ping(vec![1].into())).await.unwrap();
            assert_eq!(
                slack.next().await.unwrap().unwrap(),
                Message::Pong(vec![1].into())
            );
            let mut foreign = envelope("foreign", DM);
            foreign["payload"]["team_id"] = json!("TOTHER");
            for msg in [
                foreign,
                pairing.clone(),
                envelope("original", DM),
                envelope("retry", DM),
            ] {
                let id = msg["envelope_id"].clone();
                slack.send(text(msg)).await.unwrap();
                assert_eq!(
                    slack.next().await.unwrap().unwrap(),
                    text(json!({"envelope_id":id}))
                );
            }
            slack
                .send(text(
                    json!({"type":"disconnect","reason":"refresh_requested"}),
                ))
                .await
                .unwrap();
        };
        let (result, ()) = tokio::join!(listen(socket, TEAM, BOT, tx), peer);
        assert_eq!(result.unwrap_err(), CLOSED);
        assert!(matches!(rx.try_recv(), Ok(Event::Ready)));
        let Event::Message(event) = rx.try_recv().unwrap() else {
            panic!("missing pairing")
        };
        assert_eq!(event, pairing["payload"]["event"]);
        for _ in 0..2 {
            let Event::Message(event) = rx.try_recv().unwrap() else {
                panic!("missing event")
            };
            assert_eq!(event, envelope("original", DM)["payload"]["event"]);
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn full_queue_disconnects_without_acknowledging_the_dropped_message() {
        let (socket, mut slack) = pair().await;
        let (tx, mut rx) = mpsc::channel(1);
        slack.send(text(json!({"type":"hello"}))).await.unwrap();
        slack.send(text(envelope("pending", DM))).await.unwrap();
        assert_eq!(listen(socket, TEAM, BOT, tx).await.unwrap_err(), FULL);
        assert!(matches!(rx.try_recv(), Ok(Event::Ready)));
        assert!(!matches!(slack.next().await, Some(Ok(Message::Text(_)))));
    }

    #[tokio::test]
    async fn slack_rejects_missing_envelope_id_before_delivery() {
        let (socket, mut slack) = pair().await;
        let (tx, mut rx) = mpsc::channel(2);
        slack.send(text(json!({"type":"hello"}))).await.unwrap();
        let mut bad = envelope("id", DM);
        bad["envelope_id"] = Value::Null;
        slack.send(text(bad)).await.unwrap();
        assert_eq!(listen(socket, TEAM, BOT, tx).await.unwrap_err(), INVALID);
        assert!(matches!(rx.try_recv(), Ok(Event::Ready)));
        assert!(rx.try_recv().is_err());
    }
}
