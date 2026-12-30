# Modular project configuration — XCP and shared resource contract

2026-12-15 · Owner-approved refinement of REQ-GIT-011–015, REQ-XCP-UX-002/009/013–018. [ADR-014](29-adr-014-modular-project-storage.md) and [ADR-006](18-project-configuration-path-resolution.md) remain authoritative for persistence/security. This is a normative product/UX contract with a versioned storage baseline and explicitly identified provider-schema follow-up, not a second store.

## 1. Discovery and authoritative ownership

Only root `canexus.toml` is mandatory. A project may contain only a manifest and explicit existing resources, no folders or generated inventory. A typed directory is created on explicit save, or empty with a new project (DEV-DEC-075). All paths, including paths in fragment files, resolve relative to the manifest directory. Existing resource references keep their ordering and meaning.

| Kind | Default directory | File granularity |
|---|---|---|
| pages | canexus/pages | one named page as a folder with one file per widget (ADR-014, ADR-015) |
| ecus | canexus/ecus | one logical ECU |
| symbols | canexus/symbols | one freely partitioned alias group |
| metadata | canexus/metadata | one freely partitioned metadata group |
| calibration | canexus/calibration | one dataset |
| measurements | canexus/measurements | one [measurement list](#measurement-lists-2026-12-29-dev-dec-156) |
| scripts | canexus/scripts | one Python script; discovery contract below |
| tests | canexus/tests | one Python test source; discovery contract below |
| triggers | canexus/triggers | one trigger ([format and rules](../development/DEV-041-desktop-trigger-panel.md#saved-with-the-project-2026-12-27)) |
| computed | canexus/computed | one computed signal ([format and rules](../development/DEV-044-computed-signals.md)) |
| trace-presets | canexus/trace-presets | one shared preset of a Trace ([format and rules](../development/DEV-008-trace-presets.md#shared-with-the-project)) |
| macros | canexus/macros | one shared macro ([format and rules](../development/DEV-025-application-shell.md#macros-of-the-project-2026-12-30)) |

For the first six kinds, triggers, computed signals, Trace presets and macros, `[discovery]` uses the existing DEV-029 candidate array-of-paths syntax (PR #456, d9b250c0); do not introduce a scalar alternative. Omitted key selects its default, supplied list replaces the default rather than appending. Each list has 1–16 distinct project-relative portable directory paths, ordered for choosing a new object's destination, **not** override precedence. First root is default for new files; existing objects retain owning root, including explicit rename. UI may choose another configured root on creation. Missing optional root is empty, not an error; inaccessible/malformed root is an actionable diagnostic. Scan only direct regular lowercase .toml entries; no implicit recursive scanning, arbitrary resource enumeration, hidden fallback or files created on open. Reject duplicate roots across kinds/case-insensitively, duplicate object identities, traversal, links/reparse escapes, absolute paths and .git internals. Bound aggregate budgets: candidate non-page 8,192 entries, 1,024 objects, 16 MiB total, 1 MiB/file; page limits use existing ADR-014 store. Limit breaches never silently truncate and publish a partial authoritative catalog. Explicit references, optional A2L and external-resource policy remain separate.

Scripts/tests use their existing explicit [resources].scripts and DEV-042/function-test parser and approval. Target discovery extension: optional configurable arrays of script/test roots using the same path rules, nonrecursive regular .py only; missing roots empty; discovery lists files and statically parses top-level supported test functions without imports/execution, source-line identities and diagnostics. Explicit script references retain meaning; deduplicate same scoped path; duplicate logical test IDs report error. Discovery never enables, imports, prepares, schedules or runs unapproved code. The current #456 parser accepts six kinds only: scripts/tests keys are a **future coordinated schema extension**, not accepted by its parser yet. DEV-042 owns it; no scripts/tests keys in current-compatible TOML fixtures.

## 2. Concrete storage baseline (schema version 1)

Use the documented #456 candidate schema for the six storage kinds; if integration changes it, reconcile the contract/examples before shipping. Root manifest uses existing project/resources/channels/etc. syntax. Example:

```toml
schema_version = 1
[project]
name = "Powertrain"
[resources]
elf = ["build/firmware.elf"]
[discovery]
ecus = ["config/controllers", "supplier/controllers"]
pages = ["views"]
```

All optional non-page fragments require top-level schema_version = 1 and id matching the user-selected file stem. Same portable 1–64 lowercase ASCII rule as pages (starts with a letter, excludes reserved Windows names); duplicates across roots fail, no auto suffix. Identity is (project instance, storage scope, kind, id), not file order, display title or build address. Rename requires explicit impact preview, fresh no-clobber publication, reference update, old-file deletion only after successful replacement; display-title change keeps ID. Pages retain [page] schema (id, name, floating, optional root, widgets/nodes/floating_groups; optional top-level order). Widget IDs stable and unique within graph; new duplicate gets fresh IDs; no page UUID. Inline obsolete workspace remains rejected per ADR-014. Small projects can use the root-only manifest with explicit resource/channel and existing singleton settings; named pages/ECUs/datasets/profiles are optional independently stored objects, not a second inline authority.

| Kind | Required fields (besides schema_version/id) | Optional or provider extension | Validation |
|---|---|---|---|
| ECU | none | name, elf, a2l; future typed transport/event/connection policy | elf/a2l strings project-relative; description may be absent/offline; no capabilities inferred from presence |
| aliases | ecu, [aliases] mapping name → nonempty qualified selector string | name; future disambiguation/expected structural contract | ECU exists; (ECU, alias) one owner across groups; ambiguous/missing selector unresolved, not deleted |
| metadata | ecu, [metadata."selector"] tables | name, unit, conversion/limits/description etc. | ECU exists; (ECU, logical metadata key) one owner; provider validates semantic fields, ELF structural facts immutable |
| dataset | ecu, [values] key → finite numeric or boolean | name; future typed representation/provenance/type contracts and array/curve/map payloads | ECU exists; values are offline only; consumer validates type/unit/identity before Apply |
| measurement list | ecu, [signals] variable → `true` or the details that tell it from another one | name, active ([format](#measurement-lists-2026-12-29-dev-dec-156)) | ECU exists; one entry per variable; rates stay in the ECU |
| page | [page] id/name, layout | order, floating, widgets/nodes/floating_groups | graph validated via existing workspace model; opaque provider configuration preserved or refused safely |

See [example fixtures](examples/xcp/README.md) for complete parse-target examples. [Existing page contract](../development/DEV-029-modular-page-storage.md). #456 validates the baseline shape and preserves extension fields; it **does not** prove XCP transport, calibration semantics, multi-ECU acquisition or widget payload support. Never turn arbitrary preserved TOML into executable authority.

## 3. Typed target provider contract

The following field families are the required semantic contract for the consuming services, with illustrative TOML spelling (not a claim that current loader/provider implements it). Reuse existing project channel IDs, XCP route/identity/event and service types; DEV-029/017 agree typed conversion and versioned provider schemas before writing production data. Unknown schema version must not be overwritten. No duplicate authority between legacy explicit settings and a fragment; resolve or diagnose before use.

```toml
# ECU fragment extension candidate
schema_version = 1
id = "motor"
name = "Motor ECU"
elf = "build/motor.elf"
# a2l = "config/motor.a2l"
[transport]
kind = "xcp_can"
channel = "can1"
master_id = 1792
slave_id = 1793
extended = false
timeout_ms = 1000
[identity]
kind = "epk"
[connection]
mode = "manual"
detection = "passive"
reconnect = true
retry_initial_ms = 1000
retry_max_ms = 10000
health_check = true
[daq]
event = 2
prescaler = 1
start = "with_measurement"
ieee754 = true
timestamp = true
```

Transport requires stable logical channel, explicit direction/identifier format, bounded timeout, actual provider capability; Ethernet endpoint only when supported. Identity contract specifies actual configured GET_ID semantics, never assumes arbitrary vendor ID is a build ID. Event IDs/periods from configured metadata/A2L/ECU capabilities; no guessed events. Connection policy defaults and guards: [lifecycle contract](xcp-session-lifecycle.md). Store authorization nowhere in shared or personal configuration.

Dataset target: explicit ECU-scoped logical references (alias or qualified path + disambiguation), expected type/shape, raw/physical representation, unit/conversion identifier, finite typed value, optional captured build fingerprint/time as **user-selected dataset provenance**, not automatic timestamp churn. Current scalar baseline [values] map retained; rich array/curve/map schema requires versioned provider validation. Never persist resolved addresses as identity. Dataset apply validates all entries and reports each outcome; no implicit rollback or apply. Profile target: logical profile IDs, per-ECU requested signal bindings, event/mode, exact/negotiable rate, optional required dependencies and profile selection. Existing per-ECU [signals] is a baseline request; multi-ECU aggregate uses typed references to per-ECU profiles, no copy of their definitions. Page context target: optional default ECU and per-widget inherited/explicit/multiple mode; each configured signal/draft carries immutable ECU + logical reference; context change never rewrites those. Store widget settings in existing versioned provider configuration, not a new layout format.

Reference graph: ProjectInstance → ECU → ArtifactGeneration → SymbolKey/optional alias → typed metadata → dataset/profile → widget/subscription. Symbol identity and address resolution are separate. Shared references target shared objects only; a personal object may refer to a shared object or another personal object in its own project instance, never another worktree. Scope is explicit and same display name allowed in different scopes, no shadowing. A shared file with missing ECU/group dependency is a configuration error; a valid selector missing in current firmware is a retained unresolved symbol, not a missing configuration object. Do not equate these.

## 4. Shared/personal, extraction and publish

Default new shared object asks portable file ID and logical name, configured root. Personal page/dataset/profile supported by current candidate; personal favorite/preferences, alias/metadata groups are target extensions and stay in private project-instance storage (not checkout), coordinated with provider validation. Same UI exposes scope and file provenance; personal objects never shadow shared authority. No automatic transfer from personal. Share/export preview lists target scope/name/root, dependencies, collisions, unresolved bindings and exact proposed file edits; select explicit shared targets or copy approved personal dependencies with validated remap, no opaque unvalidated provider data or TX grants. Cancel changes nothing; failed publish retains local object. Confirm then use normal Save Project (personal source remains unless explicitly removed). Current candidate supports scalar dataset/profile and validated page export; richer alias/metadata/dependency export requires consumer implementation. Extraction of supported inline singleton fields or explicit resources to an optional fragment is an explicit typed move with preview and preservation of meaning, not automatic migration of obsolete inline pages; unsupported moves refused. On partial save report each published file and remaining dirty drafts, no blanket rollback.

## 5. Concurrency and local data

Project-instance key derived from canonical opened manifest location, distinct across clones/worktrees; prevent same live physical XCP route from being independently owned by two instances. Local cache keyed by immutable artifact content/generation and instance; no fallback to another checkout. Git optional read-only context is branch/commit/worktree display, never firmware proof or dependency. External add/change/delete and branch switch: refresh clean files, retain dirty baseline/draft, merge provably independent fields only, require explicit conflict decision on overlap/delete/order; validate merged reference graph and resource generation before save. A resource/build update never rewrites configuration. Preserve comments, compatible unknown fields, formatting, line endings, deterministic order and no-op bytes; per-file atomic publication with no-clobber creation and cooperating writer lock; no multi-file atomicity promise. Runtime data, generated indices, recordings by default, calibration drafts, window coordinates, search/scroll/collapse and hardware mappings local. Explicit shared defaults are intentionally saved. See [acceptance matrix](xcp-acceptance.md).

## 6. Example/implementation reconciliation

[PR #456](https://github.com/JannisRln/CANexus-Studio/pull/456) is an independently owned in-progress DEV-029 increment as inspected at d9b250c0; baseline syntax is grounded in its docs and discovery/objects/workspace code. Do not merge competing storage or mark schema/provider/native coverage verified. The exact semantic provider field encoding, multi-ECU composition and scripts/tests roots above require coordinated implementation and tests. The examples below target the known baseline; run the documented CLI checks after that increment is available.

## 7. Provider schema completion proposal (explicit versioned follow-up)

The following target fields are an engineering proposal for DEV-017/029/025 integration review, not additional accepted loader syntax or a second authority. Reuse typed existing provider models; reject unsupported version/payload safely. Baseline v1 scalar fragments above remain valid in their supported scope.

| Field family | Concrete target shape and constraints |
|---|---|
| ECU transport | transport.kind enum supported by provider; channel logical ID, master_id/slave_id unsigned bounded by identifier format, extended boolean, positive bounded timeout_ms; Ethernet host/port only for actual supported transport, mutually exclusive with CAN route. No hardware adapter serials or permission. |
| ECU identity | identity.kind enum (none / explicitly configured provider contract); identity contract parameters validated by provider. Unknown != mismatch; GET_ID bytes only interpreted according to contract. |
| ECU connection | connection.mode manual/auto; detection passive/active/hybrid; reconnect bool; retry_initial_ms and retry_max_ms positive with initial <= max; health_check bool; bounded timeout/interval. Active mode requires runtime TX, not a stored grant. |
| ECU events | keyed event definitions by stable event ID; display name, provider event number, optional positive period_ms, provenance and capability check. Unknown event is unavailable, no inferred event from ELF. |
| Alias extension | keep existing [aliases] map as sole selector authority; optional keyed [contracts] by same alias name for disambiguation (module/compile unit), expected type/shape and semantic fingerprint. A contract cannot override structural ELF facts. |
| Metadata | [metadata."logical selector"] optional unit, description, conversion ID, raw/physical range, enum/bitfield labels, explicit curve/map axis bindings; validate semantic fields and scope; finite limits, min <= max, valid axis sizes, no duplicate authoritative keys. |
| Dataset v1 | [values] finite numbers/bool as existing scalar authority; optional [contracts."logical selector"] supplies expected type, unit, representation and conversion identity; [provenance] captured artifact/build fingerprint and optional explicit capture time, never silently refreshed. |
| Rich dataset | future versioned provider payload for arrays/curves/maps; each logical object has expected type/shape, raw/physical representation, declared axis IDs, finite typed cells and matching dimensions; disallow duplicate key in scalar and rich collections; no guessed interpolation semantics. |
| Profile v1 | Replaced by [measurement lists](#measurement-lists-2026-12-29-dev-dec-156): a list names variables, the ECU holds their rates. |
| Multi-ECU profile | future versioned aggregate profile kind containing typed references to per-ECU profiles (not duplicated signals), profile ID and dependency policy. Validate missing, duplicate/cyclic references; ordinary capture never blocked by default. Existing v1 per-ECU profile unchanged. |
| Widget | existing versioned provider payload with optional context_mode inherited/explicit/multiple, context ECU ID, stable ECU-scoped bindings and view-only settings; page default affects new selection only. No raw address persistence. |

Illustrative scalar contract extension (not validated by baseline loader beyond preserved TOML):

```toml
schema_version = 1
id = "pid_baseline"
ecu = "motor"
[values]
"engine.pid.kp" = 1.25
[contracts."engine.pid.kp"]
expected_type = "float32"
representation = "physical"
[provenance]
artifact_fingerprint = "fixture-build-a"
```

An unsupported or unvalidated extension is offline-only; never convert it into TX or write authority. Versioned consuming schema must define compatibility, encode/decode and unknown-field preservation tests before native editors publish it. No type conversion or cross-ECU remap solely from a matching name. Rich dataset and aggregate-profile schema version/encoding must be coordinated with existing owners rather than silently introduced into the active storage PR.

## Firmware provider configuration extension (2026-12-16)

REQ-FW-014/015 in [firmware providers](firmware-providers.md) define optional per-ECU/artifact toolchain/provider selection and semantic options, provenance and generation invalidation. Reuse the current typed modular project store, root-only compatibility, conflict/no-op semantics and local installation/trust state. Exact versioned field encoding is a DEV-029/043 implementation contract; no new supported TOML keys are claimed here.

## Names of variables (2026-12-29, [DEV-DEC-143](../development/DECISIONS.md))

Widgets and computed signals name a variable of an ECU like this:

```json
{"ecu": "demo_ecu", "signal": "engine.engine_speed_rpm"}
```

| Field | Meaning |
|---|---|
| `ecu` | ID of the ECU definition, which alone holds the firmware, channel and CAN IDs |
| `signal` | C notation: `a.b`, `a[1][2]`, `list->next->value`, `scope::a` |
| `unit` | Only if several compilation units define the name: the last path components that tell them apart, for example `src/can.c` |
| `root`, `scope`, `steps` | Instead of `signal` for names that C notation does not express exactly, such as templates or a pointer read as another type |

- A build in another folder, on another operating system or with other addresses changes no file, and the names are found in it.
- `unit` matches the end of the name in the ELF, component by component. An exact name wins. If several variables remain, the signal is reported as ambiguous; none is chosen.
- An XCP tool with a chosen ECU saves neither route nor firmware. A route that the user sets in the tool itself is saved.
- The Symbol Explorer keeps the type a chosen variable had (`expected`), because REQ-XCP-UX-015 asks for a review when it changes.
- Recordings keep the full route and firmware, so that they can be read without the project.

## Values that follow the firmware (2026-12-29, [DEV-DEC-145](../development/DECISIONS.md))

An ECU file holds no number that changes with a build:

| Value | Without an entry | With an entry |
|---|---|---|
| Memory (`[[daq.ranges]]`) | The writable memory of the ELF is **measured**; **nothing is written** | Only these ranges are measured, and Calibration Tables and arrays can write there |
| EPK (`[identity] kind = "epk"`) | Address and length of the EPK text in the ELF | `address` and `length`, always both |

- Writing needs both: a range that a person entered, and a matching identity. All other checks of a write stay as they are.
- The check itself is the same with and without an address: the ECU must hold exactly the bytes of the ELF, else nothing is measured or written.
- An EPK is taken from the ELF only if it is clear: a read-only text of at least 8 printable characters whose name contains "epk". The shortest name wins. If there are several, the ECU is not measured until the address is entered.
- Enter ranges for a device whose addresses differ from the ELF (`ecu_start`), and for constants that shall be measured. Entered ranges replace the memory of the ELF. A range that covers the whole RAM of the device, not only what one build uses, stays valid for later builds.

## Firmware path of one computer (2026-12-29, [DEV-DEC-146](../development/DECISIONS.md))

`elf` in an ECU file is the default path for everybody. Who builds in another folder chooses it under **ECU setup > This computer**. It is stored in `canexus/local/firmware.toml`, which Git does not see:

```toml
schema_version = 1

[elf]
"build/motor.elf" = "/home/anna/out/motor.elf"
```

- The key is the path in the project. The value is absolute, or relative to `canexus.toml` for a file in the project folder.
- Signals, pages and recordings keep the path of the project. Only the file that is read and watched is another one.
- The choice applies at once and needs no save. Unsaved changes stay. A running measurement connects again and checks the ECU for the other firmware.
- An unusable file or entry gives the warning `local-firmware`, and the path of the project is used. CANexus does not overwrite a file that it cannot read.

## ECU facts from the A2L file (2026-12-29, DEV-DEC-166)

**CAN IDs and rates from A2L** in the ECU setup and in **Add XCP ECU** reads these parts of the A2L file, through its own A2ML:

| A2L | ECU file |
| --- | --- |
| `IF_DATA XCP` › `XCP_ON_CAN`: `CAN_ID_MASTER`, `CAN_ID_SLAVE` | `transport.master_id`, `slave_id`, `extended` (bit 31 of the identifier) |
| `IF_DATA XCP` › `EVENT` | `[[daq.events]]`; the name gets the time of the event if it does not tell it, e.g. `Task_A (10 ms)` |

- The present and the new values are shown first. Nothing changes before **Take**, and the ECU file only with **Save Project**. If the file has several routes, the user chooses one.
- Warnings: another bit rate than that of the chosen channel, a route with CAN FD, and signals that use an event the file does not have. Their event number stays.
- An `XCP_ON_CAN` without both identifiers, or with two different identifier lengths, is not offered. Up to 64 routes and 256 event channels are taken.
- The values are taken once and do not follow the A2L file. Measuring does not need the file.
- Not taken: variables, their addresses and types (these come from the ELF) and address ranges. A range permits writing and is only entered by the user.

## Measurement lists (2026-12-29, [DEV-DEC-156](../development/DECISIONS.md))

A list says which variables of one ECU are measured together. Each list is one file:

```toml
# canexus/measurements/boost_pressure.toml
schema_version = 1
id = "boost_pressure"
name = "Boost pressure"
ecu = "engine"
active = true                # on by default for everyone; without it, off

[signals]
"boost.actual_hpa" = true
"boost.target_hpa" = true
offset = { unit = "motor.c" }
```

- One variable is one line, sorted by name. Two people who add different variables conflict only if both lines belong at the same place; keeping both is right. Two new lists never conflict.
- The details (`root`, `unit`, `scope`) are the same as [for a saved signal](#names-of-variables-2026-12-29-dev-dec-143). They appear only if the name alone is not enough. `"alias:<name>" = true` uses an alias of the ECU.
- A list holds no rate. The rate of a variable is in `[daq.rates]` of its ECU, so two lists cannot contradict each other.
- The built-in list of the shown signals has no file. `measure_shown = false` under `[daq]` of the ECU switches it off by default for everyone.
- Which lists are on is personal. `canexus/local/measurements.toml`, which Git does not see, holds only what differs from the project:

```toml
schema_version = 1

[lists]
boost_pressure = false

[shown]
engine = false
```

- An unusable personal file gives the warning `local-measurements`, and the defaults of the project apply. CANexus does not overwrite a file that it cannot read.
- A variable that the firmware does not have is left out with this reason. The others are measured.

## Dynamic DAQ defaults per ECU (2026-12-21, [DEV-DEC-056](../development/DECISIONS.md))

The optional `[daq]` table of an ECU fragment is interpreted (schema version 1, unknown keys rejected): `event` (default ECU event channel; without it, variables without their own rate are polled, [DEV-DEC-072](../development/DECISIONS.md); never guessed), `prescaler` (1–255, default 1), `start` (`"manual"` default or `"with_measurement"`), `ieee754` and `timestamp` (target representation, default false), and up to 8 `[[daq.ranges]]` readable address ranges (`elf_start`, `length` > 0, optional `extension`, and `ecu_start`, required when the ELF address exceeds 32 bits). Without ranges, the writable memory of the ELF is measured ([rules](#values-that-follow-the-firmware-2026-12-29-dev-dec-145)); with them, variables outside every range are not measured. `measure_shown` (default true) says whether the signals shown in plots and value displays are measured; [measurement lists](#measurement-lists-2026-12-29-dev-dec-156) name more. TX authorization remains runtime-only and is never stored; since [DEV-DEC-057](../development/DECISIONS.md) the ECU definition itself authorizes XCP and FREE_DAQ on its route.

Per-signal rates ([DEV-DEC-059](../development/DECISIONS.md)): up to 256 `[[daq.events]]` name the ECU event channels offered as rates (the ECUs tab can [take them from the A2L file](#ecu-facts-from-the-a2l-file-2026-12-29-dev-dec-166)) (`id` 0–65535, unique; `name`, non-empty display text that does not change ECU behavior), and `[daq.rates]` maps qualified signal paths (`scope::root.member[index]`, as shown in the Symbol Explorer) to an event id. Signals without an entry use `event`; if that is missing too, they are read by polling (SHORT_UPLOAD, at most every 100 ms). A rate entry may name a signal that is not currently shown; it is kept. Each event in use becomes one dynamic DAQ list. What the ECU has no room for [is polled](../development/xcp-dynamic-daq.md#as-many-signals-as-the-ecu-takes-2026-12-29).

```toml
[daq]
event = 0

[[daq.events]]
id = 0
name = "10 ms"

[[daq.events]]
id = 2
name = "1 ms"

[daq.rates]
"engine.engine_speed_rpm" = 2
```

## Parameter sets (2026-12-25, [DEV-DEC-089](../development/DECISIONS.md))

Studio reads and writes the scalar part of "Dataset v1" in `canexus/calibration/<id>.toml`: `name` (display text, at most 128 bytes), `[values]` and `[contracts."path"]` with `expected_type` and `representation`. Paths are qualified signal paths as in `[daq.rates]`. Studio writes `representation = "raw"`; a value with `"physical"` is listed but not used, because there is no conversion yet. Updating a set keeps its other parameters and unknown fields. `[provenance]` is kept but not written or checked.

Arrays ([DEV-DEC-090](../development/DECISIONS.md)): `[arrays."path"]` holds a whole array with `expected_type`, `representation` and `values`, nested like the dimensions of the variable and in the order of the memory. All lists of one level have the same length, else the array is listed but not used. Studio uses an array only if its dimensions and its kind of type are those of the firmware. A cell belongs to its array: Studio removes single entries such as `"map[1][2]"` from `[values]` when it saves the array, changes the array when it saves the cell, and ignores a single entry beside an array. Axes are not stored; the "Rich dataset" of curves and maps remains open.

```toml
[arrays.cal_ignition_map_ddeg]
expected_type = "int16"
representation = "raw"
values = [
    [120, 160, 210],
    [110, 150, 200],
]
```

## Texts of stored values (2026-12-29, [DEV-DEC-125](../development/DECISIONS.md))

Studio reads and writes the texts of a variable in its metadata entry. The keys are stored whole numbers, at most 256, with texts of at most 128 bytes. An entry of an array is valid for its elements, unless an element has its own.

```toml
[metadata."engine.gear".labels]
0 = "Neutral"
1 = "First"
```
