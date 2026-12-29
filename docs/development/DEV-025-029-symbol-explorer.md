# DEV-025/029 · Symbol Explorer and reference repair

Use **Widgets → XCP → Symbol Explorer**, or create **Widgets → XCP → XCP Workspace**. Select a project ELF with DWARF information, and select the ECU; its symbols load automatically. No connection is needed. A project can also use an ELF without a configured ECU for offline inspection.

## Choose what to measure

A signal is measured because a plot or value display shows it, or because it is in an active [measurement list](#measurement-lists) ([DEV-DEC-062, 156](DECISIONS.md)).

- **Browse:** drag a variable to a plot or value display, or use **Add to** in its context menu or details. A measured variable shows its **Rate**; click it to choose another event channel of the ECU. A weak rate is the ECU's default.
- **Arrays:** drag an array to add all its elements. To take only some, select it and write them under **Elements**, for example `0-3, 7`; every dimension has its own field. `wheels[*].speed` works the same and adds one member of the chosen elements.
- **Structs:** drag a struct to add all its members, nested structs and arrays included. Pointers and other unsupported members are left out and counted in the details.
- **Pointers:** open a pointer to see the fields behind it, and drag them like other variables, also to a Calibration Table to write them. **Points to** in the details chooses another structure ([values behind pointers](xcp-daq-workspace-ui.md#values-behind-pointers)).
- An ECU measures [as many signals as it takes](xcp-dynamic-daq.md#as-many-signals-as-the-ecu-takes-2026-12-29); a plot or value display holds at most 256. A selection that does not fit is refused with the reason, never shortened.
- **Measured (n):** the measurement lists of the ECU, and every signal with its rate and the widgets and lists it comes from. **Set all rates** changes all at once, **×** removes a signal from the widgets of open pages. Exceeded limits, missing rates and signals saved with an old route or firmware are named here.
- Changes apply to a running measurement after a short pause. **Save Project** keeps them. Rates are stored once per ECU in `[daq.rates]`, the same setting as in Measurement setup › **ECUs**, where event channels are named or read from the A2L.
- **Options** reloads the symbols, opens the ECU setup, lists all saved references and shows index facts.

### Measurement lists

Lists decide what the ECU is asked for, so that XCP does not carry more than the task needs ([format](../requirements/xcp-project-storage-contract.md#measurement-lists-2026-12-29-dev-dec-156)). They are at the top of **Measured**.

- **New list** makes a list for the selected ECU and switches it on for you. For others it is off until they switch it on. Add variables, arrays and structs under **Browse** with **Add to**, or a signal from the menu of a plot legend or value display.
- The tick switches a list on or off, also while measuring: DAQ starts again and the curves continue after a short gap. Several lists can be on; a variable in two of them is measured once. The choice applies to this computer only.
- **Shown signals** is built in: what plots and value displays show. When it is off, only your lists count. A shown signal that is in none of them keeps its place with the note **Not in an active list**. Calibration widgets, operating points and triggers get their values in any case, because they do not work without them.
- A variable of an active list is measured and recorded even if nothing shows it.
- Select a list to see and remove its variables. The **…** menu renames, copies and deletes it, adds all shown signals, and sets with **On by default for everyone** what applies without a choice of their own.
- Each list shows its number of signals and its estimated share of the CAN bus; the line below shows the total. Switching on a list that brings the bus above 70 % asks first. The estimate uses the rates by their names, such as `10 ms`, and the packets of the DAQ lists. It is not a measurement.

## Search and identity

Since DEV-045 the search index, ranking and paging come from the isolated [`canexus-signal-engine`](DEV-045-signal-engine.md); this page's identity, owner and repair rules are unchanged.

A GNU build-ID extraction error is independent of offline DWARF readiness. The Symbol Explorer keeps the typed diagnostic with its immutable artifact index, displays a warning, and supplies no build ID to operations requiring verified identity. The strict live identity checks are unchanged. A missing build ID is distinct from a malformed note. A replaced artifact is inspected under its new revision. Actual owner firmware and native Windows acceptance remain open until verified.

The interaction follows [search, collapse and resolution screens 03, 04 and 15](../design/xcp-screens/README.md) and [A04 and A16](../requirements/xcp-acceptance.md).

The results and the selection with its details and actions share a single query. Below 620 points the inspector is a collapsed section beneath the results; it opens for array elements and repairs. The widget inspects the configured ELF on open.

One list scrolls through all entries; there are no pages ([DEV-DEC-112](DECISIONS.md)).

- **Tree** shows the last part of a name below its parents. **List** shows whole names such as `engine.pid.kp` and no hierarchy. A name that is too long loses its start. Browsing starts as a tree and a search as a list; a choice made while browsing returns after the search.
- The list keeps its place while entries are opened, closed or filtered, when text is deleted from the search, when changing between Tree and List, after Save Project and when the widget is maximized. The chosen variable stays at its height if it is visible, otherwise the first visible row. If the new filter no longer lists that row, the list starts at the top. New search text shows its best matches from the top.
- Clearing the search leads to the variable chosen in the results, with its parents opened. If none was chosen, the list returns to where it was before the search.
- The previous results stay visible until the next ones are ready. A search that takes longer is shown below the list, where it can be cancelled.
- The symbol in front of a name shows the kind of variable: structure, union, array, pointer, bitfield, enumeration, integer (steps), floating point (wave) or on and off (pulse). The hover text and **Kind** in the details name it. Wide lists also show the address and the size; a narrow list leaves out first the address, then the size and the type.
- The list ends after 200,000 entries and says so; a search narrows it.

- Search closed parents with `eng rpm` or `tgtRpm`. The options are inside the search field: **Aa** controls case independently, underlined **ab** uses identifier boundaries, `.*` accepts Rust regular expressions and **≈** selects fuzzy search. Turn the active mode off for literal matching. The funnel also searches types, units, descriptions and addresses. **×** appears once there is text to clear.
- Exact leaves precede partial leaves, path matches and weaker matches. **Reveal in Tree** expands the ancestor chain. Favorites, expansions, previews and results are local to the inspected widget and generation.
- The worker iterates array coordinates with bounded memory. The list loads 256 entries around the visible ones and the next ones while it scrolls. Once the estimated presentation cache exceeds 32 MiB, traversal continues across all discoverable entries. A second pass retains the requested result window, ancestors, marks, matching selectors and project uses. The ranking heap scales with the requested offset plus one page. Unsupported layouts produce an incomplete result that cannot establish absence or uniqueness. Pointer values are never fetched. A2L names and descriptions provide display and search evidence only.
- Widget selections preserve a logical ECU when configured, compilation unit, scope, root and exact member or array steps. Newly chosen scalars record representation, mutability, byte sizes, dimensions and relative layout. Relocation alone preserves identity. Legacy selections without that baseline remain readable. Search rank, index offsets and absolute addresses are never stored as binding identities.

## Repair

Repair is part of the Symbol Explorer ([DEV-DEC-054](DECISIONS.md)); there is no separate resolution widget. Once the symbols are loaded, the explorer checks the saved measurements and the shared owners of the selected ECU in the background. A **Reference check** section appears above the search when references exist, with the number to repair. If all are compatible, only a footer line says so. **Include compatible** also lists compatible references. Selecting a reference switches the results to **Possible replacements**. Ranking evaluates full type and layout facts only for entries whose leaf contains the saved leaf, so the search stays fast on images with tens of millions of entries.

For an ECU with `elf = "motor.elf"`, a shared symbol group can contain the following.

```toml
schema_version = 1
id = "motor"
ecu = "motor"

[aliases]
temperature = "engine.temperature"
```

In a measurement list for the same ECU, `"alias:temperature" = true` under `[signals]` explicitly consumes the alias. Direct qualified keys remain independent. Calibration values support the same reference convention. The check compares available string fields `type`, `unit`, `conversion_id` and `compile_unit` in keyed `[contracts]` or measurement `[signal_contracts]`.

Select a reference to inspect affected owners and suggestions. Check candidate type, unit and compilation unit. **Keep unresolved** or **Cancel preview** preserves the files. Confirm a single widget binding, a profile/dataset key change or a shared alias update. Only **Save Project** publishes the draft. An alias update rechecks dependent contracts and leaves consumer files untouched. No suggestion automatically changes a binding or starts acquisition.

The report covers the current widget and shared owners for the selected ECU. Independent widgets revalidate their own selections. Project-wide editing of other page instances, cross-page typed drag/drop, an advanced full firmware diff and hardware qualification remain separate work.

## Verification notes

Linux X11 smoke fixture, 1360 × 860, GCC DWARF with nested controller, wheel array, two temperature candidates and a pointer. Check search, reveal, affected measurements, preview and cancel. Automated tests cover worker inspection, ambiguity, address changes, hierarchy limits, valid and invalid regex, owner isolation, staging, discard and save.

A synthetic release-mode matcher run on Linux, Xeon Platinum 8573C with two CPU quota cores and concurrent compilation, used 100,000 paths of the form `engine[i].temperature`, every tenth ending in `targetRPM`. After one warmup, nearest-rank p95 of 20 scans including query compilation and sorting 10,000 hits was 81.8 ms for `rpm`, 97.3 ms for `eng rpm` and 90.7 ms for `tgtRpm`. This excludes indexing, debounce and rendering. Visible latency on the reference system remains unqualified.

Combined integration with #466/#469: hierarchy search uses `ElfArtifact::prepare_catalog`, retaining the shared parser result even when a presentation cache falls back to streaming. Firmware revision and symbol-generation checks fence worker results; automatic reload is session-local and blocked when the root manifest is stale. No new persistent index or native performance claim.
