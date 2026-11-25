use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::process::ExitCode;

use loglens::discover::discover;
use loglens::input::Input;
use loglens::output;

const USAGE: &str = "\
usage: loglens parse <file> [--schema <out.json>]

<file> may be `-` for stdin.
  parse     structured events as JSON Lines on stdout;
            --schema writes the detected schema as JSON";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["parse", file] => parse(file, None),
        ["parse", file, "--schema", schema] | ["parse", "--schema", schema, file] => {
            parse(file, Some(schema))
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        // `loglens parse x | head` is not an error.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("loglens: {e}");
            ExitCode::FAILURE
        }
    }
}

fn parse(file: &str, schema: Option<&str>) -> io::Result<()> {
    let (structure, events) = discover(Input::open(Path::new(file))?)?;
    if let Some(path) = schema {
        let mut w = BufWriter::new(File::create(path)?);
        serde_json::to_writer_pretty(&mut w, &output::schema(&structure))?;
        writeln!(w)?;
        w.flush()?;
    }
    let mut out = BufWriter::new(io::stdout().lock());
    output::write_events(&mut out, &structure, events)?;
    out.flush()
}
