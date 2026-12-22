---
name: launch
description: Open an observed application ID or a user-requested URL.
---

Use `open app` with an ID from the device scan, or `open url` with the target URL. The os_open tool accepts a target object containing kind (app_id or url) and value.

```sh
omni-cua --session "$SESSION" open app com.apple.calculator
omni-cua --emit open url https://example.org
```

If the application is missing, scan installed apps before trying another ID. Confirm the intended window and display before sending input. Never infer a result from launch alone.
