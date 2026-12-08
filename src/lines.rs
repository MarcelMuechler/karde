//! Read lines from the original bytes without losing data.
//!
//! Guarantees:
//! - Every line knows its exact position ([`Span`]) in the original bytes. Spans plus line
//!   endings (`\n` or `\r\n`) reconstruct the source without gaps.
//! - Overlong lines are truncated for analysis only ([`RawLine::truncated`]); the span still
//!   covers the whole line.
//! - Content never aborts reading (invalid bytes, NUL, missing final `\n`). Only real I/O
//!   errors are reported.

use std::io::{self, BufRead};
use std::str;

use crate::model::{Event, Span};

/// Default cap for analyzing a single line.
/// Large enough for bulky JSON lines, small enough to survive a file without line breaks.
pub const DEFAULT_MAX_LINE_LEN: usize = 1024 * 1024;

/// Character encoding of a source. Lines are split on the encoded `\n`; spans and
/// [`RawLine::bytes`] stay in the original encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encoding {
    #[default]
    Utf8,
    Utf16Le,
    Utf16Be,
    Latin1,
}

impl Encoding {
    /// Name as written to [`crate::model::Source::encoding`].
    pub fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf16Le => "UTF-16LE",
            Self::Utf16Be => "UTF-16BE",
            Self::Latin1 => "ISO-8859-1",
        }
    }

    /// Code unit of a UTF-16 encoding.
    fn unit(self, pair: [u8; 2]) -> u16 {
        match self {
            Self::Utf16Be => u16::from_be_bytes(pair),
            _ => u16::from_le_bytes(pair),
        }
    }

    pub(crate) fn is_utf16(self) -> bool {
        matches!(self, Self::Utf16Le | Self::Utf16Be)
    }

    /// Byte offset of an LF code unit in an aligned slice of complete units.
    fn utf16_newline(self, bytes: &[u8]) -> Option<usize> {
        let newline = match self {
            Self::Utf16Be => [0, b'\n'],
            _ => [b'\n', 0],
        };
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .position(|&unit| unit == newline)
            .map(|index| 2 * index)
    }
}

/// One line of original bytes, without its line ending.
#[derive(Debug, Clone, PartialEq)]
pub struct RawLine {
    pub span: Span,
    /// At most `max_line_len` bytes of the line, in the source encoding.
    pub bytes: Vec<u8>,
    /// Text of a non-UTF-8 line; `None` if it does not decode. Unused for UTF-8, where the bytes
    /// are the text.
    decoded: Option<String>,
    encoding: Encoding,
    pub(crate) generation: Option<u64>,
}

impl RawLine {
    /// The zero-based file generation when following a path by name. Within each
    /// generation, byte offsets and line numbers start over.
    pub fn generation(&self) -> Option<u64> {
        self.generation
    }

    /// The line exceeds the analysis limit; [`RawLine::bytes`] is a prefix.
    pub fn truncated(&self) -> bool {
        (self.bytes.len() as u64) < self.span.len
    }

    /// Content as text. `None` for invalid bytes: such lines are not interpreted but passed on
    /// as raw events. A character cut off at the end by truncation does not count as invalid.
    /// A byte order mark at the start of the source is not content.
    pub fn text(&self) -> Option<&str> {
        let text = match self.encoding {
            Encoding::Utf8 => match str::from_utf8(&self.bytes) {
                Ok(s) => s,
                Err(e) if self.truncated() && e.error_len().is_none() => {
                    str::from_utf8(&self.bytes[..e.valid_up_to()]).unwrap()
                }
                Err(_) => return None,
            },
            _ => self.decoded.as_deref()?,
        };
        Some(match self.span.offset {
            0 => text.strip_prefix('\u{feff}').unwrap_or(text),
            _ => text,
        })
    }

    /// An ASCII marker can survive an encoding error later in the line.
    pub(crate) fn starts_with_ascii(&self, marker: &str) -> bool {
        if self.encoding.is_utf16() {
            let mut units = self.bytes.as_chunks::<2>().0.iter().peekable();
            if self.span.offset == 0
                && units
                    .peek()
                    .is_some_and(|pair| self.encoding.unit(**pair) == 0xfeff)
            {
                units.next();
            }
            return marker.bytes().all(|byte| {
                units
                    .next()
                    .is_some_and(|pair| self.encoding.unit(*pair) == u16::from(byte))
            });
        }
        let bytes = if self.span.offset == 0 && self.encoding == Encoding::Utf8 {
            self.bytes
                .strip_prefix(b"\xef\xbb\xbf")
                .unwrap_or(&self.bytes)
        } else {
            &self.bytes
        };
        bytes.starts_with(marker.as_bytes())
    }

