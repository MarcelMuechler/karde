//! Bounded sample for structure discovery, without loading the whole input.
//!
//! The head always comes from the input stream itself and is buffered, so it is still delivered
//! by [`Sampled::lines`]; this works for stdin and pipes, which can only be sampled from the
//! start. Regular files are additionally sampled from the middle and the end through a second
//! file handle. Regions never overlap.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

use crate::format::csv;
use crate::input::Input;
use crate::lines::{DEFAULT_MAX_LINE_LEN, Encoding, Lines, RawLine};
use crate::model::Source;

/// Upper bound of sampled lines.
pub const SAMPLE_LINES: usize = 10_000;
/// Upper bound of sampled bytes, the raw bytes of the lines (each line counts with at most the
/// analysis limit). A hard bound (#95); the decoded text of the sample comes on top, at most
/// about twice as much for UTF-16 or Latin-1.
pub const SAMPLE_BYTES: usize = 16 * 1024 * 1024;
/// Regions of a regular file: start, middle, end.
const REGIONS: usize = 3;

pub struct Sampled {
    pub source: Source,
    /// Sampled lines as text: only lines that can become structured events, i.e. complete and
    /// validly decoded (#79). The others would be raw events anyway and must not shape the
    /// schema.
    pub sample: Vec<String>,
    /// Sampled lines left out of [`Sampled::sample`]: invalid in the encoding, or longer than
    /// the analysis limit.
    pub excluded: usize,
    sample_lines: Vec<SampleLine>,
    sample_ended: bool,
    head: Vec<RawLine>,
    head_within_budget: usize,
    rest: Lines<Box<dyn BufRead>>,
}

#[derive(Clone, Copy)]
enum SampleLine {
    Text(usize),
    UnreadableDirective,
    Unavailable,
}

/// Budget per region: lines and bytes.
#[derive(Clone, Copy)]
struct Budget(usize, usize);

// Full discovery needs whole lines for replay. A preview stops even in the middle
// of a long line. One extra byte distinguishes an unterminated line at the budget
// from a prefix cut short by Take.
fn read_limit(budget: Budget, preview: bool) -> u64 {
    if preview {
        budget.1 as u64 + 1
    } else {
        u64::MAX
    }
}

/// Reads lines until the budget is used up. Returns whether the input ended first, and how many
/// of the lines in `out` are within the budget: a line that would exceed it is still read (it
/// must be replayed), but not sampled.
fn fill(
    lines: &mut impl Iterator<Item = io::Result<RawLine>>,
    Budget(max_lines, max_bytes): Budget,
    out: &mut Vec<RawLine>,
    limit: u64,
) -> io::Result<(bool, usize)> {
    let mut bytes = 0;
    for _ in 0..max_lines {
        let Some(line) = lines.next() else {
            return Ok((true, out.len()));
        };
        let line = line?;
        // The span excludes line endings. A line reaching the limit without
        // a terminator may be incomplete and must never shape the preview.
        if line.span.offset + line.span.len >= limit {
            return Ok((false, out.len()));
        }
        bytes += line.bytes.len();
        out.push(line);
        if bytes > max_bytes {
            return Ok((false, out.len() - 1));
        }
    }
    Ok((false, out.len()))
}

/// The line's text, if it can be parsed: complete and validly decoded.
fn text(line: &RawLine) -> Option<String> {
    line.text()
        .filter(|_| !line.truncated())
        .map(str::to_string)
}

/// Adds the eligible lines to `sample`; returns how many were left out.
fn add(lines: &[RawLine], sample: &mut Vec<String>, positions: &mut Vec<SampleLine>) -> usize {
    let before = sample.len();
    positions.extend(lines.iter().map(|line| {
        if let Some(text) = text(line) {
            sample.push(text);
            SampleLine::Text(line.bytes.len())
        } else if csv::starts_directive(line) {
            SampleLine::UnreadableDirective
        } else {
            SampleLine::Unavailable
        }
    }));
    lines.len() - (sample.len() - before)
}

impl Sampled {
    pub fn take(input: Input) -> io::Result<Self> {
        Self::collect(input, false)
    }

