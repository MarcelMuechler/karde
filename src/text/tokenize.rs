//! Header tokenizer: character ranges, brackets, quotes, color codes and compound timestamps.
//! Header discovery and alignment ([`super`]) only see its tokens.

use std::collections::VecDeque;

use super::MAX_HEADER_TOKENS;
use crate::model::DataType;
use crate::tokens;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Plain token; a compound timestamp (#41) is one word.
    Word,
    /// `[...]` group, may contain spaces and nested brackets.
    Bracket,
    /// `<digits>` standing alone (#341): the number is the value.
    Angle,
    /// `"..."` string, may contain spaces and `\"`.
    Quoted,
    /// `name{..}:` (Rust `tracing`), possibly with blanks. Not a field-end marker: it comes
    /// before the target on some lines only.
    Span,
    /// Token ending with `:` (`sshd[42]:`, `dfs.DataNode:`), or a lone `:`.
    Colon,
    /// `file.go:12]` without an opening bracket: where klog/glog headers end (#395).
    Location,
    /// Lone `-`, or any `|` (also without spaces around it).
    Sep(u8),
}

/// A header token: byte range in the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
}

impl Token {
    /// The token's value without structure: bracket content, or the text before a trailing `:`.
    pub fn value(self, line: &str) -> &str {
        let text = &line[self.start..self.end];
        match self.kind {
            Kind::Word | Kind::Sep(_) => text,
            // Padding is alignment, not value (`[    3.780077]`, #164).
            Kind::Bracket => trim_color(&text[1..text.len() - 1]),
            Kind::Angle => &text[1..text.len() - 1],
            Kind::Quoted => &text[1..text.len() - 1],
            Kind::Colon | Kind::Location | Kind::Span => &text[..text.len() - 1],
        }
    }
}

fn blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// Length of an ANSI color sequence (`ESC [ 1;32 m`) at the start of `b`, or 0. In a header
/// it delimits tokens like a blank (#370); the message and raw lines keep it.
fn color_len(b: &[u8]) -> usize {
    let [0x1b, b'[', rest @ ..] = b else {
        return 0;
    };
    let digits = rest
        .iter()
        .take_while(|&&c| c.is_ascii_digit() || c == b';')
        .count();
    match rest.get(digits) {
        Some(b'm') => digits + 3,
        _ => 0,
    }
}

/// Strip only complete leading SGR sequences, leaving separators untouched.
pub(crate) fn strip_colors(mut text: &str) -> &str {
    loop {
        match color_len(text.as_bytes()) {
            0 => return text,
            n => text = &text[n..],
        }
    }
}

/// Without blanks and color sequences at either end.
pub(crate) fn trim_color(mut text: &str) -> &str {
    loop {
        text = text.trim_matches([' ', '\t']);
        match color_len(text.as_bytes()) {
            0 => {}
            n => {
                text = &text[n..];
                continue;
            }
        }
        match text.rfind('\x1b') {
            Some(at) if at + color_len(&text.as_bytes()[at..]) == text.len() => text = &text[..at],
            _ => return text,
        }
    }
}

/// Whether a token may end right before `b`: the line's end, a blank, `|` or a color change.
fn delimited(b: &[u8]) -> bool {
    b.first()
        .is_none_or(|&c| blank(c) || c == b'|' || color_len(b) > 0)
}

/// End of a `[...]` group starting at `start`, if it is balanced and stands alone (followed by
/// a delimiter or another `[` as in `[time][level]` (#156)).
fn bracket_end(b: &[u8], start: usize) -> Option<(Kind, usize)> {
    let mut depth = 0usize;
    let mut color = 0;
    for (i, &c) in b.iter().enumerate().skip(start) {
        // The `[` of a color sequence opens nothing.
        if i >= color {
            color = i + color_len(&b[i..]);
        }
        match c {
            b'[' if i >= color => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return match &b[i + 1..] {
                        rest if delimited(rest) || rest.starts_with(b"[") => {
                            Some((Kind::Bracket, i + 1))
                        }
                        // `[Mods scanning task]:` ends a field like `name:` does (#372).
                        [b':', rest @ ..] if delimited(rest) => Some((Kind::Colon, i + 2)),
                        _ => None,
                    };
                }
            }
            _ => {}
        }
    }
    None
}

/// End of a `<digits>` token starting at `start`, if it stands alone (#341).
fn angle_end(b: &[u8], start: usize) -> Option<usize> {
    let n = b[start + 1..]
        .iter()
        .take_while(|c| c.is_ascii_digit())
        .count();
    let end = start + 1 + n + 1;
    ((1..=10).contains(&n) && b.get(end - 1) == Some(&b'>') && delimited(&b[end..])).then_some(end)
}

