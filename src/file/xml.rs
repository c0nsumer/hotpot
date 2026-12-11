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

/// A reader which turns UTF-16 into UTF-8, and leaves anything else alone.
///
/// The XML reader works on bytes and expects something ASCII compatible.
/// That covers UTF-8 and the single byte encodings as far as finding the
/// elements and reading the numbers in them goes, but not UTF-16, which some
/// Windows software writes. Only UTF-16 with a byte order mark is recognized.
pub struct Utf8<R> {
    inner: R,
    encoding: Option<Encoding>,
    /// Decoded bytes not read yet, from `pos` on.
    out: Vec<u8>,
    pos: usize,
    /// The first byte of a code unit which was split between two reads.
    half_unit: Option<u8>,
    /// The first half of a surrogate pair, waiting for the second.
    high_surrogate: Option<u16>,
}

#[derive(Clone, Copy)]
enum Encoding {
    AsIs,
    Utf16 { big_endian: bool },
}

impl<R: BufRead> Utf8<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            encoding: None,
            out: Vec::new(),
            pos: 0,
            half_unit: None,
            high_surrogate: None,
        }
    }

    /// Look for a byte order mark at the start of the input.
    fn sniff(&mut self) -> io::Result<Encoding> {
        // The two bytes can come from separate reads, so take them out of the
        // input and put back (in `out`) what turns out not to be a mark.
        let mut bom = [0; 2];
        let mut len = 0;
        while len < 2 {
            match self.inner.fill_buf()?.first() {
                Some(&byte) => bom[len] = byte,
                None => break,
            }
            self.inner.consume(1);
            len += 1;
        }

        Ok(match bom[..len] {
            [0xFF, 0xFE] => Encoding::Utf16 { big_endian: false },
            [0xFE, 0xFF] => Encoding::Utf16 { big_endian: true },
            _ => {
                self.out.extend_from_slice(&bom[..len]);
                Encoding::AsIs
            }
        })
    }

    /// Decode the next chunk of UTF-16 into `out`. Leaves `out` empty only at
    /// the end of the input.
    fn decode_utf16(&mut self, big_endian: bool) -> io::Result<()> {
        self.out.clear();
        self.pos = 0;

        while self.out.is_empty() {
            let chunk = self.inner.fill_buf()?;
            let len = chunk.len();

            if chunk.is_empty() {
                // Half a code unit or half a surrogate pair is left over.
                let half_unit = self.half_unit.take().is_some();
                let half_pair = self.high_surrogate.take().is_some();
                if half_unit || half_pair {
                    self.push_char(char::REPLACEMENT_CHARACTER);
                }
                return Ok(());
            }

            let mut units = Vec::with_capacity(len / 2 + 1);
            let mut bytes = chunk.iter().copied();
            let mut first = self.half_unit.take();
            while let Some(a) = first.take().or_else(|| bytes.next()) {
                let Some(b) = bytes.next() else {
                    self.half_unit = Some(a);
                    break;
                };
                units.push(match big_endian {
                    true => u16::from_be_bytes([a, b]),
                    false => u16::from_le_bytes([a, b]),
                });
            }
            self.inner.consume(len);
            if units.is_empty() {
                continue;
            }

            // A surrogate pair can be split between two chunks as well.
            let pending = self.high_surrogate.take();
            if units.last().is_some_and(|u| (0xD800..0xDC00).contains(u)) {
                self.high_surrogate = units.pop();
            }
            for c in char::decode_utf16(pending.into_iter().chain(units)) {
                self.push_char(c.unwrap_or(char::REPLACEMENT_CHARACTER));
            }
        }

        Ok(())
    }

    fn push_char(&mut self, c: char) {
        self.out
            .extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
    }
}

