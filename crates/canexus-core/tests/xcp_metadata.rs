use canexus_core::xcp::metadata::{
    Conversion, ConversionError, Definitions, ErrorKind, FileKind, Input, Limits, Metadata, Origin,
    SymbolRef,
};

const ALIASES: &[u8] = br#"{
  "schema_version": 1,
  "namespace": "motor",
  "symbols": [
    {
      "id": "speed",
      "selector": {
        "root": "motor",
        "unit": "motor.c",
        "scope": [],
        "steps": [{"kind": "member", "name": "speed"}]
      },
      "expected": {"byte_size": 4, "encoding": 7}
    }
  ]
}"#;

const METADATA: &[u8] = br#"{
  "schema_version": 1,
  "symbols": [
    {
      "symbol": {"kind": "alias", "id": "motor.speed"},
      "metadata": {
        "display_name": "Motor speed",
        "unit": "rpm",
        "min": 0.0,
        "max": 10000.0,
        "conversion": {"kind": "linear", "scale": 0.5, "offset": 0.0}
      }
    },
    {
      "symbol": {"kind": "alias", "id": "motor.not_yet_defined"},
      "metadata": {"unit": "A"}
    },
    {
      "symbol": {"kind": "direct", "selector": {"root": "temperature"}},
      "metadata": {"unit": "degC"}
    }
  ]
}"#;

fn input<'a>(source: &'a str, kind: FileKind, bytes: &'a [u8]) -> Input<'a> {
    Input {
        source,
        kind,
        bytes,
    }
}

fn alias(id: &str) -> SymbolRef {
    SymbolRef::Alias { id: id.into() }
}

#[test]
fn separate_documents_keep_stable_ids_and_unresolved_references() {
    let inputs = [
        input("metadata/motor.json", FileKind::Metadata, METADATA),
        input("symbols/motor.json", FileKind::Aliases, ALIASES),
    ];
    let definitions = Definitions::load(&inputs, Limits::default()).unwrap();
    let definition = definitions.alias("motor.speed").unwrap();
    assert_eq!(definition.selector.root, "motor");
    assert_eq!(definition.origin.source, "symbols/motor.json");
    assert_eq!(definition.origin.record, 0);
    let metadata = definitions.metadata(&alias("motor.speed")).unwrap();
    assert_eq!(metadata.metadata.unit.as_deref(), Some("rpm"));
    assert_eq!(metadata.metadata.physical(200.0), Ok(100.0));
    assert_eq!(metadata.metadata.raw(100.0), Ok(200.0));
    assert_eq!(metadata.origin.source, "metadata/motor.json");
    assert!(definitions.alias("motor.not_yet_defined").is_none());
    assert!(definitions
        .metadata(&alias("motor.not_yet_defined"))
        .is_some());
    assert_eq!(definitions.metadata_entries().count(), 3);
    let reversed = [inputs[1], inputs[0]];
    let second = Definitions::load(&reversed, Limits::default()).unwrap();
    assert_eq!(
        definitions.aliases().collect::<Vec<_>>(),
        second.aliases().collect::<Vec<_>>()
    );
    assert_eq!(
        definitions.metadata_entries().collect::<Vec<_>>(),
        second.metadata_entries().collect::<Vec<_>>()
    );
    assert_eq!(inputs[0].bytes, METADATA);
    assert_eq!(inputs[1].bytes, ALIASES);
}

#[test]
fn duplicate_alias_and_metadata_errors_are_deterministic_with_provenance() {
    for (kind, bytes) in [(FileKind::Aliases, ALIASES), (FileKind::Metadata, METADATA)] {
        let inputs = [input("b.json", kind, bytes), input("a.json", kind, bytes)];
        let first = Definitions::load(&inputs, Limits::default()).unwrap_err();
        let second = Definitions::load(&[inputs[1], inputs[0]], Limits::default()).unwrap_err();
        assert_eq!(first, second);
        assert_eq!(first.source, "b.json");
        assert_eq!(first.record, Some(0));
        let previous = Origin {
            source: "a.json".into(),
            record: 0,
        };
        match kind {
            FileKind::Aliases => assert_eq!(
                first.kind,
                ErrorKind::DuplicateAlias {
                    id: "motor.speed".into(),
                    previous
                }
            ),
            FileKind::Metadata => assert_eq!(first.kind, ErrorKind::DuplicateMetadata { previous }),
        }
    }
}

