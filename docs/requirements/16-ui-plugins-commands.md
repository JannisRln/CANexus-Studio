# Dockable Plugin Panels and Configurable Commands

> **Owner review 2026-12-16 ([DEV-DEC-043](../development/DECISIONS.md)):** Requirements in this document that were Proposed are Accepted with their listed priorities, except those still marked Proposed, which await discussion. Acceptance implies no Implemented or Verified status. References to Slint read as the production egui/eframe/Craft desktop (ADR-012).

**Revision:** 0.7 · **Status:** Accepted product decisions and proposed design

## Accepted requirements

| ID | Proposed priority | Status | Requirement |
|---|---|---|---|
| REQ-PLG-012 | P1 | Accepted | A public UI plugin SDK enables independent extensions to contribute dockable panels to the desktop workspace through versioned host contracts. [ADR-012](26-adr-012-egui-craft-ui.md) supersedes the Slint-specific delivery mechanism. |
| REQ-CMD-001 | P1 | Accepted | Provide a fully configurable command system: core and plugin commands, keyboard shortcuts, macros, context-menu actions and toolbar customization. |

Built-in widgets and external plugin panels share a catalog and instance lifecycle; see [ADR-013](28-adr-013-project-pages-widgets.md). Type identity, instance identity and page identity are distinct. This does not stabilize the native SDK or grant permissions.

## Proposed requirements

| ID | Status | Requirement |
|---|---|---|
| REQ-PLG-013 | Accepted | UI plugin panel contracts expose stable panel IDs, state serialization, lifecycle notifications and capability limits. State follows the declared contract of [ADR-015](30-adr-015-versionable-projects.md) (owner change 2026-12-28). |
| REQ-PLG-014 | Accepted | Docked/floating panel re-instantiation does not own or reset protocol session state; missing plugin panels leave recoverable placeholders. |
| REQ-CMD-002 | Accepted | Commands carry stable IDs, argument schemas, availability conditions, user-visible descriptions and permission requirements. |
| REQ-CMD-003 | Accepted | Keybindings resolve conflicts predictably across scopes and provide an editor showing collisions. |
| REQ-CMD-004 | Accepted | Macros compose existing commands asynchronously and support cancellation/timeout and logs; privilege checks apply to each action. |
| REQ-CMD-005 | Accepted | Local command/UI customization is user-specific; explicitly shared presets may be stored in the portable project configuration (manifest or an ADR-014 discovered file), never in user-local state. |
| REQ-CMD-006 | Accepted | Command palette, toolbar, menus, context menus, scripts and future remote APIs call the same command dispatcher instead of reimplementing actions. |

## Acceptance criteria

- [ ] Build a separately packaged example panel, add it through the versioned SDK, move to floating and back, close and reopen, and verify that its persistent state and data subscriptions remain coherent.
- [ ] Disable an installed UI plugin; workspace reload shows a recoverable missing-panel placeholder rather than destroying saved layout.
- [ ] Bind a shortcut to a built-in command and a plugin command, detect a conflict, resolve it and verify it persists locally without modifying the ECU Git checkout.
- [ ] Create a macro invoking commands from two modules and verify order, authorization, cancellation and diagnostic output.
- [ ] Attempt to invoke a flashing or transmitting command without permission through a shortcut/macro; dispatcher rejects it, just as it would from the original UI.

## Conflicts and open implementation decisions

- Verify external panel loading and schema compatibility before freezing a public SDK. Host-rendered typed descriptors and isolated extension processes are candidates. Keep immediate-mode toolkit types private to built-in or trusted, statically compiled adapters.
- Trusted native UI plugins can crash the host; choose isolation/trust policy and document inability to guarantee in-process crash containment.
- Hotkeys conflict with text input and OS shortcuts; require scoped precedence rules and platform tests.
- Fully customizable does not mean arbitrary unmanaged code execution; expose controlled command objects and typed UI extensions.
- Define minimum command macro expressiveness versus Python automation; avoid competing, independently implemented schedulers.

## Trace View providers — accepted extension direction (2026-12-15)

REQ-TRACE-067 in [Trace Viewer](06-trace-viewer.md) extends REQ-PLG-012 with a programmable Trace-specific extension point. This does not imply a frozen SDK/ABI. Separate decoder, semantic identity and view contributions from arbitrary dockable widgets. A view declares a stable namespaced ID, supported modes/protocols, version/schema, typed columns and field references, bounded summary/child projections, formatting and checked command references. An identity provider declares typed grouping semantics, not mutable UI rows. Native egui/Craft remains host-owned; externally supplied views use host-rendered descriptors, validated against capability and resource budgets. No implicit capture, recording or protected-operation permission. Preserve provider ID/version and opaque compatible settings through the project-owned instance lifecycle; incompatible/missing providers display recoverable fallback and preserve settings. Qualify an independently packaged provider, invalid/over-budget descriptors, missing/reload and command denial before SDK stabilization. See [semantic design](../design/TRACE-SEMANTIC.md).

### Trace View SDK review refinement

The [Trace View SDK design](../design/TRACE-VIEW-SDK.md) refines REQ-TRACE-067, not a published stable ABI. Reuse the experimental schema and dispatcher of DEV-025/#454; extend versioned descriptors for typed filters, settings, grouping, statuses, detail layouts and checked toolbar/context commands. Independent providers and instance bindings may coexist. No row bytes or capture data may be passed to plugins without a separately authorized typed capability. Unsupported features are explicit and preserve saved state. Do not infer native code isolation from a schema boundary.
