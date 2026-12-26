//! Markdown → Dioxus RSX via pulldown-cmark and an intermediate tree.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;
use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag};

/// Production supplies the existing authenticated navigation path, not a new router.
#[derive(Clone, Copy)]
pub struct AgentChatLinks {
    pub available: Callback<String, bool>,
    pub navigate: Callback<String, bool>,
}

/// Same bounded identifier grammar as the existing conversation hash route.
pub fn agent_chat_target(href: &str) -> Option<&str> {
    let id = href.strip_prefix("#saturn/chat/")?;
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"-_".contains(&ch)))
    .then_some(id)
}

mod code_block;
use code_block::CodeBlock;
pub(crate) use code_block::CopyButton;

#[derive(PartialEq)]
pub enum MdNode {
    Paragraph(Vec<MdInline>),
    Heading(u8, Vec<MdInline>),
    CodeBlock(Option<String>, String),
    BlockQuote(Vec<MdNode>),
    List(bool, Vec<Vec<MdNode>>),
    ThematicBreak,
    /// Raw HTML source, shown as preformatted text rather than parsed markup.
    HtmlBlock(String),
    /// GFM table: per-column alignments, one header row, body rows × cells × inlines.
    Table {
        alignments: Vec<Alignment>,
        header: Vec<Vec<MdInline>>,
        rows: Vec<Vec<Vec<MdInline>>>,
    },
}

#[derive(PartialEq)]
pub enum MdInline {
    Text(String),
    Literal(String),
    Code(String),
    Strong(Vec<MdInline>),
    Emphasis(Vec<MdInline>),
    Link(String, Vec<MdInline>),
    SoftBreak,
    HardBreak,
}

pub fn parse_markdown(input: &str) -> Vec<MdNode> {
    let parser = Parser::new_ext(input, Options::ENABLE_TABLES);
    let mut builder = TreeBuilder::new();
    for event in parser {
        builder.process(event);
    }
    builder.finish()
}

enum Frame {
    /// Root, or an unhandled tag (image, footnote) whose blocks lift into the
    /// parent and whose inlines are dropped.
    Blocks(Vec<MdNode>),
    Block(MdNode),
    Inline(MdInline),
    /// A list item: blocks plus loose inlines (tight lists have no paragraph).
    Item(Vec<MdNode>, Vec<MdInline>),
    /// The table head (`true`) or a body row.
    Row(bool, Vec<Vec<MdInline>>),
    /// Inline-only: pulldown-cmark never emits blocks inside a cell.
    Cell(Vec<MdInline>),
}

struct TreeBuilder {
    stack: Vec<Frame>,
    /// Inside an HTML comment that opened in an earlier event.
    in_comment: bool,
    /// Source swallowed by the open comment; re-emitted if it never closes,
    /// so a stray `<!--` can't blank the rest of a question or a live stream.
    open_comment: String,
}

impl TreeBuilder {
    fn new() -> Self {
        Self {
            stack: vec![Frame::Blocks(Vec::new())],
            in_comment: false,
            open_comment: String::new(),
        }
    }

