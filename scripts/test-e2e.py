#!/usr/bin/env python3
"""Run one acceptance layer. The runner only launches Cargo and reads test outcomes."""

import argparse
import datetime
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
FEATURES = {"regression": [], "device": ["live-device"], "user": ["user-e2e"]}
FILTERS = {"regression": "", "device": "live_macos::", "user": "live_macos::real_user::"}


def options():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("layer", choices=FEATURES)
    cli.add_argument("--list", action="store_true", help="List selected tests without running them")
    cli.add_argument("--case", choices=["01", "08", "11", "16", "18"], help="Run one original user task")
    cli.add_argument("--provider", choices=["ollama", "deepseek"])
    cli.add_argument("--model", help="Model name, never an API key")
    args = cli.parse_args()
    if args.layer != "regression" and sys.platform != "darwin":
        cli.error("device and user require a macOS test desktop")
    if args.layer != "user" and (args.provider or args.model or args.case):
        cli.error("--provider, --model and --case apply only to the user layer")
    if args.layer == "user" and not args.list:
        if not args.provider or not (args.model or "").strip():
            cli.error("user requires --provider and --model")
        if args.provider == "deepseek" and not os.getenv("DEEPSEEK_API_KEY", "").strip():
            cli.error("set DEEPSEEK_API_KEY in the environment")
    return args


def main():
    args = options()
    os.chdir(ROOT)
    cmd = ["cargo", "test", "--locked", "-p", "omni-cua-harness-tests",
           "--test", "acceptance_blackbox"]
    if FEATURES[args.layer]:
        cmd += ["--features", ",".join(FEATURES[args.layer])]
    selector = FILTERS[args.layer]
    if args.case:
        selector += f"e2e_{args.case}_"
    cmd += ["--", "--format", "pretty", "--color", "never"]
    if selector:
        cmd.append(selector)
    listing = subprocess.check_output([*cmd, "--list"], text=True)
    tests = [line.removesuffix(": test") for line in listing.splitlines() if line.endswith(": test")]
    if not tests or any(not t.startswith(selector) for t in tests):
        sys.exit("empty or unexpected acceptance suite")
    if args.list:
        print("\n".join(tests))
        return 0

    subprocess.run(["cargo", "build", "--locked", "-p", "omni-cua-runtime",
                    "-p", "omni-cua-node-server"], check=True)
    env = os.environ.copy()
    if args.layer == "user":
        env.update(OMNI_CUA_USER_PROVIDER=args.provider, OMNI_CUA_USER_MODEL=args.model)
        print("Live desktop input. The full active display and device profile go directly to",
              args.provider, flush=True)
    started = datetime.datetime.now(datetime.timezone.utc)
    results = {test: "incomplete" for test in tests}
    with tempfile.TemporaryDirectory(prefix="omni-timing-") as timing:
        if args.layer == "user" and args.case in (None, "08") and not env.get("OMNI_CUA_TRACE_DIR"):
            env["OMNI_CUA_E2E_TIMING_DIR"] = timing
        run = subprocess.run([*cmd, "--test-threads=1", "--show-output"], env=env,
                             stdout=subprocess.PIPE, text=True)
    print(run.stdout, end="")
    for name, outcome in re.findall(r"^test (\S+) \.\.\. (ok|FAILED)$", run.stdout, re.M):
        if name in results:
            results[name] = outcome
    passed = sum(status == "ok" for status in results.values())
    report = {"layer": args.layer, "started_utc": started.isoformat(),
              "provider": args.provider, "model": args.model,
              "tests": results, "passed": passed, "total": len(tests), "exit_code": run.returncode}
    if args.layer == "user":
        report["observations"] = [json.loads(line.removeprefix("USER_E2E "))
                                  for line in run.stdout.splitlines() if line.startswith("USER_E2E ")]
    output = ROOT / "runs" / f"{started:%Y%m%dT%H%M%S%fZ}-{args.layer}.json"
    output.parent.mkdir(exist_ok=True)
    output.write_text(json.dumps(report, indent=2) + "\n")
    print(f"{args.layer}: {passed}/{len(tests)} tests passed. {output}")
    return int(run.returncode != 0 or passed != len(tests))


if __name__ == "__main__":
    sys.exit(main())
