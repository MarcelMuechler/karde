//! Zeilen aus den Originalbytes lesen, ohne Daten zu verlieren.
//!
//! Garantien:
//! - Jede Zeile kennt ihre exakte Position ([`Span`]) in den Originalbytes. Aus Spans und
//!   Zeilenenden (`\n` oder `\r\n`) lässt sich die Quelle lückenlos rekonstruieren.
//! - Überlange Zeilen werden nur für die Analyse gekürzt ([`RawLine::truncated`]); der Span
//!   umfasst weiterhin die ganze Zeile.
//! - Inhalt bricht das Lesen nie ab (ungültige Bytes, NUL, fehlendes letztes `\n`). Nur echte
//!   I/O-Fehler werden gemeldet.

use std::io::{self, BufRead};
use std::str;

use crate::model::{Event, Span};

/// Standard-Obergrenze für die Analyse einer einzelnen Zeile.
/// Groß genug für üppige JSON-Zeilen, klein genug gegen eine Datei ohne Zeilenumbruch.
pub const DEFAULT_MAX_LINE_LEN: usize = 1024 * 1024;

/// Eine Zeile in Originalbytes, ohne Zeilenende.
#[derive(Debug, Clone, PartialEq)]
pub struct RawLine {
    pub span: Span,
    /// Höchstens `max_line_len` Bytes der Zeile.
    pub bytes: Vec<u8>,
}

impl RawLine {
    /// Die Zeile ist länger als das Analyse-Limit; [`RawLine::bytes`] ist ein Präfix.
    pub fn truncated(&self) -> bool {
        (self.bytes.len() as u64) < self.span.len
    }

    /// Inhalt als UTF-8. `None` bei ungültigen Bytes: solche Zeilen werden nicht interpretiert,
    /// sondern als Raw-Event weitergegeben. Ein durch Kürzung angeschnittenes Zeichen am Ende
    /// gilt nicht als ungültig.
    pub fn text(&self) -> Option<&str> {
        match str::from_utf8(&self.bytes) {
            Ok(s) => Some(s),
            Err(e) if self.truncated() && e.error_len().is_none() => {
                Some(str::from_utf8(&self.bytes[..e.valid_up_to()]).unwrap())
            }
            Err(_) => None,
        }
    }

    /// Event ohne erkannte Struktur; Inhalt nur über den Span.
    pub fn raw_event(&self) -> Event {
        Event {
            schema: None,
            values: Vec::new(),
            span: self.span,
            template: None,
        }
    }
}

/// Iterator über die Zeilen eines [`BufRead`].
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
            // ponytail: lineare Suche; memchr-Crate, falls Benchmarks (#60) es verlangen.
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
        // Nach Dateiende oder I/O-Fehler nicht weiterlesen.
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

    /// Kleiner Puffer, damit Zeilen über mehrere `fill_buf`-Aufrufe verteilt sind.
    fn lines_chunked(data: &[u8], max: usize) -> Vec<RawLine> {
        Lines::new(BufReader::with_capacity(3, data), max)
            .collect::<io::Result<_>>()
            .unwrap()
    }

    /// Spans + Zeilenenden ergeben exakt die Originalbytes.
    fn assert_lossless(data: &[u8], lines: &[RawLine]) {
        let mut pos = 0usize;
        for l in lines {
            assert_eq!(l.span.offset as usize, pos, "Lücke vor {l:?}");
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
        // Genau am Limit (CRLF zählt nicht mit) ist nicht gekürzt.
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
        // "€" = 3 Bytes; Limit 4 schneidet das zweite "€" an.
        let l = lines("€€".as_bytes(), 4);
        assert!(l[0].truncated());
        assert_eq!(l[0].text(), Some("€"));
        // Ungültig ist ungültig, auch wenn gekürzt.
        assert_eq!(lines(b"\xffabcdef", 4)[0].text(), None);
    }

    #[test]
    fn io_error_is_reported_once() {
        struct Failing;
        impl io::Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("kaputt"))
            }
        }
        let mut it = Lines::new(BufReader::new(Failing), 10);
        assert!(it.next().unwrap().is_err());
        assert!(it.next().is_none());
    }
}