    /// Event without detected structure; content only via the span.
    pub fn raw_event(&self) -> Event {
        Event {
            schema: None,
            values: Vec::new(),
            extra: Vec::new(),
            span: self.span,
            template: None,
        }
    }
}

/// Text of a line in a non-UTF-8 encoding.
fn decode(bytes: &[u8], encoding: Encoding, truncated: bool) -> Option<String> {
    if !encoding.is_utf16() {
        return Some(bytes.iter().map(|&b| char::from(b)).collect());
    }
    let (mut pairs, rest) = bytes.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    // A surrogate pair cut off by truncation.
    if truncated
        && pairs
            .last()
            .is_some_and(|&pair| (0xD800..=0xDBFF).contains(&encoding.unit(pair)))
    {
        pairs = &pairs[..pairs.len() - 1];
    }
    let units = pairs.iter().map(|&pair| encoding.unit(pair));
    char::decode_utf16(units).collect::<Result<_, _>>().ok()
}

/// Iterator over the lines of a [`BufRead`].
pub struct Lines<R> {
    reader: R,
    max_line_len: usize,
    offset: u64,
    line: u64,
    done: bool,
    encoding: Encoding,
}

impl<R: BufRead> Lines<R> {
    pub fn new(reader: R, max_line_len: usize) -> Self {
        Self {
            reader,
            max_line_len,
            offset: 0,
            line: 0,
            done: false,
            encoding: Encoding::Utf8,
        }
    }

    /// Lines of a source in `encoding` instead of UTF-8.
    pub fn with_encoding(mut self, encoding: Encoding) -> Self {
        self.encoding = encoding;
        self
    }

    fn read_line(&mut self) -> io::Result<Option<RawLine>> {
        let mut bytes = Vec::new();
        let mut consumed: u64 = 0;
        let mut newline = false;
        let mut last: Option<u16> = None;
        let mut pending: Option<u8> = None;
        let unit = if self.encoding.is_utf16() { 2 } else { 1 };
        while !newline {
            let buf = match self.reader.fill_buf() {
                Ok(buf) => buf,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if buf.is_empty() {
                break;
            }
            let room = self.max_line_len.saturating_sub(bytes.len());
            let used = if self.encoding.is_utf16() {
                // Code units may straddle buffer boundaries; a line always starts on one.
                let mut start = 0;
                if let Some(first) = pending.take() {
                    start = 1;
                    let pair = [first, buf[0]];
                    let unit = self.encoding.unit(pair);
                    if unit == u16::from(b'\n') {
                        newline = true;
                    } else {
                        last = Some(unit);
                        if room >= 2 {
                            bytes.extend_from_slice(&pair);
                        }
                    }
                }
                if newline {
                    start
                } else {
                    let rest = &buf[start..];
                    let complete = rest.len() & !1;
                    let end = self.encoding.utf16_newline(&rest[..complete]);
                    let content = &rest[..end.unwrap_or(complete)];
                    if let Some(&pair) = content.last_chunk::<2>() {
                        last = Some(self.encoding.unit(pair));
                    }
                    let room = self.max_line_len.saturating_sub(bytes.len()) & !1;
                    bytes.extend_from_slice(&content[..content.len().min(room)]);
                    newline = end.is_some();
                    match end {
                        Some(end) => start + end + 2,
                        None => {
                            pending = rest.get(complete).copied();
                            buf.len()
                        }
                    }
                }
            } else {
                let (chunk, used) = match memchr::memchr(b'\n', buf) {
                    Some(i) => {
                        newline = true;
                        (&buf[..i], i + 1)
                    }
                    None => (buf, buf.len()),
                };
                if let Some(&b) = chunk.last() {
                    last = Some(u16::from(b));
                }
                bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
                used
            };
            self.reader.consume(used);
            consumed += used as u64;
        }
        // Keep an unmatched UTF-16 byte only when it immediately follows the retained prefix.
        if let Some(b) = pending
            && bytes.len() as u64 + 1 == consumed
            && bytes.len() < self.max_line_len
        {
            bytes.push(b);
        }
        if consumed == 0 {
            return Ok(None);
        }
        let mut len = consumed - newline as u64 * unit;
        if newline && last == Some(u16::from(b'\r')) {
            len -= unit;
        }
        bytes.truncate(len as usize);
        self.line += 1;
        let span = Span {
            offset: self.offset,
            len,
            line: self.line,
        };
        self.offset += consumed;
        let decoded = (self.encoding != Encoding::Utf8)
            .then(|| decode(&bytes, self.encoding, (bytes.len() as u64) < len))
            .flatten();
        Ok(Some(RawLine {
            span,
            bytes,
            decoded,
            encoding: self.encoding,
            generation: None,
        }))
    }
}

impl<R: BufRead> Iterator for Lines<R> {
    type Item = io::Result<RawLine>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let result = self.read_line().transpose();
        // Stop after end of input or an I/O error.
        if !matches!(result, Some(Ok(_))) {
            self.done = true;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    fn lines(data: &[u8], max: usize) -> Vec<RawLine> {
        Lines::new(data, max).collect::<io::Result<_>>().unwrap()
    }

    /// Tiny buffer so that lines span several `fill_buf` calls.
    fn lines_chunked(data: &[u8], max: usize) -> Vec<RawLine> {
        Lines::new(BufReader::with_capacity(3, data), max)
            .collect::<io::Result<_>>()
            .unwrap()
    }

    /// Spans + line endings yield exactly the original bytes.
    fn assert_lossless(data: &[u8], lines: &[RawLine]) {
        let mut pos = 0usize;
        for l in lines {
            assert_eq!(l.span.offset as usize, pos, "gap before {l:?}");
            let end = pos + l.span.len as usize;
            assert!(data[pos..end].starts_with(&l.bytes));
            pos = end;
            for term in [&b"\r\n"[..], b"\n", b""] {
                if data[pos..].starts_with(term) {
                    pos += term.len();
                    break;
                }
            }
        }
        assert_eq!(pos, data.len());
    }

    const SAMPLES: &[&[u8]] = &[
        b"",
        b"\n",
        b"a",
        b"a\n",
        b"a\nb",
        b"a\r\nb\r\n",
        b"\n\n\n",
        b"lone\rcr\n",
        b"trailing cr\r",
        b"nul\0byte\n\xff\xfe invalid\n",
        b"\xe2\x82\xac euro\nlast without newline",
    ];

    #[test]
    fn lossless_for_all_samples() {
        for data in SAMPLES {
            for max in [1, 2, 5, DEFAULT_MAX_LINE_LEN] {
                assert_lossless(data, &lines(data, max));
                assert_lossless(data, &lines_chunked(data, max));
            }
        }
    }

    #[test]
    fn line_endings() {
        let l = lines(b"a\r\nb\nc\rd\n\ne", 100);
        let text: Vec<_> = l.iter().map(|l| l.text().unwrap()).collect();
        assert_eq!(text, ["a", "b", "c\rd", "", "e"]);
        assert_eq!(
            l.iter().map(|l| l.span.line).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5]
        );
        assert_eq!(
            l[1].span,
            Span {
                offset: 3,
                len: 1,
                line: 2
            }
        );
    }

