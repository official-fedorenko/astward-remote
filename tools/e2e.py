"""Сквозная проверка настоящих программ: сервер в WSL, агенты на Windows и в WSL.
Запуск: python tools/e2e.py КАТАЛОГ_ИЗ_dist.sh [часть_имени_теста]"""
import base64, hashlib, hmac, http.cookiejar, json, os, re, shutil, socket, struct, subprocess, sys, tempfile, time
import urllib.error, urllib.parse, urllib.request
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
        self.jar = http.cookiejar.CookieJar()
        self.http = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(self.jar))
    def raw(self, method, path, body=None, headers={}):
        r = urllib.request.Request(f"{ORIGIN}/api/v1{path}", method=method, data=body, headers={"Origin": ORIGIN, **headers})
        try:
            with self.http.open(r, timeout=30) as a: return a.status, a.read(), a.headers
        except urllib.error.HTTPError as e: return e.code, e.read(), e.headers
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
            pass
        else:
            in_wsl(f"mkdir -p {W}/agent && cp {wsl(d)}/c.txt {W}/c.txt")
        start_agent(name, first=True)
        ids[name] = until(f"{name} в сети", lambda: next((m["id"] for m in machines() if m["name"] == name and m["online"]), 0))
    install(ids)
    return ids

def upload(path, d, binary):
    """Манифест, подпись и программа из каталога сборки. Возвращает манифест."""
    b = "homectl-e2e-boundary"; body = b""
    for part, f in (("manifest", "manifest.json"), ("signature", "manifest.sig"), ("binary", binary)):
        body += f'--{b}\r\nContent-Disposition: form-data; name="{part}"; filename="{part}"\r\n\r\n'.encode() + open(os.path.join(d, f), "rb").read() + b"\r\n"
    code, raw, _ = api.raw("POST", path, body + f"--{b}--\r\n".encode(), {"Content-Type": f"multipart/form-data; boundary={b}"})
    assert code < 300, (d, code, raw[:300])
    return json.load(open(os.path.join(d, "manifest.json"), encoding="utf-8"))

def install(ids):
    """Модули загружаются на сервер и ставятся на машины как в жизни, с проверкой подписи агентом."""
    for name, osname, ext in (("win", "windows", ".exe"), ("lin", "linux", "")):
        root = os.path.join(DIST, osname, "modules")
        for m in sorted(os.listdir(root)):
            v = upload("/modules", os.path.join(root, m), m + ext)["version"]
            code, t = api("POST", f"/machines/{ids[name]}/modules", {"name": m, "version": v}); assert code < 300, (m, code, t)
            t = wait(t["id"]); assert t["state"] == "ok", (m, t)

class Ws:
    """Минимальный клиент WebSocket: только то, что нужно терминалу."""
    def __init__(self, path, origin=ORIGIN):
        self.s = socket.create_connection(("127.0.0.1", PANEL), 10); cookie = "; ".join(f"{c.name}={c.value}" for c in api.jar)
        self.s.sendall((f"GET /api/v1{path} HTTP/1.1\r\nHost: 127.0.0.1:{PANEL}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {base64.b64encode(os.urandom(16)).decode()}\r\nSec-WebSocket-Version: 13\r\nOrigin: {origin}\r\nCookie: {cookie}\r\n\r\n").encode())
        self.f = self.s.makefile("rb"); self.status = int(self.f.readline().split()[1])
        while self.f.readline().strip(): pass
    def send(self, op, data):
        m = os.urandom(4); n = len(data); assert n < 65536
        self.s.sendall(bytes([0x80 | op]) + (bytes([0x80 | n]) if n < 126 else b"\xfe" + struct.pack(">H", n)) + m + bytes(c ^ m[i % 4] for i, c in enumerate(data)))
    def recv(self):
        a, n = self.f.read(2); n &= 127
        if n > 125: n = int.from_bytes(self.f.read(2 if n == 126 else 8), "big")
        return a & 15, self.f.read(n)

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
        a = ["wsl.exe", "-d", "Ubuntu", "--", "env", "HISTFILE=/dev/null", f"{W}/bin/homectl-agent", "-run", "--data", f"{W}/agent"] + (["--connect-file", f"{W}/c.txt"] if first else [])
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
def test_file_roundtrip(ids):
    data = os.urandom(3_000_000); sha = hashlib.sha256(data).hexdigest()
    for n, m in ids.items():
        path = os.path.join(TMP, "win", "файл с пробелом.bin") if n == "win" else f"{W}/файл с пробелом.bin"
        i = create(m, "files", "write", {"path": path}, input={"size": len(data), "sha256": sha})
        for a in range(0, len(data), 1 << 20):
            part = data[a:a + (1 << 20)]
            code, raw, _ = api.raw("PUT", f"/tasks/{i}/input", part, {"Content-Range": f"bytes {a}-{a+len(part)-1}/{len(data)}"}); assert code < 300, (n, code, raw)
        t = wait(i); assert t["state"] == "ok", (n, t)
        t = wait(create(m, "files", "read", {"path": path})); assert t["state"] == "ok" and t["artifacts"], (n, t)
        code, raw, h = api.raw("GET", f"/tasks/{t['id']}/artifacts/{urllib.parse.quote(t['artifacts'][0]['name'])}")
        assert raw == data and h["Content-Disposition"].startswith("attachment") and h["X-Content-Type-Options"] == "nosniff", (n, code, len(raw), dict(h))
