//! Portable generator sequences: saved form, step numbers and conversion.

use std::{collections::BTreeMap, time::Duration};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::ChannelId,
    transmit::sequence::{SequenceDefinition, SequenceStep, SequenceTimeout},
};
use canexus_project::{
    generator_sequence::{OnTimeout, SequenceConfig, SequenceProblem, StepConfig},
    interactive_generator::{GeneratorConfig, MessageConfig, SendMode},
};

fn row(id: &str) -> MessageConfig {
    MessageConfig {
        id: id.into(),
        name: format!("Frame {id}"),
        group: None,
        enabled: true,
        channel: "Drive".into(),
        can_id: 0x100,
        extended: false,
        fd: false,
        brs: false,
        payload: vec![1],
        mode: SendMode::Cyclic,
        period_ms: 10,
        delay_ms: 500,
        repetitions: 0,
        dbc: None,
        waveform: None,
        requested_pgn: None,
    }
}

fn send(message: &str) -> StepConfig {
    StepConfig::Send {
        message: message.into(),
    }
}

fn jump(step: usize) -> StepConfig {
    StepConfig::Jump { step, times: 3 }
}

fn wait_for(on_timeout: OnTimeout) -> StepConfig {
    StepConfig::WaitForFrame {
        channel: "Drive".into(),
        can_id: 0x123,
        extended: false,
        timeout_ms: 250,
        on_timeout,
    }
}

fn config(steps: Vec<StepConfig>) -> GeneratorConfig {
    let mut config = GeneratorConfig::default();
    config.messages = vec![row("a"), row("b")];
    config.sequences.push(SequenceConfig {
        id: "s".into(),
        name: "Wake up".into(),
        steps,
    });
    config
}

fn frame() -> CanFrame {
    CanFrame::new(
        CanId::standard(0x100).unwrap(),
        CanFrameFlags::CLASSIC,
        1,
        &[1],
    )
    .unwrap()
}

fn compile(config: &GeneratorConfig) -> Result<SequenceDefinition, SequenceProblem> {
    let channels = BTreeMap::from([("Drive".to_owned(), ChannelId::new(1))]);
    config.sequences[0].compile(config, &channels, |_| Ok(frame()))
}

fn problem(config: &GeneratorConfig) -> String {
    compile(config).unwrap_err().to_string()
}

fn retry(step: usize) -> OnTimeout {
    OnTimeout::Jump { step, times: 2 }
}

#[test]
fn every_step_kind_is_saved_and_converted() {
    let steps = vec![
        send("a"),
        wait_for(retry(1)),
        StepConfig::Wait { ms: 20 },
        jump(2),
        StepConfig::End,
        wait_for(OnTimeout::Fail),
        wait_for(OnTimeout::Continue),
    ];
    let config = config(steps);
    let text = config.encode().unwrap();
    assert_eq!(GeneratorConfig::decode(&text).unwrap(), config, "{text}");

    let definition = compile(&config).unwrap();
    let steps = definition.steps();
    // One frame, whatever cycle and delay the row has.
    assert_eq!(
        steps[0],
        SequenceStep::Send {
            channel: ChannelId::new(1),
            frame: frame()
        }
    );
    assert!(matches!(
        steps[1],
        SequenceStep::WaitFor {
            timeout,
            on_timeout: SequenceTimeout::Goto {
                target: 0,
                max_retries: 2
            },
            ..
        } if timeout == Duration::from_millis(250)
    ));
    assert_eq!(steps[2], SequenceStep::Wait(Duration::from_millis(20)));
    assert_eq!(
        steps[3],
        SequenceStep::Goto {
            target: 1,
            max_iterations: 3
        }
    );
    assert_eq!(steps[4], SequenceStep::Stop);
}

#[test]
fn a_saved_widget_edit_keeps_comments_and_other_sequences() {
    let mut config = config(vec![send("a")]);
    let mut widget = config.new_widget("Generator".into()).unwrap();
    widget.configuration.push_str("# note\n");
    config.sequences[0].steps.push(StepConfig::End);
    assert!(config.update_widget(&mut widget).unwrap());
    assert_eq!(GeneratorConfig::from_widget(&widget).unwrap(), config);
}

