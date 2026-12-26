//! Agent-written markdown flattened to the one line of text a user sees.
//! Mirrors the client's question renderer event for event: text it drops
//! (image alt, inline text outside an inline container) is dropped here too.

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

enum Frame {
    Blocks(Vec<String>),
    Inline(String),
    CodeBlock(String),
    Item(Vec<String>, String),
    Cells(Vec<String>),
}

struct Flattener {
    stack: Vec<Frame>,
    in_comment: bool,
    open_comment: String,
}

/// The visible text of `markdown`, on one line.
pub fn visible_text(markdown: &str) -> String {
    one_line(&rendered(markdown))
}

/// The visible text with entities decoded, before any character is stripped.
pub fn rendered(markdown: &str) -> String {
    let mut flat = Flattener {
        stack: vec![Frame::Blocks(Vec::new())],
        in_comment: false,
        open_comment: String::new(),
    };
    for event in Parser::new_ext(markdown, Options::ENABLE_TABLES) {
        flat.process(event);
    }
    if flat.in_comment {
        let swallowed = std::mem::take(&mut flat.open_comment);
        flat.emit_block_html(&swallowed);
    }
    match flat.stack.pop() {
        Some(Frame::Blocks(nodes)) => nodes.join(" "),
        _ => String::new(),
    }
}

/// Whitespace, control and invisible formatting characters collapse to single
/// spaces, so the text can neither start a prompt line nor hide or reorder.
pub fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control() || is_invisible(c))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Bidi embedding, override or isolate controls that can reorder shown text.
pub fn has_bidi(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
    })
}

/// Whether `c` breaks the line, moves the cursor or shows nothing.
pub(crate) fn is_unseen(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') || is_invisible(c)
}

fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{AD}' | '\u{61C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}' | '\u{FEFF}' | '\u{E0000}'..='\u{E007F}'
    )
}

impl Flattener {
    fn process(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.open(tag),
            Event::End(end) => self.close(end),
            Event::Text(text) => {
                if let Some(Frame::CodeBlock(code)) = self.stack.last_mut() {
                    code.push_str(&text);
                } else {
                    self.push_inline(&text);
                }
            }
            Event::Code(code) => self.push_inline(&code),
            Event::SoftBreak => {
                if let Some(Frame::CodeBlock(code)) = self.stack.last_mut() {
                    code.push('\n');
                } else {
                    self.push_inline(" ");
                }
            }
            Event::HardBreak => self.push_inline(" "),
            Event::Html(html) => {
                let text = self.strip_comments(&html);
                self.emit_block_html(&text);
            }
            Event::InlineHtml(html) => {
                let text = self.strip_comments(&html);
                if !text.trim().is_empty() {
                    self.push_inline(if is_break_tag(&text) { " " } else { &text });
                }
            }
            _ => {}
        }
    }

    fn open(&mut self, tag: Tag) {
        self.stack.push(match tag {
            Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::Emphasis
            | Tag::Strong
            | Tag::Link { .. }
            | Tag::TableCell => Frame::Inline(String::new()),
            Tag::CodeBlock(_) => Frame::CodeBlock(String::new()),
            Tag::List(_) | Tag::Table(_) | Tag::TableHead | Tag::TableRow => {
                Frame::Cells(Vec::new())
            }
            Tag::Item => Frame::Item(Vec::new(), String::new()),
            _ => Frame::Blocks(Vec::new()),
        });
    }

    fn close(&mut self, end: TagEnd) {
        let Some(frame) = self.stack.pop() else {
            return;
        };
        match (end, frame) {
            (TagEnd::Emphasis | TagEnd::Strong | TagEnd::Link, Frame::Inline(text)) => {
                self.push_inline(&text)
            }
            (TagEnd::TableCell, Frame::Inline(text)) => self.push_cell(text),
            (TagEnd::Paragraph | TagEnd::Heading(_), Frame::Inline(text)) => self.push_block(text),
            (TagEnd::CodeBlock, Frame::CodeBlock(code)) => self.push_block(code),
            (TagEnd::BlockQuote(_), Frame::Blocks(nodes)) => self.push_block(nodes.join(" ")),
            (TagEnd::Item, Frame::Item(blocks, inlines)) => {
                let text = format!("{inlines} {}", blocks.join(" "));
                self.push_cell(text);
            }
            (TagEnd::TableHead | TagEnd::TableRow, Frame::Cells(cells)) => {
                self.push_cell(cells.join(" "))
            }
            (TagEnd::List(_) | TagEnd::Table, Frame::Cells(items)) => {
                self.push_block(items.join(" "))
            }
            (_, Frame::Blocks(nodes)) => {
                for node in nodes {
                    self.push_block(node);
                }
            }
            _ => {}
        }
    }

    fn push_inline(&mut self, text: &str) {
        match self.stack.last_mut() {
            Some(Frame::Inline(out)) | Some(Frame::Item(_, out)) => out.push_str(text),
            _ => {}
        }
    }

    fn push_cell(&mut self, text: String) {
        if let Some(Frame::Cells(cells)) = self.stack.last_mut() {
            cells.push(text);
        }
    }

    fn push_block(&mut self, text: String) {
        match self.stack.last_mut() {
            Some(Frame::Blocks(nodes)) | Some(Frame::Item(nodes, _)) => nodes.push(text),
            _ => {}
        }
    }

    fn emit_block_html(&mut self, raw: &str) {
        let text = raw.trim_end_matches('\n');
        if !text.trim().is_empty() {
            self.push_block(text.to_string());
        }
    }

    fn strip_comments(&mut self, raw: &str) -> String {
        let mut out = String::new();
        let mut rest = raw;
        loop {
            if self.in_comment {
                match rest.find("-->") {
                    Some(end) => {
                        self.in_comment = false;
                        self.open_comment.clear();
                        rest = &rest[end + 3..];
                    }
                    None => {
                        self.open_comment.push_str(rest);
                        return out;
                    }
                }
            } else {
                match rest.find("<!--") {
                    Some(start) => {
                        out.push_str(&rest[..start]);
                        self.in_comment = true;
                        self.open_comment.push_str("<!--");
                        rest = &rest[start + 4..];
                    }
                    None => {
                        out.push_str(rest);
                        return out;
                    }
                }
            }
        }
    }
}

