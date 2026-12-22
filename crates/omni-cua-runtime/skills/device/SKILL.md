---
name: device
description: Inspect the device and discover installed applications for the current session.
---

Use `device scan` for current device information and `device apps` with an optional query to find an installed application. Use the observed identifier when launching. Refresh after a display change or a missing-app error. Missing data and denied access leave the relevant fields unknown.

```sh
omni-cua --session "$SESSION" device scan
omni-cua --session "$SESSION" device apps --query calculator
```

Scan receipts confirm that a query ran. Use the returned profile for observations. A scan cannot certify a previous UI change.
