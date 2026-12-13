# DEV-029 native validation — PR #400

The shared portable save path is used by the production Craft desktop.
This Core-only change affects Save Project, conflict recovery and no-op
refresh. Request the existing full Windows/Linux native desktop PR
workflow per [CI.md](../CI.md), in addition to workspace and script checks.
Prior native Windows installed-app keyboard-input failure is documented
in [STATUS](../STATUS.md), [run 49022821197](https://github.com/JannisRln/CANexus-Studio/actions/runs/49022821197).
No native, physical adapter, monitor/DPI/accessibility matrix or complete
DEV-029 qualification is claimed by this opt-in.
