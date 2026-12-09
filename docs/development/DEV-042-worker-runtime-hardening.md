# DEV-042 — Worker runtime hardening increment

Status: In Progress, branch `feat/DEV-042-worker-runtime-hardening`. Base: `de2bab66bbd97f2825fbbd94330a343874074ad3`. This is a partial implementation; no requirement is promoted to Verified.

## Scope and evidence

| Requirement | Change | Evidence required |
| --- | --- | --- |
| REQ-SCR-027/028 | Explicit compile-only supervisor entry, bounded source, original syntax location, isolated CPython with site initialization disabled; no project import, service binding or user code execution | Windows/Linux compile-only regression, workspace gates |
| REQ-SCR-028/038 | Revalidate canonical source target and digest at Ready, after authorized initialization; existing activation recheck remains | Source mutation during preparation fixture, existing activation revision fixture |
| REQ-SCR-022/024/034/041 | Expose natural termination classification without changing existing ScriptState variants; keep explicit stop and timeout distinct | Unix signal fixture and existing process tests; Windows exception classification still needs crash qualification |

Compile-only uses a normal supervisor slot and the existing bounded output readers. The trusted local interpreter must be selected by the owner; `-I -S -B` prevents project import paths, site hooks and bytecode file generation by this compiler bootstrap. The report is one JSON object with ok, source (bounded path), source_sha256, line, column, kind and message. A successful compile is a syntax/code-generation check, not a dependency check or execution grant. The existing authorized Prepare still executes normal imports, preserves compiled code and initialized module in the same worker, and gates activation. Compile-only currently discards its code object on process exit; cross-run artifact reuse and automatic dependency/runtime fingerprints are not implemented. Host environment/configuration revisions remain authoritative. Filesystem checks do not freeze mutable files.

## Process guarantees and follow-up boundaries

The supervisor deadline is checked when the control worker polls, including compile-only; it is not an independent watchdog and does not bound a blocked OS spawn or service lock. Natural exit classification records a Unix signal, an ordinary exit code, or a Windows exception-like exit code (which can also be chosen explicitly by a process). This is not a diagnosis of the underlying interpreter fault.

The existing direct-child kill/reap and bridge/subscription cleanup are retained; they do not guarantee descendant cleanup. Windows Job Objects should use a host-owned non-inheritable kill-on-close handle and assign the worker before any Python code can run (suspended creation or an equivalent verified launch gate). Fail closed on assignment failure, including incompatible enclosing jobs; qualify nested jobs, child-process limits, memory limits and completion. Linux should establish a process group before exec and use a safe race-aware signaling/reaping implementation; a group cannot contain children that change their session/group. A delegated cgroup v2 with memory.max, pids.max, cpu.max and cgroup.kill can strengthen containment when delegation and permissions permit; availability must be probed and limitations reported. Neither platform mechanism is implemented in this increment. Workspace unsafe_code is forbidden; do not introduce unreviewed FFI or a PID-based shell cleanup that can target a reused PID. A reviewed safe platform abstraction and Windows/Linux child-tree fixtures are still required.

Neither separate processes nor jobs/groups constitute a filesystem/network/device sandbox. Trusted code retains OS user privileges. No untrusted execution claim; no automatic packages, disk cache or project artifacts. Persistent bytecode storage, if needed, must be machine-local, atomic, bounded, and validate source/runtime/flags before reuse. No disk cache is created here.

Coordination: Agent 1 owns the measurement activation barrier and orchestration; this increment keeps its existing API. Agent 2 must fence and cancel native engineering jobs before releasing session resources. Agent 5 owns coordinated resource-limit/profile and lifecycle contracts; avoid parallel containment implementations. These are proposed integration boundaries, not confirmation of agent agreement. Event transport and typed CAN buffers are unchanged. Shared STATUS/BACKLOG and existing DEV-042 document are deliberately not overwritten while the Script Manager PR is active; this file records branch ownership and partial scope.

Local Rustfmt, Clippy, build and tests could not run in the chat environment (no Rust toolchain, no Git network checkout). Require exact-head workspace and dedicated Script engine CI on both platforms. No completed CI or merge is claimed.
