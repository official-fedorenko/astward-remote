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

def spawn(args, log, env=None):
    p = subprocess.Popen(args, stdout=open(log, "wb"), stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, env=env); procs.append(p); return p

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
            in_wsl(f"mkdir -p {W}/agent {W}/home && cp {wsl(d)}/c.txt {W}/c.txt")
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
def home(name):
    """Домашний каталог агента: настоящий `~/.homectl` проверка трогать не должна."""
    if name != "lin": d = os.path.join(TMP, name, "home"); os.makedirs(d, exist_ok=True); return d
    return f"{W}/home"
def start_agent(name, first=False):
    d = os.path.join(TMP, name)
    if name == "win":
        a = [os.path.join(DIST, "windows", "homectl-agent.exe"), "-run", "--data", os.path.join(d, "data")] + (["--connect-file", os.path.join(d, "c.txt")] if first else [])
    else:
        a = ["wsl.exe", "-d", "Ubuntu", "--", "env", "HISTFILE=/dev/null", f"HOME={home(name)}", f"{W}/bin/homectl-agent", "-run", "--data", f"{W}/agent"] + (["--connect-file", f"{W}/c.txt"] if first else [])
    return spawn(a, os.path.join(d, "log.txt"), {**os.environ, "USERPROFILE": home("win")} if name == "win" else None)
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
def screen_processes():
    d = os.path.join(TMP, "win", "data", "modules", "screen")
    r = subprocess.run(["powershell", "-NoProfile", "-Command", f"Get-CimInstance Win32_Process | ? {{ $_.ExecutablePath -like '{d}\\*' }} | % {{ $_.ProcessId }}"], capture_output=True); assert not r.stderr, r.stderr
    return r.stdout.split()
