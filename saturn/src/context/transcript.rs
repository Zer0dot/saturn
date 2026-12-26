//! A turn's working transcript with each message's request cost measured
//! once, when it enters; every edit keeps the per-message costs in step.

use super::ingress::{self, RequestTools};
use super::{calibration::TokenRatio, RequestAccounting};
use crate::prefix::media::{self, Blobs, Weight};
use crate::prefix::{project_row, Sent, Wire};
use crate::provider_keys::ProviderName;
use genai::chat::{Binary, ChatMessage, ChatRole, ContentPart};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

/// Whether an unsound request panics instead of being logged and sent.
static STRICT: AtomicBool = AtomicBool::new(cfg!(test));

/// For the integration tests: makes every unsound request of this process panic.
#[doc(hidden)]
pub fn panic_on_unsound_requests() {
    STRICT.store(true, Ordering::Relaxed);
}

/// What one message adds to a provider request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cost {
    pub tokens: usize,
    /// Serialized size of the non-binary parts.
    pub bytes: usize,
    /// Serialized size of the options, which requests rewrite.
    pub options: usize,
    /// Carries a native tool call or response.
    pub native: bool,
}

impl Cost {
    pub(crate) fn of(message: &ChatMessage) -> Self {
        Self {
            tokens: super::message_tokens(message),
            ..Self::sized(message)
        }
    }

    /// The request bytes and shape alone; never tokenizes, so `tokens` is 0.
    pub(crate) fn sized(message: &ChatMessage) -> Self {
        let mut cost = Self {
            options: json_len(&message.options),
            ..Self::default()
        };
        for part in message.content.parts() {
            cost.native |= matches!(
                part,
                ContentPart::ToolCall(_) | ContentPart::ToolResponse(_)
            );
            if !matches!(part, ContentPart::Binary(_)) {
                cost.bytes = cost.bytes.saturating_add(json_len(part));
            }
        }
        cost
    }
}

/// Serialized size; a value that cannot serialize never fits.
pub(super) fn json_len(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |json| json.len())
}

/// The provider and binding that a request goes to.
type Recipient = (Option<ProviderName>, Option<String>);

/// What the last [`Recipient`] gets for a row.
#[derive(Clone)]
enum Replayed {
    Unmeasured,
    Dropped,
    Kept(SentRow),
}

#[derive(Clone)]
struct SentRow {
    role: ChatRole,
    cost: Cost,
    digest: [u8; 32],
    /// Whether it names media, whose bytes the digest does not cover.
    media: bool,
    /// Size of the message that first stood for this row in a request.
    size: Option<usize>,
}

impl SentRow {
    /// Cost and digest of `message`, sent for this row alone. Unless `strict`,
    /// it is read again only when its size is not the one first sent.
    fn part(&mut self, message: &ChatMessage, strict: bool) -> (Cost, [u8; 32]) {
        let size = message.size();
        if *self.size.get_or_insert(size) != size {
            return own_part(message);
        }
        let cost = Cost {
            options: json_len(&message.options),
            ..self.cost
        };
        if !strict {
            return (cost, self.digest);
        }
        let read = digest(&body(message));
        assert!(
            self.media || read == self.digest,
            "not what its row projects to"
        );
        (cost, read)
    }
}

/// The digests of the rows in `replayed` that are sent.
fn sent_digests(replayed: &[Replayed]) -> impl Iterator<Item = &[u8; 32]> {
    replayed.iter().filter_map(|row| match row {
        Replayed::Kept(sent) => Some(&sent.digest),
        Replayed::Unmeasured | Replayed::Dropped => None,
    })
}

fn own_part(message: &ChatMessage) -> (Cost, [u8; 32]) {
    (Cost::of(message), digest(&body(message)))
}

/// What a prefix must keep of a message: all but its options.
fn body(message: &ChatMessage) -> Vec<u8> {
    serde_json::to_vec(&(&message.role, &message.content)).unwrap_or_default()
}

fn digest(json: &[u8]) -> [u8; 32] {
    Sha256::digest(json).into()
}

