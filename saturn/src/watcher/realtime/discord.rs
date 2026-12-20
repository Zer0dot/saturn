use super::{connect, Event, Session, Socket};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{
    sync::mpsc::Sender,
    time::{self, Duration, Instant},
};
use tokio_tungstenite::tungstenite::Message;

const INVALID: &str = "Invalid Discord Gateway event";
const CLOSED: &str = "Discord Gateway connection closed";
const GUILD_MESSAGES: u32 = 1 << 9;
const DIRECT_MESSAGES: u32 = 1 << 12;
const EPHEMERAL: u64 = 1 << 6;
const TIMEOUT: Duration = Duration::from_secs(20);

pub(super) async fn run(ctx: &Session<'_>, tx: Sender<Event>) -> Result<(), String> {
    let info = super::transport::discord_gateway(ctx.bot).await?;
    let socket = connect(gateway(&info)?).await?;
    listen(socket, ctx, tx, rand::random()).await
}

fn gateway(info: &Value) -> Result<&'static str, String> {
    if !matches!(
        info["url"].as_str(),
        Some("wss://gateway.discord.gg/" | "wss://gateway.discord.gg")
    ) {
        return Err("Unexpected Discord Gateway URL".into());
    }
    // Exhausting the last IDENTIFY can reset the bot token globally.
    if info["session_start_limit"]["remaining"]
        .as_u64()
        .unwrap_or(0)
        <= 1
    {
        return Err("Discord session start limit reached".into());
    }
    Ok("wss://gateway.discord.gg/?v=10&encoding=json")
}

fn snowflake(value: &Value) -> Option<&str> {
    let id = value.as_str()?;
    let n = id.parse::<u64>().ok()?;
    (n != 0 && n.to_string() == id).then_some(id)
}

fn accepts(ctx: &Session<'_>, message: &Value) -> bool {
    let Some(channel) = snowflake(&message["channel_id"]) else {
        return false;
    };
    // Ephemeral guild messages can omit guild_id too.
    if message
        .get("flags")
        .is_some_and(|flags| flags.as_u64().is_none_or(|n| n & EPHEMERAL != 0))
    {
        return false;
    }
    let kind = message.get("channel_type");
    match message.get("guild_id") {
        Some(guild) => {
            snowflake(guild).is_some() && channel == ctx.channel && kind.is_none_or(|k| k == 0)
        }
        None => {
            ctx.dms
                && channel != ctx.channel
                && kind.is_none_or(|k| k == 1)
                && message.get("member").is_none()
                && message.get("webhook_id").is_none()
                && snowflake(&message["author"]["id"]).is_some()
                && message["author"]
                    .get("bot")
                    .is_none_or(|bot| bot.as_bool() == Some(false))
        }
    }
}

async fn receive(socket: &mut Socket) -> Result<Value, String> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(&text).map_err(|_| INVALID.into())
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Close(Some(frame)))) => {
                return Err(match u16::from(frame.code) {
                    4004 => "Discord authentication failed; check the bot token",
                    4013 | 4014 => "Discord rejected Gateway intents",
                    _ => CLOSED,
                }
                .into())
            }
            _ => return Err(CLOSED.into()),
        }
    }
}

async fn send(socket: &mut Socket, data: Value) -> Result<(), String> {
    time::timeout(TIMEOUT, socket.send(Message::text(data.to_string())))
        .await
        .map_err(|_| "Discord Gateway write timed out")?
        .map_err(|_| CLOSED.into())
}

