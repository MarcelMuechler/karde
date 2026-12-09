//! CSV and TSV: delimiter, quoting (RFC 4180) and an optional header row, discovered from the
//! sample. W3C extended (IIS) and Zeek logs name their columns in a `#Fields` directive (#162).
//!
//! Only `,`, `;` and tab count as delimiters; `|`-separated headers in front of a free-text
//! message are text logs (#7). A line is a record only with exactly the discovered column count,
//! so text that merely contains commas does not pass. Quoted fields spanning several lines are not
//! joined: their lines stay raw.

use std::collections::{HashMap, HashSet};

use super::{FormatParser, Record};
use crate::lines::RawLine;
use crate::model::{Confidence, DataType, Format, ParserSpec, Value};
use crate::tokens;

#[derive(Debug, Clone, PartialEq)]
pub struct Csv {
    delimiter: char,
    /// Column names: from the header row, else `field_1`, `field_2`, ….
    names: Vec<String>,
    /// The header row itself; it is no event and stays raw. A recognized directive header makes
    /// every `#` line a non-record and `-` an empty value.
    header: Option<String>,
}

/// Fewer columns are too common in text (`10:00:00,001 INFO ...`).
const MIN_COLUMNS: usize = 3;
/// Share of sample lines that must have the most common column count.
// ponytail: fixed threshold like format::MIN_SCORE; calibration belongs to #63.
const MIN_CONSISTENT: f32 = 0.9;

struct Cell {
    value: String,
    quoted: bool,
}

impl Cell {
    fn unquoted(value: &str) -> Option<Self> {
        (!value.contains('"')).then(|| Self {
            value: value.to_string(),
            quoted: false,
        })
    }
}

/// Splits a line into cells. `None` for broken quoting: a quote inside an unquoted cell, text
/// after a closing quote, an unclosed quote. Unquoted cells are trimmed of spaces.
fn split(line: &str, delimiter: char) -> Option<Vec<Cell>> {
    let mut cells = Vec::new();
    let mut rest = line;
    loop {
        let trimmed = rest.trim_start_matches(' ');
        let (cell, after) = match trimmed.strip_prefix('"') {
            Some(quoted) => {
                let (cell, after) = unquote(quoted)?;
                let after = after.trim_start_matches(' ');
                (cell, after)
            }
            None => {
                let end = rest.find(delimiter).unwrap_or(rest.len());
                (Cell::unquoted(rest[..end].trim_matches(' '))?, &rest[end..])
            }
        };
        cells.push(cell);
        match after.strip_prefix(delimiter) {
            Some(next) => rest = next,
            None if after.is_empty() => return Some(cells),
            None => return None,
        }
    }
}

/// W3C extended logs use runs of horizontal whitespace between fields. Unlike a CSV
/// delimiter, a repeated separator does not add an empty cell.
fn split_directive(line: &str, delimiter: char) -> Option<Vec<Cell>> {
    if delimiter != ' ' {
        return split(line, delimiter);
    }
    let mut rest = line.trim_matches([' ', '\t']);
    let mut cells = Vec::new();
    while !rest.is_empty() {
        let (cell, after) = match rest.strip_prefix('"') {
            Some(quoted) => unquote(quoted)?,
            None => {
                let end = rest.find([' ', '\t']).unwrap_or(rest.len());
                (Cell::unquoted(&rest[..end])?, &rest[end..])
            }
        };
        if !after.is_empty() && !after.starts_with([' ', '\t']) {
            return None;
        }
        cells.push(cell);
        rest = after.trim_start_matches([' ', '\t']);
    }
    Some(cells)
}

/// Content of a quoted cell after its opening `"` (`""` is a quote) and the rest of the line.
fn unquote(s: &str) -> Option<(Cell, &str)> {
    let mut cell = String::new();
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        if c != '"' {
            cell.push(c);
        } else if s[i + 1..].starts_with('"') {
            cell.push('"');
            chars.next();
        } else {
            return Some((
                Cell {
                    value: cell,
                    quoted: true,
                },
                &s[i + 1..],
            ));
        }
    }
    None
}

impl Csv {
    /// Delimiter with the most columns that splits nearly all lines into the same count; the
    /// first line is the header if it looks like one ([`is_header`]).
    pub fn discover(sample: &[&str]) -> Option<Self> {
        if let Some(csv) = Self::from_directive(sample) {
            return Some(csv);
        }
        [',', '\t', ';']
            .into_iter()
            .filter_map(|delimiter| Self::discover_with_delimiter(sample, delimiter))
            .max_by_key(|csv| csv.names.len())
    }