/// One request of a turn, digested, and what it broke.
struct Digests {
    to: Recipient,
    /// Address and size of the tool list.
    tools: (usize, usize),
    /// The tools, then the body of each message.
    parts: Vec<[u8; 32]>,
    /// The rows that `parts` were built from.
    rows: Vec<[u8; 32]>,
    /// The first part of the last request to this destination that it changed.
    changed: Option<usize>,
    /// Whether the first message alone is a system message, and the last one
    /// asks for a reply.
    in_order: bool,
}

impl Digests {
    /// Of `tools` and `messages`, whose bodies digest to `bodies`, which stand
    /// for `rows` and must only add to `last`.
    fn of(
        last: Option<&Self>,
        to: Recipient,
        tools: &RequestTools,
        messages: &[ChatMessage],
        bodies: Vec<[u8; 32]>,
        rows: Vec<[u8; 32]>,
    ) -> Self {
        // A new list is built before the old one is freed: never at its address.
        let list = (tools.defs.as_ptr().addr(), ingress::tally([], tools).bytes);
        let known = last.filter(|last| last.tools == list);
        let tools = known.map_or_else(
            || digest(&serde_json::to_vec(&tools.defs).unwrap_or_default()),
            |last| last.parts[0],
        );
        let parts: Vec<_> = std::iter::once(tools).chain(bodies).collect();
        let last = last.filter(|last| last.to == to);
        let changed = last.and_then(|last| {
            let same = last.parts.iter().zip(&parts);
            let kept = same.take_while(|(was, is)| was == is).count();
            // A wire that merges user rows adds to a message without an answer.
            let grew = kept + 1 == last.parts.len()
                && parts.len() == last.parts.len()
                && rows.len() > last.rows.len()
                && rows.starts_with(&last.rows);
            (kept < last.parts.len() && !grew).then_some(kept)
        });
        let system = |message: &ChatMessage| message.role == ChatRole::System;
        let asks = |last: &ChatMessage| matches!(last.role, ChatRole::User | ChatRole::Tool);
        Self {
            to,
            tools: list,
            parts,
            rows,
            changed,
            in_order: messages.iter().rposition(system) == Some(0)
                && messages.last().is_some_and(asks),
        }
    }

    /// Logs what the request broke. It is sent all the same, unless `strict`.
    fn report(&self, strict: bool) {
        if let Some(part) = self.changed {
            let part = part
                .checked_sub(1)
                .map_or("tools".into(), |message| format!("message {message}"));
            tracing::error!(provider = ?self.to.0, part, "A request changed what the last one sent");
        }
        if !self.in_order {
            tracing::error!(provider = ?self.to.0, "A request has a misplaced system message or ends on a reply");
        }
        let sound = self.changed.is_none() && self.in_order;
        assert!(sound || !strict, "unsound request");
    }
}

#[derive(Default)]
pub(crate) struct Transcript {
    messages: Arc<Vec<ChatMessage>>,
    costs: Vec<Cost>,
    replayed: Vec<Replayed>,
    /// Whom `replayed` is for; none before the first request.
    to: Option<Recipient>,
    /// Of the first rows; the others came since the last [`Self::weigh`].
    media: Vec<Weight>,
    /// Counted tokens of all media, as of then.
    media_tokens: usize,
    /// The last request, which the next one must extend.
    sent: Option<Digests>,
    /// What the last turn sent, until this one's first request.
    last: Option<Sent>,
    /// How many rows the last answered request carried.
    answered: Option<usize>,
}

impl std::ops::Deref for Transcript {
    type Target = [ChatMessage];

    fn deref(&self) -> &[ChatMessage] {
        &self.messages
    }
}

impl Extend<ChatMessage> for Transcript {
    fn extend<I: IntoIterator<Item = ChatMessage>>(&mut self, messages: I) {
        messages.into_iter().for_each(|message| self.push(message));
    }
}

impl Transcript {
    pub(crate) async fn new(messages: Vec<ChatMessage>) -> Self {
        let mut transcript = Self {
            messages: Arc::new(messages),
            ..Self::default()
        };
        transcript.rewrite(|_| {}).await;
        transcript
    }

    /// The messages as they stand, shared without copying.
    pub(crate) fn shared(&self) -> Arc<Vec<ChatMessage>> {
        self.messages.clone()
    }

