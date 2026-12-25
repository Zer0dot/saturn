//! What a conversation last sent, to detect a prefix that changed.

/// The last request an epoch sent, digested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub adapter: String,
    /// Projected messages the chain covers.
    pub len: i64,
    /// Rolling digest over the system prompt, the tools and those messages.
    pub chain: String,
}
