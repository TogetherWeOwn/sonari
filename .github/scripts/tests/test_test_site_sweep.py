import datetime as dt, io, contextlib, json, unittest
from unittest.mock import Mock, call, patch
import sys, pathlib
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
import test_site_sweep as S

NOW = dt.datetime(2026, 12, 4, 15, 0, tzinfo=dt.timezone.utc)
def iso(h): return (NOW - dt.timedelta(hours=h)).strftime("%Y-%m-%dT%H:%M:%S.123456789Z")

class FakeCF:
    def __init__(self, scripts=(), r2=(), domains=(), r2_full=(), kv=(), kv_seen=None, queues=(), propagate=True):
        self.kv_marks = dict(kv_seen or {})
        self.data = {"workers/scripts": list(scripts), "r2/buckets": list(r2),
                     "queues": list(queues), "storage/kv/namespaces": list(kv), "workers/domains": list(domains)}
        self.deleted, self.r2_full, self.propagate = [], set(r2_full), propagate
        self.bindings, self.patched, self.failures = {}, [], set()
        self.http = lambda *a, **k: (200, {})
    def get_all(self, path, key=None): return self.data.get(path, [])
    def read(self, path):
        if path.startswith("queues/"):
            return next((queue for queue in self.data["queues"] if queue["queue_id"] == path.split("/")[1]), None)
        return {"bindings": self.bindings.get(path.split("/")[2], [])}
    def patch_bindings(self, path, bindings):
        self.patched.append((path, bindings, list(self.deleted)))
        for queue in self.data["queues"]:
            queue.pop("producers", None)
    def kv_seen(self, ns_id, now, *, mark=False):
        return self.kv_marks.setdefault(ns_id, now) if mark else self.kv_marks.get(ns_id)
    def delete(self, path):
        self.deleted.append(path)
        if path in self.failures:
            return False, 403, {}
        if "/consumers/" in path:
            queue_path, consumer_id = path.rsplit("/consumers/", 1)
            queue = self.read(queue_path)
            queue["consumers"] = [entry for entry in queue["consumers"] if entry["consumer_id"] != consumer_id]
        if path.startswith("r2/buckets/") and path.split("/")[-1] in self.r2_full:
            return False, 409, {}
        if "/objects/" in path:
            bucket = path.split("/objects/")[0]
            self.r2_full.remove(bucket.split("/")[-1])
        elif self.propagate:
            for collection, field in (("workers/scripts", "id"), ("r2/buckets", "name"),
                                      ("queues", "queue_id"), ("storage/kv/namespaces", "id")):
                if path.startswith(collection + "/"):
                    self.data[collection] = [entry for entry in self.data[collection]
                                             if entry[field] != path.split("/")[-1].split("?")[0]]
                    break
        return True, 200, {}

def run(cf, *args, prs=None):
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        rc = S.main(["--project", "sonari", *args], cf=cf, now=NOW, pr_lookup=lambda n: (prs or {}).get(n, "open"))
    return rc, out.getvalue()

