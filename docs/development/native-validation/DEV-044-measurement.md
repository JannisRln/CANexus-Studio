# DEV-044 native validation request

Run both native desktop jobs for the Core measurement and trusted plugin
preview changes. Keep the existing UI Automation and AT-SPI checks intact.
Existing desktop smoke does not qualify concurrent DBC, XCP, CANopen, UDS,
Python, recording/reopen, reconnect, dashboard changes, project close under
load or screenshot review. See [acceptance evidence](../DEV-044-acceptance.md).