    /// Request totals of the transcript as it stands plus `tools`, with room
    /// for the tag that a notice may be sent with.
    pub(crate) fn tally(&self, tools: &RequestTools) -> RequestAccounting {
        static TAG: LazyLock<Cost> =
            LazyLock::new(|| Cost::of(&ChatMessage::user(format!("{} ", Wire::NOTICE_TAG))));
        let rows = self.messages.iter().skip(1);
        let notices = rows.filter(|row| row.role == ChatRole::System).count();
        let costs = self.costs.iter().copied();
        RequestAccounting {
            media_tokens: self.media_tokens,
            ..ingress::tally(costs.chain(std::iter::repeat_n(*TAG, notices)), tools)
        }
    }

    pub(crate) fn unweighed(&self) -> &[ChatMessage] {
        &self.messages[self.media.len()..]
    }

    /// Counts the media from now on, given the `blobs` of the unweighed rows.
    /// Returns what all rows hold, and those after the last reply.
    pub(crate) fn weigh(&mut self, blobs: &Blobs, ratio: &TokenRatio) -> (Weight, Weight) {
        let rows = &self.messages[self.media.len()..];
        let weights = rows
            .iter()
            .map(|row| blobs.weigh(std::slice::from_ref(row)));
        self.media.extend(weights);
        let sum = |weights: &[Weight]| Weight {
            parts: weights.iter().map(|it| it.parts).sum(),
            bytes: weights.iter().map(|it| it.bytes).sum(),
            tokens: weights.iter().map(|it| it.tokens).sum(),
        };
        let all = sum(&self.media);
        self.media_tokens = ratio.counted(all.tokens);
        (all, sum(&self.media[ingress::last_reply(&self.messages)..]))
    }

    /// Tokens of the message at `index`.
    pub(crate) fn tokens(&self, index: usize) -> usize {
        self.costs[index].tokens
    }

    /// Appends a stored row as a reload returns it: a float among the call
    /// arguments can lose its last digit in JSON.
    pub(crate) fn push(&mut self, mut message: ChatMessage) {
        if message.role == ChatRole::Assistant {
            let json = serde_json::to_string(&message);
            if let Ok(stored) = json.and_then(|json| serde_json::from_str(&json)) {
                message = stored;
            }
        }
        self.costs.push(Cost::of(&message));
        self.replayed.push(Replayed::Unmeasured);
        Arc::make_mut(&mut self.messages).push(message);
    }

    /// Replaces one message; `cost` must be `Cost::of(&message)`.
    pub(crate) fn set(&mut self, index: usize, message: ChatMessage, cost: Cost) {
        debug_assert_eq!(cost, Cost::of(&message), "stale cost for message {index}");
        self.costs[index] = cost;
        self.replayed[index] = Replayed::Unmeasured;
        self.media.truncate(index);
        Arc::make_mut(&mut self.messages)[index] = message;
    }

    /// Changes what media parts note for later turns. No request carries that,
    /// so costs and digests stay.
    pub(crate) fn note_media(&mut self, note: impl Fn(&Binary) -> Option<Binary>) {
        for message in Arc::make_mut(&mut self.messages) {
            for part in message.content.iter_mut() {
                if let ContentPart::Binary(binary) = part {
                    *binary = note(binary).unwrap_or_else(|| binary.clone());
                }
            }
        }
    }

    /// `last` is what the last turn of this conversation sent.
    pub(crate) fn follow(&mut self, last: Option<Sent>) {
        self.last = last;
    }

    /// The first part of what the last turn sent that the last request, to
    /// `model`, changed. Later requests of the turn are compared to that one.
    pub(crate) fn changed_since_last_turn(&mut self, model: &str) -> Option<String> {
        self.sent.as_ref()?;
        let last = self.last.take()?;
        last.changed_in(&self.sent_rows(model, self.messages.len())?)
    }

    pub(crate) fn mark_answered(&mut self) {
        self.answered = Some(self.messages.len());
    }

    /// What the next turn must extend: the last answered request, to `model`.
    pub(crate) fn answered(&self, model: &str) -> Option<Sent> {
        self.sent_rows(model, self.answered?)
    }