    fn process(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.open_tag(tag),
            Event::End(_) => self.close_tag(),
            Event::Text(t) => match self.code() {
                Some(code) => code.push_str(&t),
                None => self.push_inline(MdInline::Text(t.to_string())),
            },
            Event::Code(c) => self.push_inline(MdInline::Code(c.to_string())),
            Event::SoftBreak => match self.code() {
                Some(code) => code.push('\n'),
                None => self.push_inline(MdInline::SoftBreak),
            },
            Event::HardBreak => self.push_inline(MdInline::HardBreak),
            Event::Rule => self.push_block(MdNode::ThematicBreak),
            Event::Html(h) => {
                let text = self.strip_comments(&h);
                self.emit_block_html(&text);
            }
            Event::InlineHtml(h) => self.push_inline_html(&h),
            _ => {}
        }
    }

    fn code(&mut self) -> Option<&mut String> {
        match self.stack.last_mut() {
            Some(Frame::Block(MdNode::CodeBlock(_, code))) => Some(code),
            _ => None,
        }
    }

    fn open_tag(&mut self, tag: Tag) {
        let frame = match tag {
            Tag::Paragraph => Frame::Block(MdNode::Paragraph(Vec::new())),
            Tag::Heading { level, .. } => Frame::Block(MdNode::Heading(level as u8, Vec::new())),
            Tag::CodeBlock(kind) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(lang) if !lang.trim().is_empty() => {
                        Some(lang.trim().to_string())
                    }
                    _ => None,
                };
                Frame::Block(MdNode::CodeBlock(lang, String::new()))
            }
            Tag::BlockQuote(_) => Frame::Block(MdNode::BlockQuote(Vec::new())),
            Tag::List(start) => Frame::Block(MdNode::List(start.is_some(), Vec::new())),
            Tag::Item => Frame::Item(Vec::new(), Vec::new()),
            Tag::Emphasis => Frame::Inline(MdInline::Emphasis(Vec::new())),
            Tag::Strong => Frame::Inline(MdInline::Strong(Vec::new())),
            Tag::Link { dest_url, .. } => {
                Frame::Inline(MdInline::Link(dest_url.to_string(), Vec::new()))
            }
            Tag::Table(alignments) => Frame::Block(MdNode::Table {
                alignments,
                header: Vec::new(),
                rows: Vec::new(),
            }),
            Tag::TableHead => Frame::Row(true, Vec::new()),
            Tag::TableRow => Frame::Row(false, Vec::new()),
            Tag::TableCell => Frame::Cell(Vec::new()),
            _ => Frame::Blocks(Vec::new()),
        };
        self.stack.push(frame);
    }

    fn close_tag(&mut self) {
        match self.stack.pop() {
            Some(Frame::Blocks(nodes)) => {
                for node in nodes {
                    self.push_block(node);
                }
            }
            Some(Frame::Block(node)) => self.push_block(node),
            Some(Frame::Inline(inline)) => self.push_inline(inline),
            Some(Frame::Item(mut blocks, inlines)) => {
                if !inlines.is_empty() {
                    blocks.insert(0, MdNode::Paragraph(inlines));
                }
                if let Some(Frame::Block(MdNode::List(_, items))) = self.stack.last_mut() {
                    items.push(blocks);
                }
            }
            Some(Frame::Row(head, cells)) => {
                if let Some(Frame::Block(MdNode::Table { header, rows, .. })) =
                    self.stack.last_mut()
                {
                    if head {
                        *header = cells;
                    } else {
                        rows.push(cells);
                    }
                }
            }
            Some(Frame::Cell(inlines)) => {
                if let Some(Frame::Row(_, cells)) = self.stack.last_mut() {
                    cells.push(inlines);
                }
            }
            None => {}
        }
    }

    fn push_inline(&mut self, inline: MdInline) {
        match self.stack.last_mut() {
            Some(Frame::Block(MdNode::Paragraph(v) | MdNode::Heading(_, v)))
            | Some(Frame::Inline(
                MdInline::Emphasis(v) | MdInline::Strong(v) | MdInline::Link(_, v),
            ))
            | Some(Frame::Cell(v))
            | Some(Frame::Item(_, v)) => v.push(inline),
            _ => {}
        }
    }

    fn blocks(&mut self) -> Option<&mut Vec<MdNode>> {
        match self.stack.last_mut() {
            Some(Frame::Blocks(v))
            | Some(Frame::Block(MdNode::BlockQuote(v)))
            | Some(Frame::Item(v, _)) => Some(v),
            _ => None,
        }
    }

    fn push_block(&mut self, node: MdNode) {
        if let Some(blocks) = self.blocks() {
            blocks.push(node);
        }
    }

    /// Inline HTML shows as its own source text, never markup: dropping it
    /// would eat `<placeholder>`-shaped words out of agent-authored questions.
    fn push_inline_html(&mut self, raw: &str) {
        let text = self.strip_comments(raw);
        if text.trim().is_empty() {
            return;
        }
        if is_break_tag(text.trim()) {
            self.push_inline(MdInline::HardBreak);
        } else {
            self.push_inline(MdInline::Literal(text));
        }
    }

    /// Block HTML shows as preformatted source. pulldown-cmark emits one event
    /// per line, so consecutive lines merge into a single node.
    fn emit_block_html(&mut self, raw: &str) {
        let text = raw.trim_end_matches('\n');
        if text.trim().is_empty() {
            return;
        }
        let Some(target) = self.blocks() else {
            return;
        };
        match target.last_mut() {
            Some(MdNode::HtmlBlock(existing)) => {
                existing.push('\n');
                existing.push_str(text);
            }
            _ => target.push(MdNode::HtmlBlock(text.to_string())),
        }
    }

    /// Comments never render. They can span several events, so the open state
    /// carries across calls.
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

    fn finish(mut self) -> Vec<MdNode> {
        if self.in_comment {
            let swallowed = std::mem::take(&mut self.open_comment);
            self.in_comment = false;
            self.emit_block_html(&swallowed);
        }
        match self.stack.pop() {
            Some(Frame::Blocks(nodes)) => nodes,
            _ => Vec::new(),
        }
    }
}