    #[test]
    fn long_lines_are_truncated_for_analysis_only() {
        let data = b"0123456789\nshort\n";
        for l in [lines(data, 4), lines_chunked(data, 4)] {
            assert_eq!(l[0].bytes, b"0123");
            assert!(l[0].truncated());
            assert_eq!(
                l[0].span,
                Span {
                    offset: 0,
                    len: 10,
                    line: 1
                }
            );
            assert_eq!(l[1].bytes, b"shor");
            assert_eq!(l[1].span.offset, 11);
        }
        // Exactly at the limit (CRLF not counted) is not truncated.
        let l = lines(b"abcd\r\n", 4);
        assert!(!l[0].truncated());
        assert_eq!(l[0].span.len, 4);
    }

    #[test]
    fn invalid_utf8_becomes_raw() {
        let l = lines(b"ok\n\xff\xfe bad\n", 100);
        assert_eq!(l[0].text(), Some("ok"));
        assert_eq!(l[1].text(), None);
        let e = l[1].raw_event();
        assert!(e.schema.is_none() && e.values.is_empty());
        assert_eq!(e.span, l[1].span);
    }

    #[test]
    fn truncation_inside_multibyte_char_is_still_text() {
        // "€" = 3 bytes; limit 4 cuts into the second "€".
        let l = lines("€€".as_bytes(), 4);
        assert!(l[0].truncated());
        assert_eq!(l[0].text(), Some("€"));
        // Invalid stays invalid, even when truncated.
        assert_eq!(lines(b"\xffabcdef", 4)[0].text(), None);
    }

    fn utf16(text: &str, encoding: Encoding) -> Vec<u8> {
        text.encode_utf16()
            .flat_map(|u| match encoding {
                Encoding::Utf16Be => u.to_be_bytes(),
                _ => u.to_le_bytes(),
            })
            .collect()
    }

