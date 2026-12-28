---
name: clipboard
description: Read or replace the clipboard for a task that requires it.
---

Use `clipboard get` only when reading the current value is authorized. Its receipt can contain private text. Prefer `clipboard set --json-stdin` to keep text out of command history. Supply a JSON object with a string text field.

```sh
printf '%s' '{"text":"example"}' | omni-cua --session "$SESSION" clipboard set --json-stdin
omni-cua --session "$SESSION" clipboard get
```

Verify a requested clipboard value with a subsequent read. Missing clipboard_text or a permission error leaves the value unverified. A clipboard write does not confirm a paste into an editor.
