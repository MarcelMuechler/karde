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

/// One line of original bytes, without its line ending.
#[derive(Debug, Clone, PartialEq)]
pub struct RawLine {
    pub span: Span,
    /// At most `max_line_len` bytes of the line.
    pub bytes: Vec<u8>,
}

impl RawLine {
    /// The line exceeds the analysis limit; [`RawLine::bytes`] is a prefix.
    pub fn truncated(&self) -> bool {
        (self.bytes.len() as u64) < self.span.len
    }

    /// Content as UTF-8. `None` for invalid bytes: such lines are not interpreted but passed on
    /// as raw events. A character cut off at the end by truncation does not count as invalid.
    pub fn text(&self) -> Option<&str> {
        match str::from_utf8(&self.bytes) {
            Ok(s) => Some(s),
            Err(e) if self.truncated() && e.error_len().is_none() => {
                Some(str::from_utf8(&self.bytes[..e.valid_up_to()]).unwrap())
            }
            Err(_) => None,
        }
    }

    /// Event without detected structure; content only via the span.
    pub fn raw_event(&self) -> Event {
        Event {
            schema: None,
            values: Vec::new(),
            span: self.span,
            template: None,
        }
    }
}

/// Iterator over the lines of a [`BufRead`].
pub struct Lines<R> {
    reader: R,
    max_line_len: usize,
    offset: u64,
    line: u64,
    done: bool,
}

impl<R: BufRead> Lines<R> {
    pub fn new(reader: R, max_line_len: usize) -> Self {
        Self {
            reader,
            max_line_len,
            offset: 0,
            line: 0,
            done: false,
        }
    }

    fn read_line(&mut self) -> io::Result<Option<RawLine>> {
        let mut bytes = Vec::new();
        let mut consumed: u64 = 0;
        let mut newline = false;
        let mut last = None;
        while !newline {
            let buf = match self.reader.fill_buf() {
                Ok(buf) => buf,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if buf.is_empty() {
                break;
            }
            // ponytail: linear scan; memchr crate if benchmarks (#60) demand it.
            let (chunk, used) = match buf.iter().position(|&b| b == b'\n') {
                Some(i) => {
                    newline = true;
                    (&buf[..i], i + 1)
                }
                None => (buf, buf.len()),
            };
            if let Some(&b) = chunk.last() {
                last = Some(b);
            }
            let room = self.max_line_len.saturating_sub(bytes.len());
            bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
            self.reader.consume(used);
            consumed += used as u64;
        }
        if consumed == 0 {
            return Ok(None);
        }
        let mut len = consumed - newline as u64;
        if newline && last == Some(b'\r') {
            len -= 1;
        }
        bytes.truncate(len as usize);
        self.line += 1;
        let span = Span {
            offset: self.offset,
            len,
            line: self.line,
        };
        self.offset += consumed;
        Ok(Some(RawLine { span, bytes }))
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