    #[test]
    fn utf16_lines_split_on_code_units() {
        for encoding in [Encoding::Utf16Le, Encoding::Utf16Be] {
            // U+0A0A (Gurmukhi) contains 0x0A bytes that are no line break; 𝄞 is a surrogate pair.
            let data = utf16("\u{feff}a\u{a0a}\r\n𝄞 b\n\nlast", encoding);
            for capacity in [1, 3, 64] {
                let l: Vec<RawLine> =
                    Lines::new(BufReader::with_capacity(capacity, &data[..]), 100)
                        .with_encoding(encoding)
                        .collect::<io::Result<_>>()
                        .unwrap();
                let text: Vec<_> = l.iter().map(|l| l.text().unwrap()).collect();
                assert_eq!(text, ["a\u{a0a}", "𝄞 b", "", "last"], "{encoding:?}");
                // Spans are in original bytes: BOM + 2 units, CRLF = 4 bytes.
                let spans: Vec<_> = l.iter().map(|l| (l.span.offset, l.span.len)).collect();
                assert_eq!(spans, [(0, 6), (10, 8), (20, 0), (22, 8)]);
            }
        }
    }

    #[test]
    fn utf16_does_not_find_lf_across_adjacent_code_units() {
        let text = "\u{0a41}\u{4100}\u{0a41}";
        for encoding in [Encoding::Utf16Le, Encoding::Utf16Be] {
            let input = utf16(&format!("{text}\r\nnext\n"), encoding);
            for capacity in 1..=input.len() {
                let lines = Lines::new(BufReader::with_capacity(capacity, &input[..]), 100)
                    .with_encoding(encoding)
                    .collect::<io::Result<Vec<_>>>()
                    .unwrap();
                assert_eq!(lines.len(), 2, "{encoding:?}, capacity {capacity}");
                assert_eq!(lines[0].text(), Some(text));
                assert_eq!(lines[0].span.len, 6);
                assert_eq!(lines[1].text(), Some("next"));
                assert_eq!(lines[1].span.offset, 10);
            }
        }
    }

    #[test]
    fn utf16_truncation_and_invalid_units() {
        let enc = Encoding::Utf16Le;
        let read = |data: &[u8], max| -> Vec<RawLine> {
            Lines::new(data, max)
                .with_encoding(enc)
                .collect::<io::Result<_>>()
                .unwrap()
        };
        // Limit 6 cuts the surrogate pair of 𝄞 after "ab".
        let l = read(&utf16("ab𝄞\n", enc), 6);
        assert!(l[0].truncated());
        assert_eq!((l[0].text(), l[0].span.len), (Some("ab"), 8));
        // Lone surrogate and odd trailing byte are invalid, the bytes stay.
        let mut data = utf16("x\n", enc);
        data.extend([0x00, 0xd8, b'\n', 0, b'y']);
        let l = read(&data, 100);
        assert_eq!(l[0].text(), Some("x"));
        assert_eq!((l[1].text(), &l[1].bytes[..]), (None, &[0x00, 0xd8][..]));
        assert_eq!((l[2].text(), &l[2].bytes[..]), (None, &b"y"[..]));
    }

    #[test]
    fn odd_utf16_limit_cannot_append_a_byte_from_after_the_prefix() {
        for encoding in [Encoding::Utf16Le, Encoding::Utf16Be] {
            let mut data = utf16("ab", encoding);
            data.push(b'Z');
            let line = Lines::new(&data[..], 3)
                .with_encoding(encoding)
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(line.bytes, data[..2]);
            assert_eq!(line.text(), Some("a"));
            assert_eq!(line.span.len, 5);
            assert!(line.truncated());
        }
    }

    #[test]
    fn latin1_and_utf8_bom() {
        let l: Vec<RawLine> = Lines::new(&b"caf\xe9\n"[..], 100)
            .with_encoding(Encoding::Latin1)
            .collect::<io::Result<_>>()
            .unwrap();
        assert_eq!(l[0].text(), Some("café"));
        assert_eq!(l[0].bytes, b"caf\xe9");
        let l = lines(b"\xef\xbb\xbfa\n\xef\xbb\xbfb", 100);
        // Only the BOM at the start of the source is dropped.
        assert_eq!(l[0].text(), Some("a"));
        assert_eq!(l[1].text(), Some("\u{feff}b"));
    }

    #[test]
    fn io_error_is_reported_once() {
        struct Failing;
        impl io::Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("broken"))
            }
        }
        let mut it = Lines::new(BufReader::new(Failing), 10);
        assert!(it.next().unwrap().is_err());
        assert!(it.next().is_none());
    }
}
