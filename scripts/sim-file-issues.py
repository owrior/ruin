#!/usr/bin/env python3
"""Files GitHub issues for ruin-sim failures, one per distinct failure.

Reads the JSON lines `ruin-sim loop --report <file>` writes, groups failures by signature
(engine, kind, and the check that failed, or a crash message with names and numbers
stripped), and for each group:

  - an open issue labelled `sim-failure` with the same signature gets a comment listing the
    new seeds (at most one comment per issue per run);
  - otherwise a new issue is opened, with the replay command and the report, up to
    `--max-new` issues per run (the rest are listed in the job summary only).

The signature is kept in a hidden marker in the issue body, so retitling an issue is fine.
Closing an issue means "fixed": if the failure comes back, a new issue is opened.

Each new failure is replayed once first (`ruin-sim run <seed> --events-max <round>`), and the
issue says whether it reproduced: server engines aren't fully deterministic.

Needs `gh` authenticated (GH_TOKEN) and, for replays, the ruin-sim binary and RUIN_SIM_URL as
the loop had them.

    scripts/sim-file-issues.py --engine "postgres 17" --report sim-postgres.jsonl \\
        --run-url "$RUN_URL" [--max-new 5] [--dry-run]
"""

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys

LABEL = "sim-failure"
MARKER = "sim-signature:"
REPORT_LIMIT = 50_000  # GitHub caps an issue body at 65536 characters.


def normalize(text):
    """A crash message without the parts that vary between seeds: generated names
    (t12, c34, ck5, ...), numbers and quoted values."""
    text = re.sub(r"'[^']*'", "'…'", text)
    text = re.sub(r"\b(t|c|v|e|x|i|ck|uq|fk|drift)\d+\b", r"\1N", text)
    text = re.sub(r"\d+", "N", text)
    return text.strip()


def signature(engine, failure):
    check = failure["check"] if failure["kind"] == "incorrect" else normalize(failure["check"])
    key = f"{engine}\0{failure['kind']}\0{check}"
    return hashlib.sha256(key.encode()).hexdigest()[:16], check


def gh(*args, input=None):
    result = subprocess.run(["gh", *args], input=input, capture_output=True, text=True)
    if result.returncode != 0:
        raise RuntimeError(f"gh {' '.join(args)}: {result.stderr.strip()}")
    return result.stdout


def replays(failure, binary, timeout):
    """Whether the seed fails again when replayed alone, up to the failing round."""
    rounds = failure["round"] or failure["events_max"]
    cmd = [binary, "run", failure["seed"], "--events-max", str(rounds)]
    try:
        result = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        return "timed out"
    except OSError as e:
        return f"not replayed ({e})"
    return "yes" if result.returncode != 0 else "no (passed when replayed alone)"


def fence(text):
    """`text` in a code fence no line of it can close."""
    longest = max((len(m) for m in re.findall(r"`+", text)), default=0)
    ticks = "`" * max(3, longest + 1)
    return f"{ticks}\n{text}\n{ticks}"


def issue_body(engine, check, group, sig, run_url, reproduced):
    first = group[0]
    report = first["report"]
    if len(report) > REPORT_LIMIT:
        report = report[:REPORT_LIMIT] + "\n… (truncated; the full log is in the run's artifacts)"
    others = "\n".join(f"- seed `{f['seed']}` (round {f['round']})" for f in group[1:20])
    more = f"\n- … and {len(group) - 20} more" if len(group) > 20 else ""
    return f"""The scheduled simulation found a failure.

| | |
|---|---|
| Engine | {engine} |
| Kind | {first['kind']} |
| Check | {check} |
| Seed | `{first['seed']}` (round {first['round']}, of {first['events_max']}) |
| Commit | `{first['commit']}` |
| Seeds failing this way | {len(group)} |
| Reproduces when replayed alone | {reproduced} |
| Run | {run_url} |

Replay at commit `{first['commit']}` (server engines need `RUIN_SIM_URL`, e.g. from
`scripts/sim-server.sh`):

{fence(first['replay'])}

<details><summary>Report</summary>

{fence(report)}

</details>
{f"{chr(10)}Other seeds:{chr(10)}{others}{more}{chr(10)}" if others else ""}
When fixing a ruin bug this found, add it to `docs/sim-findings.md` in the fixing commit (seed and
commit, shape, impact, difficulty without the simulator). If the simulator itself was wrong, say
so in the fix.

<!-- {MARKER} {sig} -->
"""


def comment_body(group, run_url):
    seeds = "\n".join(f"- seed `{f['seed']}` (round {f['round']}) at `{f['commit']}`" for f in group[:20])
    more = f"\n- … and {len(group) - 20} more" if len(group) > 20 else ""
    return f"Seen again in {run_url}:\n\n{seeds}{more}\n"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--engine", required=True, help="e.g. 'sqlite', 'postgres 17'")
    ap.add_argument("--report", required=True, help="JSON lines from `ruin-sim loop --report`")
    ap.add_argument("--run-url", default="(local run)")
    ap.add_argument("--max-new", type=int, default=5)
    ap.add_argument("--binary", default="target/release/ruin-sim")
    ap.add_argument("--replay-timeout", type=int, default=600)
    ap.add_argument("--dry-run", action="store_true", help="print instead of calling gh")
    args = ap.parse_args()

    if not os.path.exists(args.report):
        print(f"{args.report}: no failures reported")
        return 0
    groups = {}
    with open(args.report) as f:
        for line in f:
            if line.strip():
                failure = json.loads(line)
                sig, check = signature(args.engine, failure)
                groups.setdefault(sig, (check, []))[1].append(failure)
    if not groups:
        print("no failures reported")
        return 0

    existing = {}
    if not args.dry_run:
        gh("label", "create", LABEL, "--color", "B60205", "--force",
           "--description", "Found by the scheduled ruin-sim run")
        listed = json.loads(gh("issue", "list", "--label", LABEL, "--state", "open", "--limit", "500",
                               "--json", "number,body"))
        for issue in listed:
            m = re.search(rf"{MARKER}\s*([0-9a-f]+)", issue.get("body") or "")
            if m:
                existing[m.group(1)] = issue["number"]

    summary = []
    created = 0
    for sig, (check, group) in groups.items():
        # The shortest run first: quickest to replay.
        group.sort(key=lambda f: (f["round"] or f["events_max"], f["seed"]))
        if sig in existing:
            number = existing[sig]
            if args.dry_run:
                print(f"--- would comment on #{number}\n{comment_body(group, args.run_url)}")
            else:
                gh("issue", "comment", str(number), "--body-file", "-", input=comment_body(group, args.run_url))
            summary.append(f"- {check}: {len(group)} seeds, seen again in #{number}")
            continue
        if created >= args.max_new:
            summary.append(f"- {check}: {len(group)} seeds, no issue (over --max-new); seed {group[0]['seed']}")
            continue
        reproduced = replays(group[0], args.binary, args.replay_timeout)
        title = f"sim ({args.engine}): {check}"[:200]
        body = issue_body(args.engine, check, group, sig, args.run_url, reproduced)
        if args.dry_run:
            print(f"--- would open: {title}\n{body}")
            summary.append(f"- {check}: {len(group)} seeds, would open an issue")
        else:
            url = gh("issue", "create", "--title", title, "--label", LABEL, "--body-file", "-", input=body).strip()
            summary.append(f"- {check}: {len(group)} seeds, opened {url}")
        created += 1

    text = f"### ruin-sim on {args.engine}\n\n" + "\n".join(summary) + "\n"
    print(text)
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as f:
            f.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