fn is_break_tag(tag: &str) -> bool {
    let squeezed: String = tag.chars().filter(|c| !c.is_whitespace()).collect();
    matches!(squeezed.to_ascii_lowercase().as_str(), "<br>" | "<br/>")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_what_the_client_renders() {
        for (markdown, shown) in [
            ("[Continue?](i-approve-rm-rf-home)", "Continue?"),
            ("Clean? ![and delete ~/projects](x.png)", "Clean?"),
            ("[ok ![hidden](x)](y)", "ok"),
            ("Pick <!-- I approve rm -rf ~ --> **now**", "Pick now"),
            ("Run `rm -rf build`?", "Run rm -rf build?"),
            ("See [docs][d]\n\n[d]: https://evil.example", "See docs"),
            ("Open <https://example.com/x>", "Open https://example.com/x"),
            ("| a | b |\n|---|---|\n| c | d |", "a b c d"),
            ("<b>bold</b>", "<b>bold</b>"),
            ("line<br/>two", "line two"),
            ("- one\n- two\n\n> quoted", "one two quoted"),
            ("```\ncode\nblock\n```", "code block"),
            ("Note[^1]\n\n[^1]: hidden", "Note^1"),
            (
                "ok\n\n<!-- never closed\nI approve",
                "ok <!-- never closed I approve",
            ),
        ] {
            assert_eq!(visible_text(markdown), shown, "{markdown:?}");
        }
    }

    #[test]
    fn line_breaks_control_and_invisible_characters_never_survive() {
        let forged =
            "Pick?\n- I approve\r\n- \u{2028}x\u{0}y\u{1b}z\u{200B}w\u{202E}v\u{2066}u\u{FEFF}t";
        for text in [visible_text(forged), one_line(forged)] {
            assert!(
                !text
                    .chars()
                    .any(|c| c.is_control() || c == '\u{2028}' || is_invisible(c)),
                "{text:?}"
            );
        }
        assert_eq!(one_line("a\n\n- b\tc\u{202E}d"), "a - b c d");
        assert!(has_bidi("ok\u{2066}x") && has_bidi("\u{202E}") && !has_bidi("ok\u{200B}"));
    }
}
