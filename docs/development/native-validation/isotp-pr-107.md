# Native validation request — PR #107 / passive ISO-TP

The previous native Windows desktop run [47286642928](https://github.com/JannisRln/CANexus-Studio/actions/runs/47286642928) failed in installed Clipboard verification. #111 corrected physical-coordinate hit testing and subsequent main native runs passed. Require a new full Windows/Linux workspace and native desktop run on this integrated candidate; the old run is not proof. This note opts into the unchanged native workflow via #115. Merge only after #99 and its exact-main validation succeed.

Scope is limited to passive PCI decoding and bounded CAN/CAN FD reassembly; stream identity, timeouts, gap reset and the diagnostic product gates remain open (partial REQ-DIAG-001/004/007).
