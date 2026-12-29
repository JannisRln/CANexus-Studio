# Trace and XCP compared with CANalyzer and CANape

DEV-025, DEV-044. Owner request of 2026-12-23. This page is a working list, not
a requirement and not a parity claim. The Vector tools were not run for it: the
right-hand column comes from public descriptions (listed below) and general
knowledge of these tools, so check a detail before relying on it. The CANexus
column was checked in the code or in the running demo project.

## Trace and CANalyzer

| Topic | CANexus Studio | CANalyzer |
| --- | --- | --- |
| Chronological and fixed order | Yes, per view | Yes |
| Decoded names and signals in the row | Yes, by DBC | Yes |
| Protocol names for calibration traffic | New: XCP frames of project ECUs show the ECU and the packet, for example `demo_ecu SHORT_UPLOAD` | Yes, with a description file |
| Address, length and data of an XCP command | New: for example `4 bytes from 0x70001234`, with the byte order from the answer to CONNECT | Partly |
| Command and data of an XCP answer | New: for example `For SHORT_UPLOAD, 4 bytes from 0x70001234: 01 02 03 04` | Partly |
| Variable behind the address of an XCP command | New: for example `2 bytes from 0x70000000 (engine.engine_speed_rpm)`, from the ELF file of the ECU | With a description file |
| Symbol at the address | No | Partly |
| Compare two frames, statistics | Comparison reference, Bus Statistics | Detail, difference and statistics views |
| Several independent views, filter groups | Yes | Yes |

## XCP and CANape

| Topic | CANexus Studio | CANape |
| --- | --- | --- |
| Measure by adding a signal to a display | Yes, DAQ or polling | Yes |
| Change parameters online | New: Calibration Table for scalars, XCP Array for arrays | Yes |
| Follow pointers online | New: values behind pointers as normal signals, checked during the measurement | Not compared |
| Value table with one row per signal | New: Numeric Display | Yes |
| Curves and maps | New: XCP Array with axes, units and a chart of one row; no 3D view, no interpolation at the operating point | Yes |
| Units, conversions and limits | New: unit, factor and offset in the project, set there or taken from the A2L file, used by plots, displays, tables and maps; limits likewise. Only linear conversions; no texts from the A2L file | From A2L |
| Undo of new values | Yes | Yes |
| Parameter sets | New: save, compare with the ECU and enter as new values, for scalars and arrays | Yes |
| Compare two sets | New: list of the differences, without the ECU | Yes |
| Copy parts of a set into another one offline | New: marked parameters and cells, also into a duplicate | Yes |
| Edit a value of a set offline | New: change or remove, checked against type and limits | Yes |
| Calibration pages, flash | No | Yes |

## Largest remaining gaps, in suggested order

1. Texts from A2L tables and conversions that are not linear (REQ-CAL-011).
2. Curves and maps stored together with their axes, fixed axes, and the
   operating point in a map (REQ-CAL-003, REQ-CAL-004, REQ-CAL-009).

## Public sources for the Vector tools

- [CANoe/CANalyzer 12 feature matrix](https://manuals.plus/m/ad2affa267c6676ca36495393b410f22f8fdbfa9769842ee2d296367f7a1d8f3)
- [CANoe product information](https://studylib.net/doc/27684136/canoe-productinformation-en)
- [CANape product page](https://vector.com/vi_canape_en.html)
- [MathWorks: calibrate an ECU with CANape](https://www.mathworks.com/help/simulink/supportpkg/arduino_ref/calibrate-ecu-canape-example.html)
