//! For a single text schema, header parsing is independent of event assembly and mining.

use std::io;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::{self, JoinHandle};

use super::{EventParser, InputItem};
use crate::model::Schema;
use crate::text::TextParser;

type Batch = Vec<io::Result<InputItem>>;
type LineStream = Box<dyn Iterator<Item = io::Result<InputItem>>>;

// Keep a batch ready for the worker while it parses the current one.
const IN_FLIGHT: usize = 2;
const BATCH_LINES: usize = 256;
const BATCH_BYTES: usize = 512 * 1024;

pub(super) struct ParseAhead {
    source: LineStream,
    jobs: Option<SyncSender<Batch>>,
    done: Option<Receiver<Batch>>,
    worker: Option<JoinHandle<()>>,
    ready: std::vec::IntoIter<io::Result<InputItem>>,
    pending: usize,
}

impl ParseAhead {
    pub(super) fn start(source: LineStream, schema: Schema) -> io::Result<Self> {
        let parser = TextParser::from_spec(&schema.parser)
            .ok_or_else(|| io::Error::other("invalid text parser for read-ahead"))?;
        let (jobs, queue) = sync_channel::<Batch>(IN_FLIGHT);
        let (result, done) = sync_channel(IN_FLIGHT);
        let worker = thread::Builder::new()
            .name("loglens-text-parser".into())
            .spawn(move || {
                let parser = EventParser::new(Box::new(parser), schema);
                for batch in queue {
                    let batch = batch
                        .into_iter()
                        .map(|item| match item {
                            Ok(InputItem::Line(line)) => {
                                let event = line.text().filter(|_| !line.truncated()).map_or_else(
                                    || line.raw_event(),
                                    |text| parser.parse_event(text, line.span, 0),
                                );
                                Ok(InputItem::Parsed(line, event))
                            }
                            item => item,
                        })
                        .collect();
                    if result.send(batch).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            source,
            jobs: Some(jobs),
            done: Some(done),
            worker: Some(worker),
            ready: Vec::new().into_iter(),
            pending: 0,
        })
    }

    fn fill(&mut self) -> io::Result<()> {
        while self.pending < IN_FLIGHT
            && let Some(jobs) = &self.jobs
        {
            let mut batch = Vec::with_capacity(BATCH_LINES);
            let mut bytes = 0;
            while batch.len() < BATCH_LINES && bytes < BATCH_BYTES {
                let Some(item) = self.source.next() else {
                    break;
                };
                if let Ok(InputItem::Line(line)) = &item {
                    bytes += line.bytes.len();
                }
                batch.push(item);
            }
            if batch.is_empty() {
                self.jobs = None;
                break;
            }
            jobs.send(batch).map_err(|_| worker_stopped())?;
            self.pending += 1;
        }
        Ok(())
    }

    fn refill(&mut self) -> io::Result<()> {
        self.fill()?;
        if self.pending > 0 {
            let done = self.done.as_ref().expect("active parser receiver");
            self.ready = done.recv().map_err(|_| worker_stopped())?.into_iter();
            self.pending -= 1;
        }
        Ok(())
    }
}

impl Iterator for ParseAhead {
    type Item = io::Result<InputItem>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(item) = self.ready.next() {
            return Some(item);
        }
        if let Err(error) = self.refill() {
            self.jobs = None;
            self.pending = 0;
            return Some(Err(error));
        }
        self.ready.next()
    }
}

impl Drop for ParseAhead {
    fn drop(&mut self) {
        drop(self.jobs.take());
        drop(self.done.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn worker_stopped() -> io::Error {
    io::Error::other("text parser worker stopped")
}
