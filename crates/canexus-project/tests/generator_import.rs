//! Files an Interactive Generator reads (REQ-TX-021).

use canexus_project::{
    generator_import::Imported,
    generator_sequence::{OnTimeout, StepConfig},
    interactive_generator::{GeneratorConfig, SendMode},
};

const CHANNELS: [&str; 2] = ["Body", "Drive"];

const ROWS: &str = r#"
format = "canexus-send-list"
version = 1

[[row]]
name = "Heartbeat"
enabled = true
channel = 1
id = "18FF1234"
ext = true
fd = false
brs = false
remote = false
dlc = 2
data = "01 a2"
mode = "cyclic"
period_ms = 20
delay_ms = 5
repetitions = 3
"#;

fn import(text: &str) -> Result<Imported, String> {
    GeneratorConfig::import(text, &CHANNELS)
}

fn with_step(step: &str) -> String {
    format!(
        "{ROWS}\n[[sequence]]\nname = \"Good\"\n[[sequence.step]]\nkind = \"stop\"\n\
         [[sequence]]\nname = \"Other\"\n[[sequence.step]]\nkind = \"wait\"\nms = 5\n\
         [[sequence.step]]\n{step}\n"
    )
}

#[test]
fn a_send_list_becomes_rows_on_the_channels_of_the_project() {
    let imported = import(ROWS).unwrap();
    assert_eq!(imported.skipped, Vec::<String>::new());
    let [row] = &imported.config.messages[..] else {
        panic!("one row");
    };
    assert_eq!(
        (row.name.as_str(), row.channel.as_str()),
        ("Heartbeat", "Drive")
    );
    assert_eq!((row.can_id, row.extended), (0x18FF_1234, true));
    assert_eq!(row.payload, [0x01, 0xA2]);
    assert_eq!(row.mode, SendMode::Cyclic);
    assert_eq!((row.period_ms, row.delay_ms, row.repetitions), (20, 5, 3));
}

#[test]
fn sequences_follow_their_rows_and_bring_their_own_frames() {
    let steps = "kind = \"send\"\nrow = \"Heartbeat\"\n[[sequence.step]]\nkind = \"send\"\n\
                 name = \"Once\"\nchannel = 0\nid = \"7F\"\next = false\nfd = false\n\
                 brs = false\nremote = false\ndlc = 0\ndata = \"\"\n[[sequence.step]]\n\
                 kind = \"wait_for\"\ncondition = \"frame\"\nchannel = 1\nid = \"123\"\n\
                 ext = false\ndata = \"\"\nmask = \"\"\ndirection = \"rx\"\n\
                 timeout_ms = 50\non_timeout = \"goto\"\ntimeout_target = 2\n\
                 timeout_retries = 4\n[[sequence.step]]\nkind = \"goto\"\ntarget = 1\ncount = 9";
    let imported = import(&with_step(steps)).unwrap();
    assert_eq!(imported.skipped, Vec::<String>::new());
    let config = imported.config;
    assert_eq!(config.messages.len(), 2);
    let once = &config.messages[1];
    assert_eq!((once.name.as_str(), once.can_id), ("Once", 0x7F));
    assert_eq!(config.sequences[0].steps, [StepConfig::End]);
    let send = |row: usize| StepConfig::Send {
        message: config.messages[row].id.clone(),
    };
    let expected = [
        StepConfig::Wait { ms: 5 },
        send(0),
        send(1),
        StepConfig::WaitForFrame {
            channel: "Drive".into(),
            can_id: 0x123,
            extended: false,
            timeout_ms: 50,
            on_timeout: OnTimeout::Jump { step: 2, times: 4 },
        },
        StepConfig::Jump { step: 1, times: 9 },
    ];
    assert_eq!(config.sequences[1].steps, expected);
}

#[test]
fn a_sequence_that_does_not_fit_is_named_and_leaves_nothing_behind() {
    let frame = "kind = \"wait_for\"\ncondition = \"frame\"\nid = \"1\"\ntimeout_ms = 5\n\
                 on_timeout = \"fail\"\n";
    let inline = "kind = \"send\"\nname = \"Lost\"\nchannel = 0\nid = \"7F\"\next = false\n\
                  fd = false\nbrs = false\nremote = false\ndata = \"\"\n[[sequence.step]]\n\
                  kind = \"goto\"\ntarget = 1\ncount = 1000000";
    for (step, reason) in [
        (
            "kind = \"wait_for\"\ncondition = \"signal\"\ntimeout_ms = 5\non_timeout = \"fail\""
                .to_owned(),
            "step 2: the file does not say which DBC message",
        ),
        (
            format!("{frame}channel = 1\ndirection = \"any\""),
            "received frames",
        ),
        (format!("{frame}direction = \"rx\""), "any channel"),
        (
            format!("{frame}channel = 1\ndirection = \"rx\"\ndata = \"01\""),
            "data bytes",
        ),
        (
            "kind = \"send\"\nrow = \"Gone\"".into(),
            "row \"Gone\" is missing",
        ),
        ("kind = \"send\"".into(), "no frame is chosen"),
        ("kind = \"dance\"".into(), "dance"),
        (inline.into(), "step 3"),
    ] {
        let imported = import(&with_step(&step)).unwrap();
        let [skipped] = &imported.skipped[..] else {
            panic!("{step}: {:?}", imported.skipped);
        };
        assert!(skipped.starts_with("Sequence \"Other\": "), "{skipped}");
        assert!(skipped.contains(reason), "{skipped}");
        assert_eq!(imported.config.sequences.len(), 1);
        assert_eq!(imported.config.messages.len(), 1);
    }
}

#[test]
fn unusable_files_are_refused_with_the_reason() {
    for (text, reason) in [
        (String::new(), "neither a generator file nor a send list"),
        ("format = \"other\"".into(), "unknown file format"),
        (ROWS.replace("version = 1", "version = 2"), "version 2"),
        (
            ROWS.replace("channel = 1", "channel = 7"),
            "no channel CAN 8",
        ),
        (
            ROWS.replace("01 a2", "01 +2"),
            "Row \"Heartbeat\": invalid data",
        ),
        (ROWS.replace("dlc = 2", "dlc = 3"), "do not match"),
        (ROWS.replace("remote = false", "remote = true"), "remote"),
        (ROWS.replace("18FF1234", "FFFFFFFF"), "Row \"Heartbeat\""),
        (
            format!("{ROWS}{}", &ROWS[ROWS.find("[[row]]").unwrap()..]),
            "used twice",
        ),
    ] {
        let error = import(&text).unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
}

#[test]
fn an_exported_generator_is_read_without_loss() {
    let config = import(ROWS).unwrap().config;
    let imported = import(&config.encode().unwrap()).unwrap();
    assert_eq!(imported.config, config);
}
