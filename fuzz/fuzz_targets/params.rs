//! Parameter ranges after template mining must remain valid in each original UTF-8 message.
#![no_main]

use karde::drain::Drain;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(data) = std::str::from_utf8(data) else {
        return;
    };
    let mut drain = Drain::default();
    let messages: Vec<_> = data
        .lines()
        .map(|message| (message, drain.add(message)))
        .collect();
    for (message, id) in messages {
        let Some(spans) = id.and_then(|id| drain.params(id, message)) else {
            continue;
        };
        let mut last_end = 0;
        for span in spans {
            assert!(
                span.start >= last_end,
                "overlapping or unordered parameters"
            );
            assert!(span.end > span.start, "empty parameter");
            last_end = span.end;
            assert!(message.get(span).is_some(), "invalid byte boundaries");
        }
    }
});
