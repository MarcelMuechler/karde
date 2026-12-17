//! Compare literal promotion policies on frozen Drain slots (#302).
use karde::drain::Drain;
use std::ops::Range;

#[derive(Clone, Copy, Debug)]
enum Policy {
    Eager,
    Context,
    Variation,
}

struct Row {
    message: String,
    truth: Vec<Range<usize>>,
}

fn row(marked: &str) -> Row {
    let mut message = String::new();
    let mut truth = Vec::new();
    let mut rest = marked;
    while let Some((literal, value)) = rest.split_once("{{") {
        let (value, tail) = value.split_once("}}").unwrap();
        message.push_str(literal);
        truth.push(message.len()..message.len() + value.len());
        message.push_str(value);
        rest = tail;
    }
    message.push_str(rest);
    Row { message, truth }
}

fn evaluate(name: &str, examples: [&str; 4], order: [usize; 3]) {
    let rows = examples.map(row);
    let mut miner = Drain::default();
    let ids = order.map(|i| miner.add(&rows[i].message).unwrap());
    assert_eq!(ids, [0; 3], "{name} needs a single training cluster");
    let spans = rows
        .each_ref()
        .map(|r| miner.params(0, &r.message).unwrap());
    let first = order[0];
    let initial = &rows[first].message;
    for policy in [Policy::Eager, Policy::Context, Policy::Variation] {
        // Learn from the training records only. One reference and one variation bit per slot.
        let variable: Vec<_> = spans[first]
            .iter()
            .enumerate()
            .map(|(slot, range)| {
                let prefix = &initial[..range.start];
                match policy {
                    Policy::Eager => true,
                    Policy::Context => !["route ", "status ", "HTTP/"]
                        .iter()
                        .any(|s| prefix.ends_with(s)),
                    Policy::Variation => order.iter().any(|&i| {
                        rows[i].message[spans[i][slot].clone()] != initial[range.clone()]
                    }),
                }
            })
            .collect();
        let mut exact = 0;
        let mut fp = 0;
        let mut missed = 0;
        let mut accepted = 0;
        for (i, r) in rows.iter().enumerate() {
            assert_eq!(spans[i].len(), variable.len());
            let fits = spans[i].iter().enumerate().all(|(slot, range)| {
                variable[slot] || r.message[range.clone()] == initial[spans[first][slot].clone()]
            });
            accepted += usize::from(fits);
            let predicted: Vec<_> = spans[i]
                .iter()
                .enumerate()
                .filter_map(|(slot, range)| (fits && variable[slot]).then_some(range.clone()))
                .collect();
            let hits = predicted.iter().filter(|s| r.truth.contains(s)).count();
            exact += hits;
            fp += predicted.len() - hits;
            missed += r.truth.len() - hits;
            println!(
                "{name} {order:?} {policy:?} row {i} fit={fits} truth={:?} predicted={predicted:?}",
                r.truth
            );
        }
        println!(
            "summary {name} {order:?} {policy:?} accepted={accepted}/4 intact={} exact={exact} fp={fp} missed={missed}",
            accepted == 4
        );
    }
}

fn main() {
    let fixed = "Health route /ready returned status 200";
    let cases = [
        ("fixed", [fixed; 4]),
        (
            "status",
            [
                "Health route /ready returned status {{200}}",
                "Health route /ready returned status {{503}}",
                "Health route /ready returned status {{200}}",
                "Health route /ready returned status {{404}}",
            ],
        ),
        (
            "late-status",
            [
                "Health route /ready returned status {{200}}",
                "Health route /ready returned status {{200}}",
                "Health route /ready returned status {{200}}",
                "Health route /ready returned status {{503}}",
            ],
        ),
        (
            "route",
            [
                "Health route {{/ready}} returned status 200",
                "Health route {{/health}} returned status 200",
                "Health route {{/ready}} returned status 200",
                "Health route {{/live}} returned status 200",
            ],
        ),
        (
            "late-id",
            [
                "Handled request {{200}} over HTTP/1.1",
                "Handled request {{200}} over HTTP/1.1",
                "Handled request {{200}} over HTTP/1.1",
                "Handled request {{503}} over HTTP/1.1",
            ],
        ),
        (
            "version",
            [
                "Handled request {{200}} over HTTP/{{1.1}}",
                "Handled request {{201}} over HTTP/{{1.0}}",
                "Handled request {{202}} over HTTP/{{1.1}}",
                "Handled request {{203}} over HTTP/{{2.0}}",
            ],
        ),
    ];
    for (name, examples) in cases {
        for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
            evaluate(name, examples, order);
        }
    }
}
