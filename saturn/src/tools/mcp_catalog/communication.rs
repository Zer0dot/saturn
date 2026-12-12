//! Trusted plain-text operations. Only compiled catalog entries can define a
//! projection; neither an agent-provided schema nor a tool name grants authority.
use serde_json::Value;

pub(crate) const PRIMARY_OPERATION: &str = "telegram.sendMessage.v1";
pub(crate) const SEND_URL: &str = "https://api.telegram.org/bot{{$credential}}/sendMessage";

pub(crate) struct Operation {
    pub id: &'static str,
    pub url: &'static str,
    pub watcher_env: &'static str,
    destination: &'static str,
    body: &'static str,
    parse_destination: fn(&Value) -> Option<String>,
    valid_key: fn(&str) -> bool,
    limit: usize,
}

const OPERATIONS: &[Operation] = &[
    Operation {
        id: PRIMARY_OPERATION,
        url: SEND_URL,
        watcher_env: "TELEGRAM_BOT_TOKEN",
        destination: "chat_id",
        body: "text",
        parse_destination: |value| {
            let chat = value.as_i64().or_else(|| {
                let raw = value.as_str()?;
                let parsed: i64 = raw.parse().ok()?;
                (parsed.to_string() == raw).then_some(parsed)
            })?;
            (chat != 0).then(|| chat.to_string())
        },
        valid_key: |key| {
            key.split_once(':').is_some_and(|(bot, token)| {
                !bot.is_empty()
                    && bot.bytes().all(|b| b.is_ascii_digit())
                    && !token.is_empty()
                    && token
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            })
        },
        limit: 4096,
    },
    #[cfg(test)]
    Operation {
        id: "fixture.post.v1",
        url: "https://inbox.example.invalid/{{$credential}}/post",
        watcher_env: "FIXTURE_KEY",
        destination: "room",
        body: "message",
        parse_destination: |value| {
            let room = value.as_str()?;
            (!room.is_empty() && room.len() <= 32 && room.bytes().all(|b| b.is_ascii_lowercase()))
                .then(|| room.to_owned())
        },
        valid_key: |key| !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric()),
        limit: 1000,
    },
];

impl Operation {
    pub(crate) fn for_url(url: &str) -> Option<&'static Self> {
        OPERATIONS.iter().find(|op| op.url == url)
    }

    pub(crate) fn project<'a>(&self, args: &'a Value) -> Option<(String, &'a str)> {
        let obj = args.as_object()?;
        if obj.len() != 2 {
            return None;
        }
        let destination = (self.parse_destination)(obj.get(self.destination)?)?;
        let body = obj.get(self.body)?.as_str()?;
        (!body.trim().is_empty() && body.chars().count() <= self.limit)
            .then_some((destination, body))
    }

    pub(crate) fn matches_url(&self, resolved: &str) -> bool {
        let Some((prefix, suffix)) = self.url.split_once("{{$credential}}") else {
            return false;
        };
        resolved
            .strip_prefix(prefix)
            .and_then(|s| s.strip_suffix(suffix))
            .is_some_and(self.valid_key)
    }
}