class T(unittest.TestCase):
    def test_merged_pr_site_deleted_with_all_resources(self):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr42-api", "created_on": iso(1), "modified_on": iso(1)}],
                    r2=[{"name": "ts-sonari-pr42-files", "creation_date": iso(1)}])
        rc, out = run(cf, "--apply", prs={42: "merged"})
        self.assertEqual(rc, 0)
        self.assertEqual(cf.deleted, ["workers/scripts/ts-sonari-pr42-api?force=true", "r2/buckets/ts-sonari-pr42-files"])
    def test_merged_pr_deletes_every_resource_type_in_order(self):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr6-api", "created_on": iso(1), "modified_on": iso(1)}],
                    r2=[{"name": "ts-sonari-pr6-files", "creation_date": iso(1)}],
                    queues=[{"queue_name": "ts-sonari-pr6-jobs", "queue_id": "q6", "created_on": iso(1), "modified_on": iso(1)},
                            {"queue_name": "sonari-jobs", "queue_id": "qreal", "created_on": iso(900)}],
                    kv=[{"title": "ts-sonari-pr6-kv", "id": "k6"}])
        rc, out = run(cf, "--apply", prs={6: "merged"})
        self.assertEqual(rc, 0)
        self.assertEqual(cf.deleted, ["workers/scripts/ts-sonari-pr6-api?force=true", "queues/q6",
                                      "storage/kv/namespaces/k6", "r2/buckets/ts-sonari-pr6-files"])
    def test_queue_only_site_deleted_when_old(self):
        cf = FakeCF(queues=[{"queue_name": "ts-sonari-load-jobs", "queue_id": "q1", "created_on": iso(80), "modified_on": iso(80)}])
        run(cf, "--apply")
        self.assertEqual(cf.deleted, ["queues/q1"])
    def test_every_workflow_sweep_command_parses(self):
        root = pathlib.Path(__file__).resolve().parents[3]
        commands = [line.split("test_site_sweep.py", 1)[1].split("|")[0].split()
                    for workflow in sorted((root / ".github/workflows").glob("*.yml"))
                    for line in workflow.read_text().splitlines() if "scripts/test_site_sweep.py" in line]
        self.assertTrue(commands)
        for argv in commands:
            with self.subTest(argv=argv):
                argv = [arg.replace('"$TEST_SITE_KEY"', "pr1") for arg in argv]
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(S.main(argv, cf=FakeCF(), now=NOW, pr_lookup=lambda n: "open"), 0)
    def test_open_recent_pr_kept(self):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr7-api", "created_on": iso(2), "modified_on": iso(1)}])
        rc, out = run(cf, "--apply")
        self.assertEqual(cf.deleted, []); self.assertIn("keep", out)
    def test_idle_and_too_old_deleted(self):
        cf = FakeCF(scripts=[{"id": "ts-sonari-invite-api", "created_on": iso(30), "modified_on": iso(25)},
                             {"id": "ts-sonari-pr9-api", "created_on": iso(25), "modified_on": iso(1)}])
        run(cf, "--apply")
        self.assertEqual(sorted(cf.deleted), ["workers/scripts/ts-sonari-invite-api?force=true", "workers/scripts/ts-sonari-pr9-api?force=true"])
    def test_dry_run_deletes_nothing(self):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr1-api", "created_on": iso(1), "modified_on": iso(1)}],
                    kv=[{"title": "ts-sonari-orphan-credentials", "id": "k1"}])
        cf.data["workers/scripts/ts-sonari-pr1-api/secrets"] = [{"name": "TOKEN", "text": "fixture-value"}]
        rc, out = run(cf, prs={1: "closed"})
        self.assertEqual(cf.deleted, []); self.assertIn("would delete worker ts-sonari-pr1-api", out)
        self.assertEqual(cf.kv_marks, {})
        self.assertIn('Worker secrets ["TOKEN"]', out)
        self.assertNotIn("fixture-value", out)
    def test_other_projects_and_real_staging_untouched(self):
        cf = FakeCF(scripts=[{"id": "catalog-api", "created_on": iso(500), "modified_on": iso(500)},
                             {"id": "catalog-api-staging", "created_on": iso(500), "modified_on": iso(500)},
                             {"id": "ts-nntune-pr1-api", "created_on": iso(500), "modified_on": iso(500)}])
        run(cf, "--apply"); self.assertEqual(cf.deleted, [])
    def test_custom_domain_on_test_site_is_red(self):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr3-api", "created_on": iso(1), "modified_on": iso(1)}],
                    domains=[{"id": "d1", "service": "ts-sonari-pr3-api", "hostname": "x.pyr8zdl.com"}])
        with self.assertRaisesRegex(RuntimeError, "custom domain"):
            run(cf, "--apply")
        self.assertEqual(cf.deleted, [])
    def test_protected_live_binding_blocks_cleanup(self):
        cf = FakeCF(kv=[{"title": "ts-sonari-pr5-credentials", "id": "k5"}])
        cf.bindings["catalog-api-staging"] = [{"type": "kv_namespace", "name": "CREDENTIALS", "namespace_id": "k5"}]
        with self.assertRaisesRegex(RuntimeError, "protected kv"):
            run(cf, "--apply", prs={5: "merged"})
        self.assertEqual(cf.deleted, [])
    def test_protected_worker_references_prevent_forced_delete(self):
        worker = "ts-sonari-pr5-api"
        for binding in ({"type": "service", "service": worker},
                        {"type": "durable_object_namespace", "script_name": worker}):
            with self.subTest(binding=binding):
                cf = FakeCF(scripts=[{"id": worker, "created_on": iso(25)}])
                cf.bindings["catalog-api"] = [binding]
                with self.assertRaisesRegex(RuntimeError, "protected worker"):
                    run(cf, "--apply")
                self.assertEqual(cf.deleted, [])
    def test_worker_with_an_ordinary_route_blocks_cleanup(self):
        worker = "ts-sonari-pr5-api"
        cf = FakeCF(scripts=[{"id": worker, "created_on": iso(25)}])
        cf.data[f"workers/scripts/{worker}/routes"] = [{"pattern": "example.com/*"}]
        with self.assertRaisesRegex(RuntimeError, "Worker route"):
            run(cf, "--apply")
        self.assertEqual(cf.deleted, [])
    def test_confirmed_missing_pr_site_deleted(self):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr5-api", "created_on": iso(1)}])
        rc, out = run(cf, "--apply", prs={5: "missing"})
        self.assertEqual(rc, 0)
        self.assertIn("deleted worker ts-sonari-pr5-api", out)
    def test_full_bucket_is_emptied_and_absence_verified(self):
        cf = FakeCF(r2=[{"name": "ts-sonari-pr5-files", "creation_date": iso(1)}], r2_full={"ts-sonari-pr5-files"})
        bucket_path = "r2/buckets/ts-sonari-pr5-files"
        cf.data[f"{bucket_path}/objects"] = [{"key": "jobs/file"}]
        rc, out = run(cf, "--apply", prs={5: "merged"})
        self.assertEqual(rc, 0)
        self.assertEqual(cf.deleted, [bucket_path, f"{bucket_path}/objects/jobs%2Ffile", bucket_path])
        self.assertIn("0 test resources remaining, 0 due", out)
    @patch.object(S.time, "sleep")
    def test_bucket_delete_retries_until_emptying_propagates(self, sleep):
        cf = FakeCF(r2=[{"name": "ts-sonari-pr5-files", "creation_date": iso(1)}], r2_full={"ts-sonari-pr5-files"})
        bucket_path = "r2/buckets/ts-sonari-pr5-files"
        cf.data[f"{bucket_path}/objects"] = []
        delete = cf.delete
        def settle(path):
            if path == bucket_path and len([p for p in cf.deleted if p == bucket_path]) == 2:
                cf.r2_full.discard("ts-sonari-pr5-files")
            return delete(path)
        cf.delete = settle
        rc, out = run(cf, "--apply", "--delete-key", "pr5")
        self.assertEqual(rc, 0)
        self.assertEqual(cf.deleted, [bucket_path] * 3)
        self.assertEqual(sleep.call_args_list, [call(0), call(2)])
    def test_only_limits_scope(self):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr1-api", "created_on": iso(1), "modified_on": iso(1)},
                             {"id": "ts-sonari-pr2-api", "created_on": iso(1), "modified_on": iso(1)}])
        run(cf, "--apply", "--only", "ts-sonari-pr1", prs={1: "closed", 2: "closed"})
        self.assertEqual(cf.deleted, ["workers/scripts/ts-sonari-pr1-api?force=true"])

