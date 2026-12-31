---
name: keyboard
description: Enter text, press a key or use a shortcut in the focused application.
---

Check the foreground and focus before typing. For small or dense on-screen keys, when the goal allows, focus is confirmed and keyboard input is supported, prefer verifiable direct text input or named keys over speculative repeated clicks; respect explicit click or drag requests. Use `text_input` for a whole literal string (including continuous digits, operators or a full expression) in one complete input into a confirmed focused target when keyboard input is supported and the user permits typing; prefer it over dense key clicks or per-character `key press`. `text_input` does not auto-submit: only when safe and intended, submit separately with the named key `enter` via `key press`. Respect explicit click or drag requests and read-only or side-effect limits. Observe the actual result: if the goal is met, propose completion and do not repeat input; if it deviates, relocate on the latest image, check partial success and change strategy, and never replay a possibly effective action. Use `key press` for one key and `key combo` for an ordered chord. Modifiers are released in reverse order. The primary modifier maps to Command on macOS and Control on Windows and Linux. Use `key down` and `key up` as fragments in a balanced batch.

```sh
omni-cua --session "$SESSION" key press --key escape
omni-cua --emit key combo --keys '["primary",{"char":"a"}]'
printf '%s' '{"text":"hello"}' | omni-cua --session "$SESSION" text input --json-stdin
```

Use one Unicode character in a char object. Named keys such as home and escape take strings. A multi-character char value rejects the batch. Verify the destination after typing and avoid repeating submissions.
