//! What the XML based readers (GPX, TCX) have in common.

use std::borrow::Cow;
use std::io::{self, BufRead, Read};

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// How deep elements can nest before a file is given up on.
///
/// Real GPX and TCX files are about ten levels deep. The XML reader remembers
/// the name of every open element, so without a limit a small (or gzipped)
/// file of nothing but opening tags costs several times its size in memory.
pub const MAX_DEPTH: usize = 1024;

/// Longest free text element we'll read. Past this it's not a name or a
/// description, something is wrong with the file.
pub const MAX_FREE_TEXT: usize = 1 << 20;

/// A reader which bytes can be handed back to, to be read again.
///
/// Free text is read behind the XML reader's back (see [`read_free_text`]).
/// Handing the closing tag back afterwards is what keeps the XML reader's idea
/// of which elements are open in step with the file.
pub struct Pushback<R> {
    inner: R,
    pending: Vec<u8>,
    pos: usize,
}

impl<R> Pushback<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            pending: Vec::new(),
            pos: 0,
        }
    }

    /// Queue `bytes` to be read before anything else.
    fn unread(&mut self, bytes: &[u8]) {
        self.pending.drain(..self.pos);
        self.pos = 0;
        self.pending.splice(0..0, bytes.iter().copied());
    }
}

impl<R: BufRead> Read for Pushback<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let n = available.len().min(out.len());
        out[..n].copy_from_slice(&available[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl<R: BufRead> BufRead for Pushback<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos < self.pending.len() {
            Ok(&self.pending[self.pos..])
        } else {
            self.inner.fill_buf()
        }
    }

    fn consume(&mut self, amt: usize) {
        if self.pos < self.pending.len() {
            self.pos = (self.pos + amt).min(self.pending.len());
            if self.pos == self.pending.len() {
                self.pending.clear();
                self.pos = 0;
            }
        } else {
            self.inner.consume(amt);
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum FreeText {
    /// The closing tag was found; the buffer holds the raw content.
    Closed,
    /// Ran into a tag which no free text contains (see `is_structure`), so the
    /// element was never closed.
    Unclosed,
    TooLong,
    Eof,
}

/// Read the content of the free text element `name` straight from the
/// underlying reader, up to its closing tag, without treating any of it as
/// XML. Call this right after the XML reader returns the start tag.
///
/// Exporters write user-typed text into names, descriptions, and notes
/// without escaping it (`R&R`, `I <3 this`, `<angryface>`), which isn't XML
/// and which no XML parser can be configured to accept.
///
/// `is_structure` is given the local name of each tag found in the text. A
/// tag it returns true for can't be part of any real name or description, so
/// the closing tag must be missing: reading stops there, before the text
/// swallows the rest of the file.
///
/// Unless the file ended, a closing tag for `name` is the next thing the XML
/// reader will see, followed in the [`FreeText::Unclosed`] case by the tag
/// which stopped the text.
pub fn read_free_text<R: BufRead>(
    reader: &mut Pushback<R>,
    name: &[u8],
    out: &mut Vec<u8>,
    is_structure: fn(&[u8]) -> bool,
) -> io::Result<FreeText> {
    out.clear();

    let (result, replay) = loop {
        let start = out.len();
        let limit = (MAX_FREE_TEXT - start) as u64;
        reader.by_ref().take(limit).read_until(b'>', out)?;

        let chunk = &out[start..];
        if !chunk.ends_with(b">") {
            match out.len() {
                MAX_FREE_TEXT.. => break (FreeText::TooLong, Vec::new()),
                _ => return Ok(FreeText::Eof),
            }
        }

        // The chunk ends with some `<...>`, or with a `>` the user typed.
        let Some(lt) = chunk.iter().rposition(|&b| b == b'<') else {
            continue;
        };
        let tag = &chunk[lt + 1..chunk.len() - 1];
        let (closing, tag) = match tag.strip_prefix(b"/") {
            Some(tag) => (true, tag),
            None => (false, tag),
        };

        if closing && tag == name {
            out.truncate(start + lt);
            break (FreeText::Closed, Vec::new());
        }

        let end = tag
            .iter()
            .position(|b| b.is_ascii_whitespace() || *b == b'/')
            .unwrap_or(tag.len());
        let local = tag[..end].rsplit(|&b| b == b':').next().unwrap_or_default();
        if is_structure(local) {
            break (FreeText::Unclosed, chunk[lt..].to_vec());
        }
    };

    let mut unread = Vec::with_capacity(name.len() + 3 + replay.len());
    unread.extend_from_slice(b"</");
    unread.extend_from_slice(name);
    unread.push(b'>');
    unread.extend_from_slice(&replay);
    reader.unread(&unread);

    Ok(result)
}

/// Turn raw free text into a string, resolving the entities which are there
/// and keeping everything else exactly as typed.
pub fn unescape_free_text(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let text = text.trim();

    let cdata = text
        .strip_prefix("<![CDATA[")
        .and_then(|t| t.strip_suffix("]]>"));
    let text = match cdata {
        Some(cdata) => cdata.trim().to_owned(),
        None => {
            let mut out = String::with_capacity(text.len());
            let mut rest = text;
            while let Some(amp) = rest.find('&') {
                out.push_str(&rest[..amp]);
                rest = &rest[amp + 1..];

                match rest
                    .split_once(';')
                    .and_then(|(entity, after)| Some((resolve_entity(entity)?, after)))
                {
                    Some((resolved, after)) => {
                        out.push_str(&resolved);
                        rest = after;
                    }
                    // A bare `&`, or an entity we don't know (`R&B;`).
                    None => out.push('&'),
                }
            }
            out.push_str(rest);
            out
        }
    };

    (!text.is_empty()).then_some(text)
}

/// Resolve the name of an entity reference (`amp`, `#38`, `#x26`). Only the
/// five entities XML predefines and character references are known: nothing
/// declared in a DOCTYPE is ever expanded.
pub fn resolve_entity(entity: &str) -> Option<Cow<'static, str>> {
    if let Some(number) = entity.strip_prefix('#') {
        let code = match number.strip_prefix('x') {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return Some(Cow::Owned(char::from_u32(code)?.to_string()));
    }

    quick_xml::escape::resolve_xml_entity(entity).map(Cow::Borrowed)
}

pub fn parse_time(bytes: &[u8]) -> Option<OffsetDateTime> {
    let text = str::from_utf8(bytes).ok()?.trim();
    OffsetDateTime::parse(text, &Rfc3339)
        // Some writers leave the offset off, the spec says UTC.
        .or_else(|_| OffsetDateTime::parse(&format!("{text}Z"), &Rfc3339))
        .ok()
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use super::*;

    fn never(_: &[u8]) -> bool {
        false
    }

    fn is_stop(tag: &[u8]) -> bool {
        tag == b"stop"
    }

    /// Read free text from `input`, then everything which is left to read.
    fn free_text(input: &str, is_structure: fn(&[u8]) -> bool) -> (FreeText, String, String) {
        // A tiny buffer, so tags straddle the reads.
        let mut reader = Pushback::new(BufReader::with_capacity(3, input.as_bytes()));
        let mut out = Vec::new();
        let result = read_free_text(&mut reader, b"n:name", &mut out, is_structure).unwrap();

        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        (result, String::from_utf8(out).unwrap(), rest)
    }

    #[test]
    fn closing_tag_is_handed_back() {
        let (result, text, rest) = free_text("a <b> & c</n:name><next/>", never);
        assert_eq!(result, FreeText::Closed);
        assert_eq!(text, "a <b> & c");
        assert_eq!(rest, "</n:name><next/>");
    }

    #[test]
    fn structure_tag_is_handed_back_after_a_closing_tag() {
        let (result, _, rest) = free_text(r#"oops<x:stop at="1">more"#, is_stop);
        assert_eq!(result, FreeText::Unclosed);
        assert_eq!(rest, r#"</n:name><x:stop at="1">more"#);
    }

    #[test]
    fn end_of_file_hands_nothing_back() {
        let (result, _, rest) = free_text("never closed", never);
        assert_eq!(result, FreeText::Eof);
        assert_eq!(rest, "");
    }

    #[test]
    fn pushback_reads_pending_bytes_first() {
        let mut reader = Pushback::new("def".as_bytes());
        reader.unread(b"bc");
        reader.consume(1);
        reader.unread(b"a");

        let mut all = String::new();
        reader.read_to_string(&mut all).unwrap();
        assert_eq!(all, "acdef");
    }

    #[test]
    fn times_without_an_offset_are_utc() {
        let with = parse_time(b" 2020-01-02T03:04:05Z ").unwrap();
        assert_eq!(parse_time(b"2020-01-02T03:04:05"), Some(with));
        assert_eq!(
            parse_time(b"2020-01-02T04:04:05.5+01:00").map(|t| t.unix_timestamp()),
            Some(with.unix_timestamp())
        );
        assert_eq!(parse_time(b"yesterday"), None);
        assert_eq!(parse_time(b"\xff\xfe"), None);
    }
}
