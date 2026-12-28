---
name: keyboard
description: Enter text, press a key or use a shortcut in the focused application.
---

Check the foreground and focus before typing. Use `key press` for one key and `key combo` for an ordered chord. Modifiers are released in reverse order. The primary modifier maps to Command on macOS and Control on Windows and Linux. Use `key down` and `key up` as fragments in a balanced batch.

```sh
omni-cua --session "$SESSION" key press --key escape
omni-cua --emit key combo --keys '["primary",{"char":"a"}]'
printf '%s' '{"text":"hello"}' | omni-cua --session "$SESSION" text input --json-stdin
```

Use one Unicode character in a char object. Named keys such as home and escape take strings. A multi-character char value rejects the batch. Verify the destination after typing and avoid repeating submissions.
