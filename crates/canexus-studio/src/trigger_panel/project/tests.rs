use std::path::Path;

use canexus_project::trigger_definition::JobKind;

use super::*;
use crate::{
    capture::TriggerLink, dbc_library::DbcSlot, generator_panel::tests::slots_of,
    trigger_host::TriggerCommand,
};

const DBC: &str = "VERSION \"\"\nBU_: E\nBO_ 291 Engine: 8 E\n \
                   SG_ Speed : 0|16@1+ (0.125,0) [0|8000] \"rpm\" E\n";

/// The panel with the files of a project, as the application connects them.
struct Bench {
    panel: TriggerPanel,
    host: GeneratorHost,
    files: BTreeMap<String, String>,
    channels: Vec<&'static str>,
    dbcs: Vec<DbcSlot>,
    values: fn(&ComputedInput) -> Result<ValueSignal, String>,
    busy: bool,
}

fn power() -> ComputedInput {
    ComputedInput::Computed { id: "power".into() }
}

fn measured(input: &ComputedInput) -> Result<ValueSignal, String> {
    let ComputedInput::Computed { id } = input else {
        return Err("unknown".into());
    };
    Ok(ValueSignal {
        input: input.clone(),
        name: "Power".into(),
        meta: crate::computed_signals::meta(id, "kW"),
    })
}

impl Bench {
    fn new() -> Self {
        Self {
            panel: TriggerPanel::new(),
            host: GeneratorHost::default(),
            files: BTreeMap::new(),
            channels: vec!["Body", "Drive"],
            dbcs: slots_of(1, DBC),
            values: measured,
            busy: false,
        }
    }

    /// Opens the same files again with an empty panel.
    fn reopened(&self) -> Self {
        let mut bench = Self::new();
        bench.files.clone_from(&self.files);
        bench.frame();
        bench
    }

    fn names(&mut self) -> Names<'_> {
        Names {
            project: Project {
                directory: Path::new("/p"),
                channels: self.channels.clone(),
                dbcs: &self.dbcs,
            },
            generators: &mut self.host,
            values: &self.values,
        }
    }

    /// One frame; returns the number of files that changed.
    fn frame(&mut self) -> usize {
        let files = self.files.clone();
        let mut panel = std::mem::take(&mut self.panel);
        let files = files.iter().map(|(id, text)| (id.as_str(), text.as_str()));
        let changes = panel.follow_project(files, &mut self.names());
        let mut changed = 0;
        for (id, table) in changes {
            let result = if self.busy {
                Err("busy".to_owned())
            } else {
                changed += 1;
                match table {
                    Some(table) => {
                        let text = toml::to_string(&table).unwrap();
                        self.files.insert(id.clone(), text)
                    }
                    None => self.files.remove(&id),
                };
                Ok(())
            };
            panel.change_accepted(&id, result);
        }
        self.panel = panel;
        changed
    }

    fn saved(&self, id: &str) -> TriggerDefinition {
        TriggerDefinition::decode(id, &self.files[id]).unwrap()
    }

    fn signal(&self) -> SignalSource {
        let entry = &self.dbcs[0].entry;
        SignalSource {
            dbc_label: entry.label.clone(),
            id: entry.id_match(&entry.messages[0]),
            message: entry.messages[0].message.clone(),
        }
    }
}

fn frame_leaf(channel: Option<u32>, id: &str) -> LeafDraft {
    LeafDraft::Frame(FrameDraft {
        channel,
        id_text: id.into(),
        ..FrameDraft::default()
    })
}

fn frame_draft(name: &str) -> TriggerDraft {
    TriggerDraft {
        leaves: vec![frame_leaf(Some(1), "0x123")],
        ..TriggerDraft::new(name)
    }
}

/// Every kind of condition and action, written as a user might.
fn full(bench: &mut Bench) -> TriggerDraft {
    let job = JobReference {
        widget: "w".into(),
        job: JobKind::Sequence,
        id: "s".into(),
    };
    let row = JobReference {
        job: JobKind::Message,
        ..job.clone()
    };
    TriggerDraft {
        combine: Combine::Or,
        leaves: vec![
            LeafDraft::Frame(FrameDraft {
                channel: Some(1),
                id_text: "18F00400".into(),
                extended: true,
                data_text: "10 ff".into(),
                mask_text: "F0 FF".into(),
                direction: DirectionFilter::Rx,
            }),
            LeafDraft::Signal(SignalDraft {
                source: Some(bench.signal()),
                signal: "Speed".into(),
                channel: 1,
                test: TestDraft {
                    op: CompareOp::Le,
                    value_text: "800.5".into(),
                    ..TestDraft::default()
                },
            }),
            LeafDraft::AfterStart { ms: 5 },
            LeafDraft::Count {
                frame: FrameDraft::default(),
                n: 2,
                window_ms: 30,
            },
        ],
        rearm: RearmKind::Holdoff,
        holdoff_ms: 70,
        bookmark: false,
        notify: true,
        notify_text: "Hot".into(),
        tx_actions: vec![bench.names().tx(true, &job), bench.names().tx(false, &row)],
        start_logging: true,
        stop_logging: true,
        run_script: Some("scripts/hot.py".into()),
        ..TriggerDraft::new("Engine hot!")
    }
}