/// End of a `"..."` string starting at `start`, if it is closed and stands alone.
fn quote_end(b: &[u8], start: usize) -> Option<usize> {
    let mut escaped = false;
    for (i, &c) in b.iter().enumerate().skip(start + 1) {
        match c {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => return delimited(&b[i + 1..]).then_some(i + 1),
            _ => {}
        }
    }
    None
}

/// End of a `name{a=1 b="x"}:` span (Rust `tracing`) starting at `start`, possibly chained
/// (`outer{..}:inner{..}:`). It may contain blanks; only a closing `}:` makes it one token.
fn span_end(b: &[u8], mut start: usize) -> Option<usize> {
    // A loop, not recursion: a line can chain any number of spans.
    loop {
        let name = b[start..]
            .iter()
            .take_while(|&&c| c.is_ascii_alphanumeric() || b"_.-:".contains(&c))
            .count();
        if name == 0 || b.get(start + name) != Some(&b'{') {
            return None;
        }
        let close = closing_brace(b, start + name)?;
        match &b[close + 1..] {
            [b':', rest @ ..] if delimited(rest) => return Some(close + 2),
            [b':', ..] => start = close + 2,
            _ => return None,
        }
    }
}

/// The `}` matching the `{` at `open`; braces inside quotes do not count.
fn closing_brace(b: &[u8], open: usize) -> Option<usize> {
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    for (i, &c) in b.iter().enumerate().skip(open) {
        match c {
            _ if escaped => escaped = false,
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            b'{' if !quoted => depth += 1,
            b'}' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// `reflector.go:390]`: a file with an extension, a line number and a closing bracket.
fn location(word: &str) -> bool {
    word.strip_suffix(']')
        .filter(|w| !w.contains('['))
        .and_then(|w| w.rsplit_once(':'))
        .is_some_and(|(file, line)| {
            file.contains('.') && !line.is_empty() && line.bytes().all(|c| c.is_ascii_digit())
        })
}

/// Splits the start of a line into header tokens. Stops after [`MAX_HEADER_TOKENS`].
pub fn tokenize(line: &str) -> Vec<Token> {
    tokenize_until(line, |_| false)
}

/// [`tokenize`], stopping once `done` holds after resolving any compound timestamp lookahead.
/// Tokens already returned are the same as in [`tokenize`].
pub(super) fn tokenize_until(line: &str, done: impl Fn(&[Token]) -> bool) -> Vec<Token> {
    const LOOKAHEAD: usize = tokens::MAX_COMPOUND_TOKENS - 1;
    let mut raw = raw_tokens(line)
        .take(MAX_HEADER_TOKENS + LOOKAHEAD)
        .peekable();
    let mut pending = VecDeque::with_capacity(tokens::MAX_COMPOUND_TOKENS);
    let mut out = Vec::new();
    let mut run = [""; tokens::MAX_COMPOUND_TOKENS];
    let word = |t: Token| {
        let text = &line[t.start..t.end];
        text.strip_suffix(',').unwrap_or(text)
    };
    while out.len() < MAX_HEADER_TOKENS {
        if pending.is_empty() {
            let Some(token) = raw.next() else { break };
            pending.push_back(token);
        }
        let mut token: Token = pending[0];
        let mut used = 1;
        if token.kind == Kind::Word {
            let first = word(token);
            if tokens::compound_start(first) {
                while pending.len() < run.len() && raw.peek().is_some_and(|t| t.kind == Kind::Word)
                {
                    pending.push_back(raw.next().unwrap());
                }
                for (word_slot, &token) in run.iter_mut().zip(&pending) {
                    *word_slot = word(token);
                }
                used = tokens::compound_timestamp(&run[..pending.len()]).max(1);
            }
            if used > 1 {
                let last = pending[used - 1];
                token.end = last.start + word(last).len();
            } else if first.len() < token.end - token.start
                && tokens::classify(first) == DataType::Timestamp
            {
                // A comma after a timestamp is punctuation (#176).
                token.end = token.start + first.len();
            }
        }
        pending.drain(..used);
        out.push(token);
        if done(&out) {
            break;
        }
    }
    out
}

fn raw_tokens(line: &str) -> impl Iterator<Item = Token> + '_ {
    let b = line.as_bytes();
    let mut previous_end = 0;
    let mut first = true;
    std::iter::from_fn(move || {
        let mut i = previous_end;
        loop {
            match b.get(i)? {
                &c if blank(c) => i += 1,
                _ => match color_len(&b[i..]) {
                    0 => break,
                    n => i += n,
                },
            }
        }
        let glued = !first && previous_end == i;
        let (kind, end) = match b[i] {
            b'|' => Some((Kind::Sep(b'|'), i + 1)),
            b'[' => bracket_end(b, i),
            b'"' => quote_end(b, i).map(|end| (Kind::Quoted, end)),
            b'<' => angle_end(b, i).map(|end| (Kind::Angle, end)),
            _ => span_end(b, i).map(|end| (Kind::Span, end)),
        }
        .unwrap_or_else(|| {
            let mut end = (i + 1..b.len())
                .find(|&at| delimited(&b[at..]))
                .unwrap_or(b.len());
            // Python's default `LEVEL:logger:message` (#163): a leading level and the
            // logger glued to it end at their colon.
            if let Some(n) = line[i..end].find(':')
                && i + n + 1 < end
            {
                let head = &line[i..i + n];
                let logger = !head.is_empty()
                    && head
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c));
                if (first && tokens::level(head).is_some()) || (glued && logger) {
                    end = i + n + 1;
                }
            }
            let word = &line[i..end];
            let kind = match word {
                "-" => Kind::Sep(b'-'),
                ":" => Kind::Colon,
                // `fe80::` is an address, not a field end.
                w if w.ends_with(':') && tokens::classify(w) != DataType::Ipv6 => Kind::Colon,
                w if location(w) => Kind::Location,
                _ => Kind::Word,
            };
            (kind, end)
        });
        previous_end = end;
        first = false;
        Some(Token {
            kind,
            start: i,
            end,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tokens as `(kind, value)`.
    fn toks(line: &str) -> Vec<(Kind, &str)> {
        tokenize(line)
            .into_iter()
            .map(|t| (t.kind, t.value(line)))
            .collect()
    }

    use Kind::*;

    #[test]
    fn syslog_style() {
        assert_eq!(
            toks("Jun 14 15:16:01 combo sshd(pam_unix)[19939]: check pass;"),
            [
                (Word, "Jun 14 15:16:01"),
                (Word, "combo"),
                (Colon, "sshd(pam_unix)[19939]"),
                (Word, "check"),
                (Word, "pass;"),
            ]
        );
        assert_eq!(toks("scsi0 : LSI")[1], (Colon, ""));
    }

    #[test]
    fn tracing_spans_are_one_token() {
        let line = r#"DEBUG get{id=App { name: "a}" } all=true}:child{n=1}: app::cache: hit"#;
        assert_eq!(
            toks(line)[..3],
            [
                (Word, "DEBUG"),
                (Span, r#"get{id=App { name: "a}" } all=true}:child{n=1}"#),
                (Colon, "app::cache"),
            ]
        );
        // Without the closing `}:` the blanks still delimit.
        assert_eq!(toks("load{a=1 b} done")[0], (Word, "load{a=1"));
        // A message that is an object is no span.
        assert_eq!(toks(r#"{"a": 1}: x"#)[0], (Colon, r#"{"a""#));
    }

    #[test]
    fn brackets_and_separators() {
        assert_eq!(
            toks(
                "2015-07-29 17:41:44,747 - INFO  [QuorumPeer[myid=1]/0:0:2181:F@774] - Notification"
            ),
            [
                (Word, "2015-07-29 17:41:44,747"),
                (Sep(b'-'), "-"),
                (Word, "INFO"),
                (Bracket, "QuorumPeer[myid=1]/0:0:2181:F@774"),
                (Sep(b'-'), "-"),
                (Word, "Notification"),
            ]
        );
        assert_eq!(
            toks("[Sun Dec 04 04:47:44 2005] [notice] ok"),
            [
                (Bracket, "Sun Dec 04 04:47:44 2005"),
                (Bracket, "notice"),
                (Word, "ok")
            ]
        );
        assert_eq!(
            toks("INFO:urllib3.connectionpool:Starting new HTTPS connection (1): x:443"),
            [
                (Colon, "INFO"),
                (Colon, "urllib3.connectionpool"),
                (Word, "Starting"),
                (Word, "new"),
                (Word, "HTTPS"),
                (Word, "connection"),
                (Colon, "(1)"),
                (Word, "x:443"),
            ]
        );
        // A hyphen is part of a logger name (#397).
        assert_eq!(toks("ERROR:my-app:boom")[1], (Colon, "my-app"));
        // Only a leading level starts the chain; a glued word without it stays one token.
        assert_eq!(toks("user:root:x y")[0], (Word, "user:root:x"));
        // A source location ends a klog header (#395); other closing brackets are words.
        assert_eq!(toks("1 main.go:12] up")[1], (Location, "main.go:12"));
        assert_eq!(toks("1 12:30] up")[1], (Word, "12:30]"));
        // A comma after a timestamp is punctuation (#176).
        assert_eq!(
            toks("2026-12-02 08:00:00, Info  CSI  Ending"),
            [
                (Word, "2026-12-02 08:00:00"),
                (Word, "Info"),
                (Word, "CSI"),
                (Word, "Ending")
            ]
        );
        assert_eq!(toks("a, b")[0], (Word, "a,"));
        // Padding is not part of the value (#164).
        assert_eq!(toks("[    3.780077] x")[0], (Bracket, "3.780077"));
        assert_eq!(
            toks("20171223-22:15:29:606|Step_LSC|30002312|onStand 3579"),
            [
                (Word, "20171223-22:15:29:606"),
                (Sep(b'|'), "|"),
                (Word, "Step_LSC"),
                (Sep(b'|'), "|"),
                (Word, "30002312"),
                (Sep(b'|'), "|"),
                (Word, "onStand"),
                (Word, "3579"),
            ]
        );
    }

    #[test]
    fn color_codes_delimit_header_tokens() {
        let line =
            "\x1b[36m2026-07-14 08:36:33\x1b[0m [\x1b[32mINFO\x1b[39m] main: \x1b[31mred\x1b[0m";
        assert_eq!(
            toks(line),
            [
                (Kind::Word, "2026-07-14 08:36:33"),
                (Kind::Bracket, "INFO"),
                (Kind::Colon, "main"),
                (Kind::Word, "red"),
            ]
        );
    }

    #[test]
    fn bracket_with_blanks_before_a_colon() {
        assert_eq!(
            toks("debug [Mods scanning task]: [x]: done"),
            [
                (Kind::Word, "debug"),
                (Kind::Colon, "[Mods scanning task]"),
                (Kind::Colon, "[x]"),
                (Kind::Word, "done"),
            ]
        );
    }

    #[test]
    fn quoted_strings() {
        assert_eq!(
            toks(r#"10.0.0.1 "GET /a b HTTP/1.1" 200 "say \"hi\"" x"#),
            [
                (Word, "10.0.0.1"),
                (Quoted, "GET /a b HTTP/1.1"),
                (Word, "200"),
                (Quoted, r#"say \"hi\""#),
                (Word, "x"),
            ]
        );
        // Unclosed or glued quotes are words.
        assert_eq!(toks(r#""open x"#), [(Word, "\"open"), (Word, "x")]);
        assert_eq!(toks(r#""a"b c"#), [(Word, "\"a\"b"), (Word, "c")]);
    }

    #[test]
    fn unusual_input() {
        assert_eq!(
            toks("<07> <x> <1>|")[..2],
            [(Kind::Angle, "07"), (Kind::Word, "<x>")]
        );
        // Unbalanced or glued brackets are words; addresses ending in `:` are no field end.
        assert_eq!(toks("[open x"), [(Word, "[open"), (Word, "x")]);
        assert_eq!(toks("[a]b c"), [(Word, "[a]b"), (Word, "c")]);
        assert_eq!(toks("fe80:: x"), [(Word, "fe80::"), (Word, "x")]);
        assert_eq!(toks(""), []);
        assert_eq!(toks("  \t "), []);
        assert_eq!(toks("ünï cödé:"), [(Word, "ünï"), (Colon, "cödé")]);
        assert_eq!(toks("[ Ġĉ ]"), [(Bracket, "Ġĉ")]);
        let long = "a ".repeat(40);
        assert_eq!(tokenize(&long).len(), MAX_HEADER_TOKENS);
    }

    #[test]
    fn bounded_tokenization_matches_full_prefix() {
        for line in [
            "Sun Dec 04 04:47:44 2005 UTC [app] started",
            "2015-10-18 18:01:47,078 INFO | café",
            "WARNING:logger:message",
            "[a][b] <07> Info ready",
            r#"svc "GET /a path HTTP/1.1"|200 done"#,
        ] {
            let all = tokenize(line);
            for n in 1..=all.len() {
                assert_eq!(tokenize_until(line, |tokens| tokens.len() == n), all[..n]);
            }
        }
    }
}
