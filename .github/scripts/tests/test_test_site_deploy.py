from contextlib import redirect_stdout
import importlib
from copy import deepcopy
import io
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import unittest
from unittest.mock import call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
deploy = importlib.import_module("deploy-worker")
from committed import ROOT, committed_files
from test_test_site_sweep import FakeCF


class TestSiteDeploy(unittest.TestCase):
    def test_rehearsal_allowlist_preserves_existing_credential_policy(self):
        signing_key = "fixture-callback-signing-key-with-unique-bytes"
        rules = {
            "owner": {"max_jobs_in_flight": 2},
            "rehearsal-client": {
                "key_sha256": "a" * 64, "scopes": ["catalog", "download"],
                "callback_urls": ["https://work.example/callback"], "callback_signing_key": signing_key,
            },
        }
        _, base = deploy.rehearsal_endpoint("ts-sonari-rehearsalprod", "5150")
        callback = f"{base}/callback"
        raw = json.dumps(rules).encode()
        result = deploy.rehearsal_policy(raw, "rehearsal-client", callback, signing_key)
        rules["rehearsal-client"]["callback_urls"].append(callback)
        self.assertEqual(json.loads(result), rules)
        self.assertEqual(deploy.rehearsal_policy(result, "rehearsal-client", callback, signing_key), result)
        with self.assertRaises(ValueError):
            deploy.rehearsal_policy(raw, "rehearsal-client", callback, "different-signing-key")
        with self.assertRaises(ValueError):
            deploy.rehearsal_policy(raw, "missing-client", callback, signing_key)

    @patch.dict(os.environ, {"CLOUDFLARE_API_TOKEN": "fake", "CLOUDFLARE_ACCOUNT_ID": "account"})
    @patch.object(deploy, "Cloudflare")
    def test_rehearsal_cleanup_deletes_only_the_rehearsal_site(self, cloudflare):
        cloudflare.return_value = cf = FakeCF(scripts=[
            {"id": "ts-sonari-rehearsalprod-rehearsal", "created_on": "2026-12-01T00:00:00Z"},
            {"id": "ts-sonari-pr1-api", "created_on": "2026-12-01T00:00:00Z"},
        ])
        argv = ["deploy-worker.py", "rehearsal-cleanup", "production"]
        with patch.object(sys, "argv", argv), redirect_stdout(io.StringIO()), self.assertRaises(SystemExit) as done:
            deploy.main()
        self.assertEqual(done.exception.code, 0)
        self.assertEqual(cf.deleted, ["workers/scripts/ts-sonari-rehearsalprod-rehearsal?force=true"])

    @patch.dict(os.environ, {"OWNER_API_KEY": "configured-owner", "QOBUZ_APP_SECRET": "configured-app"})
    def test_load_credentials_are_generated_or_synthetic(self):
        keys, fixture = deploy.fixture_keys()
        other_keys, _ = deploy.fixture_keys()
        self.assertEqual(len(set(keys + other_keys)), 6)
        self.assertEqual(fixture["OWNER_API_KEY"], keys[0])
        self.assertEqual(fixture["QOBUZ_APP_SECRET"], "fixture-app")
        self.assertEqual(fixture["QOBUZ_USER_AUTH_TOKEN"], "fixture-user")
        self.assertNotIn("UPSTREAM_USER_AUTH_TOKEN", fixture)
        self.assertEqual({name: policy["max_jobs_in_flight"]
                          for name, policy in json.loads(fixture["KEY_POLICIES"]).items()},
                         {"owner": 2, "load-a": 1, "load-b": 1})

    @patch.object(deploy, "request")
    def test_canary_smoke_requires_every_check_and_the_deployed_commit(self, request):
        sha = "a" * 40
        report = {
            "ok": True,
            "version": sha,
            "checks": [{"name": name, "ok": True} for name in sorted(deploy.CANARY_CHECKS)],
        }
        request.return_value = (200, report)
        deploy.smoke_canary("https://example.test", "owner", sha)
        request.assert_called_once_with("https://example.test", "/v1/ops/smoke-canary", "owner", method="POST")
        with self.assertRaisesRegex(SystemExit, "Smoke canary failed"):
            deploy.smoke_canary("https://example.test", "owner", "b" * 40)
        report["checks"].pop()
        with self.assertRaisesRegex(SystemExit, "checks missing or failed"):
            deploy.smoke_canary("https://example.test", "owner", sha)

    @patch.object(deploy, "request")
    def test_canary_http_failure_reports_code_and_request_id(self, request):
        request.return_value = (503, {"error": {
            "code": "canary_response_mismatch",
            "request_id": "canary-ray",
        }})
        with self.assertRaisesRegex(SystemExit, "error=canary_response_mismatch, request_id=canary-ray"):
            deploy.smoke_canary("https://example.test", "owner", "a" * 40)
        for unusable in ("text from the server", ["canary-ray"]):
            request.return_value = 503, {"error": {"code": unusable, "request_id": unusable}}
            with self.assertRaisesRegex(SystemExit, "error=unknown, request_id=missing"):
                deploy.smoke_canary("https://example.test", "owner", "a" * 40)

    @patch.object(deploy.subprocess, "run")
    def test_pqc_report_warns_but_never_fails_a_live_deploy(self, run):
        classic = "PQC live: CLASSIC-ONLY Worker fetch kex=X25519 tls=TLSv1.3"
        unfinished = "::warning::PQC check did not finish"
        for outcome, line in (
            (subprocess.CompletedProcess([], 1, stdout=f"{classic}\n"), f"::warning::{classic}"),
            (subprocess.CompletedProcess([], 1, stdout="owner-key-sentinel\n"), unfinished),
            (subprocess.TimeoutExpired("pqc_check.py", 90), unfinished),
        ):
            run.side_effect = [outcome]
            with self.subTest(outcome=outcome), redirect_stdout(io.StringIO()) as log:
                deploy.report_pqc("https://example.test", "owner-key-sentinel")
                self.assertEqual(log.getvalue(), line + "\n")

    def test_lifecycle_readback_checks_every_rule_regardless_of_order(self):
        actual = deepcopy(deploy.LIFECYCLE)
        actual["rules"].reverse()
        deploy.verify_lifecycle("downloads", deploy.LIFECYCLE, actual)

        actual["rules"][-1]["deleteObjectsTransition"]["condition"]["maxAge"] = 1
        with self.assertRaisesRegex(SystemExit, "lifecycle readback differs"):
            deploy.verify_lifecycle("downloads", deploy.LIFECYCLE, actual)

    def test_download_lifecycle_expires_every_key_the_worker_writes_except_retained_audio(self):
        keys = {
            key
            for path in committed_files()
            if path.startswith(("crates/core/src/", "workers/api/src/"))
            and path.endswith(".rs") and not path.endswith("/tests.rs")
            for key in re.findall(r'format!\(\s*"([a-z][a-z0-9_-]*/[^"{]*)', (ROOT / path).read_text())
        }
        self.assertIn("audio/v1/", keys)

        def ages(transition, key):
            return [
                rule[transition]["condition"]["maxAge"] for rule in deploy.LIFECYCLE["rules"]
                if transition in rule and key.startswith(rule["conditions"]["prefix"])
            ]

        for key in sorted(keys):
            with self.subTest(key=key):
                self.assertTrue(ages("abortMultipartUploadsTransition", key), "abandoned uploads are never aborted")
                expiry = ages("deleteObjectsTransition", key)
                if key.startswith("audio/"):
                    self.assertEqual(expiry, [], "retained audio must never expire")
                else:
                    self.assertTrue(expiry, "no lifecycle rule expires these objects")

        ledger = (ROOT / "workers/api/src/jobs/ledger.rs").read_text()
        retention = re.search(r"const RETENTION_MS: u64 = ([\d_ *]+);", ledger)
        self.assertIsNotNone(retention, "RETENTION_MS is no longer a product of integer literals")
        retention_ms = math.prod(int(factor.replace("_", "")) for factor in retention[1].split("*"))
        self.assertEqual([age * 1000 for age in ages("deleteObjectsTransition", "jobs/")], [retention_ms],
                         "job records must live exactly as long as their files")

    @patch.dict(os.environ, {
        "GITHUB_SHA": "c" * 40, "TEST_SITE_SHA": "a" * 40, "CREDENTIALS_KV_ID": "b" * 32,
    })
    def test_sites_are_isolated_from_each_other_and_main_staging(self):
        first = deploy.worker_config(True, "pr42")
        second = deploy.worker_config(True, "row42")
        staging = deploy.worker_config(True)
        for config, prefix in ((first, "ts-sonari-pr42"), (second, "ts-sonari-row42")):
            self.assertEqual(config["name"], f"{prefix}-api")
            self.assertEqual(config["routes"], [])
            self.assertTrue(config["workers_dev"])
            self.assertFalse(config["preview_urls"])
            self.assertIn("global_fetch_strictly_public", config["compatibility_flags"])
            self.assertNotIn("triggers", config)
            self.assertNotIn("analytics_engine_datasets", config)
            self.assertNotIn("id", config["kv_namespaces"][0])
            self.assertEqual(config["r2_buckets"][0]["bucket_name"], f"{prefix}-downloads")
            self.assertEqual(config["queues"]["producers"][0]["queue"], f"{prefix}-jobs")
            self.assertEqual(config["queues"]["consumers"][0]["queue"], f"{prefix}-jobs")
            self.assertEqual(config["queues"]["consumers"][0]["dead_letter_queue"], f"{prefix}-jobs-dead")
            self.assertEqual(config["queues"]["consumers"][0]["max_concurrency"], 1)
            self.assertEqual(config["queues"]["producers"][1]["binding"], "JOBS_COPY")
            self.assertEqual(config["queues"]["producers"][1]["queue"], f"{prefix}-jobs-copy")
            self.assertEqual(config["queues"]["consumers"][1]["queue"], f"{prefix}-jobs-copy")
            self.assertEqual(config["queues"]["consumers"][1]["dead_letter_queue"], f"{prefix}-jobs-dead")
            self.assertGreater(config["queues"]["consumers"][1]["max_concurrency"], 1)
            self.assertEqual(config["queues"]["producers"][2]["binding"], "JOBS_LIVE")
            self.assertEqual(config["queues"]["producers"][2]["queue"], f"{prefix}-jobs-live")
            self.assertEqual(config["queues"]["consumers"][2]["queue"], f"{prefix}-jobs-live")
            self.assertEqual(config["queues"]["consumers"][2]["dead_letter_queue"], f"{prefix}-jobs-dead")
            self.assertEqual(config["queues"]["consumers"][2]["max_concurrency"], 1)
            self.assertEqual(config["queues"]["producers"][3]["binding"], "JOBS_LIVE_2")
            self.assertEqual(config["queues"]["producers"][3]["queue"], f"{prefix}-jobs-live-2")
            self.assertEqual(config["queues"]["consumers"][3]["queue"], f"{prefix}-jobs-live-2")
            self.assertEqual(config["queues"]["consumers"][3]["max_concurrency"], 1)
            self.assertEqual(config["vars"]["QOBUZ_MAX_CONCURRENCY"], "1")
            self.assertEqual(config["vars"]["DEPLOY_COMMIT"], "a" * 40)

        self.assertNotIn("analytics_engine_datasets", staging)
        self.assertEqual(staging["kv_namespaces"][0]["id"], "b" * 32)
        self.assertIn("global_fetch_strictly_public", staging["compatibility_flags"])
        self.assertEqual(staging["vars"]["DEPLOY_COMMIT"], "c" * 40)
        self.assertEqual(staging["vars"]["QOBUZ_MAX_CONCURRENCY"], "1")
        self.assertEqual(staging["queues"]["consumers"][0]["max_concurrency"], 1)
        self.assertEqual(staging["queues"]["consumers"][0]["dead_letter_queue"],
                         "catalog-api-jobs-staging-dead")
        self.assertEqual(len({config["ratelimits"][0]["namespace_id"] for config in (first, second, staging)}), 3)

    @patch.dict(os.environ, {
        "GITHUB_SHA": "c" * 40, "CREDENTIALS_KV_ID": "b" * 32,
        "PRODUCTION_HOSTNAME": "catalog-api.pyr8zdl.com",
        "CLOUDFLARE_API_TOKEN": "fake", "CLOUDFLARE_ACCOUNT_ID": "account",
    })
    @patch.object(deploy, "Cloudflare")
    @patch.object(deploy.time, "sleep")
    def test_production_reads_back_the_binding_and_the_exact_queue_consumer(self, sleep, cloudflare):
        config = deploy.worker_config(False)
        name = config["queues"]["consumers"][0]["queue"]
        copy = config["queues"]["consumers"][1]
        live = config["queues"]["consumers"][2]
        live_2 = config["queues"]["consumers"][3]
        binding = {"type": "plain_text", "name": "QOBUZ_MAX_CONCURRENCY", "text": "1"}
        queue = {"queue_id": "id", "queue_name": name}
        reader = {
            "type": "worker", "script_name": config["name"], "settings": {"max_concurrency": 1},
        }
        copy_queue = {"queue_id": "copy", "queue_name": copy["queue"]}
        copy_reader = {
            "type": "worker", "script_name": config["name"],
            "settings": {"max_concurrency": copy["max_concurrency"]},
        }
        live_queue = {"queue_id": "live", "queue_name": live["queue"]}
        live_reader = {
            "type": "worker", "script_name": config["name"],
            "settings": {"max_concurrency": live["max_concurrency"]},
        }
        live_2_queue = {"queue_id": "live2", "queue_name": live_2["queue"]}
        live_2_reader = {
            "type": "worker", "script_name": config["name"],
            "settings": {"max_concurrency": live_2["max_concurrency"]},
        }
        cf = cloudflare.return_value
        cf.get_all.return_value = [queue, copy_queue, live_queue, live_2_queue]
        cf.read.side_effect = lambda path: (
            {**queue, "consumers": [reader]} if path == "queues/id"
            else {**copy_queue, "consumers": [copy_reader]} if path == "queues/copy"
            else {**live_queue, "consumers": [live_reader]} if path == "queues/live"
            else {**live_2_queue, "consumers": [live_2_reader]} if path == "queues/live2"
            else {"bindings": [binding]}
        )
        deploy.verify_transfer_concurrency(config)
        copy_reader["settings"]["max_concurrency"] = 1
        with self.assertRaisesRegex(SystemExit, "Queue concurrency readback differs"):
            deploy.verify_transfer_concurrency(config)
        copy_reader["settings"]["max_concurrency"] = copy["max_concurrency"]
        sleep.reset_mock()
        reader["settings"]["max_concurrency"] = 4
        with self.assertRaisesRegex(SystemExit, "Queue concurrency readback differs"):
            deploy.verify_transfer_concurrency(config)
        binding["text"] = "4"
        with self.assertRaisesRegex(SystemExit, "Worker transfer concurrency readback differs"):
            deploy.verify_transfer_concurrency(config)
        self.assertEqual(sleep.call_args_list, [call(delay) for delay in (2, 4, 8, 16, 30, 30)] * 2)

    @patch.dict(os.environ, {
        "GITHUB_SHA": "c" * 40, "CREDENTIALS_KV_ID": "b" * 32,
        "PRODUCTION_HOSTNAME": "catalog-api.pyr8zdl.com",
    })
    def test_production_callbacks_use_public_fetch_routing(self):
        config = deploy.worker_config(False)
        self.assertIn("global_fetch_strictly_public", config["compatibility_flags"])

    @patch.dict(os.environ, {
        "GITHUB_SHA": "c" * 40, "TEST_SITE_SHA": "a" * 40, "CREDENTIALS_KV_ID": "b" * 32,
        "PRODUCTION_HOSTNAME": "catalog-api.pyr8zdl.com", "WORKERS_DEV_SUBDOMAIN": "account",
        "OWNER_API_KEY": "o" * 32, "CLOUDFLARE_API_TOKEN": "fake", "CLOUDFLARE_ACCOUNT_ID": "account",
        "COST_ANALYTICS_TOKEN": "fake",
    })
    @patch.object(deploy, "report_pqc")
    @patch.object(deploy, "smoke_canary")
    @patch.object(deploy, "smoke")
    @patch.object(deploy, "Cloudflare")
    @patch.object(deploy, "cloudflare_write", return_value={})
    @patch.object(deploy, "cloudflare")
    @patch.object(deploy.subprocess, "run")
    def test_production_deploy_uploads_workers_issues_and_survives_live_settings_readback(
        self, run, cloudflare, _write, cloudflare_client, smoke, smoke_canary, report_pqc
    ):
        captured = {}

        def fake_run(cmd, **_kwargs):
            captured["cmd"] = cmd
            captured["config"] = json.loads(Path(cmd[cmd.index("--config") + 1]).read_text())
            return subprocess.CompletedProcess(cmd, 0)

        run.side_effect = fake_run
        queues = (
            ("catalog-api-jobs", 1),
            ("catalog-api-jobs-copy", 3),
            ("catalog-api-jobs-live", 1),
            ("catalog-api-jobs-live-2", 1),
        )
        queue_entries = [{"queue_id": f"q-{i}", "queue_name": name} for i, (name, _) in enumerate(queues)]
        queue_by_path = {
            f"queues/q-{i}": {
                "queue_id": f"q-{i}",
                "queue_name": name,
                "consumers": [{
                    "type": "worker",
                    "script_name": "catalog-api",
                    "settings": {"max_concurrency": concurrency},
                }],
            }
            for i, (name, concurrency) in enumerate(queues)
        }

        def fake_cloudflare(path, **_kwargs):
            if path.startswith("/zones?"):
                return [{"id": "f" * 32}]
            if path.startswith("/zones/") or path.endswith("/routes"):
                return []
            if path.endswith("/settings"):
                return {"bindings": [], "observability": {"enabled": True}}
            if path.endswith("/lifecycle"):
                return deploy.LIFECYCLE
            if path.endswith("/domains/managed"):
                return {"enabled": False}
            if path.endswith("/domains/custom"):
                return {"domains": []}
            if "/r2/buckets/" in path:
                return {}
            if "/queues?" in path:
                return [{"queue_name": name} for name, _ in queues] + [{"queue_name": "catalog-api-jobs-dead"}]
            if path.endswith("/subdomain"):
                return {"enabled": False, "previews_enabled": False}
            if "/workers/domains?" in path:
                return [{"hostname": "catalog-api.pyr8zdl.com", "service": "catalog-api", "previews_enabled": False}]
            raise AssertionError(f"unexpected cloudflare call: {path}")

        cloudflare.side_effect = fake_cloudflare
        live_settings = {
            "bindings": [{"type": "plain_text", "name": "QOBUZ_MAX_CONCURRENCY", "text": "1"}],
        }
        cf = cloudflare_client.return_value
        cf.get_all.return_value = queue_entries

        def cf_read(path):
            if path == "workers/scripts/catalog-api/settings":
                return {**live_settings, "observability": captured["config"]["observability"]}
            return queue_by_path[path]

        cf.read.side_effect = cf_read

        with patch.object(sys, "argv", ["deploy-worker.py", "production"]), redirect_stdout(io.StringIO()):
            deploy.main()

        self.assertEqual(captured["cmd"][:4], ["npx", "--yes", "wrangler@4.170.0", "deploy"])
        expected = {
            "enabled": True,
            "head_sampling_rate": 1,
            "redact_query_string": True,
            "issues": {"enabled": True},
            "logs": {"enabled": True, "invocation_logs": False},
            "traces": {"enabled": True, "head_sampling_rate": 0.05},
        }
        self.assertEqual(captured["config"]["observability"], expected)
        smoke.assert_called_once()
        smoke_canary.assert_called_once()
        report_pqc.assert_called_once()

        for rollback_obs in (
            {k: v for k, v in expected.items() if k != "issues"},
            {**expected, "issues": {"enabled": False}},
        ):
            cf.read.side_effect = lambda path, obs=rollback_obs: (
                {**live_settings, "observability": obs}
                if path == "workers/scripts/catalog-api/settings"
                else queue_by_path[path]
            )
            with redirect_stdout(io.StringIO()):
                deploy.verify_transfer_concurrency(captured["config"])

        self.assertNotIn("issues", deploy.worker_config(True)["observability"])
        self.assertNotIn("issues", deploy.worker_config(True, "pr42")["observability"])

    @patch.dict(os.environ, {
        "GITHUB_SHA": "c" * 40, "CREDENTIALS_KV_ID": "b" * 32,
        "PRODUCTION_HOSTNAME": "catalog-api.pyr8zdl.com", "WORKERS_DEV_SUBDOMAIN": "account",
        "OWNER_API_KEY": "o" * 32, "CLOUDFLARE_API_TOKEN": "fake", "CLOUDFLARE_ACCOUNT_ID": "account",
        "COST_ANALYTICS_TOKEN": "fake",
    })
    @patch.object(deploy, "deploy")
    @patch.object(deploy, "provision")
    @patch.object(deploy, "cloudflare")
    def test_a_stale_production_route_stops_the_deploy_before_the_upload(self, cloudflare, provision, upload):
        cloudflare.side_effect = lambda path, **_: (
            [{"id": "f" * 32}] if path.startswith("/zones?")
            else [{"pattern": "catalog-api.pyr8zdl.com/*"}] if path.startswith("/zones/")
            else []
        )
        argv = ["deploy-worker.py", "production"]
        with patch.object(sys, "argv", argv), self.assertRaises(SystemExit) as stopped:
            deploy.main()
        upload.assert_not_called()
        self.assertIn("ordinary route intercepts", str(stopped.exception))

    @patch.dict(os.environ, {"CLOUDFLARE_API_TOKEN": "fake", "CLOUDFLARE_ACCOUNT_ID": "account"})
    @patch.object(deploy.time, "sleep")
    @patch.object(deploy, "read_transfer_concurrency")
    def test_transient_binding_and_queue_readback_mismatches_settle(self, read, sleep):
        read.side_effect = [
            deploy.ConcurrencyMismatch("Worker mismatch"),
            deploy.ConcurrencyMismatch("Queue mismatch"),
            None,
        ]
        deploy.verify_transfer_concurrency({})
        self.assertEqual(read.call_count, 3)
        self.assertEqual(sleep.call_args_list, [call(2), call(4)])

    @patch.object(deploy.time, "sleep")
    @patch.object(deploy, "request")
    def test_smoke_retries_platform_404_and_522_but_never_repeats_owner_search(self, request, sleep):
        sha = "a" * 40
        url = "https://example.workers.dev"
        request.side_effect = [
            (522, {}),
            (200, {"ok": True, "commit": sha}),
            (404, {}),
            (522, {}),
            (401, {"error": {"code": "unauthorized", "request_id": "test1"}}),
            (200, {"items": [{"id": "test", "title": "Test", "quality": {}}]}),
        ]
        path, count = deploy.smoke_search(url, "owner", sha)
        self.assertEqual(count, 1)
        self.assertEqual(request.call_args_list, [
            call(url, "/health"),
            call(url, "/health"),
            call(url, path, "deploy-smoke-unknown-key"),
            call(url, path, "deploy-smoke-unknown-key"),
            call(url, path, "deploy-smoke-unknown-key"),
            call(url, path, "owner"),
        ])
        self.assertEqual(sleep.call_args_list, [call(10), call(2), call(4)])

        request.side_effect = [
            (200, {"ok": True, "commit": sha}),
            (401, {"error": {"code": "unauthorized", "request_id": "test2"}}),
            (522, {}),
            (200, {"items": [{"id": "test", "title": "Test", "quality": {}}]}),
        ]
        with self.assertRaisesRegex(SystemExit, r"catalog smoke failed \(HTTP 522\)"):
            deploy.smoke_search(url, "owner", sha)

    @patch.object(deploy.time, "sleep")
    @patch.object(deploy, "request")
    def test_smoke_fails_on_persistent_platform_error_without_owner_search(self, request, sleep):
        sha = "a" * 40
        url = "https://example.workers.dev"
        request.side_effect = [(200, {"ok": True, "commit": sha})] + [(522, {})] * 7
        with self.assertRaisesRegex(SystemExit, r"Unknown key smoke failed .*\(HTTP 522\)"):
            deploy.smoke_search(url, "owner", sha)
        self.assertEqual(len(request.call_args_list), 8)
        self.assertTrue(all(probe.args[-1] == "deploy-smoke-unknown-key" for probe in request.call_args_list[1:]))
        self.assertEqual(sleep.call_args_list, [call(delay) for delay in (2, 4, 8, 16, 30, 30)])

    @patch.object(deploy, "smoke_search")
    @patch.object(deploy, "request")
    def test_a_failed_catalog_view_never_prints_the_owner_profile(self, request, search):
        profile = {"id": "owner-account-4471", "display_name": "Owner Name", "plan": "owner-plan"}

        def reply(base_url, path, key=None):
            if path == "/v1/me":
                return 200, profile
            field, kind = next((field, kind) for view, field, kind in deploy.CATALOG_PATHS if view == path)
            return 200, {field: [{"isrc": deploy.ISRC}] if path == deploy.ISRC_PATH else kind()}

        request.side_effect = reply
        with redirect_stdout(io.StringIO()) as log, self.assertRaises(SystemExit) as failed:
            deploy.smoke("https://example.test", "owner", "a" * 40)
        self.assertIn("/v1/me", str(failed.exception))
        for value in profile.values():
            self.assertNotIn(value, str(failed.exception) + log.getvalue())

    @patch.object(deploy.time, "sleep")
    @patch.object(deploy, "request")
    def test_smoke_does_not_retry_an_app_404(self, request, sleep):
        sha = "a" * 40
        request.side_effect = [
            (200, {"ok": True, "commit": sha}),
            (404, {"error": {"code": "not_found", "request_id": "test1"}}),
        ]
        with self.assertRaisesRegex(SystemExit, "Unknown key smoke failed"):
            deploy.smoke_search("https://example.workers.dev", "owner", sha)
        self.assertEqual(request.call_count, 2)
        sleep.assert_not_called()

    @patch.dict(os.environ, {
        "TEST_SITE_SHA": "a" * 40, "CLOUDFLARE_API_TOKEN": "fake", "CLOUDFLARE_ACCOUNT_ID": "account",
    })
    @patch.object(deploy, "cloudflare_write")
    @patch.object(deploy, "Cloudflare")
    def test_kv_reuses_exact_site_match_or_creates_it(self, cloudflare, write):
        config = deploy.worker_config(True, "pr42")
        same = {"title": "ts-sonari-pr42-credentials", "id": "b" * 32}
        other = {"title": "ts-sonari-pr420-credentials", "id": "c" * 32}
        namespaces = cloudflare.return_value.get_all
        namespaces.return_value = [other, same]
        deploy.provision_site_kv(config)
        self.assertEqual(config["kv_namespaces"][0]["id"], same["id"])
        write.assert_not_called()

        namespaces.return_value = [other]
        write.return_value = same
        deploy.provision_site_kv(config)
        write.assert_called_once_with(
            "POST", "/accounts/account/storage/kv/namespaces", {"title": same["title"]}
        )
        self.assertEqual(config["kv_namespaces"][0]["id"], same["id"])

    @patch.dict(os.environ, {"CLOUDFLARE_ACCOUNT_ID": "account"})
    @patch.object(deploy, "cloudflare_write")
    @patch.object(deploy, "cloudflare")
    def test_provision_creates_missing_dead_letter_queue(self, cloudflare, write):
        source = "site-jobs"
        dead_letter = "site-jobs-dead"
        cloudflare.return_value = [{"queue_name": source}]
        deploy.provision({
            "queues": {
                "producers": [{"queue": source}],
                "consumers": [{"queue": source, "dead_letter_queue": dead_letter}],
            }
        })
        write.assert_called_once_with("POST", "/accounts/account/queues", {"queue_name": dead_letter})

    @patch.dict(os.environ, {"CLOUDFLARE_ACCOUNT_ID": "account"})
    @patch.object(deploy, "cloudflare_write")
    @patch.object(deploy, "cloudflare")
    def test_provision_refuses_a_download_bucket_anyone_can_reach(self, cloudflare, write):
        private = {"managed": {"enabled": False}, "custom": {"domains": []}}
        for reachable, error in (({}, None),
                                 ({"managed": {"enabled": True}}, "public r2.dev access"),
                                 ({"custom": {"domains": [{"domain": "files.example"}]}}, "custom domain")):
            with self.subTest(error=error):
                answers = {"lifecycle": deploy.LIFECYCLE, **private, **reachable}
                cloudflare.side_effect = lambda path, **_: answers.get(path.rsplit("/", 1)[1], {})
                if error is None:
                    deploy.provision({"r2_buckets": [{"bucket_name": "downloads"}]})
                    continue
                with self.assertRaisesRegex(SystemExit, error):
                    deploy.provision({"r2_buckets": [{"bucket_name": "downloads"}]})

    @patch.dict(os.environ, {"CLOUDFLARE_ACCOUNT_ID": "account"})
    @patch.object(deploy.time, "sleep")
    @patch.object(deploy, "cloudflare_write")
    @patch.object(deploy, "cloudflare")
    def test_queue_create_retries_server_errors(self, cloudflare, write, sleep):
        config = {"queues": {"producers": [{"queue": "site-jobs"}]}}
        error = deploy.CloudflareServerError("HTTP 500")
        cloudflare.return_value = []
        write.side_effect = [error, None]
        deploy.provision(config)
        self.assertEqual(write.call_count, 2)
        sleep.assert_called_once_with(deploy.PROPAGATION_DELAYS[0])

        write.reset_mock(side_effect=True)
        sleep.reset_mock()
        write.side_effect = [error]
        cloudflare.side_effect = [[], [{"queue_name": "site-jobs"}]]
        deploy.provision(config)
        write.assert_called_once()

        for side_effect, calls in ((SystemExit("HTTP 400"), 1),
                                   (error, len(deploy.PROPAGATION_DELAYS) + 1)):
            with self.subTest(calls=calls):
                write.reset_mock(side_effect=True)
                cloudflare.side_effect = None
                cloudflare.return_value = []
                write.side_effect = side_effect
                with self.assertRaises(SystemExit):
                    deploy.provision(config)
                self.assertEqual(write.call_count, calls)


if __name__ == "__main__":
    unittest.main()