class KV(unittest.TestCase):
    def test_kv_only_site_marked_then_deleted_when_old(self):
        cf = FakeCF(kv=[{"title": "ts-sonari-cache-kv", "id": "k1"}])
        rc, out = run(cf, "--apply")
        self.assertEqual(cf.deleted, []); self.assertIn("k1", cf.kv_marks)
        cf.kv_marks["k1"] = NOW - dt.timedelta(hours=73)
        run(cf, "--apply")
        self.assertEqual(cf.deleted, ["storage/kv/namespaces/k1"])
    def test_kv_of_merged_pr_deleted_with_worker(self):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr4-api", "created_on": iso(1), "modified_on": iso(1)}],
                    kv=[{"title": "ts-sonari-pr4-kv", "id": "k4"}])
        run(cf, "--apply", prs={4: "merged"})
        self.assertEqual(cf.deleted, ["workers/scripts/ts-sonari-pr4-api?force=true", "storage/kv/namespaces/k4"])
    def test_kv_of_other_project_untouched(self):
        cf = FakeCF(kv=[{"title": "sonari-credentials", "id": "k9"}, {"title": "ts-nntunev2-pr1-kv", "id": "k8"}])
        run(cf, "--apply"); self.assertEqual(cf.deleted, []); self.assertEqual(cf.kv_marks, {})
    def test_real_kv_marker_roundtrip(self):
        store = {}
        def http(m, url, tok, body=None, ctype=None):
            if m == "PUT": store[url] = json.loads(body); return 200, {}
            return (200, store[url]) if url in store else (404, {})
        cf = S.Cloudflare("t", "a", http=http)
        self.assertIsNone(cf.kv_seen("n1", NOW))
        first = cf.kv_seen("n1", NOW, mark=True)
        self.assertEqual(cf.kv_seen("n1", NOW + dt.timedelta(hours=5)), first)

