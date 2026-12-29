"""Offline simulations. Never access the real Nomad, Docker or GitHub."""
import copy
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("deploy", Path(__file__).with_name("timebot-deploy.py"))
d = importlib.util.module_from_spec(spec)
spec.loader.exec_module(d)
OLD, NEW = "1" * 40, "2" * 40
IMAGE = "ghcr.io/nicarex/timetablebot@sha256:"
CURRENT, NEXT = IMAGE + "a" * 64, IMAGE + "b" * 64


class Simulation(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        for name, value in (("STATE", Path(tmp.name)), ("command", self.command),
                            ("github", self.github), ("ready", self.ready)):
            p = patch.object(d, name, value)
            p.start()
            self.addCleanup(p.stop)
        self.job = {
            "ID": d.JOB, "Namespace": "default", "Stable": True, "Status": "running",
            "Stop": False, "JobModifyIndex": 123, "Version": 7,
            "TaskGroups": [{"Name": "bot", "Count": 1, "Update": {"AutoRevert": True},
                            "Tasks": [{"Name": "bot", "Driver": "docker",
                                       "Config": {"image": CURRENT, "args": ["serve"]}}]}],
        }
        self.calls = []
        self.backup = "success"
        self.run = "success"
        self.deployment = "successful"
        self.digest = NEXT
        self.master = NEW
        self.after_backup = NEW
        self.compare = "ahead"

    def github(self, path):
        if path == "/git/ref/heads/master":
            return {"object": {"sha": self.master}}
        if path.startswith("/actions/workflows/docker.yml/runs?"):
            return {"workflow_runs": [{"event": "push", "head_sha": NEW, "head_branch": "master",
                                       "status": "completed", "conclusion": self.run}]}
        if path == "/releases/tags/sha-" + NEW:
            return {"draft": False, "prerelease": False, "target_commitish": NEW,
                    "tag_name": "sha-" + NEW, "body": NEXT}
        if path == "/git/ref/tags/sha-" + NEW:
            return {"object": {"sha": NEW}}
        if path.startswith(f"/compare/{OLD}...{NEW}?"):
            return {"status": self.compare}
        self.fail(path)

    def ready(self):
        self.calls.append("ready")

    def command(self, *args, data=None, timeout=None):
        if args[:3] == ("nomad", "job", "inspect"):
            return json.dumps({"Job": self.job})
        if args[:3] == ("docker", "image", "inspect"):
            if args[4] == d.REVISION:
                return {CURRENT: OLD, NEXT: NEW}[args[-1]]
            return json.dumps([self.digest])
        if args[:2] == ("docker", "pull"):
            self.assertEqual(args[-1], "ghcr.io/nicarex/timetablebot:sha-" + NEW)
            self.calls.append("pull")
            return ""
        if args == ("systemctl", "start", "timebot-backup.service"):
            self.calls.append("backup")
            self.master = self.after_backup
            return ""
        if args[:2] == ("systemctl", "show"):
            return self.backup
        if args == ("nomad", "job", "run", "-json", "-check-index=123", "-"):
            self.calls.append("run")
            expected = copy.deepcopy(self.job)
            expected["TaskGroups"][0]["Tasks"][0]["Config"]["image"] = NEXT
            self.assertEqual(json.loads(data), expected)
            self.job = expected
            self.job["Version"] += 1
            return ""
        if args[:3] == ("nomad", "job", "deployments"):
            return json.dumps([{"JobVersion": 8, "Status": self.deployment}])
        self.fail(args)

    def test_only_image_changes_and_stable_version_is_idempotent(self):
        d.deploy(True)
        self.assertEqual(self.calls, ["ready", "pull", "backup", "run", "ready"])
        d.deploy(True)
        self.assertEqual(self.calls.count("run"), 1)

    def test_dry_run(self):
        d.deploy(False)
        self.assertEqual(self.calls, ["ready"])
        self.assertFalse((d.STATE / NEW).exists())

    def test_failed_build(self):
        self.run = "failure"
        d.deploy(True)
        self.assertFalse(self.calls)

    def test_refuse_non_fast_forward(self):
        self.compare = "behind"
        with self.assertRaisesRegex(RuntimeError, "fast-forward"):
            d.deploy(True)

    def test_bad_digest(self):
        self.digest = CURRENT
        with self.assertRaisesRegex(RuntimeError, "digest"):
            d.deploy(True)

    def test_backups_required(self):
        self.backup = "failed"
        with self.assertRaisesRegex(RuntimeError, "backup"):
            d.deploy(True)
        self.assertNotIn("run", self.calls)

    def test_master_changed(self):
        self.after_backup = "3" * 40
        with self.assertRaisesRegex(RuntimeError, "advanced"):
            d.deploy(True)
        self.assertNotIn("run", self.calls)

    def test_failed_deployment_then_rollback(self):
        saved = self.job
        self.deployment = "failed"
        with self.assertRaisesRegex(RuntimeError, "not successful"):
            d.deploy(True)
        self.job = saved
        d.deploy(True)
        self.assertEqual(self.calls.count("run"), 1)


if __name__ == "__main__":
    unittest.main()
