//! Message-only adapter for the reference comparison. Read one message per line.

use std::io::{self, BufRead, Write};

use karde::drain::{Drain, text};

fn main() -> io::Result<()> {
    let mut drain = Drain::default();
    let mut ids = Vec::new();
    for line in io::stdin().lock().lines() {
        ids.push(drain.add(&line?));
    }
    let templates: Vec<_> = drain.templates().iter().map(text).collect();
    let mut output = io::BufWriter::new(io::stdout().lock());
    for id in ids {
        serde_json::to_writer(&mut output, &id.map(|id| &templates[id]))?;
        writeln!(output)?;
    }
    output.flush()
}
