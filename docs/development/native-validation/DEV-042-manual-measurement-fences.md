# DEV-042 — manual measurement lifecycle native validation

PR #405 changes the existing Core ScriptService used by the desktop controller. Request the full native desktop gate under CI.md because session-bound launch and reclamation semantics affect the production desktop. A previously documented Windows installed-app keyboard-input failure ([main run 49022821197](https://github.com/JannisRln/CANexus-Studio/actions/runs/49022821197)) also warrants fresh exact-head native evidence.

The new virtual CPython fixture checks a pending preparation plan, independent offline launch denial, stopped generation, refusal to replace draining workers, and scope release after reclamation. It does not prove a real measurement ingress barrier or physical hardware operation, GUI/CLI acceptance parity, native job scheduling, process-tree resource caps, or the complete DEV-042 lifecycle. No hardware writes or permission changes. The note requests validation only; DEV-042 remains In Progress.