impl<R: BufRead> Read for Utf8<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let n = available.len().min(out.len());
        out[..n].copy_from_slice(&available[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl<R: BufRead> BufRead for Utf8<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        let encoding = match self.encoding {
            Some(encoding) => encoding,
            None => {
                let encoding = self.sniff()?;
                self.encoding = Some(encoding);
                encoding
            }
        };

        if self.pos < self.out.len() {
            return Ok(&self.out[self.pos..]);
        }

        match encoding {
            Encoding::AsIs => self.inner.fill_buf(),
            Encoding::Utf16 { big_endian } => {
                self.decode_utf16(big_endian)?;
                Ok(&self.out)
            }
        }
    }

    fn consume(&mut self, amt: usize) {
        if self.pos < self.out.len() {
            self.pos = (self.pos + amt).min(self.out.len());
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
    if let Ok(time) = OffsetDateTime::parse(text, &Rfc3339) {
        return Some(time);
    }

    // An offset written without the colon: `+0100`.
    let offset_start = text.len().checked_sub(5).filter(|&i| {
        let offset = &text.as_bytes()[i..];
        matches!(offset[0], b'+' | b'-') && offset[1..].iter().all(u8::is_ascii_digit)
    });
    let fixed = match offset_start {
        Some(i) => format!("{}:{}", &text[..i + 3], &text[i + 3..]),
        // Some writers leave the offset off, the spec says UTC.
        None => format!("{text}Z"),
    };

    OffsetDateTime::parse(&fixed, &Rfc3339).ok()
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

    fn transcode(input: &[u8], buffer: usize) -> String {
        let mut out = String::new();
        Utf8::new(BufReader::with_capacity(buffer, input))
            .read_to_string(&mut out)
            .unwrap();
        out
    }

    #[test]
    fn utf16_is_decoded() {
        let text = "<a b=\"\u{e9}\">\u{1F6B4} na\u{ef}ve</a>";
        let le: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let be: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();

        // Every buffer size, so code units and surrogate pairs get split.
        for buffer in 1..12 {
            assert_eq!(transcode(&[&[0xFF, 0xFE], &le[..]].concat(), buffer), text);
            assert_eq!(transcode(&[&[0xFE, 0xFF], &be[..]].concat(), buffer), text);
        }
    }

    #[test]
    fn broken_utf16_is_replaced() {
        for buffer in 1..6 {
            // A lone low surrogate, a lone high surrogate, half a code unit.
            let input = [
                0xFF, 0xFE, 0x00, 0xDC, b'a', 0x00, 0x00, 0xD8, b'b', 0x00, 0x00,
            ];
            assert_eq!(transcode(&input, buffer), "\u{FFFD}a\u{FFFD}b\u{FFFD}");
            assert_eq!(transcode(&[0xFF, 0xFE, 0x3D, 0xD8], buffer), "\u{FFFD}");
            assert_eq!(transcode(&[0xFE, 0xFF], buffer), "");
        }
    }

    #[test]
    fn anything_but_utf16_is_left_alone() {
        let inputs: [&[u8]; 7] = [
            b"",
            b"<",
            b"<a/>",
            b"\xEF\xBB\xBF<a/>",
            b"\xFF",
            b"\xFF<a>",
            b"\xFE\xFE\xFF\x00",
        ];
        for buffer in 1..6 {
            for input in inputs {
                let mut out = Vec::new();
                Utf8::new(BufReader::with_capacity(buffer, input))
                    .read_to_end(&mut out)
                    .unwrap();
                assert_eq!(out, input);
            }
        }
    }

    #[test]
    fn times_without_an_offset_are_utc() {
        let with = parse_time(b" 2020-01-02T03:04:05Z ").unwrap();
        assert_eq!(parse_time(b"2020-01-02T03:04:05"), Some(with));
        assert_eq!(
            parse_time(b"2020-01-02T04:04:05.5+01:00").map(|t| t.unix_timestamp()),
            Some(with.unix_timestamp())
        );
        assert_eq!(parse_time(b"2020-01-02T04:04:05+0100"), Some(with));
        assert_eq!(parse_time(b"2020-01-02T01:04:05-0200"), Some(with));
        assert_eq!(parse_time(b"2020-01-02"), None);
        assert_eq!(parse_time(b"\xc3\xa9+0100"), None);
        assert_eq!(parse_time(b"+0100"), None);
        assert_eq!(parse_time(b""), None);
        assert_eq!(parse_time(b"yesterday"), None);
        assert_eq!(parse_time(b"\xff\xfe"), None);
    }
}

/// Inputs built to be expensive for an XML parser, for the readers' tests.
/// These are generated rather than kept as fixtures: they are large, and all
/// that matters about them is their shape.
#[cfg(test)]
pub(crate) mod hostile {
    use std::time::{Duration, Instant};

    /// The shapes are about a megabyte or more, and reading one takes well
    /// under a second even in a debug build, so this is generous. Anything
    /// which isn't linear in the size of the input blows straight through it.
    pub const TIME_LIMIT: Duration = Duration::from_secs(2);

    /// Run `f`, which must finish within [`TIME_LIMIT`]. It gets three tries,
    /// as tests share the machine with whatever else is running.
    pub fn timed<T>(what: &str, f: impl Fn() -> T) -> T {
        let mut best = Duration::MAX;
        for _ in 0..3 {
            let start = Instant::now();
            let result = f();
            best = best.min(start.elapsed());
            if best < TIME_LIMIT {
                return result;
            }
        }
        panic!("{what}: took {best:?}");
    }

    /// A small deterministic random number generator (xorshift).
    pub struct Rng(pub u64);

    impl Rng {
        pub fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        pub fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Damage `data` in a few random places: overwrite, flip, insert markup,
    /// drop, or repeat.
    pub fn mutate(data: &[u8], rng: &mut Rng) -> Vec<u8> {
        let mut data = data.to_vec();
        for _ in 0..=rng.below(4) {
            if data.is_empty() {
                break;
            }
            let at = rng.below(data.len());
            let end = (at + 1 + rng.below(40)).min(data.len());
            match rng.below(5) {
                0 => data[at] = rng.next() as u8,
                1 => data[at] ^= 1 << rng.below(8),
                2 => data[at] = b"<>/&;\"'= \n![]-?:"[rng.below(16)],
                3 => drop(data.drain(at..end)),
                _ => {
                    let span = data[at..end].to_vec();
                    data.splice(at..at, span);
                }
            }
        }
        data
    }

    /// Hostile documents with a root element called `root`. `free_text` is
    /// the name of an element which the reader treats as free text.
    pub fn shapes(root: &str, free_text: &str) -> Vec<(&'static str, Vec<u8>)> {
        const MB: usize = 1 << 20;

        let doc = |inner: &str| format!("<{root}>{inner}</{root}>").into_bytes();
        let open = |inner: &str| format!("<{root}>{inner}").into_bytes();

        let namespaces: String = (0..2000)
            .map(|i| format!(" xmlns:n{i}=\"urn:n{i}\""))
            .collect();
        let attributes: String = (0..50_000).map(|i| format!(" a{i}=\"{i}\"")).collect();
        let entities: String = (1..10)
            .map(|i| {
                let refs = format!("&l{};", i - 1).repeat(10);
                format!("<!ENTITY l{i} \"{refs}\">")
            })
            .collect();
        let laughs = format!("<!DOCTYPE {root} [<!ENTITY l0 \"lol\">{entities}]>");

        vec![
            (
                "200000 deep, closed",
                doc(&("<a>".repeat(200_000) + &"</a>".repeat(200_000))),
            ),
            ("200000 deep, never closed", open(&"<a>".repeat(200_000))),
            (
                "200000 deep with a namespace declared at every level",
                open(&"<a xmlns:p=\"urn:p\">".repeat(200_000)),
            ),
            (
                "2000 namespaces and 60000 siblings",
                format!("<{root}{namespaces}>{}</{root}>", "<a/>".repeat(60_000)).into_bytes(),
            ),
            (
                "2000 namespaces and 60000 prefixed siblings",
                format!(
                    "<{root}{namespaces}>{}</{root}>",
                    "<n1999:a n0:b=\"\"/>".repeat(60_000)
                )
                .into_bytes(),
            ),
            (
                "50000 attributes on the root",
                format!("<{root}{attributes}></{root}>").into_bytes(),
            ),
            (
                "50000 attributes on a child",
                doc(&format!("<a{attributes}/>")),
            ),
            (
                "50000 times the same attribute",
                doc(&format!("<a{}/>", " a=\"\"".repeat(50_000))),
            ),
            ("150000 small elements", doc(&"<a></a>".repeat(150_000))),
            ("150000 unmatched end tags", doc(&"</a>".repeat(150_000))),
            (
                "2 MB text node",
                doc(&format!("<a>{}</a>", "x".repeat(2 * MB))),
            ),
            (
                "2 MB comment",
                doc(&format!("<!--{}-->", "x->".repeat(2 * MB / 3))),
            ),
            (
                "2 MB CDATA",
                doc(&format!("<a><![CDATA[{}]]></a>", "x]>".repeat(2 * MB / 3))),
            ),
            (
                "2 MB processing instruction",
                doc(&format!("<?x {}?>", "?x>".repeat(2 * MB / 3))),
            ),
            (
                "2 MB DOCTYPE",
                format!("<!DOCTYPE x [{}]><{root}/>", "<!--x-->".repeat(MB / 4)).into_bytes(),
            ),
            (
                "2 MB element name",
                doc(&format!("<{0}></{0}>", "a".repeat(2 * MB))),
            ),
            (
                "2 MB attribute value",
                doc(&format!("<a b=\"{}\"/>", "<>&'".repeat(MB / 2))),
            ),
            (
                "entity expansion, used in an element",
                format!("{laughs}<{root}><a>{}</a></{root}>", "&l9;".repeat(50_000)).into_bytes(),
            ),
            (
                "entity expansion, used in free text",
                format!(
                    "{laughs}<{root}><{free_text}>{}</{free_text}></{root}>",
                    "&l9;".repeat(50_000)
                )
                .into_bytes(),
            ),
            (
                "external entities",
                format!(
                    "<!DOCTYPE {root} SYSTEM \"http://192.0.2.1/x.dtd\" [\
                     <!ENTITY x SYSTEM \"file:///etc/hostname\">\
                     <!ENTITY % y SYSTEM \"http://192.0.2.1/y.dtd\"> %y;]>\
                     <{root}><a>&x;</a><{free_text}>&x;</{free_text}></{root}>"
                )
                .into_bytes(),
            ),
            ("500000 bare ampersands", doc(&"&".repeat(500_000))),
            ("150000 unknown entities", doc(&"&nope;".repeat(150_000))),
            (
                "unterminated tag",
                open(&("<a ".to_owned() + &"b ".repeat(MB))),
            ),
            (
                "unterminated attribute value",
                open(&("<a b=\"".to_owned() + &"x>".repeat(MB))),
            ),
            (
                "unterminated comment",
                open(&("<!--".to_owned() + &"-x>".repeat(MB))),
            ),
            (
                "unterminated CDATA",
                open(&("<![CDATA[".to_owned() + &"]x>".repeat(MB))),
            ),
            ("500000 opening brackets", open(&"<".repeat(500_000))),
            ("500000 closing brackets", open(&">".repeat(500_000))),
            (
                "free text opened 200000 times",
                open(&format!("<{free_text}>").repeat(200_000)),
            ),
            (
                "200000 free text elements",
                doc(&format!("<{free_text}>a</{free_text}>").repeat(200_000)),
            ),
            (
                "2 MB of free text",
                doc(&format!("<{free_text}>{}</{free_text}>", "x>".repeat(MB))),
            ),
            (
                "free text full of tags",
                doc(&format!(
                    "<{free_text}>{}</{free_text}>",
                    "<b>".repeat(MB / 2)
                )),
            ),
            ("2 MB of zero bytes", vec![0; 2 * MB]),
            ("2 MB of 0xFF bytes", vec![0xFF; 2 * MB]),
            (
                "2 MB of zero bytes in the root",
                [open(""), vec![0; 2 * MB]].concat(),
            ),
        ]
    }
}
