//! Clipboard status reflects the browser promise, not a timer or simulated success.
use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::{
    MessageCopyFeedback, MessageCopyPhase, MessageCopyRequest,
};

#[derive(Default)]
pub(super) struct Clipboard {
    serial: u64,
    pub feedback: Option<MessageCopyFeedback>,
}

impl Clipboard {
    pub fn reset(&mut self) {
        self.serial = self.serial.wrapping_add(1);
        self.feedback = None;
    }
    fn begin(&mut self, request: MessageCopyRequest) -> u64 {
        self.serial = self.serial.wrapping_add(1);
        self.feedback = Some(MessageCopyFeedback {
            request,
            phase: MessageCopyPhase::Copying,
        });
        self.serial
    }
    fn finish(&mut self, serial: u64, success: bool) {
        if serial != self.serial {
            return;
        }
        if let Some(feedback) = &mut self.feedback {
            feedback.phase = if success {
                MessageCopyPhase::Copied
            } else {
                MessageCopyPhase::Failed
            };
        }
    }
}

pub(super) fn copy(mut state: Signal<Clipboard>, request: MessageCopyRequest) {
    let serial = state.write().begin(request.clone());
    let Some(promise) = saturn_app_client::dom::write_clipboard(&request.text) else {
        state.write().finish(serial, false);
        return;
    };
    spawn(async move {
        let success = wasm_bindgen_futures::JsFuture::from(promise).await.is_ok();
        if let Ok(mut state) = state.try_write() {
            state.finish(serial, success);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(text: &str) -> MessageCopyRequest {
        MessageCopyRequest {
            conversation_id: "a".into(),
            message_id: text.into(),
            text: text.into(),
        }
    }
    #[test]
    fn older_clipboard_completion_cannot_replace_newer_feedback() {
        let mut state = Clipboard::default();
        let old = state.begin(request("old"));
        let new = state.begin(request("new"));
        state.finish(old, true);
        assert_eq!(
            state.feedback.as_ref().unwrap().phase,
            MessageCopyPhase::Copying
        );
        state.finish(new, false);
        assert_eq!(
            state.feedback.as_ref().unwrap().phase,
            MessageCopyPhase::Failed
        );
    }
}
