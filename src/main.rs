use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::process::ExitCode;

use loglens::discover::discover;
use loglens::input::Input;
use loglens::model::Structure;
use loglens::output::{self, Counts};

const USAGE: &str = "\
usage: loglens inspect <file>
       loglens parse <file> [--schema <out.json>]

<file> may be `-` for stdin.
  inspect   summary of the detected format and fields
  parse     structured events as JSON Lines on stdout;
            --schema writes the detected schema as JSON";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["inspect", file] => inspect(file),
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

fn inspect(file: &str) -> io::Result<()> {
    let (structure, events) = discover(Input::open(Path::new(file))?)?;
    let counts = output::write_events(&mut io::sink(), &structure, events)?;
    let mut out = io::stdout().lock();
    write!(out, "{}", summary(&structure, counts))
}

fn summary(st: &Structure, counts: Counts) -> String {
    let mut s = format!("source:  {} ({})\n", st.source.name, st.source.encoding);
    let Some(schema) = st.schemas.first() else {
        s += "format:  not detected, all lines kept raw\n";
        s += &format!("lines:   {}\n", counts.raw);
        return s;
    };
    s += &format!(
        "format:  {} (confidence {:.2})\n",
        output::format_name(schema.format),
        schema.confidence.get()
    );
    s += &format!(
        "lines:   {} ({} structured, {} raw)\n\nfields:\n",
        counts.structured + counts.raw,
        counts.structured,
        counts.raw
    );
    let width = schema
        .fields
        .iter()
        .map(|f| f.name.len())
        .max()
        .unwrap_or(0)
        .max(4);
    s += &format!(
        "  {:width$}  {:9}  {:8}  confidence\n",
        "name", "type", "optional"
    );
    for f in &schema.fields {
        s += &format!(
            "  {:width$}  {:9}  {:8}  {:.2}\n",
            f.name,
            output::type_name(&f.data_type),
            if f.optional { "yes" } else { "no" },
            f.type_confidence.get()
        );
    }
    s
}
