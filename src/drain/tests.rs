use super::*;

fn mine(messages: &[&str]) -> (Vec<Option<usize>>, Vec<String>) {
    let mut drain = Drain::default();
    let ids = messages.iter().map(|m| drain.add(m)).collect();
    (ids, drain.templates().iter().map(text).collect())
}

#[test]
fn params_against_the_final_template() {
    let mut drain = Drain::default();
    let first = "session 7 opened for root at 2026-11-24 10:00:00 uid=0 [10.0.0.1]";
    drain.add(first);
    // Generalizes `root` after the first message was seen.
    drain.add("session 8 opened for bob at 2026-11-24 10:00:01 uid=1000 [10.0.0.2]");
    let values = |m: &str| {
        drain
            .params(0, m)
            .map(|r| r.into_iter().map(|r| m[r].to_string()).collect::<Vec<_>>())
    };
    assert_eq!(
        values(first).unwrap(),
        ["7", "root", "2026-11-24 10:00:00", "0", "10.0.0.1"]
    );
    // Whitespace inside a compound timestamp is kept; spans index the original message.
    assert_eq!(
        values("session  9 opened for x at 2026-11-24  10:00:02 uid=5 [10.0.0.3]").unwrap(),
        ["9", "x", "2026-11-24  10:00:02", "5", "10.0.0.3"]
    );
    // Another shape: no values.
    assert_eq!(
        values("session 9 closed for x at now uid=5 [10.0.0.3]"),
        None
    );
    assert_eq!(values("session 9"), None);
    assert_eq!(drain.params(5, first), None);
}

#[test]
fn parameter_names_from_context() {
    let mut drain = Drain::default();
    drain.add("Failed password for root from 10.0.0.1 port 22 uid=0 user: [41] 5 6 ssh2");
    drain.add("Failed password for bob from 10.0.0.2 port 23 uid=1 user: [42] 7 8 ssh2");
    let names = param_names(&drain.templates()[0]);
    let n = |s: &str| Some(s.to_string());
    assert_eq!(
        text(&drain.templates()[0]),
        "Failed password for <*> from <*> port <*> uid=<*> user: [<*>] <*> <*> ssh2"
    );
    // `for` is a filler; the last two have no word before them.
    assert_eq!(
        names,
        [None, n("from"), n("port"), n("uid"), n("user"), None, None]
    );
    drain.add("x ruser= 10.0.0.1 [client 10.0.0.2]");
    drain.add("x ruser= 10.0.0.3 [client 10.0.0.4]");
    assert_eq!(param_names(&drain.templates()[1]), [None, n("client")]);
    drain.add("copy from 1 to 2 from 3");
    drain.add("copy from 4 to 5 from 6");
    assert_eq!(param_names(&drain.templates()[2]), [None, n("to"), None]);
}

#[test]
fn level_words_stay_literal_until_they_vary() {
    let (_, templates) = mine(&[
        "worker 1 in error state",
        "worker 2 in error state",
        "set log level to debug now",
        "set log level to warning now",
    ]);
    assert_eq!(
        templates,
        ["worker <*> in error state", "set log level to <*> now"]
    );
}

#[test]
fn shared_punctuation_stays_when_words_vary() {
    let mut d = Drain::default();
    let m = [
        "lookup in [ldap] failed",
        "lookup in [nis] failed",
        "lookup in [files] failed",
    ];
    for m in m {
        d.add(m);
    }
    assert_eq!(text(&d.templates()[0]), "lookup in [<*>] failed");
    let values: Vec<&str> = d
        .params(0, m[1])
        .unwrap()
        .into_iter()
        .map(|r| &m[1][r])
        .collect();
    assert_eq!(values, ["nis"]);
    // Without the brackets the position becomes a plain parameter.
    d.add("lookup in dns failed");
    assert_eq!(text(&d.templates()[0]), "lookup in <*> failed");
    assert_eq!(wrapper("(a)", "(b)"), Some(("(", ")")));
    assert_eq!(wrapper("(a)", "(b),"), Some(("(", "")));
    assert_eq!(wrapper("[größer]", "[kürzer]"), Some(("[", "]")));
    assert_eq!(wrapper("[a]", "[a]"), None);
    assert_eq!(wrapper("[]", "[x]"), None);
    assert_eq!(wrapper("a", "b"), None);
}

#[test]
fn groups_messages_and_generalizes() {
    let (ids, templates) = mine(&[
        "Received block blk_1 of size 67108864 from 10.0.0.1",
        "Received block blk_2 of size 512 from 10.0.0.2",
        "PacketResponder 1 for block blk_1 terminating",
        "PacketResponder 2 for block blk_7 terminating",
        "Received block blk_3 of size 1 from 10.0.0.3",
    ]);
    assert_eq!(ids, [Some(0), Some(0), Some(1), Some(1), Some(0)]);
    assert_eq!(
        templates,
        [
            "Received block <*> of size <*> from <*>",
            "PacketResponder <*> for block <*> terminating",
        ]
    );
}

#[test]
fn different_length_or_dissimilar_messages_stay_apart() {
    let (ids, _) = mine(&[
        "connection closed",
        "connection closed by peer",
        "disk full",
        "session opened for root",
        "session opened for bob",
    ]);
    assert_eq!(ids, [Some(0), Some(1), Some(2), Some(3), Some(3)]);
}

#[test]
fn typed_parameters() {
    let mut drain = Drain::default();
    for i in 0..20 {
        drain.add(&format!("took {i}ms from 10.0.0.{i} code {i}"));
    }
    drain.add("took 5ms from 10.0.0.1 code 1.5");
    let t = &drain.templates()[0];
    assert_eq!(t.events, 21);
    assert_eq!(
        t.tokens,
        [
            TemplateToken::Literal("took ".into()),
            TemplateToken::Param(DataType::Duration),
            TemplateToken::Literal(" from ".into()),
            TemplateToken::Param(DataType::Ipv4),
            TemplateToken::Literal(" code ".into()),
            // 20 Int + 1 Float → Float.
            TemplateToken::Param(DataType::Float),
        ]
    );
}

