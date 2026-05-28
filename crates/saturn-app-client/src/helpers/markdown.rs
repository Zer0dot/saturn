//! Markdown string → Dioxus RSX renderer using pulldown-cmark.
//! Parses markdown into an intermediate tree, then renders as native RSX elements.

use dioxus::prelude::*;
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

// ── Intermediate tree types ────────────────────────────────────────

pub enum MdNode {
    Paragraph(Vec<MdInline>),
    Heading(u8, Vec<MdInline>),
    CodeBlock(Option<String>, String),
    BlockQuote(Vec<MdNode>),
    List(bool, Vec<Vec<MdNode>>),
    ThematicBreak,
    /// GFM table. `alignments[i]` is the alignment for column `i`. `header`
    /// is one row of cells; each cell is a vector of inlines. `rows` is the
    /// body — rows × cells × inlines.
    Table {
        alignments: Vec<Alignment>,
        header: Vec<Vec<MdInline>>,
        rows: Vec<Vec<Vec<MdInline>>>,
    },
}

pub enum MdInline {
    Text(String),
    Code(String),
    Strong(Vec<MdInline>),
    Emphasis(Vec<MdInline>),
    Link(String, Vec<MdInline>),
    SoftBreak,
    HardBreak,
}

// ── Parser: pulldown-cmark events → tree ───────────────────────────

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
    /// One header row. Holds cells while they accumulate; on close, moves
    /// them into the parent `Frame::Table.header`.
    TableHead(Vec<Vec<MdInline>>),
    /// One body row.
    TableRow(Vec<Vec<MdInline>>),
    /// One cell. Cell contents are inline-only — pulldown-cmark never emits
    /// nested blocks inside a cell.
    TableCell(Vec<MdInline>),
}

struct TreeBuilder {
    stack: Vec<Frame>,
}

impl TreeBuilder {
    fn new() -> Self {
        Self {
            stack: vec![Frame::Blocks(Vec::new())],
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
            // Ignore HTML, math, footnotes, task list markers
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
            // Unhandled tags (image, etc.) — push a generic block container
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
                    // Push item blocks into parent List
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
            // Discard unhandled closing tags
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
            // Inline outside a paragraph (shouldn't happen often) — ignore
            _ => {}
        }
    }

    fn push_block(&mut self, node: MdNode) {
        match self.stack.last_mut() {
            Some(Frame::Blocks(ref mut v)) | Some(Frame::BlockQuote(ref mut v)) => v.push(node),
            Some(Frame::Item(ref mut v, _)) => v.push(node),
            // Fallback: drop node if nowhere to put it
            _ => {}
        }
    }

    fn finish(mut self) -> Vec<MdNode> {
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

// ── Renderer: tree → RSX ───────────────────────────────────────────

/// Render a markdown string as Dioxus RSX elements.
pub fn render_markdown(input: &str) -> Element {
    let nodes = parse_markdown(input);
    render_blocks(&nodes)
}

fn render_blocks(nodes: &[MdNode]) -> Element {
    rsx! {
        for (i, node) in nodes.iter().enumerate() {
            {render_block(node, i)}
        }
    }
}

fn render_block(node: &MdNode, key: usize) -> Element {
    match node {
        MdNode::Paragraph(inlines) => rsx! {
            p { key: "{key}", class: "mb-2 leading-relaxed",
                {render_inlines(inlines)}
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
                    {render_inlines(inlines)}
                }
            }
        }
        MdNode::CodeBlock(lang, code) => {
            let lang_label = lang.as_deref().unwrap_or("");
            rsx! {
                div { key: "{key}", class: "mb-2 rounded bg-gray-950 border border-gray-700 overflow-hidden",
                    if !lang_label.is_empty() {
                        div { class: "px-2 py-0.5 text-[10px] text-gray-500 border-b border-gray-700 font-mono",
                            "{lang_label}"
                        }
                    }
                    pre { class: "p-2 text-xs font-mono text-gray-300 overflow-x-auto whitespace-pre-wrap",
                        code { "{code}" }
                    }
                }
            }
        }
        MdNode::BlockQuote(children) => rsx! {
            div { key: "{key}", class: "mb-2 pl-3 border-l-2 border-gray-600 text-gray-400 italic",
                {render_blocks(children)}
            }
        },
        MdNode::List(ordered, items) => {
            if *ordered {
                rsx! {
                    ol { key: "{key}", class: "mb-2 pl-4 list-decimal space-y-0.5",
                        for (j, item_blocks) in items.iter().enumerate() {
                            li { key: "{j}", class: "text-gray-300",
                                {render_blocks(item_blocks)}
                            }
                        }
                    }
                }
            } else {
                rsx! {
                    ul { key: "{key}", class: "mb-2 pl-4 list-disc space-y-0.5",
                        for (j, item_blocks) in items.iter().enumerate() {
                            li { key: "{j}", class: "text-gray-300",
                                {render_blocks(item_blocks)}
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
                                        {render_inlines(cell)}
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
                                            {render_inlines(cell)}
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

fn render_inlines(inlines: &[MdInline]) -> Element {
    rsx! {
        for (i, inline) in inlines.iter().enumerate() {
            {render_inline(inline, i)}
        }
    }
}

fn render_inline(inline: &MdInline, key: usize) -> Element {
    match inline {
        MdInline::Text(t) => rsx! { span { key: "{key}", "{t}" } },
        MdInline::Code(c) => rsx! {
            code { key: "{key}", class: "px-1 py-0.5 rounded bg-gray-700 text-pink-300 font-mono text-[0.85em]",
                "{c}"
            }
        },
        MdInline::Strong(children) => rsx! {
            strong { key: "{key}", class: "font-bold text-gray-100",
                {render_inlines(children)}
            }
        },
        MdInline::Emphasis(children) => rsx! {
            em { key: "{key}", class: "italic text-gray-200",
                {render_inlines(children)}
            }
        },
        MdInline::Link(url, children) => {
            let href = url.clone();
            rsx! {
                a {
                    key: "{key}",
                    class: "text-blue-400 hover:text-blue-300 underline",
                    href: "{href}",
                    target: "_blank",
                    rel: "noopener noreferrer",
                    {render_inlines(children)}
                }
            }
        }
        MdInline::SoftBreak => rsx! { " " },
        MdInline::HardBreak => rsx! { br { key: "{key}" } },
    }
}