#[test]
fn an_applied_trigger_becomes_a_file_and_comes_back_when_the_project_opens() {
    let mut bench = Bench::new();
    let draft = full(&mut bench);
    bench.panel.add_definition(draft.clone()).unwrap();
    assert_eq!(bench.frame(), 1);
    assert_eq!(bench.frame(), 0, "nothing more to save");
    assert_eq!(bench.files.keys().collect::<Vec<_>>(), ["engine-hot"]);

    let again = bench.reopened();
    let def = &again.panel.defs[0];
    assert_eq!(def.problem, None);
    let built = |draft: &TriggerDraft, panel: &TriggerPanel| {
        draft.build_with(TriggerId(9), &panel.scripts).unwrap()
    };
    let (mut before, mut after) = (built(&draft, &bench.panel), built(&def.draft, &again.panel));
    // Job numbers belong to a session; the job behind them is the same.
    let (old, new) = (bench.panel.tx_rows(), again.panel.tx_rows());
    let jobs = |bench: &Bench, rows: &BTreeSet<u64>| -> BTreeSet<_> {
        rows.iter()
            .map(|row| bench.host.trigger_job(*row))
            .collect()
    };
    assert_eq!(jobs(&bench, &old), jobs(&again, &new));
    before
        .actions
        .retain(|action| !format!("{action:?}").contains("Tx"));
    after
        .actions
        .retain(|action| !format!("{action:?}").contains("Tx"));
    assert_eq!(before, after);

    // Every bus event survives, too.
    for (event, _) in crate::trigger_model::BUS_EVENTS {
        for (channel, n) in [(None, 1), (Some(1), 4)] {
            let bus = LeafDraft::Bus(BusDraft {
                event,
                channel,
                n,
                ..BusDraft::default()
            });
            let mut bench = Bench::new();
            let draft = TriggerDraft {
                leaves: vec![bus],
                ..TriggerDraft::new("Bus")
            };
            bench.panel.add_definition(draft.clone()).unwrap();
            assert_eq!(bench.frame(), 1);
            assert_eq!(bench.reopened().panel.defs[0].draft.leaves, draft.leaves);
        }
    }

    // Every signal test survives, too.
    for test in SignalTestKind::ALL {
        for (op, _) in crate::trigger_model::COMPARE_OPS {
            let draft = TestDraft {
                kind: test,
                op,
                value_text: "0.1".into(),
            };
            let again = test_draft(test_config(&draft), 0.1);
            assert_eq!(again.kind, test);
            assert_eq!(again.value_text, "0.1");
            assert!(test != SignalTestKind::Compare || again.op == op);
        }
    }
}

#[test]
fn switching_editing_and_deleting_change_only_that_file() {
    let mut bench = Bench::new();
    let first = bench.panel.add_definition(frame_draft("A")).unwrap();
    let second = bench.panel.add_definition(frame_draft("A")).unwrap();
    assert_eq!(bench.frame(), 2);
    assert_eq!(bench.files.keys().collect::<Vec<_>>(), ["a", "a-2"]);

    bench.panel.set_enabled(first, false);
    assert_eq!(bench.frame(), 1);
    assert!(!bench.saved("a").enabled && bench.saved("a-2").enabled);
    assert!(!bench.reopened().panel.defs[0].enabled);

    // A new name keeps the file.
    bench
        .panel
        .update_definition(second, frame_draft("Renamed"))
        .unwrap();
    assert_eq!(bench.frame(), 1);
    assert_eq!(bench.saved("a-2").name, "Renamed");

    bench.panel.remove_definition(first);
    assert_eq!(bench.frame(), 1);
    assert_eq!(bench.files.keys().collect::<Vec<_>>(), ["a-2"]);
    assert_eq!(bench.frame(), 0);

    // Added and deleted before the project took it: no file at all.
    let key = bench.panel.add_definition(frame_draft("B")).unwrap();
    bench.busy = true;
    bench.frame();
    assert!(bench.panel.files.error.is_some());
    bench.panel.remove_definition(key);
    bench.busy = false;
    assert_eq!(bench.frame(), 0);
    assert_eq!(bench.panel.files.error, None);
}

