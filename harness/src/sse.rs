//! Incremental SSE framing for the runtime's `/events` stream.

use anyhow::{bail, Result};

/// A single frame can't plausibly exceed this; past it the stream is either
/// malformed or never sending a blank line, and buffering forever is worse
/// than failing.
const MAX_BUFFERED: usize = 8 * 1024 * 1024;

/// One `event:` / `data:` frame off the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub name: String,
    pub data: String,
}

/// Accumulates bytes and yields whole frames. Bytes, not `&str`: a multi-byte
/// character split across two reads would be mangled by a per-chunk
/// lossy decode.
#[derive(Default)]
pub struct Parser {
    buf: Vec<u8>,
    /// Where the last unsuccessful separator scan reached, so a long frame
    /// isn't rescanned from 0 on every chunk.
    scanned: usize,
}

impl Parser {
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Frame>> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        loop {
            let Some((at, len)) = find_separator(&self.buf, self.scanned) else {
                // Keep one separator's worth of overlap so a split "\r\n\r\n"
                // is still found once the rest arrives.
                self.scanned = self.buf.len().saturating_sub(3);
                break;
            };
            let block: Vec<u8> = self.buf.drain(..at + len).collect();
            self.scanned = 0;
            if let Some(frame) = parse_block(&String::from_utf8_lossy(&block)) {
                out.push(frame);
            }
        }
        if self.buf.len() > MAX_BUFFERED {
            bail!(
                "SSE frame exceeded {MAX_BUFFERED} bytes with no terminator; stream is malformed"
            );
        }
        Ok(out)
    }
}

/// Frames end at a blank line: `\n\n` from the runtime, `\r\n\r\n` per the spec.
fn find_separator(buf: &[u8], from: usize) -> Option<(usize, usize)> {
    let lf = buf[from..]
        .windows(2)
        .position(|w| w == b"\n\n")
        .map(|i| (from + i, 2));
    let crlf = buf[from..]
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (from + i, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

/// `None` for keep-alive comments and any block carrying no `data:`.
fn parse_block(block: &str) -> Option<Frame> {
    let mut name = String::new();
    let mut data: Vec<&str> = Vec::new();
    for line in block.lines() {
        // A `:`-leading line is a comment; keep-alives use one.
        if line.starts_with(':') || line.is_empty() {
            continue;
        }
        match line.split_once(':') {
            Some(("event", v)) => name = v.trim().to_string(),
            Some(("data", v)) => data.push(v.strip_prefix(' ').unwrap_or(v)),
            _ => {}
        }
    }
    if data.is_empty() {
        return None;
    }
    Some(Frame {
        name: if name.is_empty() {
            "message".to_string()
        } else {
            name
        },
        data: data.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(p: &mut Parser, s: &str) -> Vec<Frame> {
        p.push(s.as_bytes()).unwrap()
    }

    #[test]
    fn a_whole_frame_parses() {
        let mut p = Parser::default();
        let frames = push(&mut p, "event: agent.spawned\ndata: {\"id\":\"a\"}\n\n");
        assert_eq!(
            frames,
            vec![Frame {
                name: "agent.spawned".into(),
                data: "{\"id\":\"a\"}".into()
            }]
        );
    }

    #[test]
    fn a_reset_frame_parses_beside_a_keep_alive() {
        let mut p = Parser::default();
        let data = r#"{"type":"stream_reset","connection_id":"c1","reason":"connected"}"#;
        let frames = push(
            &mut p,
            &format!("event: stream.reset\ndata: {data}\n\n:\n\n"),
        );
        assert_eq!(
            frames,
            vec![Frame {
                name: "stream.reset".into(),
                data: data.into()
            }]
        );
    }

    /// Chunk boundaries are wherever the network puts them, not on frames.
    #[test]
    fn a_frame_split_across_chunks_is_held_until_complete() {
        let mut p = Parser::default();
        assert!(push(&mut p, "event: agent.spa").is_empty());
        assert!(push(&mut p, "wned\ndata: {\"id\"").is_empty());
        let frames = push(&mut p, ":\"a\"}\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].name, "agent.spawned");
    }

    /// A per-chunk lossy decode would replace the split character with U+FFFD.
    #[test]
    fn a_multibyte_char_split_across_chunks_survives() {
        let mut p = Parser::default();
        let arrow = "→".as_bytes();
        assert!(p.push(b"event: x\ndata: a").unwrap().is_empty());
        assert!(p.push(&arrow[..1]).unwrap().is_empty());
        let frames = p.push(&[&arrow[1..], b"b\n\n"].concat()).unwrap();
        assert_eq!(frames[0].data, "a→b");
    }

    #[test]
    fn several_frames_in_one_chunk_all_come_out() {
        let mut p = Parser::default();
        let frames = push(&mut p, "event: a\ndata: 1\n\nevent: b\ndata: 2\n\n");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].name, "b");
    }

    #[test]
    fn crlf_framing_parses_too() {
        let mut p = Parser::default();
        let frames = push(&mut p, "event: a\r\ndata: 1\r\n\r\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].name, "a");
        assert_eq!(frames[0].data, "1");
    }

    #[test]
    fn a_separator_split_across_chunks_is_still_found() {
        let mut p = Parser::default();
        assert!(push(&mut p, "event: a\r\ndata: 1\r").is_empty());
        assert_eq!(push(&mut p, "\n\r\n").len(), 1);
    }

    #[test]
    fn keep_alive_comments_are_not_events() {
        let mut p = Parser::default();
        assert!(push(&mut p, ":\n\n").is_empty());
        assert!(push(&mut p, ": keep-alive\n\n").is_empty());
    }

    #[test]
    fn id_and_retry_fields_are_ignored_without_dropping_the_frame() {
        let mut p = Parser::default();
        let frames = push(&mut p, "id: 7\nretry: 100\nevent: a\ndata: 1\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "1");
    }

    #[test]
    fn a_multiline_data_field_is_rejoined() {
        let mut p = Parser::default();
        let frames = push(&mut p, "event: x\ndata: one\ndata: two\n\n");
        assert_eq!(frames[0].data, "one\ntwo");
    }

    #[test]
    fn a_dataless_block_yields_nothing() {
        let mut p = Parser::default();
        assert!(push(&mut p, "event: x\n\n").is_empty());
    }

    /// An endless frame must fail rather than buffer until the timeout.
    #[test]
    fn an_unterminated_frame_is_bounded() {
        let mut p = Parser::default();
        let chunk = vec![b'x'; 1024 * 1024];
        let mut err = None;
        for _ in 0..16 {
            if let Err(e) = p.push(&chunk) {
                err = Some(e);
                break;
            }
        }
        assert!(err.is_some(), "unbounded buffering");
    }
}
