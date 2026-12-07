//! Reader setup, rotation and cancellation for live event streams.

use std::io::{self, Cursor, Read, Seek};
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel, sync_channel};
use std::time::Duration;

use super::{Events, InputItem, discover, with_schemas};
use crate::input::{Input, follow_reader, open_follow_file, sniff_live, unsupported_follow_input};
use crate::lines::{DEFAULT_MAX_LINE_LEN, Encoding, Lines};
use crate::model::{Compression, Format, Schema, Structure};

/// After this long without a new line, a followed file is idle and the last event is complete.
/// ponytail: continuation lines written later than this become raw events; adapt it if real
/// writers pause mid stack trace.
const IDLE: Duration = Duration::from_secs(1);

// A slot holds up to DEFAULT_MAX_LINE_LEN raw bytes, plus any decoded text. Bound
// read-ahead so a stalled event consumer cannot accumulate hundreds of large lines.
const FOLLOW_QUEUE_LINES: usize = 16;

/// Follows a growing regular file (#24): the structure is discovered from its current content
/// (or taken from `profile`), then every line from the start is an event, and the iterator
/// waits for new lines instead of ending. Templates keep being mined. Dropping the iterator
/// cancels its reader, including while it waits for an incomplete line.
pub fn follow(path: &Path, profile: Option<Vec<Schema>>) -> io::Result<(Structure, Events)> {
    follow_file(path, profile, false)
}

/// Follows the path across observed rotations and truncations, retaining the original
/// encoding and schemas. Each replacement begins a new generation of raw lines.
pub fn follow_by_name(
    path: &Path,
    profile: Option<Vec<Schema>>,
) -> io::Result<(Structure, Events)> {
    follow_file(path, profile, true)
}

fn follow_file(
    path: &Path,
    profile: Option<Vec<Schema>>,
    by_name: bool,
) -> io::Result<(Structure, Events)> {
    let mut file = open_follow_file(path)?;
    // Too short for a byte order mark: the live reader decides the encoding (#360).
    let undecided = file.metadata()?.len() < 2;
    let input = Input::from_file(path, file.try_clone()?)?;
    if input.source.compression != Compression::None || !input.source.capabilities.rereadable {
        return Err(unsupported_follow_input());
    }
    let mut encoding = (!undecided).then_some(input.encoding);
    let (mut structure, mut events) = match profile {
        Some(schemas) => with_schemas(input, schemas)?,
        None => discover(input)?,
    };
    // The startup snapshot may end midway through the first JSON record.
    events.pending_json_group = events.grouper.is_none()
        && structure
            .schemas
            .first()
            .is_some_and(|s| s.format == Format::JsonLines);
    // XML needs more than the first line to tell where its records are.
    events.held = (events.grouper.is_none()
        && structure
            .schemas
            .first()
            .is_some_and(|s| s.format == Format::Xml))
    .then(Vec::new);
    // The size grows; progress would only be misleading.
    structure.source.capabilities.size = None;
    // The startup date cannot supply years for future events.
    structure.source.modified = None;
    let (tx, rx) = sync_channel(FOLLOW_QUEUE_LINES);
    let (stop, cancelled) = channel();
    file.rewind()?;
    let mut reader = follow_reader(file, cancelled, by_name.then_some(path))?;
    // A thread, so that waiting for data does not block the idle check.
    std::thread::spawn(move || {
        let mut generation = 0;
        loop {
            let mut head = Vec::new();
            if encoding.is_none() {
                match sniff_live(&mut reader) {
                    Ok(sniffed) => (head, encoding) = sniffed,
                    Err(error) => {
                        let _ = tx.send(Err(error));
                        return;
                    }
                }
            }
            let lines = Lines::new(Cursor::new(head).chain(&mut reader), DEFAULT_MAX_LINE_LEN);
            for line in lines.with_encoding(encoding.unwrap_or(Encoding::Utf8)) {
                let line = line.map(|mut line| {
                    line.generation = by_name.then_some(generation);
                    InputItem::Line(line)
                });
                if tx.send(line).is_err() {
                    return;
                }
            }
            if !reader.get_mut().advance() || tx.send(Ok(InputItem::Boundary)).is_err() {
                return;
            }
            generation += 1;
        }
    });
    events.lines = Box::new(Followed {
        lines: rx,
        _stop: stop,
    });
    Ok((structure, events))
}

/// Lines of a followed file; `WouldBlock` when none arrived for [`IDLE`].
struct Followed {
    lines: Receiver<io::Result<InputItem>>,
    // Disconnects the cancellation channel when the iterator is dropped.
    _stop: Sender<()>,
}

impl Iterator for Followed {
    type Item = io::Result<InputItem>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.lines.recv_timeout(IDLE) {
            Ok(line) => Some(line),
            Err(RecvTimeoutError::Timeout) => Some(Err(io::ErrorKind::WouldBlock.into())),
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }
}
