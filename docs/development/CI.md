# CI feedback and distribution policy

The objective is fast pre-release iteration without weakening the locked Windows/Linux workspace gate. CI run and artifact success are evidence for their exact source revision, not product release acceptance.

| Change or event | Workspace CI (Windows/Linux) | Native desktop distribution (Windows/Linux) |
| --- | --- | --- |
| Core-only source/test PR to main | Required: project state, fmt, Clippy, build, all-target tests (including the desktop), opt-in publication benchmark | Not automatically triggered; dispatch before merge if the change affects desktop-visible behavior or distribution |
| Desktop source, examples or packaging PR to main | Required | Required: native release, installers, smoke, accessibility and lifecycle fixtures; PR screenshots |
| Workspace manifest/lockfile, Core manifest/build script, Rust toolchain, Cargo config, license or either CI workflow PR to main | Required | Required |
| Push to main touching Core, desktop, shared build inputs or CI workflows | Required | Required: native release, packaging and platform fixtures |
| Other PR/push to main (e.g. documentation only) | Required | Not automatically triggered |
| Manual desktop dispatch on a selected branch | Dispatch workspace CI separately when needed | Full native suite plus standalone desktop fmt, Clippy and tests |

**Merge policy:** do not merge failing or pending applicable checks. A Core-only PR affecting capture/session/Trace, native behavior or distribution must also pass the manually dispatched desktop workflow at its current revision before merge. Run the full native workflow after integrating Core changes; investigate failures before further integration. This shifts automatic native feedback for isolated Core changes to main, not all Core quality checks. Hardware and manual accessibility acceptance remain separate.

**Cache and concurrency:** both workflows use the pinned Rust dependency cache (toolchain, platform and manifests are included in its keys). Workspace debug and desktop release/static-CRT target directories have distinct keys; workspace crates are rebuilt. PRs can restore the main cache but only main saves it, avoiding per-PR cache churn. A cold cache is supported and is not a test failure. New PR revisions cancel obsolete runs of the same workflow only; main and manually dispatched runs retain their independent evidence. The automatic desktop workflow relies on the separate workspace CI rather than recompiling fmt/Clippy/test in its own job; a manual desktop run retains those steps. The existing native packaging and test commands are unchanged.

**Baseline:** successful historical workspace run [47281515320](https://github.com/JannisRln/CANexus-Studio/actions/runs/47281515320) recorded Rust jobs of 166 s (Linux) and 173 s (Windows); desktop run [47280457687](https://github.com/JannisRln/CANexus-Studio/actions/runs/47280457687) recorded 480 s (Linux) and 560 s (Windows). These are different source revisions and job times, not an end-to-end before/after comparison. A newer main revision also completed both workflows in about 14m44s from trigger to final desktop completion ([47292496836](https://github.com/JannisRln/CANexus-Studio/actions/runs/47292496836)).

**Measure after integration:** compare warm-cache job and workflow duration on several unchanged-lockfile PRs (Core-only and GUI) and main runs; record cache hit, cache size/transfer time, queue delay, compile time, native test duration and conclusion. Do not claim a measured improvement until comparable runs are available. If dependency cache overhead exceeds saved compile time, narrow the cache scope rather than remove tests. For future release tags, keep a separate explicit release qualification workflow/decision; this change does not publish artifacts to GitHub Releases.
