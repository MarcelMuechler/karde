//! Structure discovery for unknown text logs (#7): header fields and where the message starts.
//!
//! Works on the first [`MAX_HEADER_TOKENS`] tokens of a line. Fields are delimited by structure
//! (brackets, separators, a trailing `:`), not only by spaces.

use crate::model::DataType;
use crate::tokens;

/// Header tokens looked at per line. Longer headers are not detected.
pub const MAX_HEADER_TOKENS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Plain token; a compound timestamp (#41) is one word.
    Word,
    /// `[...]` group, may contain spaces and nested brackets.
    Bracket,
    /// Token ending with `:` (`sshd[42]:`, `dfs.DataNode:`), or a lone `:`.
    Colon,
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
            Kind::Bracket => &text[1..text.len() - 1],
            Kind::Colon => &text[..text.len() - 1],
        }
    }
}

fn blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// End of a `[...]` group starting at `start`, if it is balanced and stands alone (followed by
/// a blank, `|` or the end of the line).
fn bracket_end(b: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, &c) in b.iter().enumerate().skip(start) {
        match c {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    let next = b.get(i + 1);
                    return next.is_none_or(|&n| blank(n) || n == b'|').then_some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Splits the start of a line into header tokens. Stops after [`MAX_HEADER_TOKENS`].
pub fn tokenize(line: &str) -> Vec<Token> {
    // A compound timestamp needs up to 7 raw tokens; read a few more than kept.
    const LOOKAHEAD: usize = 6;
    let b = line.as_bytes();
    let mut raw = Vec::new();
    let mut i = 0;
    while i < b.len() && raw.len() < MAX_HEADER_TOKENS + LOOKAHEAD {
        if blank(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        let (kind, end) = match b[i] {
            b'|' => (Kind::Sep(b'|'), i + 1),
            b'[' if bracket_end(b, i).is_some() => (Kind::Bracket, bracket_end(b, i).unwrap()),
            _ => {
                let end = b[i..]
                    .iter()
                    .position(|&c| blank(c) || c == b'|')
                    .map_or(b.len(), |n| i + n);
                let word = &line[start..end];
                let kind = match word {
                    "-" => Kind::Sep(b'-'),
                    ":" => Kind::Colon,
                    // `fe80::` is an address, not a field end.
                    w if w.ends_with(':') && tokens::classify(w) != DataType::Ipv6 => Kind::Colon,
                    _ => Kind::Word,
                };
                (kind, end)
            }
        };
        raw.push(Token { kind, start, end });
        i = end;
    }
    merge_timestamps(line, raw)
}

/// Merges runs of words that form one compound timestamp into a single word.
fn merge_timestamps(line: &str, raw: Vec<Token>) -> Vec<Token> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < raw.len() && out.len() < MAX_HEADER_TOKENS {
        let run: Vec<&str> = raw[i..]
            .iter()
            .take_while(|t| t.kind == Kind::Word)
            .map(|t| &line[t.start..t.end])
            .collect();
        let n = tokens::compound_timestamp(&run).max(1);
        let mut token = raw[i];
        token.end = raw[i + n - 1].end;
        out.push(token);
        i += n;
    }
    out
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
    fn unusual_input() {
        // Unbalanced or glued brackets are words; addresses ending in `:` are no field end.
        assert_eq!(toks("[open x"), [(Word, "[open"), (Word, "x")]);
        assert_eq!(toks("[a]b c"), [(Word, "[a]b"), (Word, "c")]);
        assert_eq!(toks("fe80:: x"), [(Word, "fe80::"), (Word, "x")]);
        assert_eq!(toks(""), []);
        assert_eq!(toks("  \t "), []);
        assert_eq!(toks("ünï cödé:"), [(Word, "ünï"), (Colon, "cödé")]);
        let long = "a ".repeat(40);
        assert_eq!(tokenize(&long).len(), MAX_HEADER_TOKENS);
    }
}