def test_screenshot(ids):
    # Снимок проверяется в памяти по заголовку: на экране личное, на диск он не пишется.
    t = wait(create(ids["win"], "screenshot", "capture", {})); assert t["state"] == "ok", t
    code, raw, _ = api.raw("GET", f"/tasks/{t['id']}/artifacts/{urllib.parse.quote(t['artifacts'][0]['name'])}")
    w, h = struct.unpack(">II", raw[16:24]); assert raw[:8] == b"\x89PNG\r\n\x1a\n" and w >= 640 and h >= 480, (code, raw[:24]); print(f"   снимок {w}x{h}, {len(raw)} байт")
def test_terminal(ids):
    for n, m in ids.items():
        i = create(m, "exec", "shell", {"cols": 100, "rows": 30}, timeout_ms=None)
        assert Ws(f"/tasks/{i}/stream", "https://evil.example").status == 403
        w = Ws(f"/tasks/{i}/stream"); assert w.status == 101, w.status; w.s.settimeout(20)
        w.send(1, json.dumps({"t": "resize", "cols": 120, "rows": 40}).encode())
        w.send(2, b"\0" + ("echo при''вет\r" if n == "win" else "echo при''вет\n").encode()); out = b""
        while "привет".encode() not in out:
            op, d = w.recv(); assert op != 8, (n, d)
            if op == 2: out += d[1:]
        w.send(2, b"\0exit\r" if n == "win" else b"\0exit\n"); assert wait(i)["state"] == "ok", n
def test_module_reinstall_and_remove(ids):
    for n, m in ids.items():
        code, t = api("DELETE", f"/machines/{m}/modules/processes"); assert code < 300 and wait(t["id"])["state"] == "ok", (n, t)
        t = wait(create(m, "processes", "list", {})); assert t["state"] == "error", (n, t)
    install(ids)
def test_agent_builds(ids):
    for name, osname, ext in (("win", "windows", ".exe"), ("lin", "linux", "")):
        code, r = api("POST", f"/machines/{ids[name]}/update"); assert code == 404 and r["error"]["code"] == "no_build", (name, code, r)
        d = os.path.join(DIST, osname, "agent"); b = "homectl-agent" + ext; m = upload("/agent-updates", d, b); good = open(os.path.join(d, b), "rb").read()
        assert good == open(os.path.join(DIST, osname, b), "rb").read(), osname
        code, raw, h = api.raw("GET", f"/agent-updates/{m['target']}/download"); assert code == 200 and raw == good and b in h["Content-Disposition"], (name, code, len(raw), dict(h))
        assert any(u["target"] == m["target"] and u["version"] == m["version"] and u["sha256"] == m["sha256"] for u in api("GET", "/agent-updates")[1]["updates"]), m
        code, r = api("POST", f"/machines/{ids[name]}/update"); assert code == 409 and r["error"]["code"] == "up_to_date", (name, code, r)
def cli(*args, stdin=b"", cfg="client.json", check=None):
    """Настоящий homectl.exe с токеном LLM: так машинами управляет Claude."""
    r = subprocess.run([os.path.join(DIST, "windows", "homectl.exe"), "--config", os.path.join(TMP, cfg), *args], input=stdin, capture_output=True, timeout=60)
    out = r.stdout.decode(errors="replace"), r.stderr.decode(errors="replace")
    assert check is None or r.returncode == check, (args, r.returncode, out); return out[0]
