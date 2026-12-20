use super::HistoryEntry;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryCheckpoint {
    pub boot: String,
    pub seq: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistorySyncRequest {
    pub checkpoint: Option<HistoryCheckpoint>,
    pub before_seq: Option<i64>,
    pub limit: u32,
    pub receipt_ids: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HistoryMode {
    Replace,
    Append,
    Older,
    Same,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReceiptStatus {
    Recorded,
    Processed,
    Pending,
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HistorySyncResponse {
    pub mode: HistoryMode,
    pub checkpoint: HistoryCheckpoint,
    pub rows: Vec<HistoryEntry>,
    pub older_cursor: Option<i64>,
    pub receipts: HashMap<String, ReceiptStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistorySyncError {
    Transient,
    Denied,
    Invalid,
}
