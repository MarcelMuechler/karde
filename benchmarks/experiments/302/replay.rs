//! Replays small, independently annotated message families against the public Drain API.

use std::{collections::BTreeSet, ops::Range};

use karde::drain::{Drain, text};

type Ranges = BTreeSet<(usize, usize)>;

fn annotation(marked: &str) -> (String, Ranges) {
    let mut message = String::new();
    let mut ranges = BTreeSet::new();
    let mut rest = marked;
    while let Some((literal, suffix)) = rest.split_once("{{") {
        let (value, tail) = suffix.split_once("}}").unwrap();
        message.push_str(literal);
        let start = message.len();
        message.push_str(value);
        assert!(ranges.insert((start, message.len())));
        rest = tail;
    }
    message.push_str(rest);
    (message, ranges)
}

fn report(message: &str, expected: &Ranges, actual: Option<Vec<Range<usize>>>) {
    let rejected = actual.is_none();
    let actual: Ranges = actual
        .unwrap_or_default()
        .into_iter()
        .map(|span| (span.start, span.end))
        .collect();
    let fp: Vec<_> = actual.difference(expected).collect();
    let missed: Vec<_> = expected.difference(&actual).collect();
    println!(
        "  {message:?}: expected {expected:?}; predicted {actual:?}; FP {fp:?}; FN {missed:?}{}",
        if rejected { "; rejected" } else { "" },
    );
}

fn main() {
    let cases = [
        (
            "fixed HTTP constants",
            [
                "Antwort HTTP/1.1 status 200 over TLSv1.3",
                "Antwort HTTP/1.1 status 200 over TLSv1.3",
                "Antwort HTTP/1.1 status 200 over TLSv1.3",
            ],
        ),
        (
            "repeated numeric identifier",
            [
                "Worker resumed request {{17001}} during replay",
                "Worker resumed request {{17001}} during replay",
                "Worker resumed request {{29004}} during replay",
            ],
        ),
        (
            "two labelled numbers in one token",
            [
                "Started worker[{{17}}]/batch[{{4102}}] successfully",
                "Started worker[{{22}}]/batch[{{3218}}] successfully",
                "Started worker[{{103}}]/batch[{{5}}] successfully",
            ],
        ),
        (
            "signed coordinate pair",
            [
                "Recorded coordinate ({{-12.5}},{{8.75}}) successfully",
                "Recorded coordinate ({{41.1}},{{17.5}}) successfully",
                "Recorded coordinate ({{2.0}},{{-6.25}}) successfully",
            ],
        ),
        (
            "fixed and variable numbers after mixed path delimiters",
            [
                "Loaded /srv/workers/{{17}}/v2/batches/{{4102}}.log into cache",
                "Loaded /srv/workers/{{22}}/v2/batches/{{3218}}.log into cache",
                "Loaded /srv/workers/{{103}}/v2/batches/{{5}}.log into cache",
            ],
        ),
        (
            "repeated query keys beside a fixed numeric option",
            [
                "Serve https://api.example.test/v2/run?id={{17}}&id={{4102}}&limit=5 from cache",
                "Serve https://api.example.test/v2/run?id={{22}}&id={{3218}}&limit=5 from cache",
                "Serve https://api.example.test/v2/run?id={{103}}&id={{5}}&limit=5 from cache",
            ],
        ),
        (
            "variable address beside a fixed port",
            [
                "Connected to [{{2001:db8::17}}]:443 over TLS",
                "Connected to [{{2001:db8::22}}]:443 over TLS",
                "Connected to [{{2001:db8::103}}]:443 over TLS",
            ],
        ),
        (
            "same endpoint training input with a variable port",
            [
                "Connected to [{{2001:db8::17}}]:{{443}} over TLS",
                "Connected to [{{2001:db8::22}}]:{{443}} over TLS",
                "Connected to [{{2001:db8::103}}]:{{8443}} over TLS",
            ],
        ),
        (
            "query option varies for the first time on the held-out row",
            [
                "Serve https://api.example.test/v2/run?id={{17}}&limit={{5}} from cache",
                "Serve https://api.example.test/v2/run?id={{22}}&limit={{5}} from cache",
                "Serve https://api.example.test/v2/run?id={{103}}&limit={{50}} from cache",
            ],
        ),
    ];
    for (name, marked) in cases {
        let rows = marked.map(annotation);
        for order in [[0, 1], [1, 0]] {
            let mut drain = Drain::default();
            let ids = order.map(|index| drain.add(&rows[index].0).unwrap());
            let templates = drain.templates();
            println!(
                "{name}, train {order:?}, ids {ids:?}: {}",
                text(&templates[ids[0]])
            );
            for (index, (message, spans)) in rows.iter().enumerate() {
                let id = order
                    .iter()
                    .position(|&i| i == index)
                    .map_or(ids[0], |i| ids[i]);
                report(message, spans, drain.params(id, message));
            }
        }
    }
}