#[test]
fn schema_rejects_addresses_permissions_and_duplicate_fields() {
    for bytes in [
        &br#"{"schema_version":1,"namespace":"m","symbols":[{"id":"x","selector":{"root":"x","address":123}}]}"#[..],
        &br#"{"schema_version":1,"namespace":"m","symbols":[{"id":"x","selector":{"root":"x","root":"y"}}]}"#[..],
        &br#"{"schema_version":1,"namespace":"m","symbols":[{"id":"x","selector":{"root":"x","steps":[{"kind":"dereference"}]}}]}"#[..],
        &br#"{"schema_version":1,"namespace":"m","symbols":[{"id":"x","selector":{"root":"x","steps":[{"kind":"member","name":"y","address":8}]}}]}"#[..],
    ] {
        let error = Definitions::load(&[input("a.json", FileKind::Aliases, bytes)], Limits::default()).unwrap_err();
        assert!(matches!(error.kind, ErrorKind::Json { .. }));
    }
    for bytes in [
        &br#"{"schema_version":1,"symbols":[{"symbol":{"kind":"alias","id":"m.x"},"metadata":{"writable":true}}]}"#[..],
        &br#"{"schema_version":1,"symbols":[{"symbol":{"kind":"alias","id":"m.x"},"metadata":{"conversion":{"kind":"identity","address":123}}}]}"#[..],
        &br#"{"schema_version":1,"symbols":[{"symbol":{"kind":"alias","id":"m.x"},"metadata":{"byte_size":4}}]}"#[..],
        &br#"{"schema_version":1,"symbols":[{"symbol":{"kind":"alias","id":"m.x"},"metadata":{"conversion":{"kind":"linear","scale":1,"offset":0,"offset":1}}}]}"#[..],
    ] {
        let error = Definitions::load(&[input("meta.json", FileKind::Metadata, bytes)], Limits::default()).unwrap_err();
        assert!(matches!(error.kind, ErrorKind::Json { .. }));
    }
    let bytes = br#"{"schema_version":2,"namespace":"m","symbols":[]}"#;
    assert_eq!(
        Definitions::load(
            &[input("a.json", FileKind::Aliases, bytes)],
            Limits::default()
        )
        .unwrap_err()
        .kind,
        ErrorKind::UnsupportedVersion(2)
    );
}

#[test]
fn invalid_logical_keys_and_semantics_are_rejected() {
    for (bytes, kind) in [
        (&br#"{"schema_version":1,"namespace":"m..x","symbols":[]}"#[..], ErrorKind::InvalidNamespace),
        (&br#"{"schema_version":1,"namespace":"m","symbols":[{"id":"x.y","selector":{"root":"x"}}]}"#[..], ErrorKind::InvalidAlias),
        (&br#"{"schema_version":1,"namespace":"m","symbols":[{"id":"x","selector":{"root":""}}]}"#[..], ErrorKind::InvalidSelector),
        (&br#"{"schema_version":1,"namespace":"m","symbols":[{"id":"x","selector":{"root":"x","steps":[{"kind":"element","ordinals":[]}]}}]}"#[..], ErrorKind::InvalidSelector),
        (&br#"{"schema_version":1,"namespace":"m","symbols":[{"id":"x","selector":{"root":"x"},"expected":{"byte_size":0}}]}"#[..], ErrorKind::InvalidExpectedType),
    ] {
        let error = Definitions::load(&[input("a.json", FileKind::Aliases, bytes)], Limits::default()).unwrap_err();
        assert_eq!(error.kind, kind);
    }
    for bytes in [
        &br#"{"schema_version":1,"symbols":[{"symbol":{"kind":"alias","id":"m.x"},"metadata":{"min":2,"max":1}}]}"#[..],
        &br#"{"schema_version":1,"symbols":[{"symbol":{"kind":"alias","id":"m.x"},"metadata":{"conversion":{"kind":"linear","scale":0,"offset":0}}}]}"#[..],
    ] {
        let error = Definitions::load(&[input("m.json", FileKind::Metadata, bytes)], Limits::default()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidMetadata);
        assert_eq!(error.record, Some(0));
    }
}

#[test]
fn parsing_limits_and_duplicate_sources_are_enforced() {
    let inputs = [
        input("aliases.json", FileKind::Aliases, ALIASES),
        input("metadata.json", FileKind::Metadata, METADATA),
    ];
    for limits in [
        Limits {
            max_files: 1,
            ..Limits::default()
        },
        Limits {
            max_file_bytes: 8,
            ..Limits::default()
        },
        Limits {
            max_total_bytes: ALIASES.len() + METADATA.len() - 1,
            ..Limits::default()
        },
        Limits {
            max_entries: 3,
            ..Limits::default()
        },
    ] {
        assert_eq!(
            Definitions::load(&inputs, limits).unwrap_err().kind,
            ErrorKind::LimitExceeded
        );
    }
    assert_eq!(
        Definitions::load(&[inputs[0], inputs[0]], Limits::default())
            .unwrap_err()
            .kind,
        ErrorKind::DuplicateSource
    );
    assert!(Definitions::load(&[], Limits::default())
        .unwrap()
        .aliases()
        .next()
        .is_none());
}

#[test]
fn physical_conversion_enforces_finite_numbers_and_write_candidate_limits() {
    let meta = Metadata {
        min: Some(-40.0),
        max: Some(100.0),
        conversion: Conversion::Linear {
            scale: -0.5,
            offset: 100.0,
        },
        ..Metadata::default()
    };
    assert_eq!(meta.physical(20.0), Ok(90.0));
    assert_eq!(meta.raw(90.0), Ok(20.0));
    assert_eq!(meta.raw(-40.0), Ok(280.0));
    assert_eq!(meta.raw(100.0), Ok(-0.0));
    assert_eq!(meta.raw(100.1), Err(ConversionError::OutsidePhysicalLimits));
    assert_eq!(meta.physical(1000.0), Ok(-400.0));
    assert_eq!(meta.raw(f64::NAN), Err(ConversionError::NonFinite));
    assert_eq!(
        meta.physical(f64::INFINITY),
        Err(ConversionError::NonFinite)
    );
    let huge = Metadata {
        conversion: Conversion::Linear {
            scale: f64::MAX,
            offset: 0.0,
        },
        ..Metadata::default()
    };
    assert_eq!(huge.physical(2.0), Err(ConversionError::NonFinite));
    let invalid = Metadata {
        min: Some(f64::NAN),
        ..Metadata::default()
    };
    assert_eq!(invalid.raw(1.0), Err(ConversionError::InvalidMetadata));
}
