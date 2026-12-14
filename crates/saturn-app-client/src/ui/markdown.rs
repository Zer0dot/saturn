//! Markdown → Dioxus RSX via pulldown-cmark and an intermediate tree.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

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
    /// Top-level or nested block container.
    Blocks(Vec<MdNode>),
    Paragraph(Vec<MdInline>),
    Heading(u8, Vec<MdInline>),
    CodeBlock(Option<String>, String),
    BlockQuote(Vec<MdNode>),
    /// ordered?, items collected so far
    List(bool, Vec<Vec<MdNode>>),
    /// A single list item: blocks + loose inlines (for tight lists).
    Item(Vec<MdNode>, Vec<MdInline>),
    Emphasis(Vec<MdInline>),
    Strong(Vec<MdInline>),
    Link(String, Vec<MdInline>),
    Table {
        alignments: Vec<Alignment>,
        header: Vec<Vec<MdInline>>,
        rows: Vec<Vec<Vec<MdInline>>>,
    },
    /// One header row; on close, cells move into the parent `Frame::Table.header`.
    TableHead(Vec<Vec<MdInline>>),
    /// One body row.
    TableRow(Vec<Vec<MdInline>>),
    /// One cell; inline-only — pulldown-cmark never emits blocks inside a cell.
    TableCell(Vec<MdInline>),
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
            Event::End(tag) => self.close_tag(tag),
            Event::Text(t) => {
                let text = t.to_string();
                if let Some(Frame::CodeBlock(_, ref mut code)) = self.stack.last_mut() {
                    code.push_str(&text);
                } else {
                    self.push_inline(MdInline::Text(text));
                }
            }
            Event::Code(c) => self.push_inline(MdInline::Code(c.to_string())),
            Event::SoftBreak => {
                if let Some(Frame::CodeBlock(_, ref mut code)) = self.stack.last_mut() {
                    code.push('\n');
                } else {
                    self.push_inline(MdInline::SoftBreak);
                }
            }
            Event::HardBreak => self.push_inline(MdInline::HardBreak),
            Event::Rule => self.push_block(MdNode::ThematicBreak),
            Event::Html(h) => self.push_block_html(&h),
            Event::InlineHtml(h) => self.push_inline_html(&h),
            _ => {}
        }
    }

    fn open_tag(&mut self, tag: Tag) {
        let frame = match tag {
            Tag::Paragraph => Frame::Paragraph(Vec::new()),
            Tag::Heading { level, .. } => Frame::Heading(level_to_u8(level), Vec::new()),
            Tag::CodeBlock(kind) => Frame::CodeBlock(extract_lang(&kind), String::new()),
            Tag::BlockQuote(_) => Frame::BlockQuote(Vec::new()),
            Tag::List(start) => Frame::List(start.is_some(), Vec::new()),
            Tag::Item => Frame::Item(Vec::new(), Vec::new()),
            Tag::Emphasis => Frame::Emphasis(Vec::new()),
            Tag::Strong => Frame::Strong(Vec::new()),
            Tag::Link { dest_url, .. } => Frame::Link(dest_url.to_string(), Vec::new()),
            Tag::Table(alignments) => Frame::Table {
                alignments,
                header: Vec::new(),
                rows: Vec::new(),
            },
            Tag::TableHead => Frame::TableHead(Vec::new()),
            Tag::TableRow => Frame::TableRow(Vec::new()),
            Tag::TableCell => Frame::TableCell(Vec::new()),
            // Unhandled tags (image, html block) get a generic block container.
            _ => Frame::Blocks(Vec::new()),
        };
        self.stack.push(frame);
    }

    fn close_tag(&mut self, tag: TagEnd) {
        let frame = match self.stack.pop() {
            Some(f) => f,
            None => return,
        };

        match tag {
            TagEnd::Paragraph => {
                if let Frame::Paragraph(inlines) = frame {
                    self.push_block(MdNode::Paragraph(inlines));
                }
            }
            TagEnd::Heading(_) => {
                if let Frame::Heading(level, inlines) = frame {
                    self.push_block(MdNode::Heading(level, inlines));
                }
            }
            TagEnd::CodeBlock => {
                if let Frame::CodeBlock(lang, code) = frame {
                    self.push_block(MdNode::CodeBlock(lang, code));
                }
            }
            TagEnd::BlockQuote(_) => {
                if let Frame::BlockQuote(children) = frame {
                    self.push_block(MdNode::BlockQuote(children));
                }
            }
            TagEnd::List(_) => {
                if let Frame::List(ordered, items) = frame {
                    self.push_block(MdNode::List(ordered, items));
                }
            }
            TagEnd::Item => {
                if let Frame::Item(mut blocks, inlines) = frame {
                    // Tight list items have no Paragraph wrapper — synthesize one
                    if !inlines.is_empty() {
                        blocks.insert(0, MdNode::Paragraph(inlines));
                    }
                    if let Some(Frame::List(_, ref mut items)) = self.stack.last_mut() {
                        items.push(blocks);
                    }
                }
            }
            TagEnd::Emphasis => {
                if let Frame::Emphasis(inlines) = frame {
                    self.push_inline(MdInline::Emphasis(inlines));
                }
            }
            TagEnd::Strong => {
                if let Frame::Strong(inlines) = frame {
                    self.push_inline(MdInline::Strong(inlines));
                }
            }
            TagEnd::Link => {
                if let Frame::Link(url, inlines) = frame {
                    self.push_inline(MdInline::Link(url, inlines));
                }
            }
            TagEnd::Table => {
                if let Frame::Table {
                    alignments,
                    header,
                    rows,
                } = frame
                {
                    self.push_block(MdNode::Table {
                        alignments,
                        header,
                        rows,
                    });
                }
            }
            TagEnd::TableHead => {
                if let Frame::TableHead(cells) = frame {
                    if let Some(Frame::Table { header, .. }) = self.stack.last_mut() {
                        *header = cells;
                    }
                }
            }
            TagEnd::TableRow => {
                if let Frame::TableRow(cells) = frame {
                    if let Some(Frame::Table { rows, .. }) = self.stack.last_mut() {
                        rows.push(cells);
                    }
                }
            }
            TagEnd::TableCell => {
                if let Frame::TableCell(inlines) = frame {
                    match self.stack.last_mut() {
                        Some(Frame::TableHead(cells)) | Some(Frame::TableRow(cells)) => {
                            cells.push(inlines);
                        }
                        _ => {}
                    }
                }
            }
            _ => {
                if let Frame::Blocks(nodes) = frame {
                    for node in nodes {
                        self.push_block(node);
                    }
                }
            }
        }
    }

    fn push_inline(&mut self, inline: MdInline) {
        match self.stack.last_mut() {
            Some(Frame::Paragraph(ref mut v))
            | Some(Frame::Heading(_, ref mut v))
            | Some(Frame::Emphasis(ref mut v))
            | Some(Frame::Strong(ref mut v))
            | Some(Frame::Link(_, ref mut v))
            | Some(Frame::TableCell(ref mut v)) => v.push(inline),
            Some(Frame::Item(_, ref mut inlines)) => inlines.push(inline),
            _ => {}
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
    fn push_block_html(&mut self, raw: &str) {
        let text = self.strip_comments(raw);
        self.emit_block_html(&text);
    }

    fn emit_block_html(&mut self, raw: &str) {
        let text = raw.trim_end_matches('\n');
        if text.trim().is_empty() {
            return;
        }
        let target = match self.stack.last_mut() {
            Some(Frame::Blocks(ref mut v)) | Some(Frame::BlockQuote(ref mut v)) => v,
            Some(Frame::Item(ref mut v, _)) => v,
            _ => return,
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

    fn push_block(&mut self, node: MdNode) {
        match self.stack.last_mut() {
            Some(Frame::Blocks(ref mut v)) | Some(Frame::BlockQuote(ref mut v)) => v.push(node),
            Some(Frame::Item(ref mut v, _)) => v.push(node),
            _ => {}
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

fn level_to_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn extract_lang(kind: &CodeBlockKind) -> Option<String> {
    match kind {
        CodeBlockKind::Fenced(lang) => {
            let lang = lang.trim();
            if lang.is_empty() {
                None
            } else {
                Some(lang.to_string())
            }
        }
        CodeBlockKind::Indented => None,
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
            if *ordered {
                rsx! {
                    ol { key: "{key}", class: "mb-2 pl-4 list-decimal space-y-0.5",
                        for (j, item_blocks) in items.iter().enumerate() {
                            li { key: "{j}", class: "text-gray-300",
                                {render_blocks(item_blocks, text)}
                            }
                        }
                    }
                }
            } else {
                rsx! {
                    ul { key: "{key}", class: "mb-2 pl-4 list-disc space-y-0.5",
                        for (j, item_blocks) in items.iter().enumerate() {
                            li { key: "{j}", class: "text-gray-300",
                                {render_blocks(item_blocks, text)}
                            }
                        }
                    }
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
        } => {
            let header_cells: Vec<(usize, &'static str, &Vec<MdInline>)> = header
                .iter()
                .enumerate()
                .map(|(i, cell)| (i, alignment_class(alignments.get(i).copied()), cell))
                .collect();
            let body_rows: Vec<Vec<(usize, &'static str, &Vec<MdInline>)>> = rows
                .iter()
                .map(|row| {
                    row.iter()
                        .enumerate()
                        .map(|(i, cell)| (i, alignment_class(alignments.get(i).copied()), cell))
                        .collect()
                })
                .collect();
            rsx! {
                div { key: "{key}", class: "mb-2 overflow-x-auto",
                    table { class: "min-w-full text-xs border border-gray-700 border-collapse",
                        thead { class: "bg-gray-800",
                            tr {
                                for (j, align_class, cell) in header_cells {
                                    th {
                                        key: "{j}",
                                        class: "px-2 py-1 border border-gray-700 font-semibold text-gray-200 {align_class}",
                                        {render_inlines(cell, text)}
                                    }
                                }
                            }
                        }
                        tbody {
                            for (ri, row) in body_rows.into_iter().enumerate() {
                                tr { key: "{ri}",
                                    for (ci, align_class, cell) in row {
                                        td {
                                            key: "{ci}",
                                            class: "px-2 py-1 border border-gray-700 text-gray-300 {align_class}",
                                            {render_inlines(cell, text)}
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn alignment_class(alignment: Option<Alignment>) -> &'static str {
    match alignment.unwrap_or(Alignment::None) {
        Alignment::Left | Alignment::None => "text-left",
        Alignment::Center => "text-center",
        Alignment::Right => "text-right",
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
    fn safe_links_render_as_anchors() {
        let html = render("[docs](https://example.com/x)");
        assert!(html.contains("href=\"https://example.com/x\""), "{html}");
    }

    // pulldown-cmark entity-decodes destinations before we see them, so the
    // sanitizer must run on the decoded form.
    #[test]
    fn entity_encoded_scheme_is_still_rejected() {
        let html = render("[click me](&#106;avascript:alert&lpar;1&rpar;)");
        assert!(!html.contains("<a"), "{html}");
        assert!(!html.contains("javascript:"), "{html}");
    }

    // Escaped, so the source shows and no markup reaches the DOM.
    #[test]
    fn html_shaped_text_survives_as_escaped_text() {
        let html = render("Delete <all-branches> or <stale-only>?");
        assert!(html.contains("&#60;all-branches&#62;"), "{html}");
        assert!(html.contains("&#60;stale-only&#62;"), "{html}");
        assert!(!html.contains("<all-branches>"), "{html}");
    }

    #[test]
    fn block_level_html_survives_as_escaped_text() {
        let html = render("<div>pick one</div>");
        assert!(html.contains("&#60;div&#62;pick one"), "{html}");
        assert!(!html.contains("<div>"), "{html}");
    }

    // One preformatted node for the whole block, not a paragraph per line.
    #[test]
    fn multi_line_html_block_renders_as_one_node() {
        let html = render("<div>\n  <span>one</span>\n</div>");
        assert_eq!(html.matches("whitespace-pre-wrap").count(), 1, "{html}");
        assert!(html.contains("&#60;span&#62;one"), "{html}");
    }

    #[test]
    fn br_becomes_a_line_break() {
        for source in ["one<br>two", "one<br/>two", "one<br />two", "one<BR >two"] {
            let html = render(source);
            assert!(html.contains("<br"), "{source}: {html}");
            assert!(!html.contains("&#60;br"), "{source}: {html}");
        }
    }

    // An unclosed comment swallows the rest of the document in CommonMark; the
    // text still has to reach the reader, mid-stream included.
    #[test]
    fn an_unterminated_comment_keeps_its_text() {
        let html = render("<!-- start\n\nvisible after");
        assert!(html.contains("&#60;!-- start"), "{html}");
        assert!(html.contains("visible after"), "{html}");
    }

    // A closed comment leaves nothing behind for the next one to carry.
    #[test]
    fn a_closed_comment_does_not_prefix_a_later_unterminated_one() {
        let html = render("<!-- one -->\n\ntext\n\n<!-- two");
        assert!(!html.contains("one"), "{html}");
        assert!(html.contains("&#60;!-- two"), "{html}");
        assert_eq!(html.matches("&#60;!--").count(), 1, "{html}");
    }

    #[test]
    fn comments_never_render() {
        let inline = render("Deploy <!-- internal note --> now?");
        assert!(!inline.contains("internal note"), "{inline}");
        assert!(inline.contains("Deploy"), "{inline}");
        assert!(inline.contains("now?"), "{inline}");

        let multi_line = render("<!-- line one\nline two -->\n\nvisible");
        assert!(!multi_line.contains("line one"), "{multi_line}");
        assert!(!multi_line.contains("line two"), "{multi_line}");
        assert!(multi_line.contains("visible"), "{multi_line}");
    }

    // Alt text belongs to the image, so it must not leak out as a sibling block.
    #[test]
    fn image_alt_text_stays_out_of_the_document() {
        let html = render("- text ![altbody <x> b](u) more");
        assert!(!html.contains("altbody"), "{html}");
        assert!(!html.contains("&#60;x&#62;"), "{html}");
        assert!(html.contains("text"), "{html}");
        assert!(html.contains("more"), "{html}");
    }

    #[test]
    fn unsafe_links_render_as_inert_text() {
        let html = render("[click me](javascript:alert(1))");
        assert!(!html.contains("<a"), "{html}");
        assert!(!html.contains("javascript:"), "{html}");
        assert!(html.contains("click me"), "{html}");
    }
}

#[cfg(test)]
mod href_tests {
    use super::*;

    #[test]
    fn ordinary_targets_stay_linked() {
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
    }

    #[test]
    fn script_bearing_schemes_are_rejected() {
        for url in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "data:text/html;base64,PHNjcmlwdD4=",
            "vbscript:msgbox(1)",
            "file:///etc/passwd",
        ] {
            assert!(!is_safe_href(url), "{url}");
        }
    }

    // Browsers ignore whitespace/control chars inside a scheme, so `java\nscript:`
    // navigates; default-deny rejects it without normalizing first.
    #[test]
    fn whitespace_smuggled_schemes_are_rejected() {
        assert!(!is_safe_href("java\nscript:alert(1)"));
        assert!(!is_safe_href("  javascript\t:alert(1)"));
        assert!(!is_safe_href("java\u{0}script:alert(1)"));
    }
}

#[cfg(test)]
mod plain_tests {
    use super::*;

    #[test]
    fn inline_markers_are_dropped_and_text_kept() {
        assert_eq!(
            markdown_to_plain("**Deploy** the `edge` app to *Fly*?"),
            "Deploy the edge app to Fly?"
        );
    }

    #[test]
    fn link_keeps_its_label_not_its_url() {
        assert_eq!(
            markdown_to_plain("See [the runbook](https://example.com/runbook)"),
            "See the runbook"
        );
    }

    // Chips label block-HTML questions from the same source text.
    #[test]
    fn html_block_source_reaches_plain_text() {
        assert_eq!(
            markdown_to_plain("<section>\npick one\n</section>"),
            "<section> pick one </section>"
        );
    }

    #[test]
    fn html_shaped_words_are_kept() {
        assert_eq!(
            markdown_to_plain("Delete <all-branches> or <stale-only>?"),
            "Delete <all-branches> or <stale-only>?"
        );
    }

    #[test]
    fn blocks_and_list_items_join_on_one_line() {
        assert_eq!(
            markdown_to_plain("## Pick one\n\n- alpha\n- beta\n"),
            "Pick one alpha beta"
        );
    }

    #[test]
    fn code_blocks_and_quotes_keep_their_text() {
        assert_eq!(
            markdown_to_plain("> quoted ask\n\n```sh\ncargo test\n```"),
            "quoted ask cargo test"
        );
    }

    #[test]
    fn table_cells_and_rules_flatten() {
        assert_eq!(
            markdown_to_plain("| a | b |\n| - | - |\n| 1 | 2 |\n\n---\n"),
            "a b 1 2"
        );
    }

    #[test]
    fn breaks_and_runs_of_whitespace_collapse() {
        assert_eq!(
            markdown_to_plain("one\ntwo   three  \nfour"),
            "one two three four"
        );
    }
}

#[cfg(test)]
mod parse_cache_tests {
    use super::*;

    // Test threads get their own thread_local cache — no cross-test bleed.
    #[test]
    fn same_input_returns_the_cached_tree() {
        let a = parse_markdown_cached("# hi\n\nsame **doc**");
        let b = parse_markdown_cached("# hi\n\nsame **doc**");
        assert!(Rc::ptr_eq(&a, &b));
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
    fn distinct_inputs_parse_to_distinct_trees() {
        let a = parse_markdown_cached("one");
        let b = parse_markdown_cached("two");
        assert!(!Rc::ptr_eq(&a, &b));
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
