"""Live proof for the test-site sweep: create one throwaway workers.dev test
site, check it answers, let the sweep delete it, check it is gone. No AI."""
from contextlib import closing
from http.client import HTTPSConnection, HTTPException
import json, os, sys, time, uuid
sys.path.insert(0, os.path.dirname(__file__))
import test_site_sweep as S

tok, acct = os.environ["CLOUDFLARE_API_TOKEN"], os.environ["CLOUDFLARE_ACCOUNT_ID"]
sub = os.environ["WORKERS_DEV_SUBDOMAIN"]
name = f"ts-sonari-selftest{os.environ.get('GITHUB_RUN_ID', uuid.uuid4().hex[:8])}"
base = f"{S.CF}/accounts/{acct}"
boundary = uuid.uuid4().hex
meta = json.dumps({"main_module": "w.mjs", "compatibility_date": "2026-10-01"})
code = 'export default { fetch() { return new Response("test-site ok") } }'
body = (f"--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n{meta}\r\n"
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"w.mjs\"; filename=\"w.mjs\"\r\nContent-Type: application/javascript+module\r\n\r\n{code}\r\n"
        f"--{boundary}--\r\n").encode()
host = f"{name}.{sub}.workers.dev"

def answers():
    try:
        with closing(HTTPSConnection(host, timeout=10)) as connection:
            connection.request("GET", "/")
            response = connection.getresponse()
            return response.status == 200 and response.read(64) == b"test-site ok"
    except (OSError, HTTPException):
        return False

try:
    c, _ = S.http("PUT", f"{base}/workers/scripts/{name}", tok, body, f"multipart/form-data; boundary={boundary}")
    assert c == 200, f"create worker: HTTP {c}"
    c, _ = S.http("POST", f"{base}/workers/scripts/{name}/subdomain", tok, {"enabled": True, "previews_enabled": False})
    assert c == 200, f"enable workers.dev: HTTP {c}"
    for i in range(20):
        if answers():
            print(f"created and reached https://{host}/")
            break
        time.sleep(3)
    else:
        raise SystemExit(f"test site never answered at https://{host}/")
    rc = S.main(["--project", "sonari", "--apply", "--no-databases", "--only", name, "--max-hours", "0"])
    assert rc == 0, f"sweep rc {rc}"
    c, _ = S.http("GET", f"{base}/workers/scripts/{name}/settings", tok)
    assert c == 404, f"worker still there after sweep: {c}"
    for i in range(20):
        if not answers():
            break
        time.sleep(3)
    else:
        raise SystemExit(f"https://{host}/ still answers after delete")
finally:
    S.http("DELETE", f"{base}/workers/scripts/{name}?force=true", tok)
print(f"SELFTEST PASS: sweep deleted {name}; its workers.dev address no longer answers")