def test_llm_modes(ids):
    code, tok = api("POST", "/tokens", {"name": "e2e", "machines": [ids["win"]], "actions": ["*"]}); assert code < 300, tok
    cli("login", ORIGIN, stdin=tok["token"].encode(), check=0); win = ids["win"]
    def mode(m, **kw): code, r = api("PUT", f"/tokens/{tok['id']}/modes/{win}", {"mode": m, **kw}); assert code < 300, (m, r)
    def decide(decision, *args):
        p = subprocess.Popen([os.path.join(DIST, "windows", "homectl.exe"), "--config", os.path.join(TMP, "client.json"), *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        a = until("запрос подтверждения", lambda: api("GET", "/approvals")[1]["approvals"])[0]; assert a["action"] == "run" and a["machine"] == win, a
        assert p.poll() is None; code, r = api("POST", f"/approvals/{a['id']}", {"decision": decision}); assert code < 300, r
        out, err = p.communicate(timeout=30); return p.returncode, out.decode()
    seen = cli("machines", check=0); assert "win" in seen and "lin" not in seen, seen
    cli("run", "lin", "whoami", check=255)
    code, out = decide("once", "run", "win", "echo привет& exit 7"); assert code == 7 and "привет" in out, (code, out)
    assert decide("deny", "run", "win", "echo нет")[0] == 254
    assert decide("15m", "run", "win", "exit 0")[0] == 0; cli("run", "win", "exit 3", check=3)
    code, r = api("DELETE", f"/approvals/grants/{tok['id']}/{win}"); assert code < 300, r
    mode("readonly"); cli("ls", "win", TMP, check=0); cli("run", "win", "exit 0", check=254)
    mode("off"); cli("ls", "win", TMP, check=254)
    mode("full", ttl_s=60); cli("run", "win", "exit 5", check=5); assert "homectl-agent" in cli("ps", "win", check=0)
    a, b, c = (os.path.join(TMP, "win", n) for n in ("отсюда.bin", "на машине.bin", "обратно.bin")); data = os.urandom(1_500_000); open(a, "wb").write(data)
    cli("put", "win", a, b, check=0); cli("get", "win", b, c, check=0); assert open(c, "rb").read() == data
    cli("call", "win", "exec.shell", "{}", check=254); cli("call", "win", "core.uninstall", "{}", check=254)
    h = {"Authorization": "Bearer " + tok["token"]}; other = Api()
    for path in ("/tokens", "/approvals", "/audit", "/agent-updates"):
        code, _, _ = other.raw("GET", path, headers=h); assert code in (401, 403), (path, code)
    i = int(re.search(r"\d+", cli("--no-wait", "run", "win", "ping -n 60 127.0.0.1 >nul", check=0))[0])
    until("задача идёт", lambda: api("GET", f"/tasks/{i}")[1]["state"] == "running")
    code, r = api("POST", "/llm/stop"); assert code < 300, r; assert wait(i)["state"] == "cancelled"
    cli("run", "win", "exit 0", check=254); assert not api("GET", "/approvals")[1]["approvals"], "после «Стоп» возвращается прежний режим: off"
    mode("ask"); mode("full", ttl_s=60); assert api("POST", "/llm/stop")[0] < 300
    assert decide("deny", "run", "win", "exit 0")[0] == 254, "после «Стоп» нужен вопрос"
    code, r = api("DELETE", f"/tokens/{tok['id']}"); assert code < 300, r; cli("machines", check=255)
def test_offline_queue(ids):
    in_wsl(f"pkill -TERM -f '^{W}/bin/homectl-agent'"); until("lin ушёл", lambda: not online("lin"), 60)
    t = wait(create(ids["lin"], "exec", "run", {"cmd": "echo"})); assert t["state"] == "expired", t
    i = create(ids["lin"], "exec", "run", {"cmd": "echo из очереди"}, ttl_s=120); assert api("GET", f"/tasks/{i}")[1]["state"] == "queued"
    start_agent("lin"); t = wait(i, 60); assert t["state"] == "ok" and "из очереди" in t["stdout"], t
def test_request_id(ids):
    rid = base64.b16encode(os.urandom(16)).decode().lower(); a = create(ids["lin"], "exec", "run", {"cmd": "echo 1"}, request_id=rid)
    body = {"machine": ids["lin"], "module": "exec", "action": "run", "args": {"cmd": "echo 1"}, "request_id": rid}
    code, t = api("POST", "/tasks", body); assert code == 200 and t["id"] == a, (code, t)
    code, t = api("POST", "/tasks", {**body, "args": {"cmd": "echo 2"}}); assert code == 409, (code, t)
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
