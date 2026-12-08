# DEV-008 design note: Trace signal-value filters

Status: implemented preview increment. No requirement status is promoted; REQ-TRACE-005/006/014/056 stay as recorded in `docs/requirements/06-trace-viewer.md`. Builds on the whole-history query in [DEV-008-global-trace-query.md](DEV-008-global-trace-query.md).

## Syntax

Each Trace view mode (Chronological and Fixed keep separate state, like every other filter) has an optional text `[Message.]Signal <op> <value>`:

| Form | Meaning |
| --- | --- |
| `EngineSpeed > 1000` | numeric comparison on the physical value; op is one of `=` `!=` `<` `<=` `>` `>=` |
| `Motor.Temp 20..80` | inclusive range (`Temp = 20..80` is equivalent); bounds may be negative or decimal |
| `Gear = "Drive"` | value-table text, `=` or `!=` only; single or double quotes, `\"` `\'` `\\` escapes; an unquoted word (`Gear = Drive`, `Gear = Not Available`) is text too |

Text compares case-insensitively with the labels of the DBC value table. Numbers must be finite. The text is at most 128 bytes (`SIGNAL_FILTER_MAX`), also enforced for saved preferences.

## Meaning

- Matching uses the loaded DBC library exactly like the Inspector and expanded signal rows: `find_message` picks the first enabled slot whose channel scope covers the frame and that defines its ID, then `DbcMessage::decode_signals` decodes it. Comparisons use the physical value (`raw * factor + offset`); `=` and `!=` allow a relative tolerance of 1e-9 because physical values are floating point.
- A row matches only if its message is the one that carries the signal and the signal is active (multiplexed signals are active only for selecting multiplexor values; an inactive signal simply does not match, it is not an error). `!=` does not match rows without the signal.
- Classic and FD frames take the same path; the payload length is whatever the DBC signal needs.
- Decode errors (short payload, remote frame, non-finite result) do not match and are counted. The query result carries the note "N rows could not be decoded for the signal filter." next to the other result warnings. Only rows of the signal's own message are counted. In Fixed mode a row is the latest frame of an identity, so the count is in aggregates.
- Signal names are matched exactly first, then case-insensitively if that finds nothing. A name that exists in several messages is ambiguous: the error lists the candidates (`Engine.Shared, Motor.Shared`, at most 8 shown) and asks for `Message.` qualification. An unknown signal or message, a missing DBC, or text that is not in the signal's value table is an error.
- An error is shown inline below the field ("...; the view is not filtered by it") and the filter is left out: the view is not filtered by it and no rows are hidden.

## Integration

- `ModeControls::signal` / `ModePreferences::signal` hold the text per view and mode; `serde(default)` keeps older preference files loading with an empty filter. `Clear filters` clears it; `any_filter_active` includes it, so `needs_query` is true and the view uses the whole-history path (spill plus RAM), not only the page.
- `ModeControls::parse_filters_with(dbc)` binds the text to the DBC and places the result in `TraceFilters`, so the same `TraceFilters::matches` used for pages and queries evaluates it. `parse_filters()` (no DBC) leaves it out.
- The query `SpecKey` includes the saved text (through `ModePreferences`) and, whenever a signal filter is set, the identity of the DBC slots (entry pointer, enabled flag, scope). Adding, removing, disabling, reordering or rescoping a DBC, or reloading a file, therefore starts a new query generation. The worker receives a clone of the slot list (`Arc` entries, immutable) and decodes there; the UI thread only resolves the name against the DBC (a scan of message and signal names, once per frame while the filter is set) and never decodes in the query path.
- Page path fallback: a snapshot with neither archive nor capture probe (offline replay window) still uses the page path. There the filter is evaluated on the UI thread over at most one page (2,048 events), as the Name filter is. The decode-error count is only reported for queries.

## UI

One text field "Signal filter" (hint "Signal > value", 128-byte limit, tooltip with examples) and its error line sit at the end of the existing "View filters" row, after "Active filters". They are present only while the filter row is open and a DBC is loaded or the saved filter text is non-empty, so a session without a DBC has the same widgets, Tab order, accessible names and vertical layout as before (the X11 and Windows accessibility scripts load no DBC). The widgets are wrapped in `ui.scope` so that later auto ids do not depend on whether they (or the error label) exist. The "Active filters: N" menu keeps counting column filters only; a restored non-empty signal filter opens the filter row like the others.

## Tests

- `trace_signal_filter/tests.rs`: parser (every operator, ranges, qualified names, quotes and escapes, bare text, syntax errors, length cap), resolution (unknown signal and message, no enabled DBC, ambiguity and qualification, case fallback, value-table text), evaluation (physical values, enum labels, other messages, scope and enable state, Classic and FD, multiplexed signals, decode-error counting).
- `trace_query/tests.rs`: a query over a disk spill plus RAM history finds the same rows as the reference computation and mixes copied and RAM rows; a message whose signal cannot be decoded reports the exact count.
- `trace_query_view.rs`: `needs_query`, whole-history result and note through `ViewQuery::sync`, no new search for unchanged input, a new generation when the DBC changes, unknown signal leaves the view unfiltered.
- `trace_controls.rs`: per-mode state, persistence round trip, old files, validation, an unresolved filter does not filter.

## Limits

- One condition per view; combine with the existing column filters (all must match). No `and`/`or`, no comparing two signals, no filtering on raw values.
- A frame is decoded with the message of the first matching DBC slot only; a signal name that exists only in a shadowed slot does not match.
- Decoding cost is one `decode_signals` call per scanned frame of the signal's message. It was not benchmarked on a multi-million event spill.
- Native Windows and X11 acceptance runs for this field are not recorded here.