    fn discover_with_delimiter(sample: &[&str], delimiter: char) -> Option<Self> {
        let columns = consistent_columns(sample, delimiter)?;
        let rows: Vec<Vec<Cell>> = sample
            .iter()
            .filter_map(|l| split(l, delimiter))
            .filter(|c| c.len() == columns)
            .collect();
        let first = split(sample[0], delimiter)
            .filter(|_| sample.len() > 1)
            .map(|row| row.into_iter().map(|cell| cell.value).collect::<Vec<_>>());
        // A constant number of delimiters alone is no evidence (#154): punctuated text has it, too.
        let typed = (0..columns).any(|i| {
            let n = rows.iter().filter(|r| is_typed(&r[i].value)).count();
            n as f32 >= MIN_CONSISTENT * rows.len() as f32
        });
        let (names, header) = match first {
            Some(first) if is_header(&first, &rows[1..]) => (first, Some(sample[0].to_string())),
            _ if !typed => return None,
            _ => ((1..=columns).map(|i| format!("field_{i}")).collect(), None),
        };
        Some(Self {
            delimiter,
            names,
            header,
        })
    }

    /// Columns named by a directive: `#Fields: date time …` (W3C, IIS, Windows Firewall),
    /// `#fields\tts\t…` (Zeek), also with tab separated data (CloudFront) or comma separated
    /// names and data (Exchange message tracking). The delimiter is the one that splits the data
    /// lines into as many cells as there are names (#185).
    fn from_directive(sample: &[&str]) -> Option<Self> {
        let (line, body) = sample
            .iter()
            .find_map(|&line| Some((line, directive(line)?)))?;
        ['\t', ',', ' '].into_iter().find_map(|delimiter| {
            let names = directive_names(body.columns, delimiter)
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>();
            let data = declared_records(sample, delimiter, &names, body);
            let fits = data
                .iter()
                .filter(|l| split_directive(l, delimiter).is_some_and(|c| c.len() == names.len()))
                .count();
            if data.is_empty() || (fits as f32) < MIN_CONSISTENT * data.len() as f32 {
                return None;
            }
            Self::from_spec(&ParserSpec::Csv {
                delimiter,
                names,
                header: Some(line.to_string()),
            })
        })
    }

    pub fn from_spec(spec: &ParserSpec) -> Option<Self> {
        let ParserSpec::Csv {
            delimiter,
            names,
            header,
        } = spec
        else {
            return None;
        };
        let mut distinct = HashSet::with_capacity(names.len());
        let unique = names.iter().all(|name| distinct.insert(name));
        (names.len() >= 2 && unique).then(|| Self {
            delimiter: *delimiter,
            names: names.clone(),
            header: header.clone(),
        })
    }

    /// Lines of the sample that are records, i.e. without the header row.
    pub fn records<'a>(&self, sample: &[&'a str]) -> Vec<&'a str> {
        if let Some(header) = self.header.as_deref().and_then(directive) {
            return declared_records(sample, self.delimiter, &self.names, header);
        }
        let skip = usize::from(self.header.is_some());
        sample.iter().skip(skip).copied().collect()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Directive<'a> {
    marker: &'static str,
    columns: &'a str,
}

impl Directive<'_> {
    fn matches(self, observed: Directive<'_>, delimiter: char, names: &[String]) -> bool {
        self.marker == observed.marker && directive_names(observed.columns, delimiter) == names
    }
}

const DIRECTIVE_MARKERS: [&str; 2] = ["#Fields:", "#fields\t"];

pub(crate) fn directive(line: &str) -> Option<Directive<'_>> {
    DIRECTIVE_MARKERS.into_iter().find_map(|marker| {
        Some(Directive {
            marker,
            columns: line.strip_prefix(marker)?.trim(),
        })
    })
}

pub(crate) fn starts_directive(line: &RawLine) -> bool {
    DIRECTIVE_MARKERS
        .into_iter()
        .any(|marker| line.starts_with_ascii(marker))
}

pub(crate) fn has_directive(spec: &ParserSpec) -> bool {
    matches!(spec, ParserSpec::Csv { header: Some(header), .. } if directive(header).is_some())
}