#[test]
fn a_sequence_that_cannot_run_says_which_step_and_why() {
    assert_eq!(problem(&config(Vec::new())), "Add a step first");
    let deleted = config(vec![StepConfig::End, send("gone")]);
    // It stays saved, so the user can choose another frame.
    assert!(deleted.encode().is_ok());
    assert!(problem(&deleted).starts_with("Step 2: choose a frame"));

    let mut off = config(vec![send("a"), send("b")]);
    off.messages[1].enabled = false;
    assert_eq!(problem(&off), "Step 2: tick Use at Frame b");
    let mut elsewhere = config(vec![send("a")]);
    elsewhere.messages[0].channel = "Body".into();
    assert!(problem(&elsewhere).contains("channel Body"));
    assert!(problem(&config(vec![jump(2)])).contains("step 2 does not exist"));
    assert!(problem(&config(vec![send("a"), jump(1)])).contains("needs a Wait"));

    let mut request = config(vec![send("a")]);
    let row = &mut request.messages[0];
    (row.can_id, row.extended) = (0x18EA_FFF9, true);
    row.payload = Vec::new();
    row.requested_pgn = Some(0xFEEC);
    request.validate().unwrap();
    assert!(problem(&request).contains("J1939 requests"));

    let stale = config(vec![send("a")]);
    let channels = BTreeMap::from([("Drive".to_owned(), ChannelId::new(1))]);
    let refused = stale.sequences[0].compile(&stale, &channels, |_| Err("DBC changed".into()));
    assert_eq!(
        refused.unwrap_err().to_string(),
        "Step 1: Frame a: DBC changed"
    );
}

#[test]
fn invalid_saved_steps_are_refused() {
    for step in [
        StepConfig::Wait { ms: 0 },
        StepConfig::Wait { ms: 3_600_001 },
        send("not an id"),
        jump(0),
        jump(65),
        StepConfig::Jump { step: 1, times: 0 },
        wait_for(retry(0)),
        StepConfig::WaitForFrame {
            channel: "Drive".into(),
            can_id: 0x800,
            extended: false,
            timeout_ms: 1,
            on_timeout: OnTimeout::Fail,
        },
    ] {
        assert!(config(vec![step.clone()]).encode().is_err(), "{step:?}");
    }
    assert!(config(vec![StepConfig::End; 65]).encode().is_err());
    let mut twice = config(Vec::new());
    twice.sequences.push(twice.sequences[0].clone());
    assert!(twice.encode().is_err(), "duplicate ID");
    let text = config(vec![StepConfig::Wait { ms: 7 }]).encode().unwrap();
    let unknown = text.replace("ms = 7", "ms = 7\nrunning = true");
    assert_ne!(unknown, text);
    assert!(GeneratorConfig::decode(&unknown).is_err());
}

#[test]
fn jumps_follow_their_step_when_steps_move_or_go() {
    let steps = || {
        vec![
            StepConfig::Wait { ms: 1 },
            StepConfig::Wait { ms: 2 },
            StepConfig::Wait { ms: 3 },
            jump(3),
            wait_for(retry(1)),
        ]
    };
    let targets = |sequence: &SequenceConfig| {
        let steps = sequence.steps.iter();
        steps
            .filter_map(|step| match step {
                StepConfig::Jump { step, .. }
                | StepConfig::WaitForFrame {
                    on_timeout: OnTimeout::Jump { step, .. },
                    ..
                } => Some(*step),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let sequence = || config(steps()).sequences.remove(0);

    let mut moved = sequence();
    moved.swap_with_next(1);
    assert_eq!(targets(&moved), [2, 1]);
    moved.swap_with_next(1);
    assert_eq!(moved, sequence());
    moved.swap_with_next(0);
    assert_eq!(targets(&moved), [3, 2]);

    let mut removed = sequence();
    removed.remove_step(0);
    // The retry pointed to the removed step and now points to its successor.
    assert_eq!(targets(&removed), [2, 1]);
    removed.remove_step(9);
    removed.swap_with_next(3);
    assert_eq!(removed.steps.len(), 4, "a wrong index changes nothing");
}