def test_screen(ids):
    """Экран владельца: картинка проверяется в памяти по заголовку, ввода нет, шаги останавливает `expect`."""
    win = ids["win"]; do = lambda action, **a: wait(create(win, "screen", action, a), 60)
    def picture(t): code, raw, _ = api.raw("GET", f"/tasks/{t['id']}/artifacts/{urllib.parse.quote(t['artifacts'][0]['name'])}"); assert raw[:3] == b"\xff\xd8\xff", (code, raw[:9]); return len(raw)
    t = do("info"); assert t["state"] == "ok" and t["result"]["displays"] and t["result"]["state"] == "normal", t
    t = do("look"); r = t["result"]; assert t["state"] == "ok" and max(r["width"], r["height"]) <= 1568 and r["view"].startswith("1:"), t; print(f"   снимок {r['width']}x{r['height']}, {picture(t)} байт, мониторов {len(do('info')['result']['displays'])}")
    mark = "metka" + os.urandom(6).hex(); steps = json.dumps([{"do": "expect", "window": "нет такого окна"}, {"do": "text", "text": mark}])
    t = do("act", steps=steps, view=r["view"]); assert t["state"] == "ok" and t["result"]["stopped"] == {"step": 1, "code": "wrong_window"} and t["result"]["done"] == 0 and t["secret"], t
    t = do("act", steps=json.dumps([{"do": "нет", "text": mark}])); assert t["state"] == "error" and t["error"]["code"] == "bad_args", t
    assert mark not in json.dumps(api("GET", "/tasks?limit=20")[1]) and in_wsl(f"grep -rl {mark} {W}/srv {W}/agent").stdout == b"" and mark.encode() not in open(os.path.join(TMP, "win", "log.txt"), "rb").read(), "введённый текст остался"
    i = create(win, "screen", "view", {"max_side": 1280, "codecs": "jpeg"}, timeout_ms=None); assert Ws(f"/tasks/{i}/stream", "https://evil.example").status == 403
    w = Ws(f"/tasks/{i}/stream"); assert w.status == 101, w.status; w.s.settimeout(20); buf = b""; kinds = {}; frames = 0; live = False; end = time.time() + 5; first = 0; begin = time.time()
    while time.time() < end or not frames:
        try: op, d = w.recv()
        except TimeoutError: break
        assert op != 8, (d, kinds)
        if op == 9: w.send(10, d); continue
        if op == 1: live = live or json.loads(d)["t"] == "live"; continue
        assert live and d[0] == 4, d[:9]; buf += d[1:]
        while len(buf) >= 4 and len(buf) >= 4 + (n := struct.unpack("<I", buf[:4])[0]):
            kind, body, buf = buf[4], buf[5:4 + n], buf[4 + n:]; kinds[kind] = kinds.get(kind, 0) + 1; assert 1 <= kind <= 7, kind
            if kind == 1: h = json.loads(body); assert h["control"] is False and max(h["width"], h["height"]) <= 1280, h
            if kind == 2: number, _, _, _, _, left = struct.unpack("<IIHHBH", body)
            if kind == 3: assert body[12:15] == b"\xff\xd8\xff", body[:16]; left -= 1
            if kind in (2, 3) and not left: frames += 1; first = first or time.time() - begin; w.send(2, b"\0" + struct.pack("<IBI", 5, 1, number))
    assert kinds.get(1) and frames, kinds; print(f"   поток: кадров {frames} за 5 с, первый через {first * 1000:.0f} мс")
    assert screen_processes(), "процесс экрана не найден: проверка ниже ничего бы не значила"
    api("DELETE", f"/tasks/{i}"); assert wait(i)["state"] == "cancelled"
    until("процессы экрана закрылись", lambda: not screen_processes(), 25)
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
def test_connect_assistant(ids):
    """Кнопка «Подключить нейросеть»: через агента и файлом. Полученным доступом работает настоящий homectl."""
    def order(host, **kw):
        code, r = api("POST", "/assistants", {"name": "Codex", "machines": list(ids.values()), "mode": "ask", "ttl_s": None, "host": host, **kw}); assert code == 201 and list(r) == ["id"], (code, r); return r["id"]
    def token(i): return next(t for t in api("GET", "/tokens")[1]["tokens"] if t["id"] == i)
    def state(i): return token(i)["connect"]["state"]
    secrets = []; made = []
    for name, m in ids.items():
        there = run(m, "echo %USERPROFILE%" if name == "win" else "echo $HOME")["stdout"].strip(); assert there == home(name), f"домашний каталог настоящий: {there}"
        code, t = api("DELETE", f"/machines/{m}/modules/assistant"); assert code < 300 and wait(t["id"])["state"] == "ok", (name, t)
        i = order(m, mode="full", ttl_s=600); made.append(i); until("подключение", lambda: state(i) in ("connected", "failed"), 90)
        t = token(i); c = t["connect"]; assert c["state"] == "connected", c; r = c["result"]; assert {x["mode"] for x in t["modes"]} == {"full"} and len(t["modes"]) == len(ids), t
        call = [r["program"], "--config", r["config"]]; assert " ".join(f'"{x}"' if x != "--config" else x for x in call) in r["message"] and r["guide"] in r["message"], r
        assert all(r[k].startswith(there) for k in ("program", "config", "guide")), r
        def use(*a): p = subprocess.run((call if name == "win" else ["wsl.exe", "-d", "Ubuntu", "--", *call]) + [*a], capture_output=True, timeout=60); return p.returncode, p.stdout.decode(errors="replace") + p.stderr.decode(errors="replace")
        code, out = use("machines"); assert code == 0 and all(n in out for n in ids), (code, out)
        code, out = use("run", name, "exit 7"); assert code == 7, (code, out)
        code, out = use("call", name, "assistant.connect", '{}'); assert code == 254, (code, out)
        text = open(r["config"], encoding="utf-8").read() if name == "win" else in_wsl(f"stat -c %a '{r['config']}' '{r['program']}'; cat '{r['config']}'").stdout.decode()
        if name == "lin": assert text.startswith("600\n700\n"), "права файлов"
        secrets.append(re.search(r"hcl_[\w-]{43}", text)[0])
        good = open(os.path.join(DIST, "windows" if name == "win" else "linux", "homectl" + (".exe" if name == "win" else "")), "rb").read()
        assert (open(r["program"], "rb").read() if name == "win" else in_wsl(f"cat '{r['program']}'").stdout) == good, "не та программа"
        code, t = api("POST", "/tasks", {"machine": m, "module": "assistant", "action": "connect", "args": {"url": "x", "code": "y"}}); assert code == 403, (code, t)
    # Файл: машина с нейросетью агента не имеет, поэтому у неё свой каталог.
    for osname, ext in (("windows", ".exe"), ("linux", "")):
        i = order(None); made.append(i); assert state(i) == "new"; target = json.load(open(os.path.join(DIST, osname, "modules", "assistant", "manifest.json"), encoding="utf-8"))["target"]
        code, raw, h = api.raw("POST", f"/assistants/{i}/file", json.dumps({"target": target}).encode(), {"Content-Type": "application/json"}); assert code == 200 and h["Content-Disposition"].endswith("astward-remote-connect" + ext), (code, raw[:200])
        n = struct.unpack("<I", raw[-12:-8])[0]; secrets.append(json.loads(raw[-12 - n:-12])["c"]); assert state(i) == "waiting"
        path = os.path.join(TMP, "astward-remote-connect" + ext); open(path, "wb").write(raw)
        if osname == "windows": there = home("file"); cmd, env = [path], {**os.environ, "USERPROFILE": there}
        else: there = f"{W}/file"; in_wsl(f"mkdir -p {there} && cp {wsl(path)} {W}/connect && chmod +x {W}/connect"); cmd, env = ["wsl.exe", "-d", "Ubuntu", "--", "env", f"HOME={there}", f"{W}/connect"], None
        def start(): p = subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, timeout=90, env=env); return p.returncode, p.stdout.decode(errors="replace") + p.stderr.decode(errors="replace")
        code, out = start(); assert code == 0 and there in out and not any(s in out for s in secrets), (code, out.replace(secrets[-1], "КОД")); assert state(i) == "connected"
        code, out = start(); assert code != 0 and "код не подходит" in out and secrets[-1] not in out, (code, out)
    # Ни кода, ни токена в базе, в журнале, в истории и в выводе программ.
    everything = b"".join(open(os.path.join(TMP, f), "rb").read() for f in ("server.log", "win/log.txt", "lin/log.txt"))
    everything += in_wsl(f"cat {W}/srv/homectl.db*").stdout + b"".join(api.raw("GET", p)[1] for p in ("/audit?limit=500", "/tasks?limit=100", "/tokens"))
    assert b"assistant.claim" in everything and len(secrets) == 4 and not any(s.encode() in everything for s in secrets), "секрет сохранился"
    for i in made: assert api("DELETE", f"/tokens/{i}")[0] < 300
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
class Installed:
    """Установщик, скачанный с сервера, и то, что он поставил: для текущего пользователя, под своим именем службы."""
    all = []
    def __init__(self, osname, file):
        self.win = osname == "windows"; self.osname = osname; self.name = f"homectl-test-{os.path.basename(TMP)[12:]}-{len(self.all)}".lower()
        self.log = os.path.join(TMP, self.name + ".txt"); self.p = None
        if self.win: self.dir = os.path.join(os.environ["LOCALAPPDATA"], self.name); self.file = os.path.join(TMP, self.name + ".exe"); self.agent = [os.path.join(DIST, "windows", "homectl-agent.exe")]
        else:
            self.dir = in_wsl("echo -n ~").stdout.decode() + "/.local/share/" + self.name; self.file = f"/var/tmp/{self.name}"; self.agent = ["wsl.exe", "-d", "Ubuntu", "--", f"{W}/bin/homectl-agent"]
        self.all.append(self); self.put(file)
    def put(self, file):
        """Своя копия: после удачной установки файл удаляет себя. В Linux не в /tmp: это память, там он остаётся."""
        if self.win: shutil.copy(file, self.file); return
        r = in_wsl(f"cp {wsl(file)} {self.file} && chmod +x {self.file}"); assert r.returncode == 0, r.stderr
    def there(self): return os.path.exists(self.file) if self.win else in_wsl(f"test -e {self.file}").returncode == 0
    def start(self, answers):
        # Без --no-elevate на экране появился бы запрос Windows.
        cmd = ([] if self.win else ["wsl.exe", "-d", "Ubuntu", "--"]) + [self.file, "--no-elevate", "--service-name", self.name]
        with open(self.log, "wb") as log: self.p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=log, stderr=subprocess.STDOUT)
        procs.append(self.p); self.p.stdin.write(answers.encode()); self.p.stdin.close(); return self
    def text(self): return open(self.log, encoding="utf-8", errors="replace").read()
    def ended(self, ok, *words):
        try: code = self.p.wait(60)
        except subprocess.TimeoutExpired: code = "не завершился"
        assert (code == 0) == ok and all(w in self.text() for w in words), (self.osname, code, words, self.text()[-700:])
    def traces(self):
        """Всё, что осталось от установки: каталог, автозапуск, процессы."""
        if self.win:
            ps = f"(Get-ItemProperty 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run').'{self.name}'; Get-CimInstance Win32_Process | ? {{ $_.ExecutablePath -like '{self.dir}\\*' }} | % {{ $_.ExecutablePath }}"
            r = subprocess.run(["powershell", "-NoProfile", "-Command", ps], capture_output=True); assert not r.stderr, r.stderr
            return ([self.dir] if os.path.exists(self.dir) else []) + r.stdout.decode(errors="replace").split("\n")[:-1]
        r = in_wsl(f"ls -d {self.dir} ~/.config/systemd/user/{self.name}.service ~/.config/systemd/user/*.wants/{self.name}.service 2>/dev/null; pgrep -af '^{self.dir}/'")
        return r.stdout.decode().split("\n")[:-1]
    def sha256(self):
        if self.win: return hashlib.sha256(open(os.path.join(self.dir, "homectl-agent.exe"), "rb").read()).hexdigest()
        return in_wsl(f"sha256sum {self.dir}/homectl-agent").stdout.decode()[:64]
    def uninstall(self): return subprocess.run([*self.agent, "-uninstall", "--service-name", self.name], capture_output=True, stdin=subprocess.DEVNULL, timeout=90)
    def remove(self):
        """Уборка при любом исходе. Возвращает то, что пришлось убирать силой."""
        if self.p and self.p.poll() is None: self.p.kill(); self.p.wait()
        if not self.win: in_wsl(f"pkill -KILL -f '^{self.file}'; rm -f {self.file}")
        if not self.traces(): return []
        self.uninstall(); left = self.traces()
        if left and self.win:
            ps = f"Get-CimInstance Win32_Process | ? {{ $_.ExecutablePath -like '{self.dir}\\*' }} | % {{ Stop-Process -Force -Id $_.ProcessId }}; Remove-ItemProperty 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run' '{self.name}'"
            subprocess.run(["powershell", "-NoProfile", "-Command", ps], capture_output=True); time.sleep(1); shutil.rmtree(self.dir, ignore_errors=True)
        elif left: in_wsl(f"systemctl --user disable --now {self.name}; pkill -KILL -f '^{self.dir}/'; rm -rf {self.dir} ~/.config/systemd/user/{self.name}.service; systemctl --user daemon-reload")
        return left

