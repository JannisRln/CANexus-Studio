# DEV-042 native validation — PR #368

The channel-filtered subscription admission and lease-based worker event delivery modify the shared capture session and script IPC paths. Under `docs/development/CI.md`, this Core change requires the full native desktop workflow on Windows and Linux before integration. This note opts the branch into the existing workflow; it does not assert that any check passed.

The preceding exact head `8a7109908215d09c3b6aa047c2a27f79aef4a7c2` had successful workspace CI (48395086840) and Script engine CI (48395086988), but no native desktop run was returned. Reconcile the shared script runtime with #360, #363, #364, #365 and #366 on current main before merge. Re-run all applicable checks after reconciliation. Sustained multi-channel capture plus recorder, independent subscriptions, native UI interaction and reference-hardware performance remain separate acceptance work. No requirement or DEV task is promoted.