// Keep two default history pages hot, bounding source bytes per generation.
const PARSE_CACHE_CAP: usize = 128;
const PARSE_CACHE_BYTES: usize = 256 * 1024;

// Two generations: hot rotates to cold when full, so one-shot streaming
// prefixes age out without evicting the stable bubbles they render beside.
#[derive(Default)]
struct ParseCache {
    hot_bytes: usize,
    hot: HashMap<String, Rc<Vec<MdNode>>>,
    cold: HashMap<String, Rc<Vec<MdNode>>>,
}

thread_local! {
    static PARSE_CACHE: RefCell<ParseCache> = RefCell::new(ParseCache::default());
}

// Re-renders (stream ticks, timestamp ticks) re-parse identical strings.
fn parse_markdown_cached(input: &str) -> Rc<Vec<MdNode>> {
    PARSE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(hit) = cache.hot.get(input) {
            return Rc::clone(hit);
        }
        let parsed = cache
            .cold
            .get(input)
            .map(Rc::clone)
            .unwrap_or_else(|| Rc::new(parse_markdown(input)));
        if input.len() > PARSE_CACHE_BYTES {
            return parsed;
        }
        if cache.hot.len() >= PARSE_CACHE_CAP || cache.hot_bytes + input.len() > PARSE_CACHE_BYTES {
            cache.hot_bytes = 0;
            cache.cold = std::mem::take(&mut cache.hot);
        }
        cache.hot_bytes += input.len();
        cache.hot.insert(input.to_string(), Rc::clone(&parsed));
        parsed
    })
}

pub fn render_markdown(input: &str) -> Element {
    let nodes = parse_markdown_cached(input);
    render_blocks(&nodes, None)
}

/// Markdown for content inside an interactive control: formatting kept, but
/// links become their text and code blocks inline code, so nothing nested is
/// clickable. Shows the same text as [`render_markdown`].
pub fn render_markdown_inert(input: &str) -> Element {
    let nodes = inert_blocks(parse_markdown(input));
    render_blocks(&nodes, None)
}

fn inert_blocks(nodes: Vec<MdNode>) -> Vec<MdNode> {
    nodes
        .into_iter()
        .map(|node| match node {
            MdNode::Paragraph(inlines) => MdNode::Paragraph(inert_inlines(inlines)),
            MdNode::Heading(level, inlines) => MdNode::Heading(level, inert_inlines(inlines)),
            MdNode::CodeBlock(_, code) => MdNode::Paragraph(vec![MdInline::Code(code)]),
            MdNode::BlockQuote(blocks) => MdNode::BlockQuote(inert_blocks(blocks)),
            MdNode::List(ordered, items) => {
                MdNode::List(ordered, items.into_iter().map(inert_blocks).collect())
            }
            MdNode::Table {
                alignments,
                header,
                rows,
            } => MdNode::Table {
                alignments,
                header: header.into_iter().map(inert_inlines).collect(),
                rows: rows
                    .into_iter()
                    .map(|row| row.into_iter().map(inert_inlines).collect())
                    .collect(),
            },
            other => other,
        })
        .collect()
}

fn inert_inlines(inlines: Vec<MdInline>) -> Vec<MdInline> {
    let mut out = Vec::with_capacity(inlines.len());
    for inline in inlines {
        match inline {
            MdInline::Link(_, children) => out.extend(inert_inlines(children)),
            MdInline::Strong(children) => out.push(MdInline::Strong(inert_inlines(children))),
            MdInline::Emphasis(children) => out.push(MdInline::Emphasis(inert_inlines(children))),
            other => out.push(other),
        }
    }
    out
}

pub fn render_markdown_with_text(input: &str, text: &dyn Fn(&str) -> Element) -> Element {
    let nodes = parse_markdown_cached(input);
    render_blocks(&nodes, Some(text))
}

