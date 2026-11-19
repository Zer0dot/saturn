use super::*;
use dioxus::prelude::*;

fn request() -> HumanRequest {
    HumanRequest {
        id: "markdown-request".into(), agent_name: "Atlas".into(), eligible: true,
        content: RequestContent::Questions(vec![QuestionDisplay {
            prompt: "Choose **bold** and `code`\n\n- First\n- Second\n\n[Docs](https://example.com) [Unsafe](javascript:alert%281%29)\n\n<script>bad()</script>".into(),
            options: vec!["**Recommended** — use `safe`\n\n[Details](https://example.com)".into()], draft: String::new(), withheld: Vec::new()
        }]), state: RequestState::Pending,
    }
}
fn render(state: RequestState) -> String {
    fn root(state: RequestState) -> Element {
        let mut request = request();
        request.state = state;
        rsx! { RequestView { request, on_intent: |_| {} } }
    }
    let mut dom = VirtualDom::new_with_props(root, state);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}
#[test]
fn request_markdown_uses_chat_renderer_for_prompt_and_options() {
    let html = render(RequestState::Pending);
    assert!(html.contains("<strong") && html.contains(">bold</span></strong>"));
    assert!(html.contains(">Recommended</span></strong>"));
    assert!(html.contains("<ul") && html.contains(">First</span>"));
    assert!(html.contains("href=\"https://example.com\""));
    assert!(!html.contains("href=\"javascript:"));
    assert!(!html.contains("<script>"));
    assert!(html.contains("&#60;script&#62;"));
    assert!(html.contains("aria-pressed=\"false\""));
}
#[test]
fn minimized_preview_is_plain_and_resolved_answer_stays_literal() {
    let html = render(RequestState::Minimized);
    assert!(html.contains("Choose bold and code"));
    assert!(!html.contains("Choose **bold**"));
    let resolved = render(RequestState::Resolved {
        answered_by: "Alex".into(),
        answers: vec!["**literal answer**".into()],
    });
    assert!(resolved.contains("**literal answer**"));
    assert!(!resolved.contains("Submit answer"));
}