def not_admin():
    """Под администратором установщик поставил бы настоящую службу."""
    import ctypes
    assert not ctypes.windll.shell32.IsUserAnAdmin() and in_wsl("id -u").stdout.strip() != b"0", "проверка установщика только без прав администратора"
def download(osname, **order):
    d = os.path.join(DIST, osname, "agent"); m = json.load(open(os.path.join(d, "manifest.json"), encoding="utf-8")); ext = ".exe" if osname == "windows" else ""
    if not any(t["target"] == m["target"] for t in api("GET", "/installers")[1]["targets"]): upload("/agent-updates", d, "homectl-agent" + ext)
    code, raw, h = api.raw("POST", "/installers/download", json.dumps({"target": m["target"], **order}).encode(), {"Content-Type": "application/json"}); assert code == 200, (code, raw[:300])
    assert h["Content-Disposition"].startswith("attachment") and re.search(r"[='\"]astward-remote-setup" + re.escape(ext) + r'"?$', h["Content-Disposition"]), h["Content-Disposition"]
    good = open(os.path.join(d, "homectl-agent" + ext), "rb").read(); assert raw.startswith(good) and len(raw) > len(good), osname
    path = os.path.join(TMP, f"{osname}-{order['kind']}{ext}"); open(path, "wb").write(raw); return path, m["sha256"]
