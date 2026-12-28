"""Сквозная проверка настоящих программ: сервер в WSL, агенты на Windows и в WSL.
Запуск: python tools/e2e.py КАТАЛОГ_ИЗ_dist.sh [часть_имени_теста]"""
import base64, hashlib, hmac, http.cookiejar, json, os, re, shutil, struct, subprocess, sys, tempfile, time
import urllib.error, urllib.request
sys.stdout.reconfigure(encoding="utf-8")
DIST = os.path.abspath(sys.argv[1]); ONLY = sys.argv[2] if len(sys.argv) > 2 else ""
PANEL, AGENTS = 17080, 17081
ORIGIN = f"http://127.0.0.1:{PANEL}"
PASSWORD = "e2e-password-not-secret"
TMP = tempfile.mkdtemp(prefix="homectl-e2e-")
procs = []

def wsl(path): return "/mnt/" + path[0].lower() + path[2:].replace("\\", "/")
def in_wsl(cmd, **kw): return subprocess.run(["wsl.exe", "-d", "Ubuntu", "--", "bash", "-c", cmd], capture_output=True, **kw)

def totp(secret):
    key = base64.b32decode(secret + "=" * (-len(secret) % 8))
    d = hmac.new(key, struct.pack(">Q", int(time.time()) // 30), hashlib.sha1).digest()
    o = d[-1] & 15
    return f"{(struct.unpack('>I', d[o:o+4])[0] & 0x7fffffff) % 10**6:06}"

class Api:
    def __init__(self):
        self.http = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))
    def __call__(self, method, path, body=None, origin=ORIGIN):
        r = urllib.request.Request(f"{ORIGIN}/api/v1{path}", method=method,
            data=None if body is None else json.dumps(body).encode(),
            headers={"Content-Type": "application/json", "Origin": origin})
        try:
            with self.http.open(r, timeout=10) as a: code, raw = a.status, a.read()
        except urllib.error.HTTPError as e: code, raw = e.code, e.read()
        return code, json.loads(raw) if raw else None

def until(what, f, limit=20):
    end = time.time() + limit
    while time.time() < end:
        v = f()
        if v: return v
        time.sleep(0.05)
    raise AssertionError(f"не дождался: {what}")

api = Api(); W = "/tmp/homectl-e2e-" + os.path.basename(TMP)[12:]
FINAL = {"ok", "error", "cancelled", "timeout", "lost", "expired", "denied"}
def create(machine, module, action, args, **kw):
    code, t = api("POST", "/tasks", {"machine": machine, "module": module, "action": action, "args": args, **kw})
    assert code == 201, (code, t); return t["id"]
def wait(i, limit=30):
    return until(f"задача {i}", lambda: (t := api("GET", f"/tasks/{i}")[1]) and t["state"] in FINAL and t, limit)
def run(m, cmd, **kw): return wait(create(m, "exec", "run", {"cmd": cmd}, **kw))

def spawn(args, log):
    p = subprocess.Popen(args, stdout=open(log, "wb"), stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL); procs.append(p); return p

def setup():
    in_wsl(f"mkdir -p {W} && cp -r {wsl(DIST)}/linux/. {W}/bin/ && chmod -R u+x {W}/bin")
    r = in_wsl(f"{W}/bin/homectl-server init --data {W}/srv", input=(PASSWORD + "\n").encode())
    secret = re.search(r"TOTP: (\S+)", r.stdout.decode())
    assert secret, r.stderr.decode()
    start_server()
    code, r = api("POST", "/login", {"password": PASSWORD, "totp": totp(secret[1])}); assert code < 300, (code, r)
    ids = {}
    for name in ("win", "lin"):
        code, r = api("POST", "/enroll", {"name": name}); assert code < 300, (code, r)
        line = next(v for v in r.values() if isinstance(v, str) and v.startswith("hc1."))
        d = os.path.join(TMP, name); os.makedirs(d)
        open(os.path.join(d, "c.txt"), "w").write(line)
        if name == "win":
            shutil.copytree(os.path.join(DIST, "windows", "modules"), os.path.join(d, "data", "modules"))
        else:
            in_wsl(f"mkdir -p {W}/agent && cp -r {W}/bin/modules {W}/agent/ && cp {wsl(d)}/c.txt {W}/c.txt")
        start_agent(name, first=True)
        ids[name] = until(f"{name} в сети", lambda: next((m["id"] for m in machines() if m["name"] == name and m["online"]), 0))
    return ids

def machines():
    r = api("GET", "/machines")[1]; return r["machines"] if isinstance(r, dict) else r
def start_server():
    spawn(["wsl.exe", "-d", "Ubuntu", "--", f"{W}/bin/homectl-server", "--data", f"{W}/srv", "--panel", f"127.0.0.1:{PANEL}",
           "--agents", f"127.0.0.1:{AGENTS}", "--public-panel-url", ORIGIN], os.path.join(TMP, "server.log"))
    def up():
        try: return api("GET", "/machines")[0]
        except OSError: return 0
    until("сервер", up)