async fn listen(
    mut socket: Socket,
    ctx: &Session<'_>,
    tx: Sender<Event>,
    jitter: f64,
) -> Result<(), String> {
    let hello = time::timeout(TIMEOUT, receive(&mut socket))
        .await
        .map_err(|_| "Discord Gateway hello timed out")??;
    let millis = hello["d"]["heartbeat_interval"]
        .as_u64()
        .filter(|ms| hello["op"] == 10 && (1000..=120_000).contains(ms))
        .ok_or(INVALID)?;
    let interval = Duration::from_millis(millis);
    let mut beats = time::interval_at(Instant::now() + interval.mul_f64(jitter), interval);
    beats.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let mut intents = 0;
    if !ctx.channel.is_empty() {
        intents |= GUILD_MESSAGES;
    }
    if ctx.dms {
        intents |= DIRECT_MESSAGES;
    }
    send(
        &mut socket,
        json!({"op":2,"d":{
            "token":ctx.bot,"intents":intents,
            "properties":{"os":std::env::consts::OS,"browser":"Saturn","device":"Saturn"}
        }}),
    )
    .await?;

    let mut sequence = None;
    let mut awaiting_ack = false;
    let ready_by = Instant::now() + TIMEOUT;
    loop {
        let mut event = tokio::select! {
            _ = time::sleep_until(ready_by), if sequence.is_none() => return Err("Discord Gateway ready timed out".into()),
            _ = beats.tick() => {
                if awaiting_ack { return Err("Discord Gateway heartbeat timed out".into()); }
                awaiting_ack = true;
                send(&mut socket, json!({"op":1,"d":sequence})).await?;
                continue;
            },
            event = receive(&mut socket) => event?,
        };
        match event["op"].as_u64().ok_or(INVALID)? {
            0 => {
                let current = event["s"].as_u64().ok_or(INVALID)?;
                if sequence.is_some_and(|previous| previous >= current) {
                    continue;
                }
                let outgoing = match (sequence, event["t"].as_str().ok_or(INVALID)?) {
                    (None, "READY") if event["d"]["session_id"].is_string() => {
                        let user = &event["d"]["user"];
                        if user
                            .get("bot")
                            .is_some_and(|bot| bot.as_bool() != Some(true))
                        {
                            return Err(INVALID.into());
                        }
                        Some(Event::DiscordReady(
                            snowflake(&user["id"]).ok_or(INVALID)?.to_owned(),
                        ))
                    }
                    (None, _) | (_, "READY") => return Err(INVALID.into()),
                    (_, "MESSAGE_CREATE") if accepts(ctx, &event["d"]) => {
                        Some(Event::Message(event["d"].take()))
                    }
                    _ => None,
                };
                sequence = Some(current);
                if let Some(outgoing) = outgoing {
                    tx.try_send(outgoing)
                        .map_err(|_| "Discord event queue unavailable")?;
                }
            }
            1 => send(&mut socket, json!({"op":1,"d":sequence})).await?,
            7 | 9 => return Err("Discord requested reconnection".into()),
            11 => awaiting_ack = false,
            _ => return Err(INVALID.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };
    use tokio_tungstenite::{
        accept_async, client_async, tungstenite::protocol::CloseFrame, MaybeTlsStream,
    };

    proptest::proptest! {
        #[test]
        fn shared_routes_never_treat_the_bound_channel_as_a_dm(id in 1..=u64::MAX) {
            let channel = id.to_string();
            let ctx = Session { channel: &channel, dms: true, ..context() };
            let mut message = json!({"channel_id":channel,"author":{"id":"789"},"content":"hello","type":0});
            proptest::prop_assert!(!accepts(&ctx, &message));
            message["guild_id"] = json!("543");
            proptest::prop_assert!(accepts(&ctx, &message));
            message["channel_type"] = json!(1);
            proptest::prop_assert!(!accepts(&ctx, &message));
        }

        #[test]
        fn identify_requires_session_budget_and_a_pinned_host(remaining in 0..1024_u64, suffix in ".{0,12}") {
            let info = json!({"url":format!("wss://gateway.discord.gg{suffix}"),"session_start_limit":{"remaining":remaining}});
            proptest::prop_assert_eq!(gateway(&info).is_ok(), remaining > 1 && matches!(suffix.as_str(), ""|"/"));
        }
    }

    async fn pair() -> (Socket, Socket) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::join!(
            async {
                let stream = TcpStream::connect(address).await.unwrap();
                client_async(format!("ws://{address}/"), MaybeTlsStream::Plain(stream))
                    .await
                    .unwrap()
                    .0
            },
            async {
                let (stream, _) = listener.accept().await.unwrap();
                accept_async(MaybeTlsStream::Plain(stream)).await.unwrap()
            }
        )
    }

    fn context() -> Session<'static> {
        Session {
            bot: "test-token",
            channel: "123",
            app: None,
            dms: false,
            slack: None,
        }
    }

    async fn identify(socket: &mut Socket, intents: u32) {
        send(socket, json!({"op":10,"d":{"heartbeat_interval":41250}}))
            .await
            .unwrap();
        let request = receive(socket).await.unwrap();
        assert_eq!(request["op"], 2);
        assert_eq!(request["d"]["token"], "test-token");
        assert_eq!(request["d"]["intents"], intents);
    }

    fn ready() -> Value {
        json!({"op":0,"s":1,"t":"READY","d":{"session_id":"fixture","user":{"id":"12","bot":true}}})
    }

    #[tokio::test]
    async fn dispatch_tracks_sequence_across_other_channels_and_reconnects() {
        let (client, mut server) = pair().await;
        let (tx, mut rx) = mpsc::channel(2);
        let ctx = context();
        let message = json!({"id":"998","channel_id":"123","guild_id":"543","type":0,"author":{"id":"789"},"content":"<@12> hello"});
        let (result, ()) = tokio::join!(listen(client, &ctx, tx, 0.0), async {
            identify(&mut server, 512).await;
            assert_eq!(
                receive(&mut server).await.unwrap(),
                json!({"op":1,"d":null})
            );
            for event in [
                json!({"op":11,"d":null}),
                ready(),
                json!({"op":0,"s":2,"t":"MESSAGE_CREATE","d":message}),
                json!({"op":0,"s":2,"t":"MESSAGE_CREATE","d":message}),
                json!({"op":0,"s":3,"t":"MESSAGE_CREATE","d":{"channel_id":"456"}}),
                json!({"op":0,"s":4,"t":"MESSAGE_UPDATE","d":message}),
                json!({"op":1,"d":null}),
            ] {
                send(&mut server, event).await.unwrap();
            }
            assert_eq!(receive(&mut server).await.unwrap(), json!({"op":1,"d":4}));
            send(&mut server, json!({"op":7,"d":null})).await.unwrap();
        });
        assert_eq!(result.unwrap_err(), "Discord requested reconnection");
        assert!(matches!(rx.recv().await, Some(Event::DiscordReady(id)) if id == "12"));
        assert!(matches!(rx.recv().await, Some(Event::Message(m)) if m == message));
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn dispatch_separates_guild_and_direct_routes_and_rejects_spoofed_dms() {
        let direct =
            json!({"id":"998","channel_id":"456","type":0,"author":{"id":"789"},"content":"hello"});
        let guild = json!({"id":"999","channel_id":"123","guild_id":"543","channel_type":0,"type":0,"author":{"id":"789"},"content":"<@12> hi"});
        for (channel, dms, intents, expected) in [
            ("123", false, 512, vec![&guild]),
            ("", true, 4096, vec![&direct]),
            ("123", true, 4608, vec![&direct, &guild]),
        ] {
            let (client, mut server) = pair().await;
            let (tx, mut rx) = mpsc::channel(16);
            let ctx = Session {
                channel,
                dms,
                ..context()
            };
            let (result, ()) = tokio::join!(listen(client, &ctx, tx, 0.5), async {
                identify(&mut server, intents).await;
                send(&mut server, ready()).await.unwrap();
                let mut messages = vec![direct.clone(), guild.clone()];
                for extra in [
                    json!({"guild_id":"543"}),
                    json!({"guild_id":null}),
                    json!({"channel_id":"0456"}),
                    json!({"channel_type":0}),
                    json!({"channel_type":3}),
                    json!({"flags":64}),
                    json!({"member":{"roles":[]}}),
                    json!({"webhook_id":"43"}),
                    json!({"author":{"id":"12","bot":true}}),
                ] {
                    let mut spoof = direct.clone();
                    spoof
                        .as_object_mut()
                        .unwrap()
                        .extend(extra.as_object().unwrap().clone());
                    messages.push(spoof);
                }
                for (index, message) in messages.into_iter().enumerate() {
                    send(
                        &mut server,
                        json!({"op":0,"s":index+2,"t":"MESSAGE_CREATE","d":message}),
                    )
                    .await
                    .unwrap();
                }
                send(&mut server, json!({"op":7,"d":null})).await.unwrap();
            });
            assert_eq!(result.unwrap_err(), "Discord requested reconnection");
            assert!(matches!(rx.recv().await,Some(Event::DiscordReady(id)) if id=="12"));
            for item in expected {
                assert!(matches!(rx.recv().await,Some(Event::Message(m)) if &m==item));
            }
            assert!(rx.recv().await.is_none());
        }
    }

    #[tokio::test]
    async fn malformed_or_denied_sessions_do_not_deliver_or_echo_payloads() {
        for (frame, expected) in [
            (Message::text("{secret"), INVALID),
            (
                Message::text(
                    r#"{"op":0,"t":"READY","s":1,"d":{"session_id":"fixture","user":{"id":"+12","bot":true}}}"#,
                ),
                INVALID,
            ),
            (
                Message::text(
                    r#"{"op":0,"t":"READY","s":1,"d":{"session_id":"fixture","user":{"id":"12","bot":false}}}"#,
                ),
                INVALID,
            ),
            (
                Message::text(r#"{"op":0,"t":"MESSAGE_CREATE","s":1,"d":{"channel_id":"123"}}"#),
                INVALID,
            ),
            (
                Message::text(r#"{"op":9,"d":false}"#),
                "Discord requested reconnection",
            ),
            (
                Message::Close(Some(CloseFrame {
                    code: 4004.into(),
                    reason: "secret".into(),
                })),
                "Discord authentication failed; check the bot token",
            ),
        ] {
            let (client, mut server) = pair().await;
            let (tx, mut rx) = mpsc::channel(1);
            let ctx = context();
            let (result, ()) = tokio::join!(listen(client, &ctx, tx, 0.5), async {
                identify(&mut server, 512).await;
                server.send(frame).await.unwrap();
            });
            assert_eq!(result.unwrap_err(), expected);
            assert!(rx.recv().await.is_none());
        }
    }
}
