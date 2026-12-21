# Offline CAN script preflight

Run from the repository root in an activated CPython 3.12 virtual environment.

```sh
python -m pip install cantools==46.0.0
python scripts/script_preflight.py --trusted scripts/examples/preflight/check.py scripts/examples/preflight/frames.json
```

The example decodes 22 and 31 km/h. Change the second byte value from 60 to 250 to trigger the range assertion. Exit code zero means that each registered handler completed at least once and no unhandled error occurred. Use the exit code to gate a subsequent command. The desktop does not automatically run this check.

Only run trusted scripts. The offline SDK opens no live CAN connection. Python code, imports and measurement hooks execute with your account's permissions and can independently access hardware, files and the network. The worker runs in the script directory. The default 10 second timeout applies to the worker process. Set `--timeout` to a positive number of seconds up to 300.

Replace the paths with your script and fixture. Map each logical channel to a DBC relative to the fixture or to `null` for raw frames without cantools. Use decimal identifiers, byte arrays and optional `extended` (default false) and `direction` (default rx). Supply every frame required to exercise the registered handlers. Signal changes need two distinct physical values. The simulation checks the mapping in the fixture only. It uses cantools for decoding, so differences from the native decoder are possible.

The prepared worker runs module initialization, preparation, warm-up and start hooks. It supports a single decorator-based event loop with on_message, on_signal and on_signal_change. It dispatches the fixture if the script does not call canexus.run(). Timers, timeout handlers, live services and native jobs are unsupported. Frames are delivered individually in file order with synthetic timestamps. This check cannot establish real-time performance or correctness for untested inputs.