def start_agent(name, first=False):
    d = os.path.join(TMP, name)
    if name == "win":
        a = [os.path.join(DIST, "windows", "homectl-agent.exe"), "-run", "--data", os.path.join(d, "data")] + (["--connect-file", os.path.join(d, "c.txt")] if first else [])
    else:
        a = ["wsl.exe", "-d", "Ubuntu", "--", f"{W}/bin/homectl-agent", "-run", "--data", f"{W}/agent"] + (["--connect-file", f"{W}/c.txt"] if first else [])
    return spawn(a, os.path.join(d, "log.txt"))
def online(name): return any(m["name"] == name and m["online"] for m in machines())

def test_run(ids):
    for m in ids.values():
        t = run(m, "echo привет"); assert t["state"] == "ok" and t["exit_code"] == 0 and "привет" in t["stdout"], t
        t = run(m, "exit 7"); assert t["exit_code"] == 7, t
def test_oem(ids):
    t = run(ids["win"], "ipconfig"); assert t["state"] == "ok" and "\ufffd" not in t["stdout"], t["stdout"][:300]
def test_big_output(ids):
    for n, cmd in (("lin", "head -c 5000000 /dev/zero | tr '\\0' x"), ("win", "for /L %i in (1,1,30000) do @echo 0123456789012345678901234567890123456789012345678901234567890123456789")):
        t = run(ids[n], cmd, timeout_ms=60000)
        assert t["state"] == "ok" and t["truncated"]["stdout"] and len(t["stdout"]) >= 1 << 20, (n, t["state"], len(t["stdout"]), t["truncated"])
def test_cancel_and_timeout(ids):
    for n, cmd in (("lin", "sleep 60"), ("win", "ping -n 60 127.0.0.1")):
        i = create(ids[n], "exec", "run", {"cmd": cmd}); until("running", lambda: api("GET", f"/tasks/{i}")[1]["state"] == "running")
        s = time.time(); api("DELETE", f"/tasks/{i}"); assert wait(i)["state"] == "cancelled"; assert time.time() - s < 5
        assert run(ids[n], cmd, timeout_ms=1000)["state"] == "timeout"
def test_processes_and_files(ids):
    for n, m in ids.items():
        t = wait(create(m, "processes", "list", {})); assert t["state"] == "ok" and t["result"] and "homectl-agent" in json.dumps(t["result"]), (n, str(t)[:400])
        path = "C:\\Windows" if n == "win" else "/etc"
        t = wait(create(m, "files", "list", {"path": path})); assert t["state"] == "ok" and t["result"], (n, str(t)[:400])
def test_origin(ids):
    code, _ = api("POST", "/tasks", {"machine": ids["lin"], "module": "exec", "action": "run", "args": {"cmd": "id"}}, origin="https://evil.example"); assert code == 403, code
def test_tampered_module(ids):
    p = os.path.join(TMP, "win", "data", "modules", "files", "files.exe"); good = open(p, "rb").read()
    open(p, "ab").write(b"x")
    try: t = wait(create(ids["win"], "files", "stat", {"path": "C:\\"})); assert t["state"] == "error", t
    finally: open(p, "wb").write(good)
def test_zz_reconnect(ids):
    i = create(ids["lin"], "exec", "run", {"cmd": "sleep 60"}); until("running", lambda: api("GET", f"/tasks/{i}")[1]["state"] == "running")
    in_wsl(f"pkill -TERM -f '^{W}/bin/homectl-server'"); time.sleep(1); start_server()
    assert api("GET", f"/tasks/{i}")[1]["state"] == "lost"
    for n in ids: until(f"{n} вернулся", lambda: online(n), 70)
    assert run(ids["win"], "echo ok")["state"] == "ok"

bad = 0
try:
    s = time.time(); ids = setup(); print(f"OK запуск и регистрация {time.time()-s:.1f} c")
    for name, f in [(k, v) for k, v in globals().copy().items() if k.startswith("test_") and ONLY in k]:
        s = time.time()
        try: f(ids); print(f"OK {name} {time.time()-s:.1f} c")
        except Exception as e: bad += 1; print(f"FAILED {name}: {type(e).__name__} {str(e)[:900]}")
except Exception as e: bad += 1; print(f"FAILED запуск: {type(e).__name__} {str(e)[:900]}")
finally:
    in_wsl(f"pkill -KILL -f '^{W}/bin/homectl'")
    for p in procs:
        if p.poll() is None: p.kill(); p.wait()
    if bad:
        for f in ("server.log", "win/log.txt", "lin/log.txt"):
            q = os.path.join(TMP, f)
            if os.path.exists(q): print(f"--- {f}\n" + open(q, encoding="utf-8", errors="replace").read()[-2500:])
    in_wsl(f"rm -rf {W}"); time.sleep(0.3); shutil.rmtree(TMP, ignore_errors=True)
sys.exit(bool(bad))
