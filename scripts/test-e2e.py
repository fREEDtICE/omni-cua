#!/usr/bin/env python3
"""Run an acceptance layer or review its failures offline."""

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
    cli.add_argument("layer", nargs="?", choices=FEATURES)
    cli.add_argument("--review", nargs=2, type=Path, metavar=("REPORT", "NOTES"),
                     help="Review an original report offline and preserve its test verdict")
    cli.add_argument("--list", action="store_true", help="List selected tests without running them")
    cli.add_argument("--case", choices=["01", "01-safari", "01-browser", "01-scroll", "08",
                                       "11", "16", "16-local", "16-remote", "18", "23"],
                     help="Run one task or all paths under a case number")
    cli.add_argument("--provider", choices=["ollama", "deepseek"])
    cli.add_argument("--protocol", choices=["json", "native", "playbook"],
                     help="Model output format for user runs. Defaults to native for DeepSeek, json for Ollama")
    cli.add_argument("--model", help="Model name, never an API key")
    args = cli.parse_args()
    if args.review:
        if args.layer or args.list or args.case or args.provider or args.model or args.protocol:
            cli.error("--review cannot be combined with a test run")
        return args
    if not args.layer:
        cli.error("specify an acceptance layer or --review REPORT NOTES")
    if args.layer != "regression" and sys.platform != "darwin":
        cli.error("device and user require a macOS test desktop")
    if args.layer != "user" and (args.provider or args.model or args.case or args.protocol):
        cli.error("--provider, --model, --case and --protocol apply only to the user layer")
    if args.layer == "user" and not args.list:
        if not args.provider or not (args.model or "").strip():
            cli.error("user requires --provider and --model")
        if args.provider == "deepseek" and not os.getenv("DEEPSEEK_API_KEY", "").strip():
            cli.error("set DEEPSEEK_API_KEY in the environment")
    return args


def engineering(observations):
    """Keep execution properties separate from the individual UI task verdicts."""
    checks = {}
    orders = {}
    for row in observations:
        case = row["case"]
        if case == "08":
            checks["08"] = {key: row.get(key) for key in ("alpha_first", "ack_before_end")}
            if row.get("ack_us") is not None and row.get("model_end_us") is not None:
                checks["08"]["ack_minus_end_us"] = row["ack_us"] - row["model_end_us"]
        elif case == "16":
            mode = "remote" if row["remote"] else "local"
            checks["16-" + mode] = {key: row.get(key) for key in ("drag_ok", "drag_batch")}
            if row["completed"] == 1 and row["drag_batch"] is not None:
                orders[mode] = row["event_order"]
            checks["16_same_event_order"] = (
                orders["local"] == orders["remote"] if len(orders) == 2 else None
            )
        elif case.startswith("01-"):
            checks[case] = {key: row.get(key, 0) for key in ("os_open", "wheel")}
            if case == "01-browser":
                checks[case]["default_listed"] = row.get("default_listed")
    return checks


def attribution(report, notes):
    """Review evidence separately from the test verdict. Never infer cause from a timeout."""
    actions = {"undetermined": "collect_evidence", "engineering": "fix_engineering",
               "model": "no_model_fix"}
    failed = {test: status for test, status in report["tests"].items() if status != "ok"}
    if not isinstance(notes, dict) or notes.keys() - failed.keys():
        raise ValueError("only non-passing tests in this run can be reviewed")
    records = {}
    for test, status in failed.items():
        note = notes.get(test, {"attribution": "undetermined"})
        if not isinstance(note, dict) or note.get("attribution") not in actions:
            raise ValueError("expected model, engineering or undetermined")
        cause = note["attribution"]
        if cause == "model" and (report["layer"] != "user" or status != "FAILED"):
            raise ValueError("model attribution requires a failed real-user test")
        fields = {"reason", "evidence", "engineering_exclusion"}
        if note.keys() - fields - {"attribution"}:
            raise ValueError("only attribution and evidence fields may be supplied")
        required = {"reason", "evidence"} if cause != "undetermined" else set()
        if cause == "model":
            required.add("engineering_exclusion")
        for key in fields:
            value = note.get(key, "")
            if not isinstance(value, str) or (key in required and not value.strip()):
                raise ValueError(f"invalid or missing {key} for {cause} attribution")
        records[test] = {**note, "action": actions[cause]}
    return {"failures": records, "engineering_fixes": [
        name for name, record in records.items() if record["attribution"] == "engineering"
    ]}