/// Flatten markdown to plain text for chrome that can't host elements
/// (chips, titles): markers dropped, link text kept, whitespace collapsed.
pub fn markdown_to_plain(input: &str) -> String {
    let nodes = parse_markdown_cached(input);
    let mut out = String::new();
    for node in nodes.iter() {
        push_block_plain(node, &mut out);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn push_block_plain(node: &MdNode, out: &mut String) {
    match node {
        MdNode::Paragraph(inlines) | MdNode::Heading(_, inlines) => {
            push_inlines_plain(inlines, out);
            out.push(' ');
        }
        MdNode::CodeBlock(_, code) | MdNode::HtmlBlock(code) => {
            out.push_str(code);
            out.push(' ');
        }
        MdNode::BlockQuote(blocks) => {
            for block in blocks {
                push_block_plain(block, out);
            }
        }
        MdNode::List(_, items) => {
            for item in items {
                for block in item {
                    push_block_plain(block, out);
                }
            }
        }
        MdNode::ThematicBreak => {}
        MdNode::Table { header, rows, .. } => {
            for cell in header.iter().chain(rows.iter().flatten()) {
                push_inlines_plain(cell, out);
                out.push(' ');
            }
        }
    }
}

fn push_inlines_plain(inlines: &[MdInline], out: &mut String) {
    for inline in inlines {
        match inline {
            MdInline::Text(t) | MdInline::Literal(t) => out.push_str(t),
            MdInline::Code(c) => out.push_str(c),
            MdInline::Strong(children)
            | MdInline::Emphasis(children)
            | MdInline::Link(_, children) => push_inlines_plain(children, out),
            MdInline::SoftBreak | MdInline::HardBreak => out.push(' '),
        }
    }
}

/// Schemes a rendered link may carry. Scheme-less (relative, fragment) URLs
/// are safe; anything else — `javascript:`, `data:`, `vbscript:` — is not.
const SAFE_URL_SCHEMES: [&str; 4] = ["http", "https", "mailto", "tel"];

/// Whether a markdown link target is safe to put in an `href`. Default-deny:
/// a scheme that isn't allowlisted — including one padded with the whitespace
/// browsers ignore, like `java\nscript:` — never matches.
fn is_safe_href(url: &str) -> bool {
    let url = url.trim();
    let Some(colon) = url.find(':') else {
        return true;
    };
    // A `:` after the path/query/fragment start isn't a scheme separator.
    if url[..colon].contains(['/', '?', '#']) {
        return true;
    }
    let scheme = url[..colon].to_ascii_lowercase();
    SAFE_URL_SCHEMES.contains(&scheme.as_str())
}

/// `<br>` in any spelling — the only line-break mechanism inside a table cell.
fn is_break_tag(tag: &str) -> bool {
    let squeezed: String = tag.chars().filter(|c| !c.is_whitespace()).collect();
    matches!(squeezed.to_ascii_lowercase().as_str(), "<br>" | "<br/>")
}

fn render_blocks(nodes: &[MdNode], text: Option<&dyn Fn(&str) -> Element>) -> Element {
    rsx! {
        for (i, node) in nodes.iter().enumerate() {
            {render_block(node, i, text)}
        }
    }
}

pub(crate) fn render_block(
    node: &MdNode,
    key: usize,
    text: Option<&dyn Fn(&str) -> Element>,
) -> Element {
    match node {
        MdNode::Paragraph(inlines) => rsx! {
            p { key: "{key}", class: "mb-2 leading-relaxed",
                {render_inlines(inlines, text)}
            }
        },
        MdNode::HtmlBlock(source) => rsx! {
            div { key: "{key}", class: "mb-2 leading-relaxed whitespace-pre-wrap break-words",
                "{source}"
            }
        },
        MdNode::Heading(level, inlines) => {
            let class = match level {
                1 => "text-lg font-bold mb-2 mt-3 text-gray-100",
                2 => "text-base font-bold mb-2 mt-3 text-gray-100",
                3 => "text-sm font-semibold mb-1.5 mt-2 text-gray-200",
                _ => "text-xs font-semibold mb-1 mt-1.5 text-gray-300",
            };
            rsx! {
                div { key: "{key}", class: "{class}",
                    {render_inlines(inlines, text)}
                }
            }
        }
        MdNode::CodeBlock(lang, code) => rsx! {
            CodeBlock { key: "{key}", lang: lang.clone(), code: code.clone() }
        },
        MdNode::BlockQuote(children) => rsx! {
            div { key: "{key}", class: "mb-2 pl-3 border-l-2 border-gray-600 text-gray-400 italic",
                {render_blocks(children, text)}
            }
        },
        MdNode::List(ordered, items) => {
            let items = rsx! {
                for (j, item_blocks) in items.iter().enumerate() {
                    li { key: "{j}", class: "text-gray-300",
                        {render_blocks(item_blocks, text)}
                    }
                }
            };
            if *ordered {
                rsx! {
                    ol { key: "{key}", class: "mb-2 pl-4 list-decimal space-y-0.5", {items} }
                }
            } else {
                rsx! {
                    ul { key: "{key}", class: "mb-2 pl-4 list-disc space-y-0.5", {items} }
                }
            }
        }
        MdNode::ThematicBreak => rsx! {
            hr { key: "{key}", class: "my-3 border-gray-700" }
        },
        MdNode::Table {
            alignments,
            header,
            rows,
        } => rsx! {
            div { key: "{key}", class: "mb-2 overflow-x-auto",
                table { class: "min-w-full text-xs border border-gray-700 border-collapse",
                    thead { class: "bg-gray-800",
                        tr {
                            for (j, cell) in header.iter().enumerate() {
                                th {
                                    key: "{j}",
                                    class: "px-2 py-1 border border-gray-700 font-semibold text-gray-200 {alignment_class(alignments, j)}",
                                    {render_inlines(cell, text)}
                                }
                            }
                        }
                    }
                    tbody {
                        for (ri, row) in rows.iter().enumerate() {
                            tr { key: "{ri}",
                                for (ci, cell) in row.iter().enumerate() {
                                    td {
                                        key: "{ci}",
                                        class: "px-2 py-1 border border-gray-700 text-gray-300 {alignment_class(alignments, ci)}",
                                        {render_inlines(cell, text)}
                                    }
                                }
                            }
                        }
                    }
                }
            }
        },
    }
}

fn alignment_class(alignments: &[Alignment], column: usize) -> &'static str {
    match alignments.get(column) {
        Some(Alignment::Center) => "text-center",
        Some(Alignment::Right) => "text-right",
        _ => "text-left",
    }
}

fn render_inlines(inlines: &[MdInline], text: Option<&dyn Fn(&str) -> Element>) -> Element {
    if let Some(text) = text {
        let mut rendered = Vec::new();
        let mut index = 0;
        while index < inlines.len() {
            let key = index;
            if let MdInline::Text(value) = &inlines[index] {
                let mut joined = value.clone();
                index += 1;
                while let Some(MdInline::Text(value)) = inlines.get(index) {
                    joined.push_str(value);
                    index += 1;
                }
                rendered.push(rsx! { span { key: "{key}", {text(&joined)} } });
            } else {
                rendered.push(render_inline(&inlines[index], key, Some(text)));
                index += 1;
            }
        }
        return rsx! { for node in rendered { {node} } };
    }
    rsx! {
        for (i, inline) in inlines.iter().enumerate() {
            {render_inline(inline, i, None)}
        }
    }
}

fn render_inline(inline: &MdInline, key: usize, text: Option<&dyn Fn(&str) -> Element>) -> Element {
    match inline {
        MdInline::Text(t) | MdInline::Literal(t) => rsx! { span { key: "{key}", "{t}" } },
        MdInline::Code(c) => rsx! {
            code { key: "{key}", class: "px-1 py-0.5 rounded bg-gray-700 text-pink-300 font-mono text-[0.85em]",
                "{c}"
            }
        },
        MdInline::Strong(children) => rsx! {
            strong { key: "{key}", class: "font-bold text-gray-100",
                {render_inlines(children, text)}
            }
        },
        MdInline::Emphasis(children) => rsx! {
            em { key: "{key}", class: "italic text-gray-200",
                {render_inlines(children, text)}
            }
        },
        MdInline::Link(url, children) => {
            // Markdown here is model- and agent-authored: an unsafe scheme
            // renders as inert text so no click can execute in our origin.
            if !is_safe_href(url) {
                return rsx! {
                    span { key: "{key}", {render_inlines(children, None)} }
                };
            }
            // Internal conversation links stay in this tab and enter the normal
            // guarded SelectAgent path. Invalid/inaccessible IDs are inert text.
            if url.starts_with("#saturn/chat/") {
                let context = try_consume_context::<AgentChatLinks>();
                let target = agent_chat_target(url).map(str::to_owned);
                let Some((links, target)) = context
                    .zip(target)
                    .filter(|(links, target)| links.available.call(target.clone()))
                else {
                    return rsx! { span { key: "{key}", {render_inlines(children, None)} } };
                };
                return rsx! {
                    a {
                        key: "{key}",
                        class: "text-blue-400 hover:text-blue-300 underline",
                        href: "{url}",
                        onclick: move |event| {
                            event.prevent_default();
                            links.navigate.call(target.clone());
                        },
                        {render_inlines(children, None)}
                    }
                };
            }
            let href = url.clone();
            rsx! {
                a {
                    key: "{key}",
                    class: "text-blue-400 hover:text-blue-300 underline",
                    href: "{href}",
                    target: "_blank",
                    rel: "noopener noreferrer",
                    {render_inlines(children, None)}
                }
            }
        }
        MdInline::SoftBreak => rsx! { " " },
        MdInline::HardBreak => rsx! { br { key: "{key}" } },
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;

    #[component]
    fn Md(text: String) -> Element {
        render_markdown(&text)
    }

    fn render(text: &str) -> String {
        let mut dom = VirtualDom::new_with_props(
            Md,
            MdProps {
                text: text.to_string(),
            },
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[component]
    fn Inert(text: String) -> Element {
        render_markdown_inert(&text)
    }

    #[test]
    fn inert_markdown_keeps_formatting_and_text_but_nothing_clickable() {
        let text = "**Go** to [the diff](https://example.com) ![alt](x)\n\n```\ncode\n```";
        let mut dom = VirtualDom::new_with_props(
            Inert,
            InertProps {
                text: text.to_string(),
            },
        );
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("<strong"), "{html}");
        assert!(html.contains("the diff") && html.contains("code"), "{html}");
        assert!(!html.contains("<a") && !html.contains("<button"), "{html}");
        assert!(
            !html.contains("example.com") && !html.contains("alt"),
            "{html}"
        );
        assert_eq!(markdown_to_plain(text), "Go to the diff code");
    }

    #[test]
    fn every_code_block_has_its_own_copy_control() {
        let html = render("```rust\nlet x = 1;\nlet y = 2;\n```\n\n`inline`\n\n```\n<tag>& value\n\n  indented\n```\n\n~~~sh\necho third\n~~~");
        assert_eq!(
            html.matches("aria-label=\"Copy code\"").count(),
            3,
            "{html}"
        );
        assert_eq!(html.matches("<pre").count(), 3, "{html}");
        assert!(html.contains("let x = 1;\nlet y = 2;\n"), "{html}");
        assert!(
            html.contains("&#60;tag&#62;&#38; value\n\n  indented\n"),
            "{html}"
        );
        assert!(!html.contains("```"), "{html}");
    }

    #[test]
    fn blocks_keep_level_list_kind_fence_language_and_table_layout() {
        let source = "# h\n\n###### h6\n\n1. a\n\n- b\n\n```  rs  \nx\n```\n\n| l | c | r |\n|:-|:-:|-:|\n| 1 | 2 | 3 |";
        let nodes = parse_markdown(source);
        assert_eq!(nodes.len(), 6);
        assert!(matches!(&nodes[0], MdNode::Heading(1, _)));
        assert!(matches!(&nodes[1], MdNode::Heading(6, _)));
        assert!(matches!(&nodes[2], MdNode::List(true, items) if items.len() == 1));
        assert!(matches!(&nodes[3], MdNode::List(false, items) if items.len() == 1));
        assert!(matches!(
            &nodes[4],
            MdNode::CodeBlock(Some(lang), code) if lang == "rs" && code == "x\n"
        ));
        let MdNode::Table {
            alignments,
            header,
            rows,
        } = &nodes[5]
        else {
            panic!("expected a table last");
        };
        assert_eq!(
            alignments,
            &[Alignment::Left, Alignment::Center, Alignment::Right]
        );
        let plain = |row: &[Vec<MdInline>]| -> Vec<String> {
            row.iter()
                .map(|cell| {
                    let mut out = String::new();
                    push_inlines_plain(cell, &mut out);
                    out
                })
                .collect()
        };
        assert_eq!(plain(header), ["l", "c", "r"]);
        assert_eq!(rows.len(), 1);
        assert_eq!(plain(&rows[0]), ["1", "2", "3"]);

        let html = render(source);
        assert!(
            html.contains("list-decimal") && html.contains("list-disc"),
            "{html}"
        );
        let table = &html[html.find("<table").expect("table")..];
        let (head, body) = table.split_once("<tbody").expect("table body");
        for part in [head, body] {
            let at = |class: &str| part.find(class).expect(class);
            assert!(at("text-left") < at("text-center"), "{part}");
            assert!(at("text-center") < at("text-right"), "{part}");
        }
        assert!(head.contains(">l<") && body.contains(">1<"), "{html}");
    }

    #[test]
    fn code_payloads_preserve_multiline_text_without_markdown_or_chrome() {
        let source = "Intro\n\n```html\n<div>**literal** &amp;</div>\n\n\t雪  \n```\n\nBetween\n\n~~~\nsecond\n  block\n~~~";
        let payloads: Vec<_> = parse_markdown(source)
            .into_iter()
            .filter_map(|node| match node {
                MdNode::CodeBlock(_, code) => Some(code),
                _ => None,
            })
            .collect();
        assert_eq!(
            payloads,
            [
                "<div>**literal** &amp;</div>\n\n\t雪  \n",
                "second\n  block\n"
            ]
        );
    }

    #[test]
    fn nested_and_unclosed_fences_have_copy_controls() {
        let html = render("> ```sh\n> first\n> second\n> ```\n\n- ```\n  nested\n  ```\n\n```txt\nstreaming\nnext");
        assert_eq!(
            html.matches("aria-label=\"Copy code\"").count(),
            3,
            "{html}"
        );
        assert!(html.contains("streaming\nnext"), "{html}");
    }

    #[test]
    fn html_comments_images_and_links_render_safely() {
        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "[docs](https://example.com/x)",
                &["href=\"https://example.com/x\""],
                &[],
            ),
            (
                "[click me](javascript:alert(1))",
                &["click me"],
                &["<a", "javascript:"],
            ),
            // pulldown-cmark entity-decodes destinations before the sanitizer runs.
            (
                "[click me](&#106;avascript:alert&lpar;1&rpar;)",
                &[],
                &["<a", "javascript:"],
            ),
            (
                "Delete <all-branches> or <stale-only>?",
                &["&#60;all-branches&#62;", "&#60;stale-only&#62;"],
                &["<all-branches>"],
            ),
            (
                "<div>pick one</div>",
                &["&#60;div&#62;pick one"],
                &["<div>"],
            ),
            ("one<br>two", &["<br"], &["&#60;br"]),
            ("one<br/>two", &["<br"], &["&#60;br"]),
            ("one<br />two", &["<br"], &["&#60;br"]),
            ("one<BR >two", &["<br"], &["&#60;br"]),
            // CommonMark lets an unclosed comment swallow the rest; keep its text.
            (
                "<!-- start\n\nvisible after",
                &["&#60;!-- start", "visible after"],
                &[],
            ),
            (
                "Deploy <!-- internal note --> now?",
                &["Deploy", "now?"],
                &["internal note"],
            ),
            (
                "<!-- line one\nline two -->\n\nvisible",
                &["visible"],
                &["line one", "line two"],
            ),
            // Alt text belongs to the image, not a sibling block.
            (
                "- text ![altbody <x> b](u) more",
                &["text", "more"],
                &["altbody", "&#60;x&#62;"],
            ),
        ];
        for (source, present, absent) in cases {
            let html = render(source);
            for needle in *present {
                assert!(html.contains(needle), "{source}: {html}");
            }
            for needle in *absent {
                assert!(!html.contains(needle), "{source}: {html}");
            }
        }
    }

    #[test]
    fn html_blocks_merge_and_closed_comments_leave_nothing_behind() {
        let html = render("<div>\n  <span>one</span>\n</div>");
        assert_eq!(html.matches("whitespace-pre-wrap").count(), 1, "{html}");
        assert!(html.contains("&#60;span&#62;one"), "{html}");
        let html = render("<!-- one -->\n\ntext\n\n<!-- two");
        assert!(!html.contains("one"), "{html}");
        assert_eq!(html.matches("&#60;!--").count(), 1, "{html}");
        assert!(html.contains("&#60;!-- two"), "{html}");
    }
}

#[cfg(test)]
mod href_tests {
    use super::*;

    #[test]
    fn only_allowlisted_or_scheme_less_targets_stay_linked() {
        for url in [
            "https://example.com/x?y=1#z",
            "http://example.com",
            "mailto:a@b.c",
            "tel:+15551234",
            "/relative/path",
            "#anchor",
            "docs/page.md",
            "./a:b/c",
        ] {
            assert!(is_safe_href(url), "{url}");
        }
        // Browsers ignore whitespace/control chars inside a scheme.
        for url in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "data:text/html;base64,PHNjcmlwdD4=",
            "vbscript:msgbox(1)",
            "file:///etc/passwd",
            "java\nscript:alert(1)",
            "  javascript\t:alert(1)",
            "java\u{0}script:alert(1)",
        ] {
            assert!(!is_safe_href(url), "{url:?}");
        }
    }
}