#[test]
fn an_edit_waits_until_the_project_accepts_it() {
    let mut bench = Bench::new();
    bench.panel.add_definition(frame_draft("A")).unwrap();
    bench.busy = true;
    assert_eq!(bench.frame(), 0);
    assert_eq!(bench.frame(), 0);
    assert_eq!(bench.panel.defs.len(), 1);
    bench.busy = false;
    assert_eq!(bench.frame(), 1);
    assert_eq!(bench.panel.files.error, None);
}

#[test]
fn the_panel_follows_a_discard_and_a_reload() {
    let mut bench = Bench::new();
    let key = bench.panel.add_definition(frame_draft("A")).unwrap();
    bench.frame();
    let saved = bench.files.clone();
    bench.panel.set_enabled(key, false);
    bench.panel.add_definition(frame_draft("B")).unwrap();
    bench.frame();
    assert_eq!(bench.files.len(), 2);

    bench.files = saved;
    assert_eq!(bench.frame(), 0, "a discard is not an edit");
    assert_eq!(bench.panel.defs.len(), 1);
    assert_eq!(bench.panel.defs[0].key, key);
    assert!(bench.panel.defs[0].enabled);

    // A colleague's version from the reloaded file.
    let mut other = bench.saved("a");
    other.pre_frames = 9;
    let text = toml::to_string(&other.table().unwrap()).unwrap();
    bench.files.insert("a".into(), text);
    assert_eq!(bench.frame(), 0);
    assert_eq!(bench.panel.defs[0].draft.pre_frames, 9);
    bench.files.clear();
    assert_eq!(bench.frame(), 0);
    assert!(bench.panel.defs.is_empty());
}

#[test]
fn a_trigger_is_off_while_its_channel_or_message_is_missing() {
    let mut bench = Bench::new();
    let draft = TriggerDraft {
        leaves: vec![LeafDraft::Signal(SignalDraft {
            source: Some(bench.signal()),
            signal: "Speed".into(),
            channel: 1,
            ..SignalDraft::default()
        })],
        ..TriggerDraft::new("Speed")
    };
    bench.panel.add_definition(draft).unwrap();
    bench.panel.add_definition(frame_draft("Frame")).unwrap();
    bench.frame();
    let files = bench.files.clone();

    // Opened while the DBC is still being read.
    let mut bench = Bench {
        files: files.clone(),
        dbcs: Vec::new(),
        ..Bench::new()
    };
    let (link, commands) = TriggerLink::detached(1);
    let step = |bench: &mut Bench| {
        bench.frame();
        bench.panel.sync(Some(&link), Some(&link));
        let sent: Vec<_> = commands.try_iter().collect();
        sent
    };
    let sent = step(&mut bench);
    assert!(
        matches!(&sent[..], [TriggerCommand::Add { .. }]),
        "{sent:?}"
    );
    let speed = |bench: &Bench| {
        let mut defs = bench.panel.defs.iter();
        defs.position(|def| def.draft.name == "Speed").unwrap()
    };
    let index = speed(&bench);
    let problem = bench.panel.defs[index].problem.clone().unwrap();
    assert!(problem.contains("Engine is not in"), "{problem}");

    bench.dbcs = slots_of(1, DBC);
    let sent = step(&mut bench);
    assert!(
        matches!(&sent[..], [TriggerCommand::Add { .. }]),
        "{sent:?}"
    );
    assert!(step(&mut bench).is_empty());

    // The DBC changes, then the channel is renamed.
    bench.dbcs = slots_of(1, &DBC.replace("0.125", "0.25"));
    let sent = step(&mut bench);
    assert!(matches!(&sent[..], [TriggerCommand::Replace { .. }]));
    bench.panel.defs[index].pending = None; // as if the engine confirmed it
    bench.channels = vec!["Body", "Motor"];
    let sent = step(&mut bench);
    assert_eq!(sent.len(), 2);
    assert!(sent.iter().all(|c| matches!(c, TriggerCommand::Remove(_))));
    // Switching it now has nothing to tell the engine.
    let key = bench.panel.defs[index].key;
    bench.panel.set_enabled(key, false);
    assert!(step(&mut bench).is_empty());
    let mut changed = files;
    let text = changed["speed"].replace("enabled = true", "enabled = false");
    changed.insert("speed".into(), text);
    assert_eq!(bench.files, changed, "a missing name rewrites nothing else");

    // Applying the form cannot turn it into another channel.
    let frame = bench.panel.defs.iter().find(|d| d.draft.name == "Frame");
    let (key, draft) = frame.map(|d| (d.key, d.draft.clone())).unwrap();
    bench.panel.update_definition(key, draft).unwrap();
    bench.frame();
    let frame = bench.panel.defs.iter().find(|d| d.key == key).unwrap();
    assert!(matches!(&frame.origin, Origin::Session(why) if why.contains("channel 2")));
}

