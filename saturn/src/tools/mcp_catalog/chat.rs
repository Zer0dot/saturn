//! Channel-bound adapters. No generic URL or message-body templating, shell
//! post-processing or implicit communication-reply grants.
use super::{discord, slack, CatalogEntry};
use crate::{api::integrations::HttpPollConfig, credentials::AuthKind};
use serde_json::Value;

#[derive(Clone, Copy)]
pub(crate) enum Chat {
    Discord,
    Slack,
}

impl Chat {
    pub(crate) fn for_slug(slug: &str) -> Option<Self> {
        match slug {
            "discord" => Some(Self::Discord),
            "slack" => Some(Self::Slack),
            _ => None,
        }
    }

    pub(crate) fn installed(config: &Value) -> Option<Self> {
        Self::for_slug(config["common_install"]["slug"].as_str()?)
    }

    /// Environment name the watcher half collects its bot token under.
    pub(crate) fn bot_env(self) -> &'static str {
        match self {
            Self::Discord => "DISCORD_BOT_TOKEN",
            Self::Slack => "SLACK_BOT_TOKEN",
        }
    }

    pub(crate) fn configure(self, entry: &mut CatalogEntry, args: &Value) -> Result<(), String> {
        match self {
            Self::Discord => discord::configure(entry, args),
            Self::Slack => slack::configure(entry, args),
        }
    }

    pub(crate) fn poll_url(self, config: &Value, hp: &HttpPollConfig) -> Result<String, String> {
        let mut entry = match self {
            Self::Slack => slack::entry(),
            Self::Discord => discord::entry(),
        };
        self.configure(&mut entry, &config["common_install"])?;
        let expected = entry
            .watcher
            .and_then(|w| w.http_poll)
            .ok_or("Missing poll settings")?;
        let cursor = hp.cursor.as_deref().ok_or("Missing chat cursor")?;
        if hp.request.url != expected.request.url
            || cursor.is_empty()
            || !cursor.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            return Err("Invalid chat channel or cursor".into());
        }
        Ok(expected.request.url.replace("{{cursor}}", cursor))
    }

    pub(crate) fn auth(self, token: &str) -> Result<AuthKind, String> {
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("Expected a bot token without whitespace or an auth prefix".into());
        }
        match self {
            Self::Discord => Ok(AuthKind::Bot),
            Self::Slack if token.starts_with("xoxb-") => Ok(AuthKind::Bearer),
            Self::Slack => Err("Expected a Slack bot token starting with xoxb-".into()),
        }
    }

    #[cfg(test)]
    pub(crate) fn send(self, config: &Value, args: &Value) -> Result<(String, Value), String> {
        let channel = config["common_install"]["channel_id"]
            .as_str()
            .ok_or("Missing channel")?;
        match self {
            Self::Discord => discord::send(channel, args),
            Self::Slack => slack::send(channel, args),
        }
    }

    pub(crate) fn sent(self, body: &str) -> Result<Value, String> {
        match self {
            Self::Discord => discord::sent(body),
            Self::Slack => slack::sent(body),
        }
    }

    pub(crate) fn process(
        self,
        config: &Value,
        hp: &HttpPollConfig,
        body: &str,
    ) -> Result<(Option<String>, Option<String>), String> {
        match self {
            Self::Discord => discord::process(
                hp,
                body,
                config["common_install"]["user_id"]
                    .as_str()
                    .ok_or("Missing Discord user")?,
            ),
            Self::Slack => slack::process(hp, body),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tools::{http_integration::chat_request, ssrf_guard};
    use serde_json::json;
    use std::time::Duration;
    use wiremock::{
        matchers::{body_json, header, method},
        Mock, MockServer, ResponseTemplate,
    };

    #[test]
    fn chat_transports_use_the_bot_scheme_and_only_return_receipts() {
        with_local_http(check_requests());
    }

    pub(crate) fn with_local_http(test: impl std::future::Future<Output = ()>) {
        let _env = ssrf_guard::tests::env_guard();
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                unsafe {
                    match self.0.take() {
                        Some(value) => std::env::set_var(ssrf_guard::TEST_BYPASS_ENV, value),
                        None => std::env::remove_var(ssrf_guard::TEST_BYPASS_ENV),
                    }
                }
            }
        }
        let _restore = Restore(std::env::var_os(ssrf_guard::TEST_BYPASS_ENV));
        unsafe {
            std::env::set_var(ssrf_guard::TEST_BYPASS_ENV, "1");
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(test);
    }

    async fn check_requests() {
        for (slug, channel, token, auth, response) in [
            (
                "discord",
                "123",
                "fixture-token",
                "Bot fixture-token",
                json!({"id":"555","channel_id":"123"}),
            ),
            (
                "slack",
                "D12345678",
                "xoxb-fixture",
                "Bearer xoxb-fixture",
                json!({"ok":true,"channel":"D12345678","ts":"1910000001.000011"}),
            ),
        ] {
            let config =
                json!({"common_install":{"slug":slug,"channel_id":channel,"user_id":"456"}});
            let chat = Chat::installed(&config).unwrap();
            let mut entry = super::super::find_by_slug(slug).unwrap();
            let mut settings = config.clone();
            if slug == "slack" {
                settings["common_install"] = json!({"slug":"slack"});
            }
            chat.configure(&mut entry, &settings["common_install"])
                .unwrap();
            let mut hp = entry.watcher.unwrap().http_poll.unwrap();
            assert!(chat
                .poll_url(&settings, &hp)
                .unwrap()
                .contains(if slug == "slack" {
                    "conversations.history"
                } else {
                    channel
                }));
            hp.request.url = "https://example.invalid/".into();
            assert!(chat.poll_url(&settings, &hp).is_err());
            assert!(chat
                .send(&config, &json!({"text":"hello","channel":"other"}))
                .is_err());
            let (url, payload) = chat.send(&config, &json!({"text":"hello"})).unwrap();
            let sender = entry.http_integration.unwrap();
            assert_eq!(url, sender.url);
            let mock = MockServer::start().await;
            Mock::given(method("POST"))
                .and(header("authorization", auth))
                .and(body_json(payload.clone()))
                .respond_with(ResponseTemplate::new(200).set_body_json(&response))
                .expect(1)
                .mount(&mock)
                .await;
            let result = chat_request(
                chat,
                &mock.uri(),
                Some(token),
                &sender.headers,
                Some(payload),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
            assert_eq!(chat.sent(&result).unwrap(), response);
        }
    }
}
