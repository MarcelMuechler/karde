//! MySQL and Percona file slow-query logs. The event header carries timings and counters,
//! then the query can span lines. See the MySQL reference manual's "The Slow Query Log".

use super::{FormatParser, Record};
use crate::model::{DataType, Format, Value};
use crate::tokens;

pub struct MysqlSlow;

const TIME: &str = "# Time:";
const USER: &str = "# User@Host:";
const LEGACY_USER: &str = "# User:";
const METRICS: &str = "# Query_time:";
const REQUIRED_METRICS: [&str; 4] = ["Query_time", "Lock_time", "Rows_sent", "Rows_examined"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Header<'a> {
    Time(&'a str, Option<&'a str>),
    User(&'a str),
}

pub(crate) fn header(line: &str) -> Option<Header<'_>> {
    if let Some(time) = line.strip_prefix(TIME) {
        let marker = time.find(USER).or_else(|| time.find(LEGACY_USER));
        let (time, user) = marker.map_or((time, None), |index| {
            let (time, user) = time.split_at(index);
            (time, user_header(user))
        });
        let time = time.trim();
        return (!time.is_empty() && (is_log_time(time) || user.is_some()))
            .then_some(Header::Time(time, user));
    }
    user_header(line).map(Header::User)
}

fn user_header(line: &str) -> Option<&str> {
    let user = line
        .strip_prefix(USER)
        .or_else(|| line.strip_prefix(LEGACY_USER))?
        .trim();
    user.contains('@').then_some(user)
}

