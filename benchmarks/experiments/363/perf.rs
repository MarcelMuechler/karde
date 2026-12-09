use std::hint::black_box;
use std::path::Path;
use std::time::Instant;

use loglens::{discover::with_schemas, input::Input, profile};

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    let path = Path::new(&args[1]);
    let bytes = path.metadata().unwrap().len();
    let doc = serde_json::from_slice(&std::fs::read(&args[2]).unwrap()).unwrap();
    let schemas = profile::read_all(&doc).unwrap();
    let start = Instant::now();
    for _ in 0..200 {
        let (_, mut events) = with_schemas(Input::open(path).unwrap(), schemas.clone()).unwrap();
        assert!(
            black_box(events.next().unwrap().unwrap())
                .1
                .schema
                .is_some()
        );
    }
    let first_us = start.elapsed().as_secs_f64() * 1e6 / 200.;
    let start = Instant::now();
    let (_, events) = with_schemas(Input::open(path).unwrap(), schemas).unwrap();
    let mut count = 0;
    for event in events {
        assert!(black_box(event.unwrap()).1.schema.is_some());
        count += 1;
    }
    println!(
        "{first_us:.2} {:.2} {count}",
        bytes as f64 / start.elapsed().as_secs_f64() / 1e6
    );
}
