use std::io::Cursor;
use std::time::Instant;

use loglens::format::{FormatParser, Record, parser};
use loglens::lines::{DEFAULT_MAX_LINE_LEN, Lines, RawLine};
use loglens::model::{ParserSpec, Value};
use loglens::profile;

const MAX_LINES: usize = 1000;
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Line,
    RowFirst,
    RecordFirst,
}

fn closing_quote(mut text: &str) -> Option<&str> {
    while let Some((_, rest)) = text.split_once('"') {
        if let Some(after_escape) = rest.strip_prefix('"') {
            text = after_escape;
        } else {
            return Some(rest);
        }
    }
    None
}

// Use the saved column count to reject an unclosed quote beyond the record's last cell.
fn opens_record(mut text: &str, columns: usize) -> bool {
    for _ in 0..columns {
        let rest = if let Some(quoted) = text.trim_start_matches(' ').strip_prefix('"') {
            let Some(rest) = closing_quote(quoted) else {
                return true;
            };
            rest.trim_start_matches(' ')
        } else {
            let Some((cell, rest)) = text.split_once(',') else {
                return false;
            };
            if cell.contains('"') {
                return false;
            }
            text = rest;
            continue;
        };
        let Some(next) = rest.strip_prefix(',') else {
            return false;
        };
        text = next;
    }
    false
}

fn replay(
    data: &[u8],
    csv: &dyn FormatParser,
    mode: Mode,
    mut emit: impl FnMut(usize, usize, Option<Record>),
) {
    let parse = |line: &RawLine| csv.parse(line.text().filter(|_| !line.truncated())?);
    let bounds = |line: &RawLine| {
        let start = line.span.offset as usize;
        (start, start + line.span.len as usize)
    };
    let mut pending = Vec::new();
    let mut bytes = 0;
    for line in Lines::new(Cursor::new(data), DEFAULT_MAX_LINE_LEN).map(Result::unwrap) {
        let (start, end) = bounds(&line);
        let text = line.text().filter(|_| !line.truncated());
        if !pending.is_empty() {
            let row = (mode == Mode::RowFirst).then(|| parse(&line)).flatten();
            if let Some(text) = text
                && bytes + line.bytes.len() <= MAX_BYTES
                && pending.len() < MAX_LINES
                && row.is_none()
            {
                let closes = closing_quote(text).is_some();
                bytes += line.bytes.len();
                pending.push(line);
                if !closes {
                    continue;
                }
                let record_start = bounds(&pending[0]).0;
                let input = std::str::from_utf8(&data[record_start..end]).unwrap();
                if let Some(record) = csv.parse(input) {
                    emit(record_start, end, Some(record));
                    pending.clear();
                    bytes = 0;
                    continue;
                }
                for old in pending.drain(..) {
                    let (start, end) = bounds(&old);
                    emit(start, end, parse(&old));
                }
                bytes = 0;
                continue;
            }

            for old in pending.drain(..) {
                let (start, end) = bounds(&old);
                emit(start, end, parse(&old));
            }
            bytes = 0;
        }
        let record = parse(&line);
        if record.is_none() && mode != Mode::Line && text.is_some_and(|text| opens_record(text, 4))
        {
            bytes = line.bytes.len();
            pending.push(line);
        } else {
            emit(start, end, record);
        }
    }
    for old in pending {
        let (start, end) = bounds(&old);
        emit(start, end, parse(&old));
    }
}

fn collect(data: &[u8], csv: &dyn FormatParser, mode: Mode) -> Vec<(usize, usize, Option<Record>)> {
    let mut rows = Vec::new();
    replay(data, csv, mode, |start, end, record| {
        rows.push((start, end, record))
    });
    let mut next = 0;
    for &(start, end, _) in &rows {
        assert_eq!(start, next);
        next = end
            + if data[end..].starts_with(b"\r\n") {
                2
            } else {
                usize::from(data[end..].starts_with(b"\n"))
            };
    }
    assert_eq!(next, data.len());
    rows
}

