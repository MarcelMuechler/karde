//! Balanced quoted multiword values, with spans in the original message.

use std::ops::Range;

use super::is_label;
use crate::model::DataType;
use crate::tokens;

const SUFFIXES: [char; 3] = [',', ';', '.'];

pub(super) fn may_contain_quote(text: &str) -> bool {
    let bytes = text.as_bytes();
    memchr::memchr2(b'"', b'\'', bytes).is_some()
}

/// Standalone quotes are ambiguous. A filename-like extension provides
/// additional evidence without collapsing arbitrary quoted sentences (#98).
fn filename(value: &str) -> bool {
    let Some((stem, ext)) = value.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && !stem.ends_with(char::is_whitespace)
        && ext.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        && !value.contains(['/', ':', '='])
}

/// A separate option is evidence that a path starts a command line (#492).
/// A lone dash, a negative number and a hyphen inside a filename are common.
fn has_option(value: &str) -> bool {
    value.contains('-')
        && value.split_whitespace().skip(1).any(|word| {
            let Some(flag) = word.strip_prefix("--").or_else(|| word.strip_prefix('-')) else {
                return false;
            };
            flag.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        })
}

/// Locate a quoted assignment, filename or path. Escapes affect scanning only.
fn scan(text: &str, first_word_end: usize) -> Option<(Range<usize>, usize)> {
    let first = &text[..first_word_end];
    let opening = if first.starts_with(['"', '\'']) {
        0
    } else {
        let (key, value) = first.split_once('=')?;
        if !is_label(key) || !value.starts_with(['"', '\'']) {
            return None;
        }
        key.len() + 1
    };
    let quote = text.as_bytes()[opening];
    let mut bytes = text.as_bytes().iter().enumerate().skip(opening + 1);
    while let Some((index, &byte)) = bytes.next() {
        if byte == b'\\' {
            bytes.next();
        } else if byte == quote {
            let suffix = &text[index + 1..];
            let after = suffix.strip_prefix(SUFFIXES).unwrap_or(suffix);
            let separated = after.is_empty() || after.starts_with(char::is_whitespace);
            let range = opening + 1..index;
            // A path can contain whitespace and typed words. Keep the same
            // boundaries for single-word values of the same key (#487, #489).
            let value = &text[range.clone()];
            if separated && tokens::is_path(value) {
                return Some((range, text.len() - after.len()));
            }
            // A quoted request line can contain a path, duration or another typed
            // token that already has meaningful boundaries of its own.
            if separated
                && index > first_word_end
                && (opening != 0 || filename(value))
                && value.split_whitespace().all(|word| {
                    matches!(tokens::classify(word), DataType::String | DataType::Level)
                })
            {
                return Some((range, text.len() - after.len()));
            }
            return None;
        }
    }
    None
}

/// Keep the closing delimiter length by final word index for split commands.
/// An unmatched trailing quote may itself be part of a filename.
pub(super) fn words(message: &str) -> (Vec<&str>, Vec<(usize, usize)>) {
    let mut endings = Vec::new();
    let mut words = Vec::new();
    let mut rest = message.trim_start();
    while !rest.is_empty() {
        let first = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let end = if let Some((range, end)) = scan(rest, first) {
            let value = &rest[range.clone()];
            if tokens::is_path(value) && has_option(value) {
                words.extend(rest[..end].split_whitespace());
                endings.push((words.len() - 1, end - range.end));
            } else {
                words.push(&rest[..end]);
            }
            end
        } else {
            words.push(&rest[..first]);
            first
        };
        rest = rest[end..].trim_start();
    }
    (words, endings)
}

pub(super) fn complete(word: &str) -> Option<Range<usize>> {
    let body = word.strip_suffix(SUFFIXES).unwrap_or(word);
    if !body.ends_with(['"', '\'']) {
        return None;
    }
    let first = word.find(char::is_whitespace).unwrap_or(word.len());
    let (value, end) = scan(word, first)?;
    (end == word.len()).then_some(value)
}

pub(super) fn shared<'a>(a: &'a str, b: &str) -> Option<(&'a str, &'a str)> {
    let range = complete(a)?;
    let (pre, post) = (&a[..range.start], &a[range.end..]);
    matching(b, pre, post)?;
    Some((pre, post))
}

pub(super) fn matching(word: &str, pre: &str, post: &str) -> Option<Range<usize>> {
    if !word.starts_with(pre) || !word.ends_with(post) {
        return None;
    }
    let range = complete(word)?;
    (range.start == pre.len() && range.end == word.len() - post.len()).then_some(range)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_assignments_keep_byte_boundaries() {
        let message = r#"name="Rémi \"L\"", alias='Ada Lee' fixed"#;
        let (units, _) = words(message);
        assert_eq!(units, [r#"name="Rémi \"L\"","#, "alias='Ada Lee'", "fixed"]);
        assert_eq!(&units[0][complete(units[0]).unwrap()], r#"Rémi \"L\""#);
        assert_eq!(&units[1][complete(units[1]).unwrap()], "Ada Lee");
    }

    #[test]
    fn other_quote_shapes_keep_whitespace_boundaries() {
        for message in [
            r#"name="Ada Lee"#,
            r#"name="Ada Lee"suffix"#,
            r#""GET /index.html HTTP/1.1""#,
            r#"request="GET /index.html HTTP/1.1""#,
            r#"Saved "monthly report" to cache"#,
            r#"GET "files /path/report.csv" now"#,
            r#"Build "release version.123" now"#,
            r#"Saved "monthly report.csv"suffix"#,
        ] {
            assert!(words(message).0.into_iter().eq(message.split_whitespace()));
            assert!(complete(message).is_none());
        }
    }
}