fn directive_names(body: &str, delimiter: char) -> Vec<&str> {
    let mut names: Vec<&str> = body.split(delimiter).map(str::trim).collect();
    if delimiter == ' ' || names.len() < 2 {
        names = body.split_whitespace().collect();
    }
    names.retain(|name| !name.is_empty());
    names
}

/// An unreadable declaration has no known columns, so no declared layout can claim it.
pub(crate) fn matches_directive(spec: &ParserSpec, observed: Option<Directive<'_>>) -> bool {
    let ParserSpec::Csv {
        delimiter,
        names,
        header,
    } = spec
    else {
        return true;
    };
    header
        .as_deref()
        .and_then(directive)
        .is_none_or(|expected| {
            observed.is_some_and(|line| expected.matches(line, *delimiter, names))
        })
}

/// Keep data belonging to this layout when the sample contains several declared sections.
/// A profile or sample may begin partway into a section, so use the layout until a directive
/// explicitly changes it.
pub(crate) fn declared_records<'a>(
    sample: &[&'a str],
    delimiter: char,
    names: &[String],
    expected: Directive<'_>,
) -> Vec<&'a str> {
    let mut matches = true;
    sample
        .iter()
        .copied()
        .filter(|line| {
            if let Some(observed) = directive(line) {
                matches = expected.matches(observed, delimiter, names);
            }
            matches && !line.starts_with('#') && !line.trim().is_empty()
        })
        .collect()
}

pub(crate) fn space_w3c_columns(spec: &ParserSpec) -> Option<&[String]> {
    let ParserSpec::Csv {
        delimiter: ' ',
        names,
        header: Some(header),
    } = spec
    else {
        return None;
    };
    header.starts_with("#Fields:").then_some(names)
}

/// Additional space-delimited W3C layouts require evidence in a contiguous sample prefix.
pub(crate) fn additional_w3c_layouts<'a>(
    head: &'a [RawLine],
    primary: &ParserSpec,
    limit: usize,
) -> Vec<(Csv, Confidence, Vec<&'a str>)> {
    let Some(primary_names) = space_w3c_columns(primary) else {
        return Vec::new();
    };

    let mut ids = HashMap::new();
    let mut layouts: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut active: Option<usize> = None;
    for raw in head {
        let Some(line) = raw.text().filter(|_| !raw.truncated()) else {
            if starts_directive(raw) {
                active = None;
            }
            continue;
        };
        if let Some(observed) = directive(line) {
            active = None;
            if observed.marker == "#Fields:" {
                let names = directive_names(observed.columns, ' ');
                if names != primary_names {
                    active = Some(*ids.entry(names).or_insert_with(|| {
                        let id = layouts.len();
                        layouts.push((line, Vec::new()));
                        id
                    }));
                }
            }
        } else if let Some(id) = active
            && !line.starts_with('#')
            && !line.trim().is_empty()
        {
            layouts[id].1.push(line);
        }
    }

    layouts
        .into_iter()
        .filter_map(|(header, rows)| {
            let names = directive_names(directive(header)?.columns, ' ')
                .into_iter()
                .map(str::to_string)
                .collect();
            let csv = Csv::from_spec(&ParserSpec::Csv {
                delimiter: ' ',
                names,
                header: Some(header.to_string()),
            })?;
            let fits = rows.iter().filter(|row| csv.parse(row).is_some()).count();
            if fits < 3 {
                return None;
            }
            let score = fits as f32 / rows.len() as f32;
            (score >= MIN_CONSISTENT).then(|| (csv, Confidence::new(score).unwrap(), rows))
        })
        .take(limit)
        .collect()
}

/// Most common column count, if it is at least [`MIN_COLUMNS`] and shared by nearly all lines.
fn consistent_columns(sample: &[&str], delimiter: char) -> Option<usize> {
    let counts: Vec<usize> = sample
        .iter()
        .map(|l| split(l, delimiter).map_or(0, |c| c.len()))
        .collect();
    let mut shares: HashMap<usize, usize> = HashMap::new();
    for &c in &counts {
        *shares.entry(c).or_default() += 1;
    }
    let share = |n: usize| shares[&n];
    let n = counts.iter().copied().max_by_key(|&n| (share(n), n))?;
    (n >= MIN_COLUMNS && share(n) as f32 >= MIN_CONSISTENT * counts.len() as f32).then_some(n)
}