    pub(crate) fn preview(input: Input) -> io::Result<Self> {
        Self::collect(input, true)
    }

    fn collect(mut input: Input, preview: bool) -> io::Result<Self> {
        let source = input.source.clone();
        let sample_file = input.sample_file.take();
        let encoding = input.encoding;
        let regions = if sample_file.is_some() { REGIONS } else { 1 };
        let budget = Budget(SAMPLE_LINES / regions, SAMPLE_BYTES / regions);

        let reader = input.into_reader();
        let limit = read_limit(budget, preview);
        let reader: Box<dyn BufRead> = if preview {
            Box::new(reader.take(limit))
        } else {
            reader
        };
        let mut rest = Lines::new(reader, DEFAULT_MAX_LINE_LEN).with_encoding(encoding);
        let mut head = Vec::new();
        let (ended, within) = fill(&mut rest, budget, &mut head, limit)?;
        let mut sample_ended = ended;
        let mut sample = Vec::new();
        let mut sample_lines = Vec::new();
        let mut excluded = add(&head[..within], &mut sample, &mut sample_lines);

        if let (false, Some(mut file), Some(size)) = (ended, sample_file, source.capabilities.size)
        {
            // A cloned handle shares its cursor with the streaming reader, whose own buffer
            // still contains any lines it read ahead. Restore the physical cursor after sampling.
            let position = file.stream_position()?;
            // The head's byte length estimates how long a region is, so the last region can
            // end at the end of the file.
            let mut start = head.last().map_or(0, |l| l.span.offset + l.span.len);
            // A byte-limited preview can stop part way through its first line.
            // Use the entire window for the estimate even if no line was retained.
            let window = if preview && head.len() < budget.0 {
                limit
            } else {
                start
            };
            let last_start = size.saturating_sub(window);
            for k in 1..regions as u64 {
                start = start.max(last_start * k / (regions as u64 - 1));
                if encoding.is_utf16() {
                    start &= !1; // regions start on a code unit
                }
                let (region, ended) = sample_region(&mut file, start, budget, encoding, limit)?;
                sample_ended = ended;
                sample_lines.push(SampleLine::Unavailable); // A record cannot span separate regions.
                excluded += add(&region, &mut sample, &mut sample_lines);
                start = region.last().map_or(start, |l| l.span.offset + l.span.len);
            }
            file.seek(SeekFrom::Start(position))?;
        }
        Ok(Self {
            source,
            sample,
            excluded,
            sample_lines,
            sample_ended,
            head,
            head_within_budget: within,
            rest,
        })
    }

    pub(crate) fn head(&self) -> &[RawLine] {
        &self.head[..self.head_within_budget]
    }

    pub(crate) fn sample_ended(&self) -> bool {
        self.sample_ended
    }

    /// The sample in source order, preserving interruptions and original byte counts.
    pub(crate) fn record_lines(&self) -> impl Iterator<Item = Option<(&str, usize)>> {
        let mut texts = self.sample.iter();
        self.sample_lines.iter().map(move |line| match line {
            SampleLine::Text(size) => Some((texts.next().unwrap().as_str(), *size)),
            _ => None,
        })
    }

    /// Rows below an unreadable declaration have no known layout until the next declaration.
    pub(crate) fn declared_csv_lines(&self) -> impl Iterator<Item = &str> {
        let mut texts = self.sample.iter();
        let mut unknown_layout = false;
        self.sample_lines.iter().filter_map(move |line| match line {
            SampleLine::Text(_) => {
                let text = texts.next().unwrap();
                if unknown_layout {
                    unknown_layout = csv::directive(text).is_none();
                }
                (!unknown_layout).then_some(text.as_str())
            }
            SampleLine::UnreadableDirective => {
                unknown_layout = true;
                None
            }
            SampleLine::Unavailable => None,
        })
    }

    /// All lines of the input in order, including the buffered head.
    pub fn lines(self) -> impl Iterator<Item = io::Result<RawLine>> {
        self.head.into_iter().map(Ok).chain(self.rest)
    }
}