def connected(osname, before, i, sha, invite=None):
    """Новая машина на связи, программа без хвоста, модули приехали сами."""
    want = set(os.listdir(os.path.join(DIST, osname, "modules"))) - {"assistant"}  # его ставит только кнопка
    m = until("новая машина", lambda: next((m for m in machines() if m["id"] not in before and m["online"]), 0), 60)
    until(f"модули {want}", lambda: {x["name"] for m2 in machines() if m2["id"] == m["id"] for x in m2["modules"]} >= want, 90)
    assert i.sha256() == sha, "установлена не та программа"; assert m["invite"] == invite, m
    # Временное соединение установщика задач не получает: терять нечего, каждая удалась с первого раза.
    def tasks(): return [t for t in api("GET", f"/tasks?machine={m['id']}&limit=100")[1]["tasks"] if t["action"] == "module_install"]
    until("задачи модулей закончены", lambda: all(t["state"] in FINAL for t in tasks())); assert sorted(t["state"] for t in tasks()) == ["ok"] * len(want), [(t["id"], t["state"]) for t in tasks()]
    t = run(m["id"], "echo привет"); assert t["state"] == "ok" and "привет" in t["stdout"], t; return m["id"]
def clean(i):
    r = i.uninstall(); assert r.returncode == 0 and not i.traces(), (i.osname, r.returncode, r.stdout.decode(errors="replace"), r.stderr.decode(errors="replace"), i.traces())
