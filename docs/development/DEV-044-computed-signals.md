# DEV-044 · Computed signals

REQ-SIG-013 ([DEV-DEC-142 and 147](DECISIONS.md)): signals calculated by a formula or a Python script.

## Use

**New computed signal…** in the Signal Explorer opens the editor: name, unit, the signals of the formula and the formula. **+ Signal** adds a DBC signal, an ECU variable or another computed signal and writes its name where the cursor is; the name can be changed. Like any other signal, a computed one is shown in Graphics and Numeric Display, during a measurement and in a recording.

Errors are shown below the formula and in the Signal Explorer: a wrong formula with the position, a missing signal, and a formula that needs its own value, with the path. Different units in a sum or comparison are a warning, because units are free text (`km/h`, `kph`).

**Value from: Script** replaces the formula, see [below](#signals-of-a-script).

## Formula

- Operators: `+ - * / % ^`, comparisons `< <= > >= == !=` (1 or 0), `and`, `or`, `not`, brackets
- Functions: `if(condition, then, else)`, `min(…)`, `max(…)`, `abs`, `sqrt`, `exp`, `ln`, `log10`, `sin`, `cos`, `tan`, `asin`, `acos`, `atan`, `atan2(y, x)`, `pow(x, y)`, `floor`, `ceil`, `round`
- Constant `pi`; angles in radians; numbers with a decimal point

The formula uses physical values. Limits: 4096 bytes and 16 signals per formula, 64 measured signals also through others, 256 computed signals per project.

## Values, times and quality

- A new value appears whenever one of the signals has one, at its time, with the last value of the others. Values of one time give one result.
- While a signal is invalid, older than three of its DBC cycle times or no longer measured, the result is invalid, stale or unavailable. A division by zero and every other result that is not a finite number is invalid. No old result is repeated.
- A gap of the recording or capture is also a gap of the result.
- A DBC loaded for all channels gives one result per channel; a signal that exists on one channel only counts for all of them.
- XCP values of a running measurement arrive after the frames that carried them. A formula with both kinds therefore waits 0.1 s. A recording has all values in order and gives the same results.
- In a recording, XCP values end where the master stopped the measurement or disconnected. If the ECU only fell silent, its last value counts until the next XCP connection.
- The decode thread computes; a formula never delays the capture. The needed signals are measured and decoded even if no widget shows them.
- A changed formula is computed again from the values that are still kept.

## Signals of a script

A formula has no memory. For a filter, an integral or a counter, choose **Script** in the editor and set the value in a [script](DEV-042-script-engine.md) of the project:

```python
import canexus

smooth = None

@canexus.on_signal("BatteryVoltage", can_id=1000, channel="can1_powertrain")
def voltage(signal, frame):
    global smooth
    value = signal["physical"]
    smooth = value if smooth is None else smooth + 0.05 * (value - smooth)
    canexus.set_signal("Smoothed voltage", smooth)

canexus.run()
```

- In a handler, the value gets the time of the event: a message, a signal, a measured value, a diagnostic or CANopen event. In a replay, a value set in `on_timer` gets the time of the timer. Everywhere else it is the time of the newest message; `timestamp_ns=` sets another one.
- `None`, `nan` and infinite values are shown as invalid.
- The signal is unavailable while no script sets it, also after the script ended. While the script runs, its last value counts, however old it is.
- Only one script at a time can set a signal; another one gets `signal_in_use`. The name must be unique among the computed signals, which the editor checks.
- A value older than the last one, before the measurement or more than 1 s ahead of the newest message is dropped and counted by the Signal Explorer.
- Formulas can use these signals. If a formula also uses others, it waits 0.1 s for the script, also in a recording. A script that is slower than that gives values that count from the next one on.
- Scripts can also [read](DEV-042-script-engine.md) computed signals, with `canexus.on_value` and `canexus.value`.
- The values are not recorded. In a recording they exist where it was played with **Run scripts during replay**. The times do not depend on the speed.
- The value goes directly to the displays, never on the bus. A slow display or script does not delay the capture.
- Changing the unit or a formula keeps the values of scripts; nobody could compute them again.

## Saved with the project

One file per signal, `canexus/computed/<id>.toml`. Renaming a signal does not change its file.

```toml
schema_version = 1
id = "battery-power"
name = "Battery power"
unit = "W"
formula = "BatteryVoltage * BatteryCurrent"

[inputs.BatteryVoltage]
kind = "dbc"
path = "demo-vehicle.dbc"
channel = "can1_powertrain"
can_id = 1000
signal = "BatteryVoltage"

[inputs.BatteryCurrent]
kind = "dbc"
path = "demo-vehicle.dbc"
channel = "can1_powertrain"
can_id = 1000
signal = "BatteryCurrent"
```

An ECU variable has `kind = "xcp"`, `ecu` and `signal` ([names of variables](../requirements/xcp-project-storage-contract.md#names-of-variables-2026-12-29-dev-dec-143)).

A signal of a script has `script = true` and neither formula nor inputs.

`kind` is `dbc`, `xcp`, `canopen` or `computed` (with the `id` of the other signal). A file with a wrong formula does not keep the project from opening.
