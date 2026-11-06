//! Slash presentation leaves the native textarea/value as the editing authority.
use super::SlashCommand;

pub(super) fn token<'a>(
    text: &'a str,
    skills: &[SlashCommand],
    ask_available: bool,
) -> Option<(&'a str, &'a str, bool)> {
    if !text.starts_with('/') {
        return None;
    }
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    let (command, rest) = text.split_at(end);
    let name = &command[1..];
    let known = (name == "ask" && ask_available)
        || skills
            .iter()
            .any(|skill| skill.name != "ask" && skill.name == name);
    Some((command, rest, known))
}

pub(super) fn sync_scroll(input_id: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let Some(document) = web_sys::window().and_then(|window| window.document()) else {
            return;
        };
        let input = document
            .get_element_by_id(input_id)
            .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok());
        let mirror = document
            .get_element_by_id(&format!("{input_id}-mirror"))
            .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok());
        if let (Some(input), Some(mirror)) = (input, mirror) {
            // Match the native content width when a vertical scrollbar appears.
            let gutter = input.offset_width() - input.client_width();
            let _ = mirror
                .style()
                .set_property("--cv-scrollbar", &format!("{gutter}px"));
            mirror.set_scroll_top(input.scroll_top());
            mirror.set_scroll_left(input.scroll_left());
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = input_id;
}

pub(super) fn reveal(menu_id: &str, option_id: Option<&str>) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let Some(document) = web_sys::window().and_then(|window| window.document()) else {
            return;
        };
        let list = document.get_element_by_id(&format!("{menu_id}-options"));
        let option = option_id.and_then(|id| document.get_element_by_id(id));
        if let (Some(list), Some(option)) = (list, option) {
            if let Ok(list) = list.dyn_into::<web_sys::HtmlElement>() {
                let viewport = list.get_bounding_client_rect();
                let item = option.get_bounding_client_rect();
                // Nearest-edge reveal; round away from zero so fractional
                // row offsets never leave the selection partly clipped.
                let delta = if item.top() < viewport.top() {
                    (item.top() - viewport.top()).floor()
                } else if item.bottom() > viewport.bottom() {
                    (item.bottom() - viewport.bottom()).ceil()
                } else {
                    0.0
                };
                if delta != 0.0 {
                    list.set_scroll_top(list.scroll_top() + delta as i32);
                }
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (menu_id, option_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_leading_exact_available_command_is_known_and_arguments_are_untouched() {
        let skills = vec![SlashCommand {
            name: "review-brief".into(),
            description: "Review".into(),
        }];
        assert_eq!(
            token("/ask 多行\n<script>&", &skills, true),
            Some(("/ask", " 多行\n<script>&", true))
        );
        assert_eq!(token("/ask q", &skills, false), Some(("/ask", " q", false)));
        assert_eq!(
            token("/review-brief  preserve  spaces", &skills, false),
            Some(("/review-brief", "  preserve  spaces", true))
        );
        for text in ["/", "/asking", "/unknown", "/ASK", "/ask<script>"] {
            assert!(!token(text, &skills, true).unwrap().2, "{text}");
        }
        assert!(token("ordinary /ask", &skills, true).is_none());
        assert!(token("", &skills, true).is_none());
    }
}
