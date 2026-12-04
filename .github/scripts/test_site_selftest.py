"""Live proof for the test-site sweep: create one throwaway workers.dev test
site, check it answers, let the sweep delete it, check it is gone. No AI."""
import json, os, re, sys, time, urllib.request, uuid
sys.path.insert(0, os.path.dirname(__file__))
import test_site_sweep as S

tok, acct = os.environ["CLOUDFLARE_API_TOKEN"], os.environ["CLOUDFLARE_ACCOUNT_ID"]
sub = os.environ.get("WORKERS_DEV_SUBDOMAIN", "")
name = f"ts-sonari-selftest{os.environ.get('GITHUB_RUN_ID', uuid.uuid4().hex[:8])}"
base = f"{S.CF}/accounts/{acct}"
boundary = uuid.uuid4().hex
meta = json.dumps({"main_module": "w.mjs", "compatibility_date": "2026-10-01"})
code = 'export default { fetch() { return new Response("test-site ok") } }'
body = (f"--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n{meta}\r\n"
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"w.mjs\"; filename=\"w.mjs\"\r\nContent-Type: application/javascript+module\r\n\r\n{code}\r\n"
        f"--{boundary}--\r\n").encode()
def now(): return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())

def answers(url):
    try:
        # Cloudflare rejects Python's default User-Agent with 403 / error 1010, so send our own.
        req = urllib.request.Request(url, headers={"User-Agent": "sonari-test-site-selftest/1.0"})
        with urllib.request.urlopen(req, timeout=5) as r:
            body = r.read()
            return body == b"test-site ok", f"{r.status} {body[:80]!r}"
    except Exception as e:
        return False, repr(e)[:160]

# The account's real workers.dev subdomain comes from Cloudflare; the repo variable is only a fallback.
c, b = S.http("GET", f"{base}/workers/subdomain", tok)
sub = ((b or {}).get("result") or {}).get("subdomain") or sub
assert sub, f"no workers.dev subdomain: API {c}, WORKERS_DEV_SUBDOMAIN unset"
url = f"https://{name}.{sub}.workers.dev/"
# Remove throwaways an earlier failed self-test may have left behind.
for w in S.Cloudflare(tok, acct).get_all("workers/scripts"):
    if re.fullmatch(r"ts-sonari-selftest(?:[0-9]+|[0-9a-f]{8})", w["id"]) and w["id"] != name:
        c, _ = S.http("DELETE", f"{base}/workers/scripts/{w['id']}?force=true", tok)
        print(f"{now()} removed earlier self-test leftover {w['id']} ({c})")
try:
    c, b = S.http("PUT", f"{base}/workers/scripts/{name}", tok, body, f"multipart/form-data; boundary={boundary}")
    assert c == 200, f"create worker: {c} {str(b)[:300]}"
    print(f"{now()} uploaded worker {name}")
    c, b = S.http("POST", f"{base}/workers/scripts/{name}/subdomain", tok, {"enabled": True, "previews_enabled": False})
    assert c == 200, f"enable workers.dev: {c} {str(b)[:300]}"
    last = ""
    end = time.time() + 240  # a new workers.dev address can take a few minutes to go live
    while time.time() < end:
        ok, last = answers(url)
        if ok:
            print(f"{now()} created and reached {url}"); break
        time.sleep(5)
    else:
        raise SystemExit(f"{now()} test site never answered at {url} (last: {last})")
    rc = S.main(["--project", "sonari", "--apply", "--no-databases", "--only", name, "--max-hours", "0"])
    assert rc == 0, f"sweep rc {rc}"
    c, _ = S.http("GET", f"{base}/workers/scripts/{name}/settings", tok)
    assert c == 404, f"worker still there after sweep: {c}"
    print(f"{now()} sweep deleted worker {name} (settings now 404)")
    end = time.time() + 240
    while time.time() < end:
        ok, last = answers(url)
        if not ok:
            break
        time.sleep(5)
    else:
        raise SystemExit(f"{url} still answers after delete")
    print(f"{now()} {url} no longer answers ({last})")
finally:
    c, b = S.http("DELETE", f"{base}/workers/scripts/{name}?force=true", tok)  # never leave the throwaway behind
    if c not in (200, 404):  # 404 = the sweep already deleted it
        print(f"::error::{now()} cleanup DELETE of {name} failed: {c} {str(b)[:200]}; the hourly sweep removes it within 24 h")
        raise SystemExit(1)
print(f"{now()} SELFTEST PASS: sweep deleted {name}; its workers.dev address no longer answers")