#[cfg(test)]
mod plain_tests {
    use super::*;

    #[test]
    fn markdown_flattens_to_one_line_of_text() {
        for (source, plain) in [
            (
                "**Deploy** the `docs` app to *Staging*?",
                "Deploy the docs app to Staging?",
            ),
            (
                "See [the runbook](https://example.com/runbook)",
                "See the runbook",
            ),
            // Chips label block-HTML questions from the same source text.
            (
                "<section>\npick one\n</section>",
                "<section> pick one </section>",
            ),
            (
                "Delete <all-branches> or <stale-only>?",
                "Delete <all-branches> or <stale-only>?",
            ),
            ("## Pick one\n\n- alpha\n- beta\n", "Pick one alpha beta"),
            (
                "> quoted ask\n\n```sh\ncargo test\n```",
                "quoted ask cargo test",
            ),
            ("| a | b |\n| - | - |\n| 1 | 2 |\n\n---\n", "a b 1 2"),
            ("one\ntwo   three  \nfour", "one two three four"),
        ] {
            assert_eq!(markdown_to_plain(source), plain, "{source}");
        }
    }
}

#[cfg(test)]
mod parse_cache_tests {
    use super::*;

    // Test threads get their own thread_local cache — no cross-test bleed.
    #[test]
    fn same_input_returns_the_cached_tree_and_distinct_inputs_do_not() {
        let a = parse_markdown_cached("# hi\n\nsame **doc**");
        let b = parse_markdown_cached("# hi\n\nsame **doc**");
        assert!(Rc::ptr_eq(&a, &b));
        assert!(!Rc::ptr_eq(
            &parse_markdown_cached("one"),
            &parse_markdown_cached("two")
        ));
    }