def requests(): return api("GET", "/pairings")[1]["pairings"]
def test_installer_code(ids):
    not_admin()
    for osname in ("windows", "linux"):
        before = {m["id"] for m in machines()}; file, sha = download(osname, kind="code"); i = Installed(osname, file)
        def ask():
            i.put(file); i.start("д\n"); p = until("заявка", lambda: next(iter(requests()), 0)); until("код на экране", lambda: f"\n  {p['code']}\n" in i.text().replace("\r", ""))
            assert p["os"] == osname and not p["privileged"] and not i.traces(), (p, i.traces()); return f"/pairings/{p['id']}"
        try:
            i.start("н\n"); i.ended(False, "ничего не установлено", *([] if i.win else [f"sudo '{i.file}'"])); assert not requests() and not i.traces() and i.there(), i.traces()
            code, r = api("POST", ask(), {"decision": "deny"}); assert code == 200, (code, r)
            i.ended(False, "отклонил", "ничего не установлено"); assert not i.traces() and {m["id"] for m in machines()} == before, i.traces()
            code, r = api("POST", ask(), {"decision": "accept", "name": "e2e " + osname}); assert code == 200, (code, r); i.ended(True)
            new = connected(osname, before, i, sha); assert new == r["machine"] and online("e2e " + osname) and not requests(), (new, r)
            until("файл с кодом удалён", lambda: not i.there()); i.put(file)
            i.start("н\n"); i.ended(True, "уже установлен и работает"); assert i.traces() and i.there() and not requests()
            i.start("д\n"); i.ended(True, "Программа удалена с этого компьютера"); assert not i.traces() and not requests(), i.traces()
            assert api("DELETE", f"/machines/{new}")[0] < 300
        finally: i.remove()