def write_report(output, report):
    """Apply the model redactor's credential markers even on offline review hosts."""
    body = json.dumps(report, ensure_ascii=False, indent=2)
    key = os.getenv("DEEPSEEK_API_KEY", "").strip()
    marker = re.compile(r"(?<!\w)(?:bearer\s+|sk-|ghp_|github_pat_)[\w.+/=-]{8,}", re.I | re.ASCII)
    # Check escaped fields as well, including JSON pasted into an evidence note.
    text = body
    for _ in range(9):
        if (key and key in text) or marker.search(text):
            raise ValueError("do not include credentials in reports")
        decoded = re.sub(r'\\(?:u[0-9a-fA-F]{4}|["\\/btnfr])',
                         lambda match: json.loads('"' + match[0] + '"'), text)
        if decoded == text:
            break
        text = decoded
    with open(output, "x", encoding="utf-8", opener=lambda p, flags: os.open(p, flags, 0o600)) as f:
        print(body, file=f)


def review(source, notes_path):
    raw = json.loads(source.read_text(encoding="utf-8"))
    notes = json.loads(notes_path.read_text(encoding="utf-8"))
    if not isinstance(notes, dict) or notes.get("source") != source.name:
        raise ValueError("notes must name the original report in source")
    report = {key: raw[key] for key in ("layer", "tests", "passed", "total", "exit_code")}
    tests = report["tests"]
    if ("source" in raw or report["layer"] not in FEATURES or not isinstance(tests, dict)
            or not tests or report["total"] != len(tests)
            or report["passed"] != sum(status == "ok" for status in tests.values())
            or any(status not in ("ok", "FAILED", "incomplete") for status in tests.values())):
        raise ValueError("expected an original test-e2e report with consistent test results")
    report.update(source=source.name, **attribution(report, notes["failures"]))
    stamp = datetime.datetime.now(datetime.timezone.utc)
    output = source.with_name(f"{source.stem}-{stamp:%Y%m%dT%H%M%S%fZ}-review.json")
    write_report(output, report)
    print(f"Reviewed {len(report['failures'])} non-passing tests. "
          f"Engineering fixes: {len(report['engineering_fixes'])}. {output}")
    return int(report["exit_code"] != 0 or report["passed"] != report["total"])


def main():
    args = options()
    if args.review:
        try:
            return review(*args.review)
        except (ValueError, TypeError, KeyError, OSError) as err:
            print(f"Invalid review: {err}", file=sys.stderr)
            return 2
    os.chdir(ROOT)
    cmd = ["cargo", "test", "--locked", "-p", "omni-cua-harness-tests",
           "--test", "acceptance_blackbox"]
    if FEATURES[args.layer]:
        cmd += ["--features", ",".join(FEATURES[args.layer])]
    cmd += ["--", "--format", "pretty", "--color", "never"]
    selector = FILTERS[args.layer]
    if args.case:
        selector += "e2e_" + args.case.replace("-", "_")
        if "-" in args.case:
            cmd.append("--exact")
        else:
            selector += "_"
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
        protocol = args.protocol or ("native" if args.provider == "deepseek" else "json")
        env.update(OMNI_CUA_USER_PROVIDER=args.provider, OMNI_CUA_USER_MODEL=args.model,
                   OMNI_CUA_USER_PROTOCOL=protocol)
        print("Live desktop input. Use an isolated desktop and empty test clipboard.",
              "Screens, device profiles and tool results can be shared with",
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
        report["protocol"] = protocol
        report["observations"] = [json.loads(line.removeprefix("USER_E2E "))
                                  for line in run.stdout.splitlines() if line.startswith("USER_E2E ")]
        report["engineering"] = engineering(report["observations"])
    report.update(attribution(report, {}))
    output = ROOT / "runs" / f"{started:%Y%m%dT%H%M%S%fZ}-{args.layer}.json"
    output.parent.mkdir(exist_ok=True)
    try:
        write_report(output, report)
    except ValueError as err:
        sys.exit(str(err))
    print(f"{args.layer}: {passed}/{len(tests)} tests passed. {output}")
    return int(run.returncode != 0 or passed != len(tests))


if __name__ == "__main__":
    sys.exit(main())
