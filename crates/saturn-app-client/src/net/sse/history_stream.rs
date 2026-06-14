use dioxus::prelude::*;

use crate::models::*;

use super::SseSignals;

pub(super) fn handle_history_updated(ctx: SseSignals, agent_id: String, entry: HistoryEntry) {
    let SseSignals {
        mut history_stream,
        mut files,
        ..
    } = ctx;
    let file_refs = crate::helpers::files::parse_file_refs(&entry, &agent_id);
    if !file_refs.is_empty() {
        let mut fs = files.write();
        for fr in file_refs {
            fs.insert_unique(fr);
        }
    }
    history_stream.write().push(agent_id, entry);
}

pub(super) fn handle_stream_chunk(ctx: SseSignals, agent_id: String, content: String) {
    let SseSignals { mut streaming, .. } = ctx;
    streaming
        .write()
        .streams
        .entry(agent_id)
        .or_default()
        .push_str(&content);
}

pub(super) fn handle_reasoning_chunk(ctx: SseSignals, agent_id: String, content: String) {
    let SseSignals { mut streaming, .. } = ctx;
    streaming
        .write()
        .reasoning
        .entry(agent_id)
        .or_default()
        .push_str(&content);
}

pub(super) fn handle_stream_end(ctx: SseSignals, agent_id: String) {
    let SseSignals { mut streaming, .. } = ctx;
    let mut st = streaming.write();
    st.streams.remove(&agent_id);
    st.reasoning.remove(&agent_id);
}