def pairing(on): code, r = api("PUT", "/installers/pairing", {"enabled": on}); assert code < 300 and api("GET", "/installers")[1]["pairing"] is on, (code, r)
def test_installer_closed_windows(ids):
    """Три подряд закрытых окна не мешают четвёртому; выключенный приём отказывает сразу."""
    not_admin(); i = Installed("windows", download("windows", kind="code")[0])
    def ask():
        i.start("д\n"); p = until("заявка на связи", lambda: next((p for p in requests() if p["online"]), 0)); until("код на экране", lambda: f"\n  {p['code']}\n" in i.text().replace("\r", "")); return p
    try:
        for _ in range(3): ask(); i.p.kill(); i.p.wait(); until("окно закрыто", lambda: not any(p["online"] for p in requests()))
        assert len(requests()) == 3, requests()
        p = ask(); assert len(requests()) == 3, requests(); code, r = api("POST", f"/pairings/{p['id']}", {"decision": "deny"}); assert code == 200, (code, r); i.ended(False, "отклонил")
        for p in requests(): assert api("POST", f"/pairings/{p['id']}", {"decision": "deny"})[0] == 200
        pairing(False); i.start("д\n"); i.ended(False, "выключено в панели", "ничего не установлено"); assert not requests() and not i.traces(), i.traces()
    finally:
        i.remove(); pairing(True)
        for p in requests(): api("POST", f"/pairings/{p['id']}", {"decision": "deny"})
def test_installer_open(ids):
    not_admin()
    for osname in ("windows", "linux"):
        before = {m["id"] for m in machines()}; mine = []; file, sha = download(osname, kind="open", name="e2e " + osname)
        a, b, c = (Installed(osname, file) for _ in range(3))
        def invite(): return next(v for v in api("GET", "/installers")[1]["invites"] if v["name"] == "e2e " + osname)
        try:
            pairing(False)  # файлам без кода выключатель не мешает
            for i in (a, b):
                i.start("д\n"); i.ended(True); until("файл без кода удалён", lambda: not i.there())
                mine.append(connected(osname, before | set(mine), i, sha, invite()["id"])); assert i.traces() and not requests()
            v = invite(); assert v["used"] == 2 and not v["revoked"], v
            code, r = api("DELETE", f"/installers/{v['id']}"); assert code < 300, (code, r)
            c.start("д\n"); c.ended(False, "владелец его отозвал", "ничего не установлено"); assert not c.traces(), c.traces()
            v = invite(); assert v["used"] == 2 and v["revoked"], v
            now = {m["id"]: m["online"] for m in machines()}; assert set(now) == before | set(mine), now
            for m in mine: assert now[m] and run(m, "exit 7")["exit_code"] == 7, m
            for i in (a, b): clean(i)
            for m in mine: assert api("DELETE", f"/machines/{m}")[0] < 300
        finally:
            pairing(True)
            for i in (a, b, c): i.remove()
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
    for i in Installed.all:
        try: left = i.remove() and i.traces()
        except Exception as e: left = e
        if left: bad += 1; print(f"FAILED уборка {i.name}: {left}")
    in_wsl(f"pkill -KILL -f '^{W}/bin/homectl'")
    for p in procs:
        if p.poll() is None: p.kill(); p.wait()
    if bad:
        for f in ("server.log", "win/log.txt", "lin/log.txt"):
            q = os.path.join(TMP, f)
            if os.path.exists(q): print(f"--- {f}\n" + open(q, encoding="utf-8", errors="replace").read()[-2500:])
    in_wsl(f"rm -rf {W}"); time.sleep(0.3); shutil.rmtree(TMP, ignore_errors=True)
sys.exit(bool(bad))