class ImmediateDelete(unittest.TestCase):
    @patch.object(S.time, "sleep")
    def test_delete_uses_exact_key_and_reads_back(self, sleep):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr1-api"}, {"id": "ts-sonari-pr10-api"}],
                    kv=[{"title": "ts-sonari-pr1-credentials", "id": "k1"},
                        {"title": "ts-sonari-pr10-credentials", "id": "k10"}], propagate=False)
        rc, out = run(cf, "--apply", "--delete-key", "pr1")
        self.assertEqual(rc, 1)
        self.assertIn("ts-sonari-pr1: 2 resources remaining", out)
        self.assertEqual(cf.deleted, ["workers/scripts/ts-sonari-pr1-api?force=true",
                                      "storage/kv/namespaces/k1"])
        self.assertEqual(cf.kv_marks, {})
        self.assertEqual(sleep.call_args_list, [call(delay) for delay in (2, 4, 8, 16, 30, 30)])

        cf.data["workers/scripts"].pop(0)
        cf.data["storage/kv/namespaces"].pop(0)
        rc, out = run(cf, "--apply", "--delete-key", "pr1")
        self.assertEqual(rc, 0)
        self.assertIn("ts-sonari-pr1: 0 resources remaining", out)

    @patch.object(S.time, "sleep")
    def test_delete_waits_for_inventory_without_deleting_again(self, sleep):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr1-api"}], propagate=False)
        sleep.side_effect = lambda _: cf.data["workers/scripts"].clear()
        rc, out = run(cf, "--apply", "--delete-key", "pr1")
        self.assertEqual(rc, 0)
        self.assertIn("ts-sonari-pr1: 0 resources remaining", out)
        self.assertEqual(cf.deleted, ["workers/scripts/ts-sonari-pr1-api?force=true"])
        sleep.assert_called_once_with(2)

    def test_rejects_resource_names_in_place_of_key(self):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr1-api"}])
        with self.assertRaises(SystemExit):
            run(cf, "--apply", "--delete-key", "pr1-api")
        self.assertEqual(cf.deleted, [])

