//! Syslog wire formats, recognized by their `<PRI>` prefix.
//!
//! - RFC 5424: `<PRI>1 TIMESTAMP HOSTNAME APP-NAME PROCID MSGID STRUCTURED-DATA [MSG]`
//! - RFC 3164 (BSD): `<PRI>TIMESTAMP [HOSTNAME] [TAG[PID]:] MSG`
//!
//! Lines without `<PRI>` (the traditional `/var/log/syslog` file layout) are left to the generic
//! text discovery, which finds the same header columns without guessing their names.
//! Both parsers use the same field names. Nil values (`-`) and absent parts are missing fields;
//! structured data stays verbatim. All values are text; their type is inferred later.

use super::{FormatParser, Record};
use crate::model::{DataType, Format, Value};
use crate::tokens;

pub struct Syslog5424;
pub struct Syslog3164;

/// `<PRI>` with a priority of 0..=191; returns the priority and the rest of the line.
fn pri(line: &str) -> Option<(&str, &str)> {
    let (pri, rest) = line.strip_prefix('<')?.split_once('>')?;
    let ok = (1..=3).contains(&pri.len())
        && pri.bytes().all(|b| b.is_ascii_digit())
        && (pri == "0" || !pri.starts_with('0'))
        && pri.parse::<u8>().is_ok_and(|p| p <= 191);
    ok.then_some((pri, rest))
}

fn push(record: &mut Record, key: &str, value: &str) {
    record.push((key.to_string(), Value::Str(value.to_string())));
}

impl FormatParser for Syslog5424 {
    fn format(&self) -> Format {
        Format::Syslog5424
    }

    fn message_field(&self) -> Option<&str> {
        Some("message")
    }

    fn parse(&self, line: &str) -> Option<Record> {
        let (priority, rest) = pri(line)?;
        let rest = rest.strip_prefix("1 ")?;
        let mut record = Record::new();
        push(&mut record, "priority", priority);
        let mut parts = rest.splitn(6, ' ');
        for key in ["timestamp", "hostname", "app_name", "procid", "msgid"] {
            let value = parts.next()?;
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_graphic()) {
                return None;
            }
            if value != "-" {
                push(&mut record, key, value);
            }
        }
        let rest = parts.next()?;
        let sd_len = structured_data(rest)?;
        let (sd, msg) = rest.split_at(sd_len);
        if sd != "-" {
            push(&mut record, "structured_data", sd);
        }
        let msg = match msg {
            "" => "",
            m => m.strip_prefix(' ')?,
        };
        // A UTF-8 BOM marks the message encoding; it is not content.
        let msg = msg.strip_prefix('\u{feff}').unwrap_or(msg);
        if !msg.is_empty() {
            push(&mut record, "message", msg);
        }
        Some(record)
    }
}