#[test]
fn a_path_projects_only_after_its_anchored_component_varies() {
    let mut miner = Drain::default();
    let a = "Loaded /var/log/archive/2026-04-04.log";
    let b = "Loaded /var/log/archive/2026-04-11.log";
    let id = miner.add(a).unwrap();
    assert_eq!(text(&miner.templates()[id]), "Loaded <*>");
    assert_eq!(miner.add(a), Some(id));
    assert_eq!(text(&miner.templates()[id]), "Loaded <*>");
    assert_eq!(miner.add(b), Some(id));
    assert_eq!(
        text(&miner.templates()[id]),
        "Loaded /var/log/archive/<*>.log"
    );
    for (message, value) in [(a, "2026-04-04"), (b, "2026-04-11")] {
        let spans = miner.params(id, message).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(&message[spans[0].clone()], value);
    }
    assert_eq!(
        miner.add("Loaded /var/log/another/2026-04-12.log"),
        Some(id)
    );
    assert_eq!(text(&miner.templates()[id]), "Loaded <*>");
}

#[test]
fn path_projects_independently_varying_components_in_any_observation_order() {
    let first = "Loaded /srv/jobs/22/archive/4/batch/1234.log";
    let second = "Loaded /srv/jobs/22/archive/4/batch/56789.log";
    let third = "Loaded /srv/jobs/375/archive/4/batch/1234.log";
    for messages in [[first, second, third], [third, first, second]] {
        let mut miner = Drain::default();
        let id = miner.add(messages[0]).unwrap();
        assert_eq!(text(&miner.templates()[id]), "Loaded <*>");
        assert_eq!(miner.add(messages[1]), Some(id));
        assert_eq!(miner.add(messages[2]), Some(id));
        assert_eq!(
            text(&miner.templates()[id]),
            "Loaded /srv/jobs/<*>/archive/4/batch/<*>.log"
        );
        for (message, values) in [
            (first, ["22", "1234"]),
            (second, ["22", "56789"]),
            (third, ["375", "1234"]),
        ] {
            let spans = miner.params(id, message).unwrap();
            assert_eq!(
                spans
                    .into_iter()
                    .map(|span| &message[span])
                    .collect::<Vec<_>>(),
                values
            );
        }
        assert!(
            miner
                .params(id, "Loaded /srv/jobs/9/archive/5/batch/100.log")
                .is_none()
        );
    }
}