fn main() {
    let path = std::env::args_os().nth(1).unwrap();
    let doc = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let schemas = profile::read_all(&doc).unwrap();
    let [schema] = schemas.as_slice() else {
        panic!("expected exactly one CSV schema");
    };
    assert!(matches!(
        &schema.parser,
        ParserSpec::Csv { delimiter: ',', names, .. } if names.len() == 4
    ));
    let csv = parser(schema.format, &schema.parser).unwrap();
    let csv = csv.as_ref();

    for newline in ["\n", "\r\n"] {
        let good = "1,a,7,plain";
        let multiline = format!("2,b,8,\"line one{newline}line two \"\"quoted\"\"\"");
        let input = format!("{good}{newline}{multiline}{newline}{good}{newline}");
        let expected = csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(input.as_bytes())
            .records()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        assert_eq!(
            collect(input.as_bytes(), csv, Mode::Line)
                .iter()
                .filter(|row| row.2.is_some())
                .count(),
            2
        );
        for mode in [Mode::RowFirst, Mode::RecordFirst] {
            let actual = collect(input.as_bytes(), csv, mode);
            assert_eq!(actual.len(), expected.len());
            assert_eq!(actual[1].0, good.len() + newline.len());
            assert_eq!(actual[1].1 - actual[1].0, multiline.len());
            for (row, desired) in actual.iter().zip(&expected) {
                let fields = row.2.as_ref().unwrap();
                assert_eq!(fields.len(), desired.len());
                assert!(
                    fields
                        .iter()
                        .zip(desired.iter())
                        .all(|((_, value), expected)| *value == Value::Str(expected.into()))
                );
            }
            let unclosed = format!("2,b,8,\"broken{newline}{good}{newline}");
            assert!(collect(unclosed.as_bytes(), csv, mode)[1].2.is_some());
        }
        let ambiguous = format!("2,b,8,\"first{newline}{good}{newline}last\"{newline}");
        assert_eq!(
            collect(ambiguous.as_bytes(), csv, Mode::RecordFirst).len(),
            1
        );
        assert_eq!(collect(ambiguous.as_bytes(), csv, Mode::RowFirst).len(), 3);
    }

    for (lines, expected) in [(MAX_LINES, true), (MAX_LINES + 1, false)] {
        let data = format!(
            "2,b,8,\"first\n{}last\"\n1,a,7,plain\n",
            "\n".repeat(lines - 2)
        );
        for mode in [Mode::RowFirst, Mode::RecordFirst] {
            let events = collect(data.as_bytes(), csv, mode);
            assert_eq!(events[0].2.is_some(), expected);
            assert!(events.last().unwrap().2.is_some());
        }
    }
    for (size, expected) in [(MAX_BYTES, true), (MAX_BYTES + 1, false)] {
        let data = format!(
            "2,b,8,\"{}\n{}\"\n1,a,7,plain\n",
            "a".repeat(size / 2 - 7),
            "b".repeat(size - size / 2 - 1)
        );
        for mode in [Mode::RowFirst, Mode::RecordFirst] {
            let events = collect(data.as_bytes(), csv, mode);
            assert_eq!(events[0].2.is_some(), expected);
            assert!(events.last().unwrap().2.is_some());
        }
    }

    let data: String = (0..500_000)
        .map(|i| format!("{i},connector,{i},\"quote \"\"inside\"\" field\"\n"))
        .collect();
    println!("bytes {}", data.len());
    let mut modes = [Mode::Line, Mode::RowFirst, Mode::RecordFirst];
    for _ in 0..9 {
        for mode in modes {
            let mut rows = 0;
            let start = Instant::now();
            replay(data.as_bytes(), csv, mode, |_, _, record| {
                assert!(std::hint::black_box(record).is_some());
                rows += 1;
            });
            assert_eq!(rows, 500_000);
            println!(
                "{mode:?} {:.2}",
                data.len() as f64 / start.elapsed().as_secs_f64() / 1e6
            );
        }
        modes.reverse();
    }
}