/// Byte length of the STRUCTURED-DATA at the start of `s`: `-` or one or more
/// `[id param="value" ...]` elements. `None` if malformed.
fn structured_data(s: &str) -> Option<usize> {
    if s == "-" || s.starts_with("- ") {
        return Some(1);
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    while bytes.get(i) == Some(&b'[') {
        let mut quoted = false;
        i += 1;
        loop {
            match (bytes.get(i)?, quoted) {
                (b'\\', true) => i += 1,
                (b'"', _) => quoted = !quoted,
                (b']', false) => break,
                _ => {}
            }
            i += 1;
        }
        i += 1;
    }
    (i > 0).then_some(i)
}

impl FormatParser for Syslog3164 {
    fn format(&self) -> Format {
        Format::Syslog3164
    }

    fn message_field(&self) -> Option<&str> {
        Some("message")
    }

    fn parse(&self, line: &str) -> Option<Record> {
        let (priority, rest) = pri(line)?;
        // RFC 5424 has its own parser.
        if rest.starts_with("1 ") {
            return None;
        }
        let mut record = Record::new();
        push(&mut record, "priority", priority);

        // `Nov  4 20:01:01` (several tokens) or a single-token timestamp (RFC 3339).
        let words: Vec<&str> = rest.split(' ').filter(|w| !w.is_empty()).take(4).collect();
        let n = match tokens::compound_timestamp(&words) {
            0 if words
                .first()
                .is_some_and(|w| tokens::classify(w) == DataType::Timestamp) =>
            {
                1
            }
            n => n,
        };
        if n == 0 || !rest.starts_with(words[0]) {
            return None;
        }
        let end = words[n - 1].as_ptr() as usize - rest.as_ptr() as usize + words[n - 1].len();
        push(&mut record, "timestamp", &rest[..end]);
        let mut rest = rest[end..].strip_prefix(' ').unwrap_or(&rest[end..]);
        if rest.is_empty() {
            return Some(record);
        }

        // Hostname, unless the next word already is the tag.
        let (word, after) = rest.split_once(' ').unwrap_or((rest, ""));
        if tag(word).is_none() && !word.contains(['[', ']', ':']) {
            push(&mut record, "hostname", word);
            rest = after;
        }
        let (word, after) = rest.split_once(' ').unwrap_or((rest, ""));
        if let Some((app, pid)) = tag(word) {
            push(&mut record, "app_name", app);
            if let Some(pid) = pid {
                push(&mut record, "procid", pid);
            }
            rest = after;
        }
        if !rest.is_empty() {
            push(&mut record, "message", rest);
        }
        Some(record)
    }
}

/// `app:` or `app[pid]:`, returning the app name and pid.
fn tag(word: &str) -> Option<(&str, Option<&str>)> {
    let word = word.strip_suffix(':')?;
    let (app, pid) = match word.strip_suffix(']') {
        Some(w) => {
            let (app, pid) = w.split_once('[')?;
            (app, Some(pid))
        }
        None => (word, None),
    };
    let ok = (1..=48).contains(&app.len())
        && !app.contains(['[', ']', ':'])
        && pid.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric()));
    ok.then_some((app, pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(parser: &dyn FormatParser, line: &str) -> Option<Vec<(String, String)>> {
        let record = parser.parse(line)?;
        Some(
            record
                .into_iter()
                .map(|(k, v)| match v {
                    Value::Str(s) => (k, s),
                    v => panic!("{v:?}"),
                })
                .collect(),
        )
    }

    fn pairs(p: &[(&str, &str)]) -> Option<Vec<(String, String)>> {
        Some(
            p.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn rfc5424() {
        let p = &Syslog5424;
        assert_eq!(
            fields(
                p,
                r#"<165>1 2003-10-11T22:14:15.003Z mymachine.example.com evntslog - ID47 [exampleSDID@32473 iut="3" eventID="1011"][x a="b\]c"] An application event"#
            ),
            pairs(&[
                ("priority", "165"),
                ("timestamp", "2003-10-11T22:14:15.003Z"),
                ("hostname", "mymachine.example.com"),
                ("app_name", "evntslog"),
                ("msgid", "ID47"),
                (
                    "structured_data",
                    r#"[exampleSDID@32473 iut="3" eventID="1011"][x a="b\]c"]"#
                ),
                ("message", "An application event"),
            ])
        );
        assert_eq!(
            fields(
                p,
                "<34>1 2003-10-11T22:14:15Z host su - ID47 - \u{feff}'su root' failed"
            ),
            pairs(&[
                ("priority", "34"),
                ("timestamp", "2003-10-11T22:14:15Z"),
                ("hostname", "host"),
                ("app_name", "su"),
                ("msgid", "ID47"),
                ("message", "'su root' failed"),
            ])
        );
        assert_eq!(fields(p, "<0>1 - - - - - -"), pairs(&[("priority", "0")]));
        for bad in [
            "<34>2 2003-10-11T22:14:15Z host su - ID47 - msg", // version
            "<192>1 - - - - - -",                              // priority range
            "<034>1 - - - - - -",                              // leading zero
            "<34>1 - - - - -",                                 // missing SD
            "<34>1 - - - - [unclosed",                         // broken SD
            "<34>1 - - - - -msg",                              // no space before MSG
            "<34>Oct 11 22:14:15 host su: msg",                // RFC 3164
        ] {
            assert_eq!(p.parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn rfc3164() {
        let p = &Syslog3164;
        assert_eq!(
            fields(p, "<34>Oct 11 22:14:15 mymachine su[230]: 'su root' failed"),
            pairs(&[
                ("priority", "34"),
                ("timestamp", "Oct 11 22:14:15"),
                ("hostname", "mymachine"),
                ("app_name", "su"),
                ("procid", "230"),
                ("message", "'su root' failed"),
            ])
        );
        // Space-padded day, no hostname.
        assert_eq!(
            fields(p, "<13>Feb  5 17:32:18 kernel: eth0: link up"),
            pairs(&[
                ("priority", "13"),
                ("timestamp", "Feb  5 17:32:18"),
                ("app_name", "kernel"),
                ("message", "eth0: link up"),
            ])
        );
        // RFC 3339 timestamp, no tag.
        assert_eq!(
            fields(p, "<13>2026-11-24T20:01:01+01:00 host free text"),
            pairs(&[
                ("priority", "13"),
                ("timestamp", "2026-11-24T20:01:01+01:00"),
                ("hostname", "host"),
                ("message", "free text"),
            ])
        );
        for bad in [
            "Oct 11 22:14:15 mymachine su: msg", // no PRI
            "<34>hello world",                   // no timestamp
            "<34> Oct 11 22:14:15 host su: x",   // space before timestamp
            "<34>1 - - - - - -",                 // RFC 5424
        ] {
            assert_eq!(p.parse(bad), None, "{bad}");
        }
    }
}