/// Samples lines starting at byte `start`, skipping the first one if it is partial.
fn sample_region(
    file: &mut File,
    start: u64,
    budget: Budget,
    encoding: Encoding,
    limit: u64,
) -> io::Result<(Vec<RawLine>, bool)> {
    let newline: &[u8] = match encoding {
        Encoding::Utf16Le => b"\n\0",
        Encoding::Utf16Be => b"\0\n",
        _ => b"\n",
    };
    let at_boundary = match start.checked_sub(newline.len() as u64) {
        Some(prior) => {
            file.seek(SeekFrom::Start(prior))?;
            let mut previous = [0; 2];
            let previous = &mut previous[..newline.len()];
            match file.read_exact(previous) {
                Ok(()) => previous == newline,
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => false,
                Err(err) => return Err(err),
            }
        }
        None => start == 0,
    };
    file.seek(SeekFrom::Start(start))?;
    let mut lines =
        Lines::new(BufReader::new(file).take(limit), DEFAULT_MAX_LINE_LEN).with_encoding(encoding);
    if !at_boundary {
        lines.next().transpose()?;
    }
    let mut region = Vec::new();
    let (ended, within) = fill(&mut lines, budget, &mut region, limit)?;
    // Regions are only sampled, not replayed: a line over the budget is just dropped.
    region.truncate(within);
    for line in &mut region {
        // Keep absolute offsets so a BOM at the region start is only stripped at source start.
        line.span.offset += start;
    }
    Ok((region, ended))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn preview_stops_inside_an_oversized_line() {
        let input = Input::from_reader("pipe", std::io::repeat(b'x').take(2 * SAMPLE_BYTES as u64))
            .unwrap();
        let sample = Sampled::preview(input).unwrap();
        assert!(sample.sample.is_empty());
        assert!(!sample.sample_ended());
    }

    #[test]
    fn preview_never_infers_from_a_cut_line() {
        for (data, expected) in [
            ("a\nbb", vec!["a", "bb"]),
            ("a\nbb\n", vec!["a", "bb"]),
            ("a\nbbbbbb", vec!["a"]),
        ] {
            let budget = Budget(10, 4);
            let limit = read_limit(budget, true);
            let mut lines = Lines::new(data.as_bytes().take(limit), DEFAULT_MAX_LINE_LEN);
            let mut out = Vec::new();
            fill(&mut lines, budget, &mut out, limit).unwrap();
            assert_eq!(
                out.iter().map(|l| l.text().unwrap()).collect::<Vec<_>>(),
                expected
            );
        }
    }

    fn numbered(n: usize) -> String {
        (0..n).map(|i| format!("line {i}\n")).collect()
    }

    fn index(line: &str) -> usize {
        line.strip_prefix("line ").unwrap().parse().unwrap()
    }

    #[test]
    fn stream_is_sampled_from_the_head_and_fully_replayed() {
        let data = numbered(SAMPLE_LINES + 500);
        let sampled =
            Sampled::take(Input::from_reader("pipe", std::io::Cursor::new(data.clone())).unwrap())
                .unwrap();
        assert_eq!(sampled.sample.len(), SAMPLE_LINES);
        assert_eq!(index(sampled.sample.last().unwrap()), SAMPLE_LINES - 1);
        let lines: Vec<RawLine> = sampled.lines().collect::<io::Result<_>>().unwrap();
        assert_eq!(lines.len(), SAMPLE_LINES + 500);
        assert!(
            lines
                .iter()
                .enumerate()
                .all(|(i, l)| l.span.line == i as u64 + 1)
        );
        assert_eq!(lines.last().unwrap().span.offset as usize + 11, data.len());
    }

    #[test]
    fn small_input_is_sampled_completely() {
        let sampled = Sampled::take(Input::from_reader("pipe", &b"a\nb"[..]).unwrap()).unwrap();
        assert_eq!(sampled.sample, ["a", "b"]);
    }

    #[test]
    fn regular_file_is_sampled_from_start_middle_and_end() {
        let n = 3 * SAMPLE_LINES;
        let path = std::env::temp_dir().join(format!("karde-sample-{}.log", std::process::id()));
        File::create(&path)
            .unwrap()
            .write_all(numbered(n).as_bytes())
            .unwrap();
        let sampled = Sampled::take(Input::open(&path).unwrap()).unwrap();
        let lines = sampled.lines().count();
        let sampled = Sampled::take(Input::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();

        assert_eq!(lines, n);
        let idx: Vec<usize> = sampled.sample.iter().map(|l| index(l)).collect();
        // The end region is estimated from the head; later lines are longer here.
        assert!(idx.len() <= SAMPLE_LINES && idx.len() > SAMPLE_LINES * 9 / 10);
        assert!(
            idx.windows(2).all(|w| w[0] < w[1]),
            "no duplicates, in order"
        );
        assert_eq!(idx[0], 0);
        assert!(idx.iter().any(|&i| (n / 3..n / 2).contains(&i)), "middle");
        assert!(*idx.last().unwrap() >= n - 2, "end");
    }

    #[test]
    fn short_regular_file_has_no_overlapping_regions() {
        // Fewer lines than the head budget: the head reaches the end, nothing is sampled twice.
        let path =
            std::env::temp_dir().join(format!("karde-sample-short-{}.log", std::process::id()));
        File::create(&path)
            .unwrap()
            .write_all(numbered(100).as_bytes())
            .unwrap();
        let sampled = Sampled::take(Input::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(sampled.sample.len(), 100);
    }

    #[test]
    fn file_sampling_and_replay_stay_on_the_opened_file() {
        let root =
            std::env::temp_dir().join(format!("karde-sample-rotated-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("active.log");
        let retired = root.join("rotated.log");
        let count = 3 * SAMPLE_LINES;
        let original = numbered(count);
        std::fs::write(&path, &original).unwrap();
        let input = Input::open(&path).unwrap();
        std::fs::rename(&path, &retired).unwrap();
        std::fs::write(&path, "replacement text\n".repeat(count)).unwrap();

        let sampled = Sampled::take(input).unwrap();
        assert!(sampled.sample.iter().all(|line| line.starts_with("line ")));
        assert!(index(sampled.sample.last().unwrap()) >= count - 2);
        let replayed: Vec<_> = sampled.lines().map(Result::unwrap).collect();
        assert_eq!(replayed.len(), count);
        assert!(
            replayed
                .iter()
                .zip(original.lines())
                .all(|(line, expected)| line.text() == Some(expected))
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sample_region_skips_only_a_partial_line() {
        let path =
            std::env::temp_dir().join(format!("karde-sample-boundary-{}.log", std::process::id()));
        let source = "one\r\n\u{feff}two\r\nthree\n";
        for encoding in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
            let bytes: Vec<_> = match encoding {
                Encoding::Utf16Le => source.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                Encoding::Utf16Be => source.encode_utf16().flat_map(u16::to_be_bytes).collect(),
                _ => source.as_bytes().to_vec(),
            };
            std::fs::write(&path, bytes).unwrap();
            let unit = if encoding.is_utf16() { 2 } else { 1 };
            for (offset, expected) in [
                (0, "one"),
                (5 * unit, "\u{feff}two"),
                (if unit == 1 { 8 } else { 6 * unit }, "three"),
            ] {
                let mut file = File::open(&path).unwrap();
                let (region, _) =
                    sample_region(&mut file, offset, Budget(10, 100), encoding, u64::MAX).unwrap();
                assert_eq!(region[0].text(), Some(expected), "{encoding:?} at {offset}");
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn byte_budget_is_a_hard_bound() {
        let data = "123456789\n".repeat(10);
        let mut lines = Lines::new(data.as_bytes(), DEFAULT_MAX_LINE_LEN);
        let mut out = Vec::new();
        let (ended, within) = fill(&mut lines, Budget(100, 25), &mut out, u64::MAX).unwrap();
        // 9 bytes per line: the third line would make 27 > 25; it is read for replay only.
        assert_eq!((ended, within, out.len()), (false, 2, 3));
        let (ended, within) = fill(&mut lines, Budget(100, 1000), &mut out, u64::MAX).unwrap();
        assert_eq!((ended, within, out.len()), (true, 10, 10));
    }
}