fn is_log_time(time: &str) -> bool {
    if tokens::classify(time) == DataType::Timestamp {
        return true;
    }
    // Older releases use YYMMDD hh:mm:ss and may omit the hour's leading zero.
    let Some((date, clock)) = time.split_once(char::is_whitespace) else {
        return false;
    };
    if date.len() != 6 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut parts = clock.trim().split(':');
    let (Some(hours), Some(minutes), Some(seconds), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let valid = |part: &str, max| {
        part.bytes().all(|b| b.is_ascii_digit())
            && part.parse::<u8>().is_ok_and(|value| value <= max)
    };
    hours.len() <= 2
        && minutes.len() == 2
        && seconds.len() == 2
        && valid(hours, 23)
        && valid(minutes, 59)
        && valid(seconds, 60)
}

pub(crate) fn is_preamble(line: &str) -> bool {
    (line.ends_with("started with:")
        && ["mysqld,", "mysqld.exe,", "mariadbd,"]
            .iter()
            .any(|server| line.contains(server))
        && line.contains("Version:"))
        || (line.starts_with("Tcp port:") && line.contains("Unix socket:"))
        || line
            .split_ascii_whitespace()
            .eq(["Time", "Id", "Command", "Argument"])
}

fn push(record: &mut Record, field: &str, value: Value) {
    let field = field.to_ascii_lowercase();
    // The user line's Id and the extra header's Thread_id can describe the same thread.
    if field == "thread_id"
        && let Some((_, previous)) = record.iter_mut().find(|(key, _)| key == &field)
    {
        *previous = value;
    } else {
        record.push((field, value));
    }
}

fn user_fields(record: &mut Record, user: &str) -> Option<()> {
    if !user.contains('@') {
        return None;
    }
    let (user, id) = user
        .rsplit_once(" Id:")
        .and_then(|(user, id)| Some((user.trim_end(), Some(id.trim().parse::<i64>().ok()?))))
        .unwrap_or((user, None));
    push(record, "user_host", Value::Str(user.to_string()));
    if let Some(id) = id {
        push(record, "thread_id", Value::Int(id));
    }
    Some(())
}

fn label(word: &str) -> Option<&str> {
    let name = word.strip_suffix(':')?;
    (name.as_bytes().first()?.is_ascii_alphabetic()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then_some(name)
}

pub(crate) fn timing_header(line: &str) -> bool {
    if !line.starts_with(METRICS) {
        return false;
    }
    let mut words = line[2..].split_ascii_whitespace();
    REQUIRED_METRICS
        .into_iter()
        .all(|key| words.next().and_then(label) == Some(key) && words.next().is_some())
}

fn metric_fields(record: &mut Record, line: &str) -> Option<()> {
    let mut words = line.strip_prefix("# ")?.split_ascii_whitespace();
    for key in REQUIRED_METRICS {
        (label(words.next()?)? == key).then_some(())?;
        let text = words.next()?;
        let value = if key.ends_with("_time") {
            let time = text.parse::<f64>().ok()?;
            (time.is_finite() && time >= 0.0).then_some(Value::Float(time))?
        } else {
            let count = text.parse::<i64>().ok()?;
            (count >= 0).then_some(Value::Int(count))?
        };
        push(record, key, value);
    }
    extra_fields(record, words);
    Some(())
}

fn extra_fields<'a>(record: &mut Record, words: impl Iterator<Item = &'a str>) {
    let mut words = words.peekable();
    while let Some(key) = words.next().and_then(label) {
        let mut value = String::new();
        while let Some(word) = words.next_if(|word| label(word).is_none()) {
            if !value.is_empty() {
                value.push(' ');
            }
            value.push_str(word);
        }
        if !value.is_empty() {
            let value = value
                .parse::<i64>()
                .map_or_else(|_| Value::Str(value), Value::Int);
            push(record, key, value);
        }
    }
}

fn extra_header(line: &str) -> Option<&str> {
    let content = line.strip_prefix("# ")?;
    let first = content.split_ascii_whitespace().next()?;
    let key = label(first)?;
    (matches!(key, "Thread_id" | "Schema" | "QC_Hit" | "Filesort") || key.starts_with("InnoDB_"))
        .then_some(content)
}

fn statement_timestamp(line: &str) -> Option<i64> {
    let assign = line.strip_prefix("SET ")?.strip_suffix(';')?;
    let mut fields = assign.split(',').peekable();
    while let Some(field) = fields.next() {
        let (key, value) = field.trim().split_once('=')?;
        let number = value.parse::<i64>().ok().filter(|&n| n >= 0)?;
        match key {
            "timestamp" if fields.peek().is_none() => return Some(number),
            "last_insert_id" | "insert_id" => {}
            _ => return None,
        }
    }
    None
}

impl FormatParser for MysqlSlow {
    fn format(&self) -> Format {
        Format::MysqlSlow
    }

    fn message_field(&self) -> Option<&str> {
        Some("query")
    }

    fn parse(&self, block: &str) -> Option<Record> {
        let mut lines = block.lines().peekable();
        let mut record = Record::new();
        let first = *lines.peek()?;
        if !timing_header(first) {
            lines.next();
            match header(first)? {
                Header::Time(time, user) => {
                    push(&mut record, "time", Value::Str(time.to_string()));
                    let user = match user {
                        Some(user) => user,
                        None => match header(lines.next()?)? {
                            Header::User(user) => user,
                            Header::Time(..) => return None,
                        },
                    };
                    user_fields(&mut record, user)?;
                }
                Header::User(user) => user_fields(&mut record, user)?,
            }
        }

        let mut timing = false;
        while let Some(&line) = lines.peek() {
            if line.starts_with(METRICS) && !timing {
                metric_fields(&mut record, line)?;
                timing = true;
            } else if let Some(extra) = extra_header(line) {
                extra_fields(&mut record, extra.split_ascii_whitespace());
            } else if line != "# No InnoDB statistics available for this query" {
                break;
            }
            lines.next();
        }
        if !timing {
            return None;
        }

        let mut query: Vec<_> = lines.collect();
        let timestamp_line = query
            .first()
            .is_some_and(|line| line.starts_with("use ") && line.ends_with(';'))
            as usize;
        if let Some(timestamp) = query
            .get(timestamp_line)
            .and_then(|line| statement_timestamp(line))
        {
            if query[timestamp_line + 1..]
                .iter()
                .all(|line| line.trim().is_empty())
            {
                return None;
            }
            push(&mut record, "timestamp_unix", Value::Int(timestamp));
            // Keep a preceding USE in the query; it carries execution context.
            query.remove(timestamp_line);
        }
        let query = query.join("\n");
        if query.trim().is_empty() || !query.trim_end().ends_with(';') {
            return None;
        }
        push(&mut record, "query", Value::Str(query));
        Some(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_header_and_admin_command() {
        let block = concat!(
            "# Time: 071218 11:48:27 # User@Host: [SQL_SLAVE] @  []\n",
            "# Thread_id: 10  Schema: store\n",
            "# Query_time: 1  Lock_time: 0.000002  Rows_sent: 0  Rows_examined: 12\n",
            "# QC_Hit: No  Full_scan: Yes\n",
            "# administrator command: Refresh;",
        );
        let data = MysqlSlow.parse(block).unwrap();
        assert_eq!(
            data[0],
            ("time".into(), Value::Str("071218 11:48:27".into()))
        );
        assert!(data.contains(&("schema".into(), Value::Str("store".into()))));
        assert!(data.contains(&("rows_examined".into(), Value::Int(12))));
        assert!(data.contains(&("full_scan".into(), Value::Str("Yes".into()))));
        assert_eq!(
            data.last().unwrap(),
            &(
                "query".into(),
                Value::Str("# administrator command: Refresh;".into())
            )
        );
        assert!(MysqlSlow.parse(block.trim_end_matches(';')).is_none());
    }
}