class QueueCleanup(unittest.TestCase):
    worker = "ts-sonari-pr1-api"
    queue = "ts-sonari-pr1-jobs"
    consumer_path = "queues/q1/consumers/c1"
    worker_path = f"workers/scripts/{worker}?force=true"

    def site(self):
        cf = FakeCF(scripts=[{"id": self.worker, "created_on": iso(1)}],
                    queues=[{"queue_name": self.queue, "queue_id": "q1",
                             "consumers": [{"type": "worker", "script": self.worker, "consumer_id": "c1"}],
                             "producers": [{"type": "worker", "script": self.worker}]}],
                    kv=[{"title": "ts-sonari-pr1-credentials", "id": "k1"}],
                    r2=[{"name": "ts-sonari-pr1-files"}])
        cf.bindings[self.worker] = [
            {"type": "secret_text", "name": "OWNER_API_KEY", "text": "fixture-secret"},
            {"type": "queue", "name": "JOBS", "queue_name": self.queue},
            {"type": "queue", "name": "OTHER", "queue_name": "ts-sonari-pr10-jobs"},
        ]
        return cf

    @patch.object(S.time, "sleep")
    def test_keyed_and_sweep_detach_before_deleting_and_can_retry(self, _sleep):
        for args in ([], ["--delete-key", "pr1"]):
            with self.subTest(args=args):
                cf = self.site()
                _, out = run(cf, "--apply", *args, prs={1: "closed"})
                self.assertIn("detached consumer", out)
                self.assertEqual(cf.patched, [(f"workers/scripts/{self.worker}/settings", [
                    {"type": "inherit", "name": "OWNER_API_KEY"}, {"type": "inherit", "name": "OTHER"},
                ], [self.consumer_path])])
                ordered = [self.worker_path, "queues/q1", "storage/kv/namespaces/k1", "r2/buckets/ts-sonari-pr1-files"]
                self.assertEqual(cf.deleted, [self.consumer_path, *ordered])
                cf.deleted.clear()
                run(cf, "--apply", *args, prs={1: "closed"})
                self.assertEqual(cf.deleted, [])
                self.assertEqual(len(cf.patched), 1)

    def test_failed_detach_or_delete_stops_later_phases(self):
        for failed, expected in ((self.consumer_path, [self.consumer_path]),
                                 (self.worker_path, [self.consumer_path, self.worker_path]),
                                 ("queues/q1", [self.consumer_path, self.worker_path, "queues/q1"])):
            with self.subTest(failed=failed):
                cf = self.site()
                cf.failures.add(failed)
                rc, _ = run(cf, "--apply", prs={1: "closed"})
                self.assertEqual(rc, 1)
                self.assertEqual(cf.deleted, expected)

    def test_foreign_producer_blocks_all_site_changes(self):
        cf = self.site()
        cf.data["queues"][0]["producers"][0]["script"] = "ts-sonari-pr10-api"
        rc, out = run(cf, "--apply", "--delete-key", "pr1")
        self.assertEqual(rc, 1)
        self.assertIn("Unverified producer", out)
        self.assertEqual(cf.deleted, [])
        self.assertEqual(cf.patched, [])

    def test_failed_producer_detach_preserves_site_for_retry(self):
        cf = self.site()
        cf.patch_bindings = Mock(side_effect=RuntimeError("fixture patch failed"))
        rc, out = run(cf, "--apply", prs={1: "closed"})
        self.assertEqual(rc, 1)
        self.assertIn("fixture patch failed", out)
        self.assertEqual(cf.deleted, [self.consumer_path])

    def test_worker_consumer_name_variants(self):
        for field in ("script_name", "service"):
            with self.subTest(field=field):
                cf = self.site()
                consumer = cf.data["queues"][0]["consumers"][0]
                consumer[field] = consumer.pop("script")
                consumer["environment"] = "production"
                rc, _ = run(cf, "--apply", prs={1: "closed"})
                self.assertEqual(rc, 0)
                self.assertEqual(cf.deleted[:2], [self.consumer_path, self.worker_path])

    def test_other_consumer_environment_blocks_cleanup(self):
        cf = self.site()
        consumer = cf.data["queues"][0]["consumers"][0]
        consumer["service"] = consumer.pop("script")
        consumer["environment"] = "staging"
        rc, _ = run(cf, "--apply", prs={1: "closed"})
        self.assertEqual(rc, 1)
        self.assertEqual(cf.deleted, [])

class KVErr(unittest.TestCase):
    def test_read_error_keeps_clock_and_bad_marker_rewritten(self):
        calls = []
        def http(m, url, tok, body=None, ctype=None):
            calls.append(m)
            return (503, {}) if m == "GET" else (200, {})
        self.assertIsNone(S.Cloudflare("t", "a", http=http).kv_seen("n", NOW)); self.assertEqual(calls, ["GET"])
        http2 = lambda m, url, tok, body=None, ctype=None: (200, {"raw": "junk"}) if m == "GET" else (200, {})
        self.assertEqual(S.Cloudflare("t", "a", http=http2).kv_seen("n", NOW, mark=True), NOW)

