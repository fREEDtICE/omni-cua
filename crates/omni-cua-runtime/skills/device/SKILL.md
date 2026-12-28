---
name: device
description: Inspect the device and discover installed applications for the current session.
---

Use `device scan` for current device information and `device apps` with an optional query to find an installed application. Use the observed identifier when launching. Refresh after a display change or a missing-app error. Missing data and denied access leave the relevant fields unknown.

Use `device displays` to inspect the full layout, including negative origins. The primary monitor can differ from the active capture display in `device scan`. Use `device foreground` to see which app has focus and `device locate` to find the display hosting a specific app. A null value means the device could not establish that fact. Never assume an unknown location is the primary display. These queries do not change focus or switch the display.

```sh
omni-cua --session "$SESSION" device scan
omni-cua --session "$SESSION" device apps --query calculator
omni-cua --session "$SESSION" device displays
omni-cua --session "$SESSION" device foreground
omni-cua --session "$SESSION" device locate --app-id com.apple.calculator
```

Scan receipts confirm that a query ran. Use the returned profile for observations. A scan cannot certify a previous UI change.
