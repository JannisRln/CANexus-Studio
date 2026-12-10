# DEV-042 Script Manager native validation — PR #347

The Script Manager changes desktop workspace and project/capture service integration. `docs/development/CI.md` requires full native desktop validation on Windows and Linux. Exact preceding head `f334ff204f8e9fbb8f50ea5c31799feffac3e0a8` had successful workspace CI 48405087619, Windows layout recovery 48405087592 and Script engine CI 48405087714; no full Virtual desktop app run was returned. This note explicitly requests that gate and is not verification evidence.

Reconcile the shared shell with #344 and the shared script engine/service changes, then check exact-head CI and native Script Manager interaction. GUI/CLI parity, capture continuity and lifecycle qualification remain separate acceptance scope. No requirement or task promotion.
