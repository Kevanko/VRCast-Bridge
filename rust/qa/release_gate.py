"""Validate hosted evidence before drafting the exact packages tested on the RC branch."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib

REPO = "Kevanko/VRCast-Bridge"
BRANCH = "codex/rust-gpui"
ROOT = Path(__file__).resolve().parents[2]
VERSION = tomllib.loads((ROOT / "rust/Cargo.toml").read_text("utf-8"))["package"]["version"]
TAG = "v" + VERSION
NOTES = ROOT / f"docs/releases/{VERSION}.md"
ASSETS = {"VRCast.Bridge.exe", f"VRCast-Bridge-{VERSION}-amd64.deb",
          f"VRCast-Bridge-{VERSION}-x86_64.AppImage"}
CHECKS = {
    "native": {
        "typefaces": [], "reference": [],
        "endurance (dns-windows)": [
            "Verify the bundled Windows SSH helper with two public marker clients",
        ],
        "endurance (dns-video)": [
            "Check public tunnel registration and delivery on a disposable Linux guest",
        ],
        "endurance (formats)": [
            "Repeat media format and handoff checks on an independent VM",
        ],
        "device-helpers (windows-2025)": [], "device-helpers (ubuntu-24.04)": [],
        "native (windows-2025)": [
            "Native tests",
            "Round trip between 0.62.6 and native profiles",
            "Navigate from a blocked port through a full Windows broadcast and restart",
            "Select two newly added links during a Windows broadcast",
            "Exercise narrow logical work areas without changing the Windows display",
            "Decode moving WGC frames on one HLS client across a manual video restart",
            "Decode every frame of a moving window through odd portrait and landscape resizes",
            "Compare Direct3D GPUI and published desktop on a Windows VM",
        ],
        "native (ubuntu-24.04)": [
            "Native tests",
            "Keep the same picture and playhead when pausing a slow encoder",
            "Decode automatic overload protection and manual FPS retry at the same viewer address",
            "Check media timestamps across audio formats and speeds",
            "GPUI mouse and keyboard to real broadcast and back",
            "Select two newly added links during an X11 broadcast",
            "Follow live 1080p rate changes with two browsers and one encoder core",
            "Compare native GPUI against v0.62.6 on isolated X11",
            "Verify automatic public delivery to two clients across 31 minutes on one URL",
        ],
        "windows-release": [
            "Cold install and first launch without saved window state",
            "Compare release 0.62.6 and native on the same hosted Windows desktop",
            "Validate publisher rejection and recovery from interrupted staging",
            "Rehearse native install, failed activation, retry and double-click with a disposable test identity",
        ],
        "endurance (rtsp)": [
            "Stall recovery",
            "Two RTSP viewers and HLS across all profiles",
        ],
        "endurance (relay)": [
            "Simulate independent delayed links and check the decoded stream",
        ],
        "endurance (watch)": [
            "Monitor displayed frames and decoded browser audio over a paced link",
        ],
        "endurance (aac)": [
            "Isolate decoded AAC packet boundaries from delivery",
        ],
        **{f"endurance ({case})": [
            "Stable link and decoded A/V across idle, resume and next item",
        ] for case in (
            "idle-600-480", "idle-1200-480", "idle-1860-720",
            "idle-3600-720", "idle-1860-1080", "idle-3600-1080")},
    },
    "distribution": {
        "source": [], "linux": ["Build native Linux packages"],
        "windows": ["Sign the actual installer", "Verify the exact payloads to be distributed"],
        **{f"windows-upgrade ({version})": [
            "Test the actual signed package through setup and the published update dialog"
        ] for version in ("fresh", "0.61.6", "0.62.6")},
        **{f"linux-upgrade (ubuntu-{version})": [
            "Launch fresh and upgrade the published Debian and AppImage builds on X11"
        ] for version in ("22.04", "24.04")},
    },
}


def require(condition, reason):
    if not condition:
        raise SystemExit(reason)


def api(endpoint):
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{REPO}/{endpoint}"]))


def validate(workflow, run, jobs, sha):
    require(run["head_sha"] == sha and run["head_branch"] == BRANCH, "Unexpected commit or branch")
    require(run["head_repository"]["full_name"] == REPO and run["event"] == "push",
            "Expected a push in this repository")
    require(run["actor"]["login"] == run["triggering_actor"]["login"] == REPO.split("/")[0],
            "Unexpected initiator")
    require(run["path"] == f".github/workflows/{workflow}.yml" and run["conclusion"] == "success",
            f"Missing successful {workflow} run")
    indexed = {job["name"]: job for job in jobs}
    require(len(indexed) == len(jobs), "Ambiguous job names")
    for name, checks in CHECKS[workflow].items():
        job = indexed.get(name, {})
        require(job.get("conclusion") == "success", f"Required job did not pass: {name}")
        passed = {s["name"] for s in job["steps"] if s["conclusion"] == "success"}
        require(set(checks) <= passed, f"Missing {name} steps: {sorted(set(checks)-passed)}")


def metadata():
    require(re.fullmatch(r"0\.[1-9]\d*\.(0|[1-9]\d*)", VERSION), "Not a stable build")
    text = NOTES.read_text("utf-8")
    # Both original launchers show just the first 400 characters of the body.
    summary = text.split("\n\n## ", 1)[0].strip()
    require(bool(summary) and len(summary) <= 400, "The update summary is too long")
    for newline in ("\n", "\r\n"):
        preview = text.replace("\n", newline)[:400].replace("\r\n", "\n").strip()
        require(preview == summary, "The legacy dialog cuts a word or includes partial Markdown")
    return text


def evidence():
    sha = os.environ["GITHUB_SHA"]
    require(os.environ["GITHUB_REPOSITORY"] == REPO and os.environ["GITHUB_REF"] == "refs/heads/main",
            "Only the published repository's default branch may prepare a draft")
    require(api("commits/main")["sha"] == sha, "Main moved")
    require(os.environ["EXPECTED_TAG"] == TAG, "Incorrect version requested")
    for workflow in CHECKS:
        run_id = os.environ[workflow.upper() + "_RUN"]
        require(re.fullmatch(r"[0-9]+", run_id), "Invalid run id")
        path = f"actions/runs/{run_id}"
        run = api(path)
        jobs = api(path + "/jobs?per_page=100")
        require(jobs["total_count"] == len(jobs["jobs"]), "Unexpected pagination")
        validate(workflow, run, jobs["jobs"], sha)
        print(workflow, run["html_url"], sha, flush=True)


def prepare():
    evidence()
    folder = Path(os.environ["RUNNER_TEMP"]) / "verified"
    files = sorted(folder.iterdir())
    require({p.name for p in files} == ASSETS, "Unexpected release files")
    hashes = {}
    for file in files:
        require(file.is_file() and not file.is_symlink() and 1024 < file.stat().st_size < 512 << 20,
                "Invalid package")
        with file.open("rb") as stream:
            hashes[file.name] = "sha256:" + hashlib.file_digest(stream, "sha256").hexdigest()
        print(file.name, file.stat().st_size, hashes[file.name], flush=True)
    require(not any(r["tag_name"] == TAG for r in api("releases?per_page=100")), "Release already exists")
    require(not api(f"git/matching-refs/tags/{TAG}"), "Tag name is already in use")
    require(api("commits/main")["sha"] == os.environ["GITHUB_SHA"], "Main moved before draft")
    subprocess.run(["gh", "release", "create", TAG, "--draft", "--repo", REPO,
                    "--target", os.environ["GITHUB_SHA"], "--title", f"VRCast Bridge {VERSION}",
                    "--notes-file", str(NOTES), *map(str, files)], check=True)
    draft, = [r for r in api("releases?per_page=100") if r["tag_name"] == TAG]
    require(draft["draft"] and not draft["prerelease"] and draft["target_commitish"] == os.environ["GITHUB_SHA"],
            "Unexpected draft metadata")
    require(draft["body"].replace("\r\n", "\n").strip() == metadata().strip(), "Draft notes changed")
    uploaded = draft["assets"]
    require(len(uploaded) == len(files) and all(a["state"] == "uploaded" for a in uploaded),
            "Incomplete draft")
    require({a["name"]: a["digest"] for a in uploaded} == hashes, "Package changed during transfer")
    print("Verified draft", TAG, draft["id"], "pending publication", flush=True)


def self_test():
    # A successful run by itself is insufficient. A skipped comparison, stale
    # run, retry from a different owner or replayed package must not qualify.
    for workflow, steps in CHECKS.items():
        run = dict(head_sha="candidate", head_branch=BRANCH, head_repository=dict(full_name=REPO),
                   actor=dict(login="Kevanko"), triggering_actor=dict(login="Kevanko"), event="push",
                   path=f".github/workflows/{workflow}.yml", conclusion="success")
        jobs = [dict(name=name, conclusion="success",
                     steps=[dict(name=s, conclusion="success") for s in checks]) for name, checks in steps.items()]
        validate(workflow, run, jobs, "candidate")

        def reject(info, records):
            try:
                validate(workflow, info, records, "candidate")
            except SystemExit:
                return
            raise AssertionError("Invalid evidence accepted")

        for bad in [dict(head_sha="old"), dict(event="pull_request"), dict(head_branch="main"),
                    dict(head_repository=dict(full_name="another/fork")), dict(conclusion="cancelled"),
                    dict(triggering_actor=dict(login="other")), dict(path="other.yml")]:
            reject(run | bad, jobs)
        for job in jobs:
            for check in [job, *job["steps"]]:
                check["conclusion"] = "skipped"
                reject(run, jobs)
                check["conclusion"] = "success"
    print("Release gates reject stale, substituted, skipped and incomplete evidence for", TAG)


if __name__ == "__main__":
    metadata()
    mode, = sys.argv[1:]
    {"test": self_test, "check": evidence, "draft": prepare}[mode]()
