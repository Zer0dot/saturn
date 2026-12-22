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
    let input = crate::dom::element::<web_sys::HtmlElement>(input_id);
    let mirror = crate::dom::element::<web_sys::HtmlElement>(&format!("{input_id}-mirror"));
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

pub(super) fn reveal(menu_id: &str, option_id: Option<&str>) {
    let list = crate::dom::element::<web_sys::HtmlElement>(&format!("{menu_id}-options"));
    let option = option_id.and_then(crate::dom::element::<web_sys::Element>);
    if let (Some(list), Some(option)) = (list, option) {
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