    #[test]
    fn full_history_pages_reuse_parsed_messages_but_skip_oversize_inputs() {
        let first = parse_markdown_cached("first row");
        for i in 1..100 {
            parse_markdown_cached(&format!("message {i}"));
        }
        let large = "x".repeat(PARSE_CACHE_BYTES + 1);
        assert!(!Rc::ptr_eq(
            &parse_markdown_cached(&large),
            &parse_markdown_cached(&large)
        ));
        assert!(Rc::ptr_eq(&first, &parse_markdown_cached("first row")));
    }

    #[test]
    fn entry_survives_one_rotation_via_the_cold_generation() {
        let first = parse_markdown_cached("doc-first");
        for i in 0..PARSE_CACHE_CAP {
            parse_markdown_cached(&format!("doc-{i}"));
        }
        let again = parse_markdown_cached("doc-first");
        assert!(Rc::ptr_eq(&first, &again));
    }

    #[test]
    fn untouched_entry_evicts_after_two_rotations() {
        let first = parse_markdown_cached("doc-first");
        for i in 0..(2 * PARSE_CACHE_CAP + 1) {
            parse_markdown_cached(&format!("doc-{i}"));
        }
        let again = parse_markdown_cached("doc-first");
        assert!(!Rc::ptr_eq(&first, &again));
        assert_eq!(again.len(), first.len());
    }
}

