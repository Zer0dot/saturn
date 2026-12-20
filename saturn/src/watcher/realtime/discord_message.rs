use serde_json::Value;

pub(super) struct Text {
    pub(super) id: u64,
    pub(super) channel: String,
    pub(super) sender: String,
    pub(super) text: String,
    pub(super) mentions_bot: bool,
}

fn snowflake(id: &str) -> Option<u64> {
    let n = id.parse::<u64>().ok()?;
    (n != 0 && n.to_string() == id).then_some(n)
}

// Replies can add the bot to mentions even without an explicit tag.
fn tagged(text: &str, bot_id: &str) -> bool {
    let plain = format!("<@{bot_id}>");
    let legacy = format!("<@!{bot_id}>");
    let mut chars = text.char_indices().peekable();
    let mut code = 0;
    while let Some((index, ch)) = chars.next() {
        match ch {
            '\\' if code == 0 => {
                chars.next();
            }
            '`' => {
                let mut run = 1;
                while chars.next_if(|(_, c)| *c == '`').is_some() {
                    run += 1;
                }
                if code == 0 {
                    code = run;
                } else if code == run {
                    code = 0;
                }
            }
            '<' if code == 0
                && (text[index..].starts_with(&plain) || text[index..].starts_with(&legacy)) =>
            {
                return true
            }
            _ => {}
        }
    }
    false
}

pub(super) fn parse(item: &Value, bot_id: &str) -> Option<Text> {
    snowflake(bot_id)?;
    let id = snowflake(item["id"].as_str()?)?;
    let channel = item["channel_id"].as_str()?;
    snowflake(channel)?;
    let author = &item["author"];
    let sender = author["id"].as_str()?;
    snowflake(sender)?;
    let text = item["content"].as_str()?;
    if sender == bot_id
        || text.trim().is_empty()
        || !matches!(item["type"].as_u64()?, 0 | 19)
        || ["bot", "system"]
            .iter()
            .any(|key| author.get(*key).is_some_and(|v| v.as_bool() != Some(false)))
        || [
            "webhook_id",
            "application",
            "application_id",
            "interaction",
            "interaction_metadata",
            "message_snapshots",
        ]
        .iter()
        .any(|key| item.get(*key).is_some())
    {
        return None;
    }
    const IS_CROSSPOST: u64 = 1 << 1;
    const URGENT: u64 = 1 << 4;
    const LOADING: u64 = 1 << 7;
    const EPHEMERAL: u64 = 1 << 6;
    const HAS_SNAPSHOT: u64 = 1 << 14;
    if let Some(flags) = item.get("flags") {
        if flags.as_u64()? & (IS_CROSSPOST | URGENT | LOADING | EPHEMERAL | HAS_SNAPSHOT) != 0 {
            return None;
        }
    }
    if let Some(reference) = item.get("message_reference") {
        if reference
            .as_object()?
            .get("type")
            .is_some_and(|kind| kind.as_u64() != Some(0))
        {
            return None;
        }
    }
    let mut listed = false;
    for mention in item["mentions"].as_array()? {
        let user = mention["id"].as_str()?;
        snowflake(user)?;
        listed |= user == bot_id;
    }
    Some(Text {
        id,
        channel: channel.into(),
        sender: sender.into(),
        text: text.into(),
        mentions_bot: listed && tagged(text, bot_id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message() -> Value {
        json!({"type":0,"id":"123","channel_id":"456","author":{"id":"789"},"content":"hello 🌖", "mentions":[]})
    }

    proptest::proptest! {
        #[test]
        fn only_explicit_listed_mentions_route_to_the_bot(bot in 1000..=u64::MAX, listed in proptest::bool::ANY, legacy in proptest::bool::ANY) {
            let bot = bot.to_string();
            let mut item = message();
            let prefix = if legacy { "!" } else { "" };
            item["content"] = json!(format!("hi <@{prefix}{bot}>"));
            if listed { item["mentions"] = json!([{"id":bot,"bot":true}]); }
            proptest::prop_assert_eq!(parse(&item, &bot).unwrap().mentions_bot, listed);
        }
    }

    #[test]
    fn direct_text_keeps_its_route_without_requiring_a_mention() {
        let parsed = parse(&message(), "42").unwrap();
        assert_eq!(
            (parsed.id, parsed.channel.as_str(), parsed.sender.as_str()),
            (123, "456", "789")
        );
        assert_eq!(parsed.text, "hello 🌖");
        assert!(!parsed.mentions_bot);
    }

    #[test]
    fn reply_notification_is_not_an_explicit_mention() {
        let mut item = message();
        item["type"] = json!(19);
        item["message_reference"] = json!({"type":0,"message_id":"100","channel_id":"456"});
        item["mentions"] = json!([{"id":"42","bot":true}]);
        for content in [
            "hello",
            "@everyone",
            "<@&42>",
            "<@420>",
            "<@!042>",
            r"\<@42>",
            "`<@42>`",
            "```\n<@42>\n```",
        ] {
            item["content"] = json!(content);
            assert!(!parse(&item, "42").unwrap().mentions_bot);
        }
        item["content"] = json!("hey <@!42>");
        assert!(parse(&item, "42").unwrap().mentions_bot);
        item["mentions"] = json!([{"id":"24"}]);
        assert!(!parse(&item, "42").unwrap().mentions_bot);
    }

    #[test]
    fn malformed_ids_and_untrusted_message_sources_are_rejected() {
        for invalid in [
            json!(null),
            json!(42),
            json!("0"),
            json!("+42"),
            json!("042"),
            json!("18446744073709551616"),
        ] {
            for path in ["/id", "/channel_id", "/author/id", "/mentions/0/id"] {
                let mut item = message();
                item["mentions"] = json!([{"id":"42"}]);
                *item.pointer_mut(path).unwrap() = invalid.clone();
                assert!(parse(&item, "42").is_none());
            }
        }
        for fields in [
            json!({"author":{"id":"42"}}),
            json!({"author":{"id":"789","bot":true}}),
            json!({"author":{"id":"789","system":true}}),
            json!({"author":{"id":"789","bot":"false"}}),
            json!({"content":" \n"}),
            json!({"type":7}),
            json!({"type":"0"}),
            json!({"mentions":null}),
            json!({"webhook_id":"9"}),
            json!({"application_id":"8"}),
            json!({"application":{}}),
            json!({"interaction_metadata":{}}),
            json!({"interaction":{}}),
            json!({"flags":16384}),
            json!({"flags":2}),
            json!({"flags":64}),
            json!({"flags":16}),
            json!({"flags":128}),
            json!({"flags":"0"}),
            json!({"message_reference":{"type":1}}),
            json!({"message_reference":null}),
            json!({"message_snapshots":[{"message":{}}]}),
        ] {
            let mut item = message();
            item.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            assert!(parse(&item, "42").is_none(), "{fields}");
        }
    }
}