/// A number, timestamp, address, …: neither empty nor just text.
fn is_typed(cell: &str) -> bool {
    !cell.is_empty() && tokens::classify(cell) != DataType::String
}

/// The first row is a header if its cells are distinct, non-empty names, and at least one
/// column has a typed value (number, timestamp, …) in every other row: then the first row
/// differs in kind from the data. With only text columns it cannot be told apart, and the row
/// stays data.
fn is_header(first: &[String], data: &[Vec<Cell>]) -> bool {
    if first.len() != data.first().map_or(0, Vec::len) {
        return false;
    }
    let name = |c: &String| !c.is_empty() && tokens::classify(c) == DataType::String;
    let distinct = first.iter().collect::<HashSet<_>>().len() == first.len();
    let typed_column = (0..first.len()).any(|i| data.iter().all(|r| is_typed(&r[i].value)));
    first.iter().all(name) && distinct && typed_column
}

impl FormatParser for Csv {
    fn format(&self) -> Format {
        Format::Csv
    }

    fn spec(&self) -> ParserSpec {
        ParserSpec::Csv {
            delimiter: self.delimiter,
            names: self.names.clone(),
            header: self.header.clone(),
        }
    }

    /// Empty cells are missing fields; all values are text, their type is inferred later.
    fn parse(&self, line: &str) -> Option<Record> {
        let header = self.header.as_deref();
        let directive = header.and_then(directive);
        if header == Some(line) || (directive.is_some() && line.starts_with('#')) {
            return None;
        }
        let w3c = matches!(self.delimiter, ' ' | '\t')
            && directive.is_some_and(|header| header.marker == "#Fields:");
        let present = |cell: &Cell| {
            (w3c && cell.quoted)
                || (!cell.value.is_empty() && (directive.is_none() || cell.value != "-"))
        };
        let cells = if directive.is_some() {
            split_directive(line, self.delimiter)?
        } else {
            split(line, self.delimiter)?
        };
        if cells.len() != self.names.len() {
            return None;
        }
        Some(
            self.names
                .iter()
                .zip(cells)
                .filter(|(_, cell)| present(cell))
                .map(|(name, cell)| (name.clone(), Value::Str(cell.value)))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(line: &str, d: char) -> Option<Vec<String>> {
        split(line, d).map(|row| row.into_iter().map(|cell| cell.value).collect())
    }

    #[test]
    fn quoting() {
        assert_eq!(
            cells(r#"a, "b,c" ,"say ""hi""",,"""#, ','),
            Some(vec![
                "a".into(),
                "b,c".into(),
                r#"say "hi""#.into(),
                "".into(),
                "".into()
            ])
        );
        for bad in [r#"a,b"c,d"#, r#"a,"b"c,d"#, r#"a,"b,c"#] {
            assert_eq!(cells(bad, ','), None, "{bad}");
        }
        assert_eq!(
            cells("x\ty z\t", '\t'),
            Some(vec!["x".into(), "y z".into(), "".into()])
        );
    }

    #[test]
    fn header_and_delimiter() {
        let sample = [
            "time,level,user,message",
            "2026-11-24T10:00:00Z,INFO,bob,\"login ok, welcome\"",
            "2026-11-24T10:00:01Z,WARN,,disk full",
        ];
        let csv = Csv::discover(&sample).unwrap();
        assert_eq!(csv.delimiter, ',');
        assert_eq!(csv.names, ["time", "level", "user", "message"]);
        assert_eq!(csv.parse(sample[0]), None);
        assert_eq!(csv.records(&sample), sample[1..]);
        let r = csv.parse(sample[2]).unwrap();
        let keys: Vec<&str> = r.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["time", "level", "message"]);
        assert_eq!(csv.parse("a,b"), None);
    }

    #[test]
    fn directive_names_the_columns() {
        // W3C extended (IIS), space separated; `-` is no value, directives are no records.
        let w3c = [
            "#Software: Microsoft Internet Information Services 10.0",
            "#Fields: date time c-ip cs-method sc-status",
            "2026-11-30 00:00:01 10.0.0.7 GET 200",
            "2026-11-30 00:00:02 - POST 500",
        ];
        let csv = Csv::discover(&w3c).unwrap();
        assert_eq!(
            csv.names,
            ["date", "time", "c-ip", "cs-method", "sc-status"]
        );
        assert_eq!(csv.records(&w3c), &w3c[2..]);
        assert_eq!(csv.parse(w3c[0]), None);
        assert_eq!(csv.parse(w3c[3]).unwrap().len(), 4);
        // Zeek, tab separated.
        let zeek = [
            "#separator \\x09",
            "#fields\tts\tuid\tproto",
            "1.5\tCx1\ttcp",
        ];
        let csv = Csv::discover(&zeek).unwrap();
        assert_eq!((csv.delimiter, csv.names.len()), ('\t', 3));
        assert_eq!(Csv::from_spec(&csv.spec()), Some(csv));
        // CloudFront: names space separated, data tab separated; Exchange: commas (#185).
        let cloudfront = [
            "#Version: 1.0",
            "#Fields: date time c-ip sc-status",
            "2026-12-02\t08:00:01\t10.0.0.7\t200",
        ];
        let csv = Csv::discover(&cloudfront).unwrap();
        assert_eq!((csv.delimiter, csv.names.len()), ('\t', 4));
        let exchange = [
            "#Fields: date-time,client-ip,event-id",
            "2026-12-02T08:00:00Z,10.1.0.1,RECEIVE",
        ];
        let csv = Csv::discover(&exchange).unwrap();
        assert_eq!((csv.delimiter, csv.names[1].as_str()), (',', "client-ip"));
        assert_eq!(csv.parse(exchange[0]), None);
    }

    #[test]
    fn w3c_fields_allow_mixed_whitespace_and_quoted_values() {
        let sample = [
            "#Fields: date request status",
            "2026-03-04  \t\"GET /some path\" \t 200",
            "2026-03-05 \"GET /next\" 404",
        ];
        let csv = Csv::discover(&sample).unwrap();
        assert_eq!(csv.delimiter, ' ');
        let row = csv.parse(sample[1]).unwrap();
        assert_eq!(
            row[1],
            ("request".into(), Value::Str("GET /some path".into()))
        );
        assert_eq!(row[2], ("status".into(), Value::Str("200".into())));
        assert!(csv.parse("2026-03-05 \"GET /next\"404").is_none());
    }

    #[test]
    fn w3c_omission_is_distinct_from_quoted_empty_and_dash() {
        let header = "#Fields: absent empty dash";
        for row in ["- \"\" \"-\"", "-\t\"\"\t\"-\""] {
            let csv = Csv::discover(&[header, row]).unwrap();
            assert_eq!(
                csv.parse(row).unwrap(),
                [
                    ("empty".into(), Value::Str(String::new())),
                    ("dash".into(), Value::Str("-".into())),
                ]
            );
        }
    }

    #[test]
    fn delimiter_candidates_need_type_evidence() {
        let sample = [
            "2026-03-04,101,alpha;beta;gamma",
            "2026-03-05,102,one;two;three",
            "2026-03-06,103,red;green;blue",
        ];
        let csv = Csv::discover(&sample).unwrap();
        assert_eq!(csv.delimiter, ',');
        assert_eq!(
            csv.parse(sample[0]).unwrap()[2],
            ("field_3".into(), Value::Str("alpha;beta;gamma".into()))
        );
    }

    #[test]
    fn without_header() {
        let sample = ["alice;berlin;7", "bob;paris;8"];
        let csv = Csv::discover(&sample).unwrap();
        assert_eq!((csv.delimiter, csv.header.as_deref()), (';', None));
        assert_eq!(csv.names, ["field_1", "field_2", "field_3"]);
        assert!(csv.parse(sample[0]).is_some());
        let tsv = ["1\t2\t3", "4\t5\t6"];
        assert_eq!(Csv::discover(&tsv).unwrap().delimiter, '\t');
    }

    #[test]
    fn text_logs_are_not_csv() {
        for sample in [
            // One comma: two columns only.
            &[
                "2026-11-24 10:00:00,001 INFO a: x",
                "2026-11-24 10:00:01,002 INFO a: y",
            ][..],
            // Varying comma counts.
            &["a, b, c happened", "d happened", "e, f", "g, h, i, j"],
            // No typed column (#154).
            &["alice;berlin;red", "bob;paris;blue"],
            &["GET [s=1;i=2;b=3;m=4]", "PUT [s=5;i=6;b=7;m=8]"],
            // JSON: quotes in unquoted cells.
            &[r#"{"a":1,"b":2,"c":3}"#, r#"{"a":4,"b":5,"c":6}"#],
        ] {
            assert_eq!(Csv::discover(sample), None, "{sample:?}");
        }
    }
}