#[test]
fn a_trigger_on_a_measured_value_waits_for_its_signal() {
    let missing = |_: &ComputedInput| Err("The computed signal does not exist".to_owned());
    let mut bench = Bench::new();
    let value = ValueDraft {
        signal: Some(Box::new(measured(&power()).unwrap())),
        test: TestDraft {
            kind: SignalTestKind::Falling,
            value_text: "-2.5".into(),
            ..TestDraft::default()
        },
    };
    let draft = TriggerDraft {
        leaves: vec![LeafDraft::Value(value)],
        ..TriggerDraft::new("Load")
    };
    assert!(
        matches!(&draft.leaves[0], LeafDraft::Value(v) if v.summary() == "Power falling through -2.5 kW")
    );
    let key = bench.panel.add_definition(draft.clone()).unwrap();
    assert_eq!(bench.frame(), 1);
    let files = bench.files.clone();
    let measures = |bench: &Bench| bench.panel.measured().flat_map(|(_, keys)| keys).count();
    assert_eq!(measures(&bench), 1);

    bench.values = missing;
    assert_eq!(bench.frame(), 0);
    let def = &bench.panel.defs[0];
    let problem = def.problem.as_deref();
    assert_eq!(problem, Some("The computed signal does not exist"));
    assert_eq!(measures(&bench), 0);
    assert_eq!(bench.files, files, "the file keeps the signal");

    bench.values = measured;
    assert_eq!(bench.frame(), 0);
    assert_eq!(bench.panel.defs[0].problem, None);
    assert_eq!(bench.panel.defs[0].draft.leaves, draft.leaves);
    bench.panel.set_enabled(key, false);
    assert_eq!(
        measures(&bench),
        0,
        "a trigger that is off measures nothing"
    );
}

#[test]
fn a_chosen_signal_goes_into_the_condition_it_was_chosen_for() {
    let mut panel = TriggerPanel::new();
    let value = || LeafDraft::Value(ValueDraft::default());
    let draft = TriggerDraft {
        leaves: vec![value(), value()],
        ..TriggerDraft::new("Load")
    };
    let signal = measured(&power()).unwrap();
    panel.editor = Some(super::super::Editor::new(None, draft));
    panel.picked(signal.clone());
    let chosen = |panel: &TriggerPanel| {
        let leaves = &panel.editor.as_ref().unwrap().draft.leaves;
        let mut signals = leaves.iter().map(|leaf| match leaf {
            LeafDraft::Value(value) => value.signal.is_some(),
            _ => false,
        });
        [signals.next().unwrap(), signals.next().unwrap()]
    };
    assert_eq!(chosen(&panel), [false, false], "nothing was asked for");
    panel.editor.as_mut().unwrap().picking = Some(1);
    assert!(panel.is_picking());
    panel.picked(signal);
    assert_eq!(chosen(&panel), [false, true]);
    assert!(!panel.is_picking());
}

#[test]
fn what_the_project_cannot_name_stays_in_the_session_and_says_why() {
    let mut bench = Bench::new();
    // Row 1 of the Transmit widget.
    let transmit = TriggerDraft {
        tx_actions: vec![TxActionDraft {
            start: true,
            row: Some(1),
        }],
        ..frame_draft("Transmit")
    };
    // The DBC is assigned to Drive only.
    let mut signal = SignalDraft {
        source: Some(bench.signal()),
        signal: "Speed".into(),
        channel: 0,
        ..SignalDraft::default()
    };
    let leaf = |signal: &SignalDraft| TriggerDraft {
        leaves: vec![LeafDraft::Signal(signal.clone())],
        ..TriggerDraft::new("Speed")
    };
    bench.panel.add_definition(transmit).unwrap();
    let key = bench.panel.add_definition(leaf(&signal)).unwrap();
    assert_eq!(bench.frame(), 0);
    for (def, reason) in bench.panel.defs.iter().zip(["Transmit", "Body"]) {
        assert!(
            matches!(&def.origin, Origin::Session(why) if why.contains(reason)),
            "{:?}",
            def.origin
        );
        assert_eq!(def.problem, None, "it works in this session");
    }
    signal.channel = 1;
    bench.panel.update_definition(key, leaf(&signal)).unwrap();
    assert_eq!(bench.frame(), 1);
    assert!(bench.files.contains_key("speed"));
}

#[test]
fn file_names_are_portable_and_unique() {
    let taken = BTreeSet::from(["engine-hot", "engine-hot-2"]);
    for (name, id) in [
        ("Engine hot!", "engine-hot-3"),
        ("Öl  Druck / 2", "l-druck-2"),
        ("7 up", "trigger-7-up"),
        ("con", "trigger-con"),
        ("Ä", "trigger"),
    ] {
        assert_eq!(file_id(name, "trigger", &taken), id);
    }
    let long = file_id(&"x".repeat(64), "trigger", &taken);
    assert!(valid_page_name(&long) && long.len() == 48);
}
