#!/usr/bin/python3
"""Pull verified master releases on the Nomad client with the data volume."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import re
import subprocess
import urllib.request

JOB = "timebot-rust"
API = "https://api.github.com/repos/Nicarex/TimetableBot"
STATE = Path("/var/lib/timebot-deploy")
IMAGE = r"ghcr\.io/nicarex/timetablebot@sha256:[a-f0-9]{64}"
REVISION = '{{index .Config.Labels "org.opencontainers.image.revision"}}'


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def command(*args, data=None, timeout=30):
    env = os.environ.copy()
    if args[0] == "nomad" and env.get("NOMAD_TOKEN_FILE"):
        env["NOMAD_TOKEN"] = Path(env["NOMAD_TOKEN_FILE"]).read_text().strip()
    return subprocess.run(args, input=data, text=True, capture_output=True,
                          env=env, timeout=timeout, check=True).stdout.strip()


def github(path):
    headers = {"Accept": "application/vnd.github+json", "User-Agent": "timebot-deploy"}
    if os.getenv("GITHUB_TOKEN_FILE"):
        headers["Authorization"] = "Bearer " + Path(os.environ["GITHUB_TOKEN_FILE"]).read_text().strip()
    req = urllib.request.Request(API + path, headers=headers)
    with urllib.request.urlopen(req, timeout=20) as response:
        return json.load(response)


def revision(image):
    require(re.fullmatch(IMAGE, image), "invalid image digest")
    sha = command("docker", "image", "inspect", "--format", REVISION, image)
    require(re.fullmatch("[a-f0-9]{40}", sha), "image lacks revision")
    return sha


def head():
    sha = github("/git/ref/heads/master")["object"]["sha"]
    require(re.fullmatch("[a-f0-9]{40}", sha), "invalid master revision")
    return sha


def release(sha, old):
    runs = github("/actions/workflows/docker.yml/runs?event=push&branch=master"
                  f"&head_sha={sha}&per_page=1")["workflow_runs"]
    if not runs or runs[0]["conclusion"] != "success":
        return None
    run = runs[0]
    require(run["head_sha"] == sha and run["head_branch"] == "master"
            and run["event"] == "push" and run["status"] == "completed", "unexpected CI run")
    tag = "sha-" + sha
    rel = github("/releases/tags/" + tag)
    require(rel["tag_name"] == tag and not rel["draft"] and not rel["prerelease"]
            and rel["target_commitish"] == sha, "unexpected release")
    image = rel["body"].strip()
    require(re.fullmatch(IMAGE, image), "unexpected release body")
    require(github("/git/ref/tags/" + tag)["object"]["sha"] == sha, "tag moved")
    comparison = github(f"/compare/{old}...{sha}?per_page=1")
    require(comparison["status"] == "ahead", "non-fast-forward deployment blocked")
    return image


def inspect():
    spec = json.loads(command("nomad", "job", "inspect", "-json", JOB))
    job = spec.get("Job", spec)
    require(job["ID"] == JOB and job["Namespace"] == "default"
            and job["Stable"] and job["Status"] == "running" and not job["Stop"]
            and job["JobModifyIndex"] > 0, "job is not stable")
    group, = job["TaskGroups"]
    task, = group["Tasks"]
    require(group["Name"] == "bot" and group["Count"] == 1
            and group["Update"]["AutoRevert"] and task["Name"] == "bot"
            and task["Driver"] == "docker", "unexpected job structure")
    return job, task["Config"]


def ready():
    with urllib.request.urlopen("http://127.0.0.1:18447/ready", timeout=4) as response:
        require(response.status == 200 and response.read(64).strip().isdigit(), "not ready")


def deploy(apply):
    job, config = inspect()
    old = revision(config["image"])
    sha = head()
    if sha == old:
        ready()
        print("current", sha)
        return
    marker = STATE / sha
    if marker.exists():
        print("already attempted", sha)
        return
    image = release(sha, old)
    if not image:
        print("waiting for successful master workflow", sha)
        return
    print("candidate", sha, image, flush=True)
    ready()
    if not apply:
        return
    tag = "ghcr.io/nicarex/timetablebot:sha-" + sha
    command("docker", "pull", tag, timeout=180)
    digests = command("docker", "image", "inspect", "--format", "{{json .RepoDigests}}", tag)
    require(image in json.loads(digests), "GHCR tag and release digest differ")
    require(revision(image) == sha, "image revision mismatch")
    command("systemctl", "start", "timebot-backup.service", timeout=180)
    result = command("systemctl", "show", "-p", "Result", "--value", "timebot-backup.service")
    require(result == "success", "backup failed")
    require(head() == sha, "master advanced during preparation")
    config["image"] = image
    # Keep the attempt even on timeout, auto-revert or a later manual rollback.
    with marker.open("x") as f:
        print(job["Version"], old, image, file=f, flush=True)
        os.fsync(f.fileno())
    command("nomad", "job", "run", "-json", f"-check-index={job['JobModifyIndex']}",
            "-", data=json.dumps(job), timeout=420)
    updated, current = inspect()
    require(updated["Version"] == job["Version"] + 1 and current["image"] == image,
            "deployment rolled back or superseded")
    deployments = json.loads(command("nomad", "job", "deployments", "-json", JOB))
    require(any(d["JobVersion"] == updated["Version"] and d["Status"] == "successful"
                for d in deployments), "deployment not successful")
    ready()
    print("deployed", sha, image)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    STATE.mkdir(mode=0o700, exist_ok=True)
    with (STATE / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        deploy(args.apply)


if __name__ == "__main__":
    main()