#[test]
fn quoted_assignments_keep_fixed_text_and_project_varying_values() {
    let mut drain = Drain::default();
    let first = r#"Authenticated name="Rémi \"L\"", label='primary gateway' accepted"#;
    let second = r#"Authenticated name="Ada Lee", label='primary gateway' accepted"#;
    let id = drain.add(first).unwrap();
    assert_eq!(drain.add(first), Some(id));
    assert_eq!(text(&drain.templates()[id]), first);
    assert!(drain.params(id, first).unwrap().is_empty());
    assert_eq!(drain.add(second), Some(id));
    assert_eq!(
        text(&drain.templates()[id]),
        r#"Authenticated name="<*>", label='primary gateway' accepted"#
    );
    for (message, value) in [(first, r#"Rémi \"L\""#), (second, "Ada Lee")] {
        let spans = drain.params(id, message).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(&message[spans[0].clone()], value);
    }
    assert!(drain.params(id, r#"Authenticated name="Ada Lee"#).is_none());
}

#[test]
fn quoted_assignment_keeps_a_sentence_period_outside_the_parameter() {
    let mut drain = Drain::default();
    let first = r#"Authenticated name="Rémi Lee"."#;
    let second = r#"Authenticated name="Ada Patel"."#;
    let id = drain.add(first).unwrap();
    assert_eq!(drain.add(second), Some(id));
    assert_eq!(text(&drain.templates()[id]), r#"Authenticated name="<*>"."#);
    for (message, value) in [(first, "Rémi Lee"), (second, "Ada Patel")] {
        let spans = drain.params(id, message).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(&message[spans[0].clone()], value);
    }
}

#[test]
fn parenthesized_numbers_keep_fixed_literals_and_preserve_varying_spans() {
    let mut miner = Drain::default();
    let fixed = "policy deny(1) on outbound requests";
    let policy = miner.add(fixed).unwrap();
    assert_eq!(miner.add(fixed), Some(policy));
    assert_eq!(text(&miner.templates()[policy]), fixed);
    assert!(miner.params(policy, fixed).unwrap().is_empty());

    let first = "Accepted request(17001) into queue";
    let request = miner.add(first).unwrap();
    assert_eq!(text(&miner.templates()[request]), first);
    assert_eq!(
        miner.add("Accepted request(29004) into queue"),
        Some(request)
    );
    assert_eq!(
        text(&miner.templates()[request]),
        "Accepted request(<*>) into queue"
    );
    let params = miner.params(request, first).unwrap();
    assert_eq!(params.len(), 1);
    assert_eq!(&first[params[0].clone()], "17001");
}

#[test]
fn decimal_pairs_preserve_delimiters_and_only_promote_changed_values() {
    let mut drain = Drain::default();
    let first = "geo: point(-12.5,8.75) recorded";
    let second = "geo: point(41.1,8.75) recorded";
    let id = drain.add(first).unwrap();
    assert_eq!(drain.add(first), Some(id));
    assert!(drain.params(id, first).unwrap().is_empty());
    assert_eq!(drain.add(second), Some(id));
    assert_eq!(
        text(&drain.templates()[id]),
        "geo: point(<*>,8.75) recorded"
    );
    assert_eq!(drain.add("geo: point(2.0,-6.25) recorded"), Some(id));
    assert_eq!(text(&drain.templates()[id]), "geo: point(<*>,<*>) recorded");
    let unseen = "geo: point(-0.2,17.5) recorded";
    let spans = drain.params(id, unseen).unwrap();
    assert_eq!(
        spans
            .iter()
            .map(|span| &unseen[span.clone()])
            .collect::<Vec<_>>(),
        ["-0.2", "17.5"]
    );

    let grouped = "total(1,234) seconds elapsed";
    let id = drain.add(grouped).unwrap();
    assert_eq!(drain.add("total(2,345) seconds elapsed"), Some(id));
    let spans = drain.params(id, grouped).unwrap();
    assert_eq!(spans.len(), 1);
    assert_eq!(&grouped[spans[0].clone()], "1,234");
}

#[test]
fn labelled_numeric_slots_preserve_brackets_and_slashes() {
    let mut miner = Drain::default();
    let message = "worker[17] finished batch/4102";
    let id = miner.add(message).unwrap();
    assert_eq!(miner.add("worker[25] finished batch/8391"), Some(id));
    let template = &miner.templates()[id];
    assert_eq!(text(template), "worker[<*>] finished batch/<*>");
    let values = miner
        .params(id, message)
        .unwrap()
        .into_iter()
        .map(|span| &message[span])
        .collect::<Vec<_>>();
    assert_eq!(values, ["17", "4102"]);
    assert_eq!(labelled_number("worker[17]:").unwrap().0, 7..9);
    assert!(labelled_number("/var/log/42").is_none());
    assert!(labelled_number("worker[17,24]").is_none());
}

#[test]
fn compound_labelled_slots_project_only_observed_variation() {
    let first = "Démarré worker[17]/batch[4102], successfully";
    let second = "Démarré worker[22]/batch[4102], successfully";
    let third = "Démarré worker[103]/batch[5], successfully";
    for order in [[first, second], [second, first]] {
        let mut drain = Drain::default();
        let id = drain.add(order[0]).unwrap();
        assert!(drain.params(id, order[0]).unwrap().is_empty());
        assert_eq!(drain.add(order[1]), Some(id));
        assert_eq!(
            text(&drain.templates()[id]),
            "Démarré worker[<*>]/batch[4102], successfully"
        );
        assert!(drain.params(id, third).is_none());
        assert_eq!(drain.add(third), Some(id));
        assert_eq!(
            text(&drain.templates()[id]),
            "Démarré worker[<*>]/batch[<*>], successfully"
        );
        let held_out = "Démarré worker[-10]/batch[6], successfully";
        let values = drain
            .params(id, held_out)
            .unwrap()
            .into_iter()
            .map(|span| &held_out[span])
            .collect::<Vec<_>>();
        assert_eq!(values, ["-10", "6"]);
        assert!(
            drain
                .params(id, &held_out.replace("batch", "job"))
                .is_none()
        );
    }
}

#[test]
fn projected_assignments_keep_their_keys_and_sentence_punctuation() {
    for (first, second, template, values) in [
        (
            "loaded job=worker[17]/batch[4102].",
            "loaded job=worker[22]/batch[3218].",
            "loaded job=worker[<*>]/batch[<*>].",
            ["17", "4102"],
        ),
        (
            "recorded point=(12.5,8.75), recently",
            "recorded point=(41.1,17.5), recently",
            "recorded point=(<*>,<*>), recently",
            ["12.5", "8.75"],
        ),
        (
            "connected to peer=unknown[10.0.0.5].",
            "connected to peer=mail.example.com[10.0.0.9].",
            "connected to peer=<*>[<*>].",
            ["unknown", "10.0.0.5"],
        ),
    ] {
        let mut drain = Drain::default();
        let id = drain.add(first).unwrap();
        assert_eq!(drain.add(second), Some(id));
        assert_eq!(text(&drain.templates()[id]), template);
        let params: Vec<_> = drain
            .params(id, first)
            .unwrap()
            .into_iter()
            .map(|span| &first[span])
            .collect();
        assert_eq!(params, values);
    }
}

#[test]
fn typed_values_in_punctuation_are_parameters() {
    // Same instance twice in a row must not glue different messages together (#123).
    let (ids, templates) = mine(&[
        "[instance: 78dc1847-8848-49cc-933e-9239b12c9dcf] Total memory: 2048 MB",
        "[instance: 78dc1847-8848-49cc-933e-9239b12c9dcf] Claim successful now",
        "[instance: faf974ea-cba5-4e1b-93f4-3a3bc606006f] Total memory: 512 MB",
        "connect to (10.0.0.1), port 22,",
        "connect to (10.0.0.2), port 23,",
    ]);
    assert_eq!(ids, [Some(0), Some(1), Some(0), Some(2), Some(2)]);
    assert_eq!(templates[0], "[instance: <*>] Total memory: <*> MB");
    assert_eq!(templates[2], "connect to (<*>), port <*>,");
}

#[test]
fn keys_and_timestamps_inside_messages() {
    let (ids, templates) = mine(&[
        "connection from 10.0.0.1 at Sun Jul 24 02:38:22 2005",
        "connection from 10.0.0.2 at Mon Jun 13 11:00:01 2005",
        "auth failure; uid=0 euid=0 tty=ssh rhost=10.0.0.1 logname=",
        "auth failure; uid=0 euid=0 tty=NODEVssh rhost=host-7.example logname=",
    ]);
    assert_eq!(ids, [Some(0), Some(0), Some(1), Some(1)]);
    assert_eq!(templates[0], "connection from <*> at <*>");
    assert_eq!(
        templates[1],
        "auth failure; uid=<*> euid=<*> tty=<*> rhost=<*> logname="
    );
}

#[test]
fn parameter_type_without_majority_is_string() {
    let mut drain = Drain::default();
    for v in ["a1", "b2", "10.0.0.1", "c3"] {
        drain.add(&format!("user {v} logged in"));
    }
    let t = &drain.templates()[0];
    assert_eq!(t.tokens[1], TemplateToken::Param(DataType::String));
    assert_eq!(text(t), "user <*> logged in");
}

/// `word:value` keeps the word (#98), unless the word varies like a host name.
#[test]
fn words_before_a_colon() {
    let (ids, templates) = mine(&[
        "onExtend:1514038530000 1 2 3",
        "onExtend:1514038530001 4 5 6",
        "onStop:1514038530002 4 5 6",
        "wpad:80 error: cannot connect to proxy",
        "intranet:443 error: cannot connect to proxy",
        "eth link state:up",
        "eth link state:down",
    ]);
    assert_eq!(ids, [0, 0, 1, 2, 2, 3, 3].map(Some));
    assert_eq!(templates[0], "onExtend:<*> <*> <*> <*>");
    assert_eq!(templates[2], "<*> error: cannot connect to proxy");
    assert_eq!(templates[3], "eth link state:<*>");
    let mut d = Drain::default();
    let m = "onExtend:15 1";
    assert_eq!(d.add(m), Some(0));
    assert_eq!(d.params(0, m), Some(vec![9..11, 12..13]));
}

/// One of four words differs: another event (#85), unless the word evidently varies.
#[test]
fn differing_words_in_short_messages() {
    let (ids, _) = mine(&[
        "Command has completed successfully",
        "Command has been aborted",
        "time sync enabled 1",
        "time sync disabled 2",
        "session opened for user alice",
        "session opened for user bob",
    ]);
    assert_eq!(ids, [0, 1, 2, 3, 4, 4].map(Some));

    let mut d = Drain::default();
    for a in 'a'..='z' {
        for b in 'a'..='z' {
            d.add(&format!("open file {a}{b}"));
        }
    }
    assert!(d.clusters.len() <= VARYING, "{}", d.clusters.len());
}

#[test]
fn empty_message_has_a_template() {
    let (ids, templates) = mine(&["", " ", "x"]);
    assert_eq!(ids, [Some(0), Some(0), Some(1)]);
    assert_eq!(templates[0], "");
}

#[test]
fn fingerprint_depends_on_structure_only() {
    let a = [
        TemplateToken::Literal("x".into()),
        TemplateToken::Param(DataType::Int),
    ];
    let b = [
        TemplateToken::Literal("x".into()),
        TemplateToken::Param(DataType::Ipv4),
    ];
    assert_eq!(fingerprint(&a), fingerprint(&a.clone()));
    assert_ne!(fingerprint(&a), fingerprint(&b));
    // Token boundaries matter: "ab" ≠ "a" "b".
    let c = [TemplateToken::Literal("ab".into())];
    let d = [
        TemplateToken::Literal("a".into()),
        TemplateToken::Literal("b".into()),
    ];
    assert_ne!(fingerprint(&c), fingerprint(&d));
    // Pinned value: changing the hash breaks stored profiles (#13).
    assert_eq!(fingerprint(&a), 0x3e36739892e7efa6);
    // Without types (#88): equal for a and b, still different from c.
    assert_eq!(structure_fingerprint(&a), structure_fingerprint(&b));
    assert_ne!(structure_fingerprint(&a), structure_fingerprint(&c));
    assert_ne!(structure_fingerprint(&a), fingerprint(&a));
}

/// The index only leaves out templates that cannot match: a miner without it gives the same
/// ids and templates (#151).
#[test]
fn index_finds_what_a_scan_finds() {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut below = |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    let (mut indexed, mut scan) = (Drain::default(), Drain::default());
    for _ in 0..5000 {
        let mut m = String::from("process item");
        for _ in 0..below(8) {
            let w = char::from(b'a' + below(20) as u8);
            m += &match below(6) {
                0 => format!(" {w}={w}"),
                1 => format!(" k{w}={}", below(9)),
                2 => format!(" [{w}]"),
                3 => format!(" {}", below(99)),
                _ => format!(" {w}{w}"),
            };
        }
        let expected = scan.add(&m);
        scan.groups.values_mut().for_each(|g| g.index = None);
        assert_eq!(indexed.add(&m), expected, "{m}");
    }
    assert!(indexed.groups.values().any(|g| g.index.is_some()));
    assert_eq!(indexed.templates(), scan.templates());
}

#[test]
fn keeps_is_merge_without_change() {
    let words = [
        "a", "b", "a=1", "a=x", "a=y", "b=1", "a=", "[x]", "[y]", "[1]", "42", "10.0.0.1",
    ];
    let units: Vec<Unit> = words.iter().flat_map(|w| units(w)).collect();
    for a in &units {
        for b in &units {
            if matches!(a.slot, Slot::Literal(_) | Slot::Keyed(_)) {
                assert_eq!(keeps(a.slot, b), merge(a.slot, b) == a.slot, "{a:?} {b:?}");
            }
        }
    }
}

#[test]
fn rejected_messages_leave_no_groups() {
    let word = |mut i: usize| {
        let mut w = String::new();
        loop {
            w.push(char::from(b'a' + (i % 26) as u8));
            i /= 26;
            if i == 0 {
                return w;
            }
        }
    };
    let mut d = Drain::default();
    for i in 0..MAX_TEMPLATES {
        assert!(d.add(&format!("{} end", word(i))).is_some());
    }
    let groups = d.groups.len();
    for i in 0..1000 {
        assert_eq!(
            d.add(&format!("{} {} end", word(i + 20_000), word(i))),
            None
        );
    }
    assert_eq!(d.groups.len(), groups);
    // Existing templates still match.
    assert_eq!(d.add("a end"), Some(0));
}

#[test]
fn long_messages_and_slot_budget() {
    let mut d = Drain::default();
    let long = vec!["a"; MAX_UNITS + 1].join(" ");
    assert_eq!(d.add(&long), None);
    assert_eq!(d.add(&long[2..]), Some(0), "MAX_UNITS words are fine");
    // Fill the slot budget with distinct long templates.
    let mut n = 1;
    while d.slots + MAX_UNITS <= MAX_SLOTS {
        // Letters only: words with digits do not select a group.
        let w: String = n
            .to_string()
            .bytes()
            .map(|b| char::from(b - b'0' + b'c'))
            .collect();
        let m = format!("{w} {w} {}", vec!["b"; MAX_UNITS - 2].join(" "));
        assert_eq!(d.add(&m), Some(n));
        n += 1;
    }
    let m = format!("zz zz {}", vec!["b"; MAX_UNITS - 2].join(" "));
    assert_eq!(d.add(&m), None);
    assert_eq!(d.unmined(), 2);
    // Existing templates still match.
    assert_eq!(d.add(&long[2..]), Some(0));
}

#[test]
fn address_and_port_use_independent_parameter_spans() {
    for (message, pattern, address, port) in [
        (
            "connected to peer=192.0.2.1:443, ok",
            "connected to peer=<*>:<*>, ok",
            "192.0.2.1",
            "443",
        ),
        (
            "connected to peer=[2001:db8::1]:8443, ok",
            "connected to peer=[<*>]:<*>, ok",
            "2001:db8::1",
            "8443",
        ),
    ] {
        let mut d = Drain::default();
        let id = d.add(message).unwrap();
        assert_eq!(text(&d.templates()[id]), pattern);
        let ranges = d.params(id, message).unwrap();
        let values: Vec<_> = ranges.into_iter().map(|range| &message[range]).collect();
        assert_eq!(values, [address, port]);

        let incompatible = "connected to peer=service2, ok";
        assert_eq!(d.add(incompatible), Some(id));
        assert_eq!(text(&d.templates()[id]), "connected to peer=<*> ok");
        assert_eq!(
            &incompatible[d.params(id, incompatible).unwrap()[0].clone()],
            "service2,"
        );
    }
}

#[test]
fn interleaved_address_families_keep_their_own_parameter_boundaries() {
    let messages = [
        "connected to peer=192.0.2.1:443, ok",
        "connected to peer=[2001:db8::1]:8443, ok",
        "connected to peer=192.0.2.2:9443, ok",
        "connected to peer=[2001:db8::2]:443, ok",
    ];
    let mut miner = Drain::default();
    let ids = messages.map(|message| miner.add(message).unwrap());
    assert_ne!(ids[0], ids[1]);
    assert_eq!(&ids[..2], &ids[2..]);
    assert_eq!(
        text(&miner.templates()[ids[0]]),
        "connected to peer=<*>:<*>, ok"
    );
    assert_eq!(
        text(&miner.templates()[ids[1]]),
        "connected to peer=[<*>]:<*>, ok"
    );
    for ((message, id), expected) in messages.into_iter().zip(ids).zip([
        ["192.0.2.1", "443"],
        ["2001:db8::1", "8443"],
        ["192.0.2.2", "9443"],
        ["2001:db8::2", "443"],
    ]) {
        let values = miner
            .params(id, message)
            .unwrap()
            .into_iter()
            .map(|span| &message[span])
            .collect::<Vec<_>>();
        assert_eq!(values, expected);
    }
}

#[test]
fn endpoint_projection_preserves_other_parameter_boundaries() {
    let first = "connection from 192.0.2.1:443 finished";
    let second = "connection from 192.0.2.2:8443 finished";
    let mut d = Drain::default();
    let id = d.add(first).unwrap();
    assert_eq!(d.add(second), Some(id));
    let template = &d.templates()[id];
    assert_eq!(text(template), "connection from <*>:<*> finished");
    let types: Vec<_> = template
        .tokens
        .iter()
        .filter_map(|token| match token {
            TemplateToken::Param(kind) => Some(kind),
            _ => None,
        })
        .collect();
    assert_eq!(types, [&DataType::Ipv4, &DataType::Int]);

    for value in [
        "backend3:443",
        "192.0.2.1:65536",
        "https://192.0.2.1:443/path",
    ] {
        let message = format!("connect from peer={value} ok");
        let mut d = Drain::default();
        let id = d.add(&message).unwrap();
        let params = d.params(id, &message).unwrap();
        assert_eq!(params.len(), 1);
        assert_eq!(&message[params[0].clone()], value);
    }
}

#[test]
fn literal_memory_is_bounded_alongside_slot_count() {
    let mut d = Drain::default();
    let large = "x".repeat(MAX_MESSAGE_BYTES + 1);
    assert_eq!(d.add(&large), None);
    let id = d.add("send packet").unwrap();
    assert_eq!(d.literal_bytes, 2 * ("send".len() + "packet".len()));
    assert_eq!(d.params(id, &large), None);

    // A new group needs both the slot and the key strings.
    d.literal_bytes = MAX_LITERAL_BYTES - 3;
    assert_eq!(d.add("xy"), None);
    assert_eq!(d.add("x"), Some(1));
    assert_eq!(d.literal_bytes, MAX_LITERAL_BYTES - 1);
    assert_eq!(d.add("send packet"), Some(id));
    assert_eq!(d.groups.len(), 2);
}

#[test]
fn parameter_only_messages_join_their_template() {
    let mut d = Drain::default();
    let ids: Vec<_> = [
        "42",
        "42",
        "7",
        "200 350ms",
        "201 12ms",
        "1.5",
        "a 1 2 3 4",
        "a 5 6 7 8",
    ]
    .iter()
    .map(|m| d.add(m).unwrap())
    .collect();
    assert_eq!(ids, [0, 0, 0, 1, 1, 2, 3, 3]);
    // Same punctuation, other type: no match.
    assert_ne!(d.add("[42]"), d.add("[10.0.0.1]"));
}

#[test]
fn a_period_after_a_closer_stays_out_of_the_parameter() {
    for (a, b, template) in [
        ("link '/a/x'.", "link '/b/y'.", "link '<*>'."),
        (
            "removed the user 'ada'.",
            "removed the user 'bob'.",
            "removed the user '<*>'.",
        ),
        (
            "running the hook 'alpha.hook'...",
            "running the hook 'beta.hook'...",
            "running the hook '<*>'...",
        ),
    ] {
        let mut drain = Drain::default();
        drain.add(a);
        drain.add(b);
        assert_eq!(text(&drain.templates()[0]), template);
    }
}

/// A group that keeps growing (one new literal word per message among many parameters) must
/// not use up the template limit (#448): one varying literal in seven positions is below
/// `SIMILARITY` unless parameter positions count in a saturated group.
#[test]
fn a_saturated_group_merges_messages_with_one_varying_word() {
    let mut drain = Drain::default();
    // A different digit-free word per message: base-26 letters of the counter.
    let word = |mut i: usize| {
        let mut w = String::from("w");
        while i > 0 {
            w.push((b'a' + (i % 26) as u8) as char);
            i /= 26;
        }
        w
    };
    for i in 0..600 {
        let msg = format!(
            "SmtpSender {i} Send: {} {} {} {}",
            word(i),
            i * 7,
            i * 3,
            i % 5
        );
        assert!(drain.add(&msg).is_some(), "{msg}");
    }
    assert_eq!(drain.unmined(), 0);
    assert!(
        drain.templates().len() < 150,
        "{} templates",
        drain.templates().len()
    );
}

#[test]
fn hash_endpoints_keep_typed_subspans_and_separate_families() {
    let messages = [
        "connected to peer=192.0.2.1#443, ok",
        "connected to peer=2001:db8::1#8443, ok",
        "connected to peer=192.0.2.1:443, ok",
        "connected to peer=192.0.2.2#9443, ok",
        "connected to peer=2001:db8::2#443, ok",
        "connected to peer=192.0.2.2:9443, ok",
    ];
    for reverse in [false, true] {
        let mut miner = Drain::default();
        let mut input = messages;
        if reverse {
            input.reverse();
        }
        let ids = input.map(|message| miner.add(message).unwrap());
        assert_eq!(miner.template_count(), 3);
        assert_eq!(ids[..3], ids[3..]);
        let templates = miner.templates();
        for (message, id) in input.into_iter().zip(ids) {
            let hash = message.contains('#');
            let sep = if hash { "#" } else { ":" };
            let ip = if message.contains("db8") {
                DataType::Ipv6
            } else {
                DataType::Ipv4
            };
            let template = &templates[id];
            assert_eq!(text(template), format!("connected to peer=<*>{sep}<*>, ok"));
            assert!(matches!(&template.tokens[1], TemplateToken::Param(t) if *t == ip));
            assert!(matches!(
                template.tokens[3],
                TemplateToken::Param(DataType::Int)
            ));
            let spans = miner.params(id, message).unwrap();
            assert_eq!(spans.len(), 2);
            let endpoint = message
                .split_once('=')
                .unwrap()
                .1
                .split_once(',')
                .unwrap()
                .0;
            let (address, port) = endpoint.split_once(sep).unwrap();
            assert_eq!(&message[spans[0].clone()], address);
            assert_eq!(&message[spans[1].clone()], port);
        }
    }
    for value in [
        "192.0.2.1#65536",
        "host#42",
        "2001:db8::x#53",
        "192.0.2.1#4#5",
        "https://192.0.2.1#80",
    ] {
        assert!(Endpoint::parse(value).is_none(), "{value}");
    }
}

#[test]
fn explicit_hex_handles_leave_at_signs_in_the_template() {
    let mut miner = Drain::default();
    let messages = ["für client (@0x3f), ready", "für client (@0XABCD), ready"];
    let id = miner.add(messages[0]).unwrap();
    assert_eq!(miner.add(messages[1]), Some(id));
    let template = &miner.templates()[id];
    assert_eq!(text(template), "für client (@<*>), ready");
    assert!(matches!(
        template.tokens[1],
        TemplateToken::Param(DataType::Hex)
    ));
    for (message, value) in messages.into_iter().zip(["0x3f", "0XABCD"]) {
        let spans = miner.params(id, message).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(&message[spans[0].clone()], value);
    }
    assert_eq!(wrapped_value("@0x12"), Some((1..5, DataType::Hex)));
    for word in [
        "@worker",
        "@123",
        "user@0x12",
        "@0x",
        "@0xZZ",
        "@0x12/log",
        "@0x12@example.org",
    ] {
        assert_eq!(wrapped_value(word), None, "{word}");
    }
}

#[test]
fn quoted_filenames_preserve_literal_quotes_escapes_and_utf8_offsets() {
    let first = r#"Saved object "Été \"final\" report.csv", to cache"#;
    let second = r#"Saved object "月次  summary.csv", to cache"#;
    for (a, b) in [(first, second), (second, first)] {
        let mut miner = Drain::default();
        let id = miner.add(a).unwrap();
        assert_eq!(miner.add(a), Some(id));
        assert_eq!(text(&miner.templates()[id]), a);
        assert!(miner.params(id, a).unwrap().is_empty());
        assert_eq!(miner.add(b), Some(id));
        assert_eq!(
            text(&miner.templates()[id]),
            r#"Saved object "<*>", to cache"#
        );
        for message in [a, b, r#"Saved object "new weekly report.csv", to cache"#] {
            let ranges = miner.params(id, message).unwrap();
            assert_eq!(ranges.len(), 1);
            let name = &message[ranges[0].clone()];
            assert_eq!(format!(r#"Saved object "{name}", to cache"#), message);
        }
        assert!(
            miner
                .params(id, r#"Saved object "just prose", to cache"#)
                .is_none()
        );
    }
}

#[test]
fn quoted_paths_keep_spaces_and_type_across_word_counts() {
    let paths = [
        "/tmp/report.csv",
        "/var/log/Été  report.csv",
        r"C:\Program Files\Daily Reports\月次.txt",
        r"\\server\shared files\report 2026.csv",
    ];
    for reverse in [false, true] {
        let mut paths = paths;
        if reverse {
            paths.reverse();
        }
        let mut miner = Drain::default();
        for path in paths {
            let message = format!(r#""{path}", saved to cache"#);
            let tokens = units(&message);
            assert_eq!(tokens[0].ty, DataType::Path);
            assert_eq!(miner.add(&message), Some(0));
            let spans = miner.params(0, &message).unwrap();
            assert_eq!(spans.len(), 1);
            assert_eq!(spans[0], 1..1 + path.len());
        }
        assert_eq!(text(&miner.templates()[0]), r#""<*>", saved to cache"#);
    }
}

#[test]
fn quoted_path_assignments_keep_key_and_delimiters() {
    let mut miner = Drain::default();
    for path in [
        "/tmp/out.csv",
        "/var/log/weekly billing export.csv",
        r"C:\Program Files\月次.txt",
    ] {
        let message = format!("Migré object dst.file='{path}'; to cache");
        assert_eq!(miner.add(&message), Some(0));
        let spans = miner.params(0, &message).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(&message[spans[0].clone()], path);
        assert_eq!(
            text(&miner.templates()[0]),
            "Migré object dst.file='<*>'; to cache"
        );
    }
}

#[test]
fn different_quoted_path_keys_keep_separate_templates() {
    let source = r#"Saved object src="/tmp/monthly report.csv" to cache"#;
    let destination = r#"Saved object dst="/tmp/monthly report.csv" to cache"#;
    let (ids, templates) = mine(&[source, destination, source, destination]);
    assert_eq!(ids, [Some(0), Some(1), Some(0), Some(1)]);
    assert_eq!(
        templates,
        [
            r#"Saved object src="<*>" to cache"#,
            r#"Saved object dst="<*>" to cache"#
        ]
    );
}

#[test]
fn quoted_commands_keep_options_and_numeric_arguments_separate() {
    for flag in ["--threads", "-j"] {
        let mut miner = Drain::default();
        for n in ["3", "42"] {
            let message = format!(r#"Running "/usr/bin/worker {flag} {n}" on node"#);
            assert_eq!(miner.add(&message), Some(0));
            let spans = miner.params(0, &message).unwrap();
            let values: Vec<_> = spans.into_iter().map(|r| &message[r]).collect();
            assert_eq!(values, ["/usr/bin/worker", n]);
            assert_eq!(
                text(&miner.templates()[0]),
                format!(r#"Running "<*> {flag} <*>" on node"#)
            );
        }
    }
    for path in ["/tmp/report - final.csv", "/tmp/Jan-Feb -2.csv"] {
        let message = format!(r#"Saved "{path}" to cache"#);
        let mut miner = Drain::default();
        let id = miner.add(&message).unwrap();
        let spans = miner.params(id, &message).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(&message[spans[0].clone()], path);
    }
}

#[test]
fn command_paths_exclude_only_balanced_closing_delimiters() {
    let message = r#"Run "/bin/a -v /tmp/é.csv", then '/bin/b -q C:\logs\b.txt' now"#;
    let mut miner = Drain::default();
    let id = miner.add(message).unwrap();
    let spans = miner.params(id, message).unwrap();
    let values: Vec<_> = spans.into_iter().map(|r| &message[r]).collect();
    assert_eq!(values, ["/bin/a", "/tmp/é.csv", "/bin/b", r"C:\logs\b.txt"]);
    assert_eq!(
        text(&miner.templates()[id]),
        r#"Run "<*> -v <*>", then '<*> -q <*>' now"#
    );
    let unpaired = r#"Saved /tmp/foo" to cache"#;
    let id = miner.add(unpaired).unwrap();
    let spans = miner.params(id, unpaired).unwrap();
    assert_eq!(&unpaired[spans[0].clone()], r#"/tmp/foo""#);
}

#[test]
fn ansi_colors_stay_literal_around_typed_values() {
    for (prefix, value, suffix, ty) in [
        ("", "3ms", "\x1b[0m", DataType::Duration),
        ("\x1b[31m", "31", "\x1b[0m", DataType::Int),
        (
            "\x1b[1m\x1b[32m(",
            "10.0.0.1",
            ")\x1b[39m\x1b[0m",
            DataType::Ipv4,
        ),
        ("\x1b[34m", "/tmp/out", "\x1b[m", DataType::Path),
    ] {
        let message = format!("Durée de {prefix}{value}{suffix}");
        let mut miner = Drain::default();
        let id = miner.add(&message).unwrap();
        let spans = miner.params(id, &message).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(&message[spans[0].clone()], value);
        assert_eq!(units(&message)[2].ty, ty);
        assert_eq!(
            text(&miner.templates()[id]),
            format!("Durée de {prefix}<*>{suffix}")
        );
    }
    for word in ["3ms\x1b[0", "3ms\x1b[K", "\x1b[31m", "\x1b[31m3\x1b[0mms"] {
        assert!(colored_value(word).is_none());
    }
}

#[test]
fn colored_and_plain_durations_replay_without_escape_bytes() {
    let messages = [
        "Request done in \x1b[31m3ms\x1b[0m",
        "Request done in \x1b[32m4ms\x1b[0m",
        "Request done in 5ms",
        "Request done in \x1b[31m6ms\x1b[0m",
    ];
    let mut miner = Drain::default();
    let ids = messages.map(|m| miner.add(m).unwrap());
    assert_eq!(ids, [0, 1, 2, 0]);
    for ((id, message), value) in ids
        .into_iter()
        .zip(messages)
        .zip(["3ms", "4ms", "5ms", "6ms"])
    {
        let spans = miner.params(id, message).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(&message[spans[0].clone()], value);
    }
}

#[test]
fn shared_color_edges_stay_literal_when_text_varies() {
    for prefix in ["", "\x1b[32m"] {
        let messages =
            ["María", "Rémi", "李"].map(|name| format!("Session opened for {prefix}{name}\x1b[0m"));
        let mut miner = Drain::default();
        for _ in 0..2 {
            assert_eq!(miner.add(&messages[0]), Some(0));
            assert!(miner.params(0, &messages[0]).unwrap().is_empty());
        }
        for message in &messages[1..] {
            assert_eq!(miner.add(message), Some(0));
        }
        assert_eq!(
            text(&miner.templates()[0]),
            format!("Session opened for {prefix}<*>\x1b[0m")
        );
        for (message, name) in messages.iter().zip(["María", "Rémi", "李"]) {
            let ranges = miner.params(0, message).unwrap();
            assert_eq!(ranges.len(), 1);
            assert_eq!(&message[ranges[0].clone()], name);
        }
    }
}

#[test]
fn ansi_digits_do_not_promote_constant_assignments() {
    for pre in ["user=", "user=\x1b[32m", "\x1b[32muser="] {
        let messages =
            ["alpha", "beta", "gamma"].map(|v| format!("Session opened {pre}{v}\x1b[0m"));
        let mut miner = Drain::default();
        for _ in 0..2 {
            assert_eq!(miner.add(&messages[0]), Some(0));
            assert!(miner.params(0, &messages[0]).unwrap().is_empty());
        }
        for message in &messages[1..] {
            assert_eq!(miner.add(message), Some(0));
        }
        assert_eq!(
            text(&miner.templates()[0]),
            format!("Session opened {pre}<*>\x1b[0m")
        );
        for (message, value) in messages.iter().zip(["alpha", "beta", "gamma"]) {
            let ranges = miner.params(0, message).unwrap();
            assert_eq!(ranges.len(), 1);
            assert_eq!(&message[ranges[0].clone()], value);
        }
    }
    let message = "Task took elapsed=\x1b[35m42ms\x1b[0m";
    let mut miner = Drain::default();
    let id = miner.add(message).unwrap();
    let ranges = miner.params(id, message).unwrap();
    assert_eq!(&message[ranges[0].clone()], "42ms");
    assert_eq!(units(message)[2].ty, DataType::Duration);
}

#[test]
fn compound_and_single_word_units_share_original_message_offsets() {
    let message = "Événement Jun  14 15:16:01 \"/bin/a -v /tmp/path\" elapsed=\x1b[32m42ms\x1b[0m";
    let parts = units(message);
    let slices: Vec<_> = parts.iter().map(|u| &message[u.span.clone()]).collect();
    assert_eq!(
        slices,
        [
            "Événement",
            "Jun  14 15:16:01",
            "\"/bin/a",
            "-v",
            "/tmp/path\"",
            "elapsed=\x1b[32m42ms\x1b[0m"
        ]
    );
    assert_eq!(parts[1].ty, DataType::Timestamp);
    assert_eq!(parts[4].slot, Slot::Wrapped("", "\""));
    assert_eq!(parts[5].ty, DataType::Duration);
}

#[test]
fn quotes_around_an_assigned_value_stay_literal() {
    for (a, b, template) in [
        (
            r#"set id="1" done"#,
            r#"set id="2" done"#,
            r#"set id="<*>" done"#,
        ),
        ("set x='1', done", "set x='2', done", "set x='<*>', done"),
        (
            r#"memory free="27.6 GiB""#,
            r#"memory free="6.6 GiB""#,
            r#"memory free="<*> GiB""#,
        ),
    ] {
        let mut drain = Drain::default();
        let id = drain.add(a).unwrap();
        drain.add(b);
        assert_eq!(text(&drain.templates()[0]), template);
        let value = &b[drain.params(id, b).unwrap()[0].clone()];
        assert!(!value.contains(['"', '\'']), "{value}");
    }
}

#[test]
fn a_colon_after_a_labelled_number_stays_literal() {
    let mut drain = Drain::default();
    drain.add("port IOAPIC[0]: ready");
    drain.add("port IOAPIC[1]: ready");
    assert_eq!(text(&drain.templates()[0]), "port IOAPIC[<*>]: ready");
}

#[test]
fn a_quoted_assignment_keeps_its_key_in_any_order() {
    for (values, template) in [
        ([r#"app="web""#, r#"app="web2""#], r#"app="<*>""#),
        ([r#"app="web2""#, r#"app="web""#], r#"app="<*>""#),
        ([r#"app="2""#, "app=3"], "app=<*>"),
        (["app=3", r#"app="2""#], "app=<*>"),
    ] {
        let mut drain = Drain::default();
        for value in values {
            drain.add(&format!("request handled {value} done ok"));
        }
        assert_eq!(drain.templates().len(), 1, "{values:?}");
        assert_eq!(
            text(&drain.templates()[0]),
            format!("request handled {template} done ok"),
            "{values:?}"
        );
    }
}

#[test]
fn a_shared_label_and_parenthesis_stay_literal() {
    for (a, b, template) in [
        (
            r#"missing QUrl("file:///a.mp4") now"#,
            r#"missing QUrl("file:///b.mp4") now"#,
            r#"missing QUrl("<*>") now"#,
        ),
        (
            "call Listener(0x55a0) for x",
            "call Listener(0x55b0) for x",
            "call Listener(<*>) for x",
        ),
    ] {
        let mut drain = Drain::default();
        drain.add(a);
        drain.add(b);
        assert_eq!(text(&drain.templates()[0]), template);
    }
    // Without the closer the label is no evidence of a shared frame.
    assert!(wrapper("f(a", "f(b").is_none());
}
