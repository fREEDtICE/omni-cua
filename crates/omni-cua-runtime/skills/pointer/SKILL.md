---
name: pointer
description: Point, click, scroll or draw along a sampled path on the current display.
---

Use coordinates from the latest full active-display image, normalized to 0–1 from the top left (x scales by image width, y by image height). Do not use window-local coordinates, device logical/physical pixels, or older images; all pointer tools stay [0,1] regardless of session coord_space. When locating a single control, aim clicks at its center and obey any position the user specifies. Keep drag start/end points, two distinct pinch contact trajectories, and requested ordered path samples; do not snap trajectory points (including pointer_move items) to a control center. Choose points from the task and the image. After a dialog closes or the display changes, inspect the new image before choosing another target. A receipt confirms injection only, not a hit. If an action misses or only partially succeeds, inspect the latest image, compare the actual change or error value, relocate the target, and confirm focus and partial success; do not retry the same point or blindly append/clear. Choose a different control or strategy, and directly type or use named keys when safe and allowed. Never replay a possibly effective action; explicit repeated clicks are allowed when requested. For small or dense controls, when the goal allows, focus is confirmed and keyboard input is supported, prefer verifiable direct text or named keys over speculative repeated clicks; respect explicit click or drag requests.

- `pointer move` and `pointer click` take x and y. `pointer wheel` takes integer dx and dy.
- `pointer drag` takes from and to pairs. `pointer pinch` takes two pairs at each end. Use duration_ms in multiples of 10 from 10 to 30000.
- `pointer path` takes at least two ordered points and duration_ms. A positive duration must allow at least one millisecond per segment. Zero requests no delays. The path is a single press and release. Allow 10–16 ms per segment for smooth sampling.
- For a closed circle, replace points with a circle object containing center, radius as a fraction of the shorter image side, and segments (16–1024). Select the center and radius from the available space. The tool uses the delivered image dimensions. When replaying via CLI supply the original [width,height] as viewport. For example use `--viewport '[1200,800]' --circle '{"center":[0.4,0.6],"radius":0.15,"segments":48}' --duration-ms 576`. A circle that would leave the screen is rejected.
- `pointer down` and `pointer up` take button and optional pointer_id. Use `--emit` to generate fragments. Pair them in one `atoms` batch for execution.

```sh
omni-cua --session "$SESSION" pointer drag --from 0.2,0.5 --to 0.8,0.5 --duration-ms 500
omni-cua --emit pointer path --points '[[0.1,0.2],[0.3,0.5],[0.6,0.4]]' --duration-ms 80
```

An invalid point rejects the entire batch. Check the post-action screen for the requested result. A final position alone cannot verify smoothness.
