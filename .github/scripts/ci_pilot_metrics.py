#!/usr/bin/env python3
"""Measure blocking-ci runner time and elapsed time from GitHub Actions."""

import argparse
from collections import defaultdict
from datetime import date, datetime
import json
from statistics import median
import subprocess


def api(endpoint, *, paginate=False):
    args = ["gh", "api", endpoint]
    if paginate:
        args.extend(["--paginate", "--slurp"])
    return json.loads(subprocess.check_output(args))


def seconds(start, end):
    started = datetime.fromisoformat(start.replace("Z", "+00:00"))
    finished = datetime.fromisoformat(end.replace("Z", "+00:00"))
    return max(0, (finished - started).total_seconds())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default="dkropachev/codex")
    parser.add_argument(
        "--since",
        required=True,
        type=date.fromisoformat,
        help="First day of the pilot (YYYY-MM-DD)",
    )
    args = parser.parse_args()
    root = f"repos/{args.repo}/actions"
    pages = api(
        f"{root}/workflows/blocking-ci.yml/runs?event=pull_request"
        f"&status=completed&created=>={args.since}&per_page=100",
        paginate=True,
    )

    samples = defaultdict(list)
    canceled_seconds = 0
    canceled_runs = 0
    for run in (run for page in pages for run in page["workflow_runs"]):
        for attempt in range(1, run["run_attempt"] + 1):
            endpoint = f"{root}/runs/{run['id']}/attempts/{attempt}"
            detail = run if attempt == run["run_attempt"] else api(endpoint)
            if detail["conclusion"] not in {"success", "cancelled"}:
                continue
            job_pages = api(f"{endpoint}/jobs?per_page=100", paginate=True)
            jobs = [
                job
                for page in job_pages
                for job in page["jobs"]
                if job["runner_id"] and job["started_at"] and job["completed_at"]
            ]
            runner_seconds = sum(
                seconds(job["started_at"], job["completed_at"]) for job in jobs
            )
            if detail["conclusion"] == "cancelled":
                canceled_runs += 1
                canceled_seconds += runner_seconds
                continue

            gate = next((job for job in jobs if job["name"] == "CI required"), None)
            if gate is None:
                continue
            completed_steps = {
                step["name"]
                for step in gate["steps"]
                if step["conclusion"] == "success"
            }
            fallback = "Broad Bazel fallback" in completed_steps
            cold = "Cold external-fork run" in completed_steps
            group = {
                (True, True): "Broad fallback, cold external fork",
                (True, False): "Broad fallback",
                (False, True): "Cold external fork",
                (False, False): "Routine code",
            }[fallback, cold]
            if "Run native Bazel tests" not in completed_steps:
                group = "Docs only"
            started = run["created_at"] if attempt == 1 else detail["run_started_at"]
            samples[group].append(
                (runner_seconds, seconds(started, gate["completed_at"]))
            )

    print(
        "| PR run class | Successful attempts | Median runner-minutes | Median elapsed minutes |"
    )
    print("|---|---:|---:|---:|")
    for group, pairs in sorted(samples.items()):
        runner, elapsed = (median(values) / 60 for values in zip(*pairs, strict=True))
        print(f"| {group} | {len(pairs)} | {runner:.1f} | {elapsed:.1f} |")
    print(
        f"\nCanceled attempts: {canceled_runs}, {canceled_seconds / 60:.1f} runner-minutes."
    )


if __name__ == "__main__":
    main()