/// Escaped detail and its matching clipboard value.
pub fn render_detail(label: String, text: String) -> Element {
    rsx! { CodeBlock { lang: Some(label), code: text } }
}

#[cfg(test)]
mod agent_chat_tests {
    use super::agent_chat_target;

    #[test]
    fn internal_links_accept_only_existing_route_identifier_grammar() {
        for id in ["a", "agent-name_2", "8615f87c-ce09-4810-a819-84ab9fb0e4a1"] {
            assert_eq!(agent_chat_target(&format!("#saturn/chat/{id}")), Some(id));
        }
        for href in [
            "#saturn/chat/",
            "#saturn/chat/a/b",
            "#saturn/chat/a?x=1",
            "#saturn/chat/a#x",
            "#saturn/chat/%2f",
            "#saturn/chat/a b",
            "#saturn/chat/α",
            "https://other/#saturn/chat/a",
            "javascript:alert(1)",
        ] {
            assert_eq!(agent_chat_target(href), None, "{href}");
        }
        assert!(agent_chat_target(&format!("#saturn/chat/{}", "a".repeat(129))).is_none());
    }
}

#[cfg(test)]
mod agent_chat_render_tests {
    use super::*;

    fn linked() -> Element {
        let available = use_callback(|id: String| id == "agent-1");
        let navigate = use_callback(|_: String| true);
        use_context_provider(|| AgentChatLinks {
            available,
            navigate,
        });
        render_markdown("[Reviewer](#saturn/chat/agent-1) [Missing](#saturn/chat/not-visible) [Bad](#saturn/chat/a/b) [Docs](https://example.com)")
    }

    #[test]
    fn internal_links_use_guarded_same_tab_navigation_and_unavailable_targets_are_inert() {
        let mut dom = VirtualDom::new(linked);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("href=\"#saturn/chat/agent-1\""), "{html}");
        assert!(
            !html.contains("href=\"#saturn/chat/not-visible\""),
            "{html}"
        );
        assert!(!html.contains("href=\"#saturn/chat/a/b\""), "{html}");
        assert!(html.contains("Missing") && html.contains("Bad"), "{html}");
        // Only the ordinary external link gets a new-tab target.
        assert_eq!(html.matches("target=\"_blank\"").count(), 1, "{html}");
        assert!(html.contains("href=\"https://example.com\""), "{html}");
    }
}
