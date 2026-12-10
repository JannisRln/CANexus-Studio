# DEV-017 native validation — PR #358

This change affects physical measurement admission through AppService. Request full native desktop CI on Windows and Linux under `docs/development/CI.md`. Preserve the exact permission checks, existing plugin fences, and service-owned reservation ledger. Prior head 8754d606 had successful workspace CI 48407038884 and script engine CI 48407038965; the combined revision must be tested anew. Real adapter ownership and cross-process exclusion remain unverified. No requirement or task promotion.