class P(unittest.TestCase):
    @patch.object(S, "HTTPSConnection")
    def test_a_token_goes_only_to_the_host_it_was_meant_for(self, connect):
        response = connect.return_value.getresponse.return_value
        response.status, response.read.return_value = 302, b""
        self.assertEqual(S.http("GET", f"{S.CF}/accounts/a/queues?page=1", "fixture"), (302, {}))
        connect.assert_called_once_with("api.cloudflare.com", timeout=60)
        connect.return_value.request.assert_called_once_with(
            "GET", "/client/v4/accounts/a/queues?page=1", body=None,
            # GitHub refuses a request without a User-Agent.
            headers={"Authorization": "Bearer fixture", "User-Agent": "sonari-test-site-sweep/1.0"},
        )

    def test_r2_object_paging_honors_explicit_final_page(self):
        http = Mock(side_effect=[
            (200, {"result": [{"key": "first"}], "result_info": {"is_truncated": True, "cursor": "next"}}),
            (200, {"result": [{"key": "last"}], "result_info": {"is_truncated": False, "cursor": "end"}}),
        ])
        cf = S.Cloudflare("t", "a", http=http)
        self.assertEqual(cf.get_all("r2/buckets/test/objects"), [{"key": "first"}, {"key": "last"}])
        self.assertEqual(http.call_count, 2)

    def test_confirms_repository_access_before_treating_pr_as_missing(self):
        http = Mock(side_effect=[(404, {}), (200, [])])
        self.assertEqual(S.pr_state("org/repo", 123, "fixture", http), "missing")
        self.assertIn("pulls?per_page=1", http.call_args.args[1])
        http = Mock(side_effect=[(404, {}), (404, {})])
        with self.assertRaisesRegex(RuntimeError, "Could not verify PR"):
            S.pr_state("org/repo", 123, "fixture", http)

    def test_paging_follows_pages_and_cursor_and_stops_on_repeat(self):
        calls = []
        def http(m, url, tok, body=None, ctype=None):
            calls.append(url)
            if "r2/buckets" in url:
                if "cursor=c1" in url:
                    return 200, {"result": {"buckets": [{"name": "b2"}]}, "result_info": {}}
                return 200, {"result": {"buckets": [{"name": "b1"}]}, "result_info": {"cursor": "c1"}}
            n = int(url.split("page=")[1].split("&")[0])
            if "queues" in url:
                return 200, {"result": [{"name": f"d{i}"} for i in range((n-1)*100, min(n*100, 150))], "result_info": {"total_count": 150}}
            return 200, {"result": [{"id": "same"}] * 100}
        cf = S.Cloudflare("t", "a", http=http)
        self.assertEqual(len(cf.get_all("queues")), 150)
        self.assertEqual([b["name"] for b in cf.get_all("r2/buckets")], ["b1", "b2"])
        self.assertEqual(len(cf.get_all("workers/scripts")), 100)
    def test_keys_never_merge(self):
        p = "ts-sonari-"
        self.assertEqual(S.site_key("ts-sonari-pr1abc-api", p), "ts-sonari-pr1abc")
        self.assertNotEqual(S.site_key("ts-sonari-loginflow-api", p), S.site_key("ts-sonari-loginv2-api", p))
    def test_naive_timestamp_is_utc(self):
        self.assertIsNotNone(S.ts("2026-12-04T10:00:00").tzinfo)
    def test_only_ignores_unrelated_domain_breach(self):
        cf = FakeCF(scripts=[{"id": "ts-sonari-pr1-api", "created_on": iso(1), "modified_on": iso(1)}],
                    domains=[{"id": "d9", "service": "ts-sonari-pr8-api", "hostname": "x.example.com"}])
        rc, out = run(cf, "--apply", "--only", "ts-sonari-pr1", prs={1: "closed"})
        self.assertEqual(rc, 0); self.assertNotIn("workers/domains/d9", cf.deleted)

class StorageLeftovers(unittest.TestCase):
    def site(self, **extra):
        cf = FakeCF(r2=[{"name": "ts-sonari-pr5-files", "creation_date": iso(1)}],
                    r2_full={"ts-sonari-pr5-files"}, **extra)
        cf.data["r2/buckets/ts-sonari-pr5-files/objects"] = []
        return cf

    @patch.object(S.time, "sleep")
    def test_stuck_bucket_fails_by_default(self, sleep):
        rc, out = run(self.site(), "--apply", "--delete-key", "pr5")
        self.assertEqual(rc, 1)
        self.assertNotIn("::warning::", out)

    @patch.object(S.time, "sleep")
    def test_only_private_buckets_left_is_a_warning(self, sleep):
        cf = self.site(scripts=[{"id": "ts-sonari-pr5-api", "created_on": iso(1)}])
        rc, out = run(cf, "--apply", "--allow-storage-leftovers", "--delete-key", "pr5")
        self.assertEqual(rc, 0)
        self.assertIn("deleted worker ts-sonari-pr5-api", out)
        self.assertIn("::warning::ts-sonari-pr5: 1 private bucket(s) left for the daily sweep", out)

    @patch.object(S.time, "sleep")
    def test_leftover_worker_still_fails(self, sleep):
        cf = self.site(scripts=[{"id": "ts-sonari-pr5-api", "created_on": iso(1)}])
        cf.failures.add("workers/scripts/ts-sonari-pr5-api?force=true")
        rc, out = run(cf, "--apply", "--allow-storage-leftovers", "--delete-key", "pr5")
        self.assertEqual(rc, 1)
        self.assertNotIn("::warning::", out)


if __name__ == "__main__":
    unittest.main()
