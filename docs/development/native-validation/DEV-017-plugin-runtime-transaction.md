# DEV-017 native runtime validation

PR #362 changes native worker startup, callback and teardown deadlines, terminal
fault fencing and measurement retirement. Request full native desktop validation
on Windows and Linux in addition to the locked workspace checks. This is a gate,
not evidence of successful execution. Real hardware, hostile process isolation
and hung native code termination are not qualified by these jobs.
