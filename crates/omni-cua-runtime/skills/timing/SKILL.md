---
name: timing
description: Insert a short, bounded pause when a UI transition needs time.
---

Use `wait` with a nonnegative integer ms. A negative duration is invalid. Use only when a transition is expected and automatic observation needs time. Prefer a fresh observation to repeated waits.

```sh
omni-cua --session "$SESSION" wait --ms 150
```

Drag and pinch already include device-side timing. Scheduled waits in one CLI batch must total less than the 60-second request timeout. After a timeout, check the device before retrying. A timer does not prove the UI changed.