    /// The first `count` rows as the last request to `model` sent them.
    fn sent_rows(&self, model: &str, count: usize) -> Option<Sent> {
        let request = self.sent.as_ref()?;
        let (provider, binding) = &request.to;
        // Rows apart: a run of user rows grows on a wire that merges it.
        let rows = sent_digests(&self.replayed[..count]);
        let parts = std::iter::once(&request.parts[0]).chain(rows);
        Some(Sent::of(format!("{provider:?} {binding:?} {model}"), parts))
    }

    /// Rewrites the transcript on purpose: the next request starts a prefix.
    pub(crate) async fn edit<R>(&mut self, edit: impl FnOnce(&mut Vec<ChatMessage>) -> R) -> R {
        (self.sent, self.last, self.answered) = (None, None, None);
        self.rewrite(edit).await
    }

    /// Applies an arbitrary edit, then measures every message again off the
    /// async workers.
    async fn rewrite<R>(&mut self, edit: impl FnOnce(&mut Vec<ChatMessage>) -> R) -> R {
        let result = edit(Arc::make_mut(&mut self.messages));
        let costs = |messages: &[ChatMessage]| messages.iter().map(Cost::of).collect();
        self.costs = super::measured(&self.messages, costs).await;
        self.replayed = vec![Replayed::Unmeasured; self.costs.len()];
        self.media.clear();
        result
    }

    /// [`Self::account`], which also reports a request that does not extend the
    /// last one to the same destination. Tests read all of it, and panic.
    pub(crate) fn check_request(
        &mut self,
        request: &[ChatMessage],
        wire: Wire<'_>,
        tools: &RequestTools,
        input_budget: usize,
    ) -> std::io::Result<RequestAccounting> {
        let strict = STRICT.load(Ordering::Relaxed);
        self.check(request, wire, tools, input_budget, strict)
    }

    fn check(
        &mut self,
        request: &[ChatMessage],
        wire: Wire<'_>,
        tools: &RequestTools,
        input_budget: usize,
        strict: bool,
    ) -> std::io::Result<RequestAccounting> {
        let accounting = self.account(request, wire, tools, input_budget, strict)?;
        self.sent.iter().for_each(|sent| sent.report(strict));
        Ok(accounting)
    }

    /// `ingress::check_request_accounting` of `request`, which was built from
    /// this transcript by [`crate::prefix::project`] for `wire`. One whose
    /// roles do not follow from that is recounted in full.
    pub(crate) fn account(
        &mut self,
        request: &[ChatMessage],
        wire: Wire<'_>,
        tools: &RequestTools,
        input_budget: usize,
        strict: bool,
    ) -> std::io::Result<RequestAccounting> {
        let to = (wire.provider, wire.binding.map(str::to_owned));
        if self.to.as_ref() != Some(&to) {
            self.replayed.fill(Replayed::Unmeasured);
            self.to = Some(to.clone());
        }
        let entries = self.messages.iter().zip(&self.costs);
        for (index, ((message, cost), replayed)) in entries.zip(&mut self.replayed).enumerate() {
            if !matches!(replayed, Replayed::Unmeasured) {
                continue;
            }
            let sent = if index == 0 && message.role == ChatRole::System {
                Some(message.clone())
            } else {
                project_row(message.clone(), wire)
            };
            let Some(sent) = sent else {
                *replayed = Replayed::Dropped;
                continue;
            };
            let json = body(&sent);
            let media = !sent.content.binaries().is_empty();
            *replayed = Replayed::Kept(SentRow {
                cost: if json == body(message) {
                    *cost
                } else {
                    Cost::of(&sent)
                },
                // The notes in media are for later turns, not for a provider.
                digest: match media {
                    true => digest(&body(&media::without_notes(sent.clone()))),
                    false => digest(&json),
                },
                media,
                role: sent.role,
                size: None,
            });
        }
        let (accounting, bodies) = if let Some(parts) = self.request_parts(request, strict) {
            let (costs, bodies): (Vec<_>, _) = parts.into_iter().unzip();
            (ingress::check_costs(costs, tools, input_budget)?, bodies)
        } else {
            tracing::error!(provider = ?to.0, "A request does not follow the transcript");
            assert!(!strict, "request does not follow the transcript");
            let bodies = request.iter().map(|it| digest(&body(it))).collect();
            let accounting = ingress::check_request_accounting(request, tools, input_budget)?;
            (accounting, bodies)
        };

        let rows = sent_digests(&self.replayed).copied().collect();
        let last = self.sent.as_ref();
        self.sent = Some(Digests::of(last, to, tools, request, bodies, rows));
        // Whether the media fits is for the provider to say.
        Ok(RequestAccounting {
            media_tokens: self.media_tokens,
            ..accounting
        })
    }

    /// Each request message's cost and digest: its row's, or its own when it
    /// merges rows. `None` when the roles in `request` do not follow the
    /// replayed rows.
    fn request_parts(
        &mut self,
        request: &[ChatMessage],
        strict: bool,
    ) -> Option<Vec<(Cost, [u8; 32])>> {
        let is_user = |role: &ChatRole| *role == ChatRole::User;
        // A wire gets either no user messages in a row or every row apart.
        let merges = !request
            .windows(2)
            .any(|two| two.iter().all(|it| is_user(&it.role)));
        let rows = self.replayed.iter_mut();
        let mut rows = rows
            .filter_map(|row| match row {
                Replayed::Kept(sent) => Some(sent),
                Replayed::Unmeasured | Replayed::Dropped => None,
            })
            .peekable();
        let mut parts = Vec::with_capacity(request.len());
        for message in request {
            let part = match rows.next() {
                Some(row) if row.role == message.role => {
                    let mut merged = false;
                    while merges
                        && is_user(&row.role)
                        && rows.next_if(|row| is_user(&row.role)).is_some()
                    {
                        merged = true;
                    }
                    if merged {
                        own_part(message)
                    } else {
                        row.part(message, strict)
                    }
                }
                _ => return None,
            };
            parts.push(part);
        }
        rows.next().is_none().then_some(parts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::{MessageContent, Tool, ToolCall};

    const WIRE: Wire<'static> = Wire {
        provider: None,
        model: "claude-opus-4-8",
        binding: None,
    };

    #[derive(Clone, Default)]
    struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(line);
            Ok(line.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Transcript {
        /// Whether the last request was checked as `request`, read in full.
        pub(crate) fn sent_as(&self, request: &[ChatMessage]) -> bool {
            let sent = &self.sent.as_ref().unwrap().parts[1..];
            sent.iter()
                .copied()
                .eq(request.iter().map(|it| digest(&body(it))))
        }
    }

    /// Checks `request`; returns the part of the last one that it changed.
    fn send(transcript: &mut Transcript, request: &[ChatMessage]) -> Option<usize> {
        let tools = &RequestTools::NONE;
        let checked = transcript.account(request, WIRE, tools, usize::MAX, false);
        checked.unwrap();
        assert!(transcript.sent_as(request));
        transcript.sent.as_ref().unwrap().changed
    }

    /// Checks the request that sends every row as it stands.
    fn send_rows(transcript: &mut Transcript) -> Option<usize> {
        let request = transcript.to_vec();
        send(transcript, &request)
    }

    async fn conversation(texts: &[&str]) -> Transcript {
        let mut rows = vec![ChatMessage::system("standing")];
        rows.extend(texts.iter().map(|text| ChatMessage::user(*text)));
        Transcript::new(rows).await
    }

    #[tokio::test]
    async fn only_a_deliberate_edit_starts_a_new_prefix() {
        let mut transcript = conversation(&["one", "two"]).await;
        assert_eq!(send_rows(&mut transcript), None);
        transcript.push(ChatMessage::user("three"));
        assert_eq!(send_rows(&mut transcript), None);

        let shorter = ChatMessage::user("o");
        transcript.set(1, shorter.clone(), Cost::of(&shorter));
        assert_eq!(send_rows(&mut transcript), Some(2));

        transcript.edit(|rows| rows.truncate(2)).await;
        assert_eq!(send_rows(&mut transcript), None);
    }

    #[tokio::test]
    async fn the_request_itself_is_compared_not_the_rows_it_came_from() {
        let mut transcript = conversation(&["one", "two", "three"]).await;
        let rows = transcript.to_vec();
        assert_eq!(send(&mut transcript, &rows), None);
        let mut reordered = rows.clone();
        reordered.swap(2, 3);
        assert_eq!(send(&mut transcript, &reordered), Some(3));

        let mut merged = rows.clone();
        let last = merged.pop().unwrap().content.into_parts();
        transcript.sent = None;
        assert_eq!(send(&mut transcript, &rows[..2]), None);
        merged.truncate(2);
        merged[1].content.extend(last);
        assert_eq!(send(&mut transcript, &merged), Some(2));
    }

    /// Some wires take no user messages in a row, so an unanswered one grows.
    #[tokio::test]
    async fn only_a_new_row_may_make_the_last_message_longer() {
        for (request, changed) in [
            (&["one\n\ntwo"][..], None),
            (&["one", "two"], None),
            (&["1", "two"], Some(2)),
        ] {
            let mut transcript = conversation(&["one"]).await;
            assert_eq!(send_rows(&mut transcript), None);
            transcript.push(ChatMessage::user("two"));
            let request = conversation(request).await.to_vec();
            assert_eq!(send(&mut transcript, &request), changed, "{request:?}");
        }
    }

    #[tokio::test]
    async fn a_request_may_name_media_whose_bytes_are_lost() {
        let tools = &RequestTools::NONE;
        let mut transcript = conversation(&[]).await;
        let image = ContentPart::from_binary_url("image/png", "saturn-media:a1", None);
        transcript.push(ChatMessage::user(image));
        for _ in 0..2 {
            let request = crate::prefix::project(&transcript, WIRE, &Blobs::default());
            assert!(request[1].content.binaries().is_empty());
            let checked = transcript.check_request(&request, WIRE, tools, usize::MAX);
            assert!(checked.is_ok());
        }
    }

    /// The one test that may reach these `error!`s: a thread without a
    /// subscriber reaching one first would keep it out of this capture.
    #[tokio::test]
    async fn an_unsound_request_panics_in_tests_alone() {
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::ERROR)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let system = || ChatMessage::system("standing");
        let user = ChatMessage::user;
        for (request, is_sound, told) in [
            (vec![system(), user("one")], true, ""),
            // Only a strict check reads what kept its size.
            (vec![system(), user("ONE")], false, ""),
            (
                vec![ChatMessage::system("STANDING"), user("one")],
                false,
                "",
            ),
            (
                vec![system(), user("longer")],
                false,
                "changed what the last",
            ),
            (vec![system()], false, "does not follow the transcript"),
            (vec![user("one")], false, "misplaced system message"),
        ] {
            for strict in [false, true] {
                let mut transcript = conversation(&["one"]).await;
                assert_eq!(send_rows(&mut transcript), None);
                let sent = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let tools = &RequestTools::NONE;
                    let sent = transcript.check(&request, WIRE, tools, usize::MAX, strict);
                    assert!(sent.is_ok());
                }));
                assert_eq!(sent.is_ok(), is_sound || !strict, "{request:?}");
                let logged = std::mem::take(&mut *log.0.lock().unwrap());
                let logged = String::from_utf8(logged).unwrap();
                assert_eq!(logged.is_empty(), told.is_empty(), "{logged}");
                assert!(strict || logged.contains(told), "{logged}");
            }
        }
        assert!(STRICT.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn a_turn_must_extend_what_the_last_one_got_an_answer_for() {
        let model = WIRE.model;
        let turn = async |texts: &[&str], last: Option<Sent>| {
            let mut transcript = conversation(texts).await;
            transcript.follow(last);
            transcript
        };
        let mut first = turn(&["one", "two"], None).await;
        send_rows(&mut first);
        assert_eq!(first.changed_since_last_turn(model), None);
        first.mark_answered();
        // This one gets no answer.
        first.push(ChatMessage::user("three"));
        send_rows(&mut first);
        let last = first.answered(model);

        for (texts, changed) in [
            (["one", "two", "3"], None),
            (["one", "2", "three"], Some("message 2")),
        ] {
            let mut next = turn(&texts, last.clone()).await;
            send_rows(&mut next);
            let found = next.changed_since_last_turn(model);
            assert_eq!(found.as_deref(), changed);
            assert_eq!(next.changed_since_last_turn(model), None, "told once");
        }

        // A recovery from what the provider refused.
        let mut edited = turn(&["one", "two"], last).await;
        send_rows(&mut edited);
        edited.mark_answered();
        edited.edit(|rows| rows.truncate(2)).await;
        assert!(edited.answered(model).is_none());
        send_rows(&mut edited);
        assert_eq!(edited.changed_since_last_turn(model), None);
    }

    /// A round must cost what it adds, not the whole conversation again.
    #[tokio::test]
    async fn only_what_a_request_adds_is_digested() {
        const KNOWN: [u8; 32] = [7; 32];
        let digests = |transcript: &Transcript| transcript.sent.as_ref().unwrap().parts.clone();
        let mut transcript = conversation(&["one"]).await;
        let mut request = transcript.to_vec();
        // The row names the bytes, the request carries them.
        let image = ContentPart::from_binary_url("image/png", "saturn-media:a1", None);
        transcript.push(ChatMessage::user(image));
        let image = ContentPart::from_binary_base64("image/png", "aGVsbG8=", None);
        request.push(ChatMessage::user(image));
        let list = |tool: &str| RequestTools::new(vec![Tool::new(tool)]).unwrap();
        let tools = list("look");
        let check = |transcript: &mut Transcript, request: &[ChatMessage], tools| {
            let checked = transcript.account(request, WIRE, tools, usize::MAX, false);
            checked.unwrap();
        };
        check(&mut transcript, &request, &tools);
        let read = digests(&transcript);

        // Reading a part again would undo its mark.
        for row in &mut transcript.replayed {
            let Replayed::Kept(sent) = row else {
                panic!("every row was sent");
            };
            sent.digest = KNOWN;
        }
        transcript.sent.as_mut().unwrap().parts[0] = KNOWN;
        let three = ChatMessage::user("three");
        transcript.push(three.clone());
        request.push(three.with_options(genai::chat::CacheControl::Ephemeral));
        check(&mut transcript, &request, &tools);
        let next = digests(&transcript);
        assert_eq!(next[..4], [KNOWN; 4]);
        assert_eq!(next[4], digest(&body(&request[3])));

        let changed = list("lock");
        let size = |tools: &RequestTools| ingress::tally([], tools).bytes;
        assert_eq!(size(&changed), size(&tools));
        check(&mut transcript, &request, &changed);
        assert_ne!(digests(&transcript)[0], KNOWN);
        assert_ne!(digests(&transcript)[0], read[0]);

        // With no earlier turn left to compare, nothing may read the request.
        transcript.sent.as_mut().unwrap().parts.clear();
        assert_eq!(transcript.changed_since_last_turn(WIRE.model), None);
    }

    #[tokio::test]
    async fn media_weighs_on_the_total_but_never_fails_the_request() {
        let ratio = TokenRatio::new(2.0);
        let mut transcript = conversation(&["one"]).await;
        let sound = |tokens: usize| {
            use base64::Engine as _;
            let bytes = base64::prelude::BASE64_STANDARD.encode(vec![7; tokens * 500]);
            ChatMessage::user(ContentPart::from_binary_base64("audio/wav", bytes, None))
        };
        let blobs = Blobs::default();
        let weigh = |transcript: &mut Transcript| {
            let (all, new) = transcript.weigh(&blobs, &ratio);
            assert!(transcript.unweighed().is_empty());
            let counted = transcript.tally(&RequestTools::NONE).media_tokens;
            (all.tokens, new.tokens, counted)
        };
        transcript.push(sound(1_000));
        assert_eq!(weigh(&mut transcript), (1_000, 1_000, 500));
        transcript.push(ChatMessage::assistant("heard"));
        transcript.push(sound(300));
        assert_eq!(transcript.unweighed().len(), 2);
        assert_eq!(weigh(&mut transcript), (1_300, 300, 650));

        let rows = transcript.to_vec();
        let text = transcript.tally(&RequestTools::NONE).history_tokens;
        let tools = &RequestTools::NONE;
        let checked = transcript.check_request(&rows, WIRE, tools, text);
        assert_eq!(checked.unwrap().total_tokens(), text + 650);

        let seen = ChatMessage::user("a sound");
        transcript.set(2, seen.clone(), Cost::of(&seen));
        assert_eq!(weigh(&mut transcript), (300, 300, 150));
        transcript.edit(|rows| rows.truncate(4)).await;
        assert_eq!(weigh(&mut transcript), (0, 0, 0));
    }

    #[tokio::test]
    async fn a_request_whose_roles_do_not_follow_the_rows_has_no_row_costs() {
        let mut transcript = conversation(&["one"]).await;
        transcript.push(ChatMessage::assistant("reply"));
        let rows = transcript.to_vec();
        send_rows(&mut transcript);
        assert!(transcript.request_parts(&rows, false).is_some());
        let mut swapped = rows.clone();
        swapped.swap(1, 2);
        assert!(transcript.request_parts(&swapped, false).is_none());
        assert!(transcript.request_parts(&rows[..2], false).is_none());
        let mut continued = rows.clone();
        continued.push(ChatMessage::user("continue"));
        assert!(transcript.request_parts(&continued, false).is_none());
    }

    #[test]
    fn a_request_may_only_add_to_the_last_one_and_the_changed_part_is_named() {
        let of = |last: Option<&Digests>, to: &Recipient, tool: &str, texts: &[&str]| {
            let mut messages = vec![ChatMessage::system(texts[0])];
            messages.extend(texts[1..].iter().map(|text| ChatMessage::user(*text)));
            let tools = RequestTools::new(vec![Tool::new(tool)]).unwrap();
            let bodies = messages.iter().map(|it| digest(&body(it))).collect();
            Digests::of(last, to.clone(), &tools, &messages, bodies, vec![])
        };
        let to = |provider, binding: &str| (Some(provider), Some(binding.to_owned()));
        let home = to(ProviderName::Anthropic, "a");
        let first = of(None, &home, "look", &["system", "one", "two"]);
        assert_eq!(first.changed, None);
        for (tool, texts, changed) in [
            ("look", &["system", "one", "two"][..], None),
            ("look", &["system", "one", "two", "three"], None),
            ("see", &["system", "one", "two", "three"], Some(0)),
            ("look", &["new", "one", "two", "three"], Some(1)),
            ("look", &["system", "one", "new", "two"], Some(3)),
            ("look", &["system", "one"], Some(3)),
        ] {
            assert_eq!(of(Some(&first), &home, tool, texts).changed, changed);
            for other in [
                to(ProviderName::Gemini, "a"),
                to(ProviderName::Anthropic, "b"),
            ] {
                assert_eq!(of(Some(&first), &other, tool, texts).changed, None);
            }
        }
    }

    #[test]
    fn a_request_starts_with_its_only_system_message_and_ends_on_a_question() {
        let system = || ChatMessage::system("system");
        let user = || ChatMessage::user("question");
        for (messages, in_order) in [
            (vec![system(), user()], true),
            (vec![system(), user(), system(), user()], false),
            (vec![user()], false),
            (
                vec![system(), user(), ChatMessage::assistant("reply")],
                false,
            ),
            (vec![system()], false),
        ] {
            let sent = Digests::of(
                None,
                Default::default(),
                &RequestTools::NONE,
                &messages,
                vec![],
                vec![],
            );
            assert_eq!(sent.in_order, in_order, "{messages:?}");
        }
    }

    #[test]
    fn a_pushed_call_reads_as_it_will_after_a_reload() {
        let json = |row: &ChatMessage| serde_json::to_string(row).unwrap();
        let reload = |row: &str| json(&serde_json::from_str(row).unwrap());
        let mut lossy = 0;
        for n in 1..2_000 {
            let row = ChatMessage::assistant(MessageContent::from_tool_calls(vec![ToolCall {
                call_id: "call".into(),
                fn_name: "scale".into(),
                fn_arguments: serde_json::json!({"by": f64::from(n).sqrt() * 1e-7}),
                thought_signatures: None,
            }]));
            let sent = json(&row);
            lossy += usize::from(reload(&sent) != sent);
            let mut transcript = Transcript::default();
            transcript.push(row);
            assert_eq!(json(&transcript[0]), reload(&sent));
        }
        assert!(lossy > 0, "no float here loses a digit");
    }
}
