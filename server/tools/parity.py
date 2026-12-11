"""Send the same requests to two Shepherd servers and report any difference in the answers.

    python3 tools/parity.py REFERENCE_URL CANDIDATE_URL ADMIN_KEY

REFERENCE_URL is the Python server, CANDIDATE_URL the Rust one. Start both on an empty data
folder with the same admin key, SHEPHERD_FEED_URL="", SHEPHERD_ADS_FEED_URL="" and no alert
settings. The script writes to both, so never point it at a server you care about.

Ids, keys and timestamps are ignored, as are the accepted differences in REQUIREMENTS.md. The
value of the Allow header is not compared, only that a 405 has one. Exit status: 0 same,
1 different, 2 the servers are not set up as above.
"""
import gzip
import http.client
import json
import sys
from urllib.parse import quote, urlsplit

TIMES = {"ts", "created_at", "last_seen", "added_at", "updated"}
IDS = {"id", "key", "device_id"}


class Server:
    def __init__(self, base: str, admin_key: str):
        self.base = urlsplit(base)
        self.admin_key = admin_key
        self.vars: dict[str, str] = {}  # per-server values: device keys, ids, versions

    def request(self, method: str, path: str, headers: dict, body: bytes | None):
        cls = http.client.HTTPSConnection if self.base.scheme == "https" else http.client.HTTPConnection
        conn = cls(self.base.hostname, self.base.port, timeout=30)
        try:
            conn.request(method, self.base.path.rstrip("/") + path, body=body, headers=headers)
            r = conn.getresponse()
            return r.status, {k.lower(): v for k, v in r.getheaders()}, r.read()
        finally:
            conn.close()


def normalise(value, key=""):
    if isinstance(value, dict):
        # Accepted: 422 entries need not carry `input` or `ctx`.
        if {"type", "loc", "msg"} <= value.keys():
            value = {k: value[k] for k in ("type", "loc", "msg")}
        return {k: normalise(v, k) for k, v in value.items()}
    if isinstance(value, list):
        return [normalise(v) for v in value]
    if value is None:
        return None
    if key in TIMES:
        return "<time>"
    if key in IDS:
        return f"<{key}>" if value else value
    if key == "version" and value != "0":
        return "<version>"
    # Accepted: the library's error text differs.
    if key in ("detail", "error") and isinstance(value, str) and value.startswith("download failed:"):
        return "download failed: <reason>"
    if key == "error" and isinstance(value, str):
        return "<error>"
    return value


class Run:
    def __init__(self, reference: Server, candidate: Server):
        self.servers = (reference, candidate)
        self.count = 0
        self.failures = 0

    def send(self, method, path, *, auth=None, body=None, raw=None, headers=None,
             ctype="application/json", accept=None, label=""):
        """Send one request to both servers and compare.

        auth: "admin", the name of a stored device key, or None. body is sent as JSON, raw as
        bytes. path may use {name} for a stored value. accept(a, b) excuses a known difference.
        """
        self.count += 1
        results = []
        for s in self.servers:
            h = {"Accept-Encoding": "identity", **(headers or {})}
            if auth == "admin":
                h["X-Admin-Key"] = s.admin_key
            elif auth:
                h["X-Device-Key"] = s.vars[auth]
            data = raw if raw is not None else None if body is None else json.dumps(body).encode()
            if data is not None and ctype:
                h["Content-Type"] = ctype
            target = path.format(**{k: quote(v, safe="") for k, v in s.vars.items()}) if "{" in path else path
            results.append(self.parse(*s.request(method, target, h, data)))
        a, b = results
        if self.view(a) != self.view(b) and not (accept and accept(a, b)):
            self.failures += 1
            print(f"DIFF {method} {path[:150]} {label}")
            print(f"  reference: {str(self.view(a))[:600]}")
            print(f"  candidate: {str(self.view(b))[:600]}")
        return a, b

    @staticmethod
    def parse(status, headers, body):
        encoding = headers.get("content-encoding", "")
        if encoding == "gzip":
            body = gzip.decompress(body)
        ctype = headers.get("content-type", "").split(";")[0].strip()
        parsed = body
        if ctype == "application/json" and body:
            parsed = json.loads(body)
        location = headers.get("location")
        if location:
            u = urlsplit(location)
            location = u.path + ("?" + u.query if u.query else "")
        return {"status": status, "type": ctype, "body": parsed, "encoding": encoding,
                "location": location, "allow": "allow" in headers}

    @staticmethod
    def view(r):
        if 300 <= r["status"] < 400:  # a redirect's body and type don't matter
            return {"status": r["status"], "location": r["location"]}
        out = {"status": r["status"], "type": r["type"], "body": normalise(r["body"]),
               "encoding": r["encoding"]}
        if r["status"] == 405:
            out["allow"] = r["allow"]
        return out

    def store(self, name, results, field):
        for s, r in zip(self.servers, results):
            s.vars[name] = r["body"][field]

    def add_device(self, var, payload):
        results = self.send("POST", "/admin/devices", auth="admin", body=payload)
        self.store(var, results, "key")
        self.store(var + "_id", results, "id")


def gone(a, b):
    """Accepted: FastAPI's generated pages are 404 in the new server."""
    return b["status"] == 404 and b["body"] == {"detail": "Not Found"}


def new_health(a, b):
    """/health is new: the Python server answers 404."""
    return a["status"] == 404 and b["status"] == 200 and b["body"] == {"ok": True}


def malformed(a, b):
    """Accepted: a malformed URL is a 500 in Python and has no hostname in Rust."""
    return a["status"] == 500 and b["status"] == 200


def preflight(servers):
    for s in servers:
        name = s.base.geturl()
        auth = {"X-Admin-Key": s.admin_key}
        try:
            status, _, body = s.request("GET", "/admin/feeds", auth, None)
            if status != 200:
                return f"{name}: GET /admin/feeds returned {status}; is the admin key right?"
            if any(f["enabled"] for f in json.loads(body).values()):
                return f"{name}: a feed is turned on; start it with both feed URLs empty"
            status, _, body = s.request("GET", "/admin/devices", auth, None)
            if status != 200 or json.loads(body):
                return f"{name}: already has devices; use an empty data folder"
            status, _, body = s.request("GET", "/admin/stats", auth, None)
            if status != 200 or json.loads(body)["alert_channels"]:
                return f"{name}: has an alert channel; start it without alert settings"
        except OSError as e:
            return f"{name}: {e}"
    return ""


def scenario(run: Run):
    send = run.send

    # ---- pages that need no data ----
    send("GET", "/")
    send("GET", "/", headers={"Accept-Encoding": "gzip"}, label="gzip")
    send("GET", "/health", accept=new_health)
    for path in ("/docs", "/redoc", "/openapi.json"):
        send("GET", path, accept=gone)
    for path in ("/nope", "/api", "/api/nope", "/admin", "/admin/devices/a/b", "/favicon.ico"):
        send("GET", path)

    # ---- wrong method ----
    for method, path in (
        ("HEAD", "/"), ("OPTIONS", "/"), ("POST", "/"), ("GET", "/api/check"), ("OPTIONS", "/api/check"),
        ("POST", "/api/banned"), ("POST", "/api/adblock"), ("GET", "/api/proceed"),
        ("PUT", "/admin/devices"), ("GET", "/admin/devices/abc"), ("POST", "/admin/feeds"),
        ("GET", "/admin/feeds/ads/refresh"), ("PUT", "/admin/adblock/allow"),
        ("GET", "/admin/adblock/allow/a.test"), ("DELETE", "/admin/banned"),
        ("GET", "/admin/banned/a.test"), ("DELETE", "/admin/events"), ("POST", "/admin/stats"),
        ("GET", "/admin/alerts/test"),
    ):
        send(method, path)

    # ---- trailing slash ----
    for method, path in (
        ("GET", "/api/banned/"), ("POST", "/api/check/"), ("GET", "/api/adblock/?since=0"),
        ("GET", "/admin/devices/"), ("GET", "/admin/events/?limit=1"), ("DELETE", "/admin/banned/a.test/"),
    ):
        send(method, path)

    # ---- authentication ----
    device_routes = (("POST", "/api/check", {"url": "https://a.test"}), ("GET", "/api/banned", None),
                     ("GET", "/api/adblock", None), ("POST", "/api/proceed", {"url": "https://a.test"}))
    admin_routes = (
        ("POST", "/admin/devices", {"name": "x"}), ("GET", "/admin/devices", None),
        ("DELETE", "/admin/devices/abc", None), ("GET", "/admin/feeds", None),
        ("POST", "/admin/feeds/ads/refresh", None), ("GET", "/admin/adblock/allow", None),
        ("POST", "/admin/adblock/allow", {"domain": "a.test"}),
        ("DELETE", "/admin/adblock/allow/a.test", None), ("GET", "/admin/banned", None),
        ("POST", "/admin/banned", {"domain": "a.test"}), ("DELETE", "/admin/banned/a.test", None),
        ("GET", "/admin/events", None), ("GET", "/admin/stats", None),
        ("POST", "/admin/alerts/test", None),
    )
    for method, path, body in device_routes:
        send(method, path, body=body, label="no key")
        send(method, path, body=body, headers={"X-Device-Key": "wrong"}, label="wrong key")
    for method, path, body in admin_routes:
        send(method, path, body=body, label="no key")
        send(method, path, body=body, headers={"X-Admin-Key": "wrong"}, label="wrong key")
    # Unparseable JSON is reported before the key is checked; bad fields and queries after.
    send("POST", "/api/check", raw=b"{bad", label="bad JSON, no key")
    send("POST", "/admin/banned", raw=b"{bad", label="bad JSON, no key")
    send("POST", "/api/check", body={}, label="missing field, no key")
    send("POST", "/admin/banned", body={}, label="missing field, no key")
    send("GET", "/admin/events?limit=abc", label="bad query, no key")

    # ---- empty server ----
    send("GET", "/admin/devices", auth="admin")
    send("GET", "/admin/feeds", auth="admin")
    send("GET", "/admin/banned", auth="admin")
    send("GET", "/admin/banned", auth="admin", headers={"Accept-Encoding": "gzip"}, label="gzip, large")
    send("GET", "/admin/events", auth="admin")
    send("GET", "/admin/events", auth="admin", headers={"Accept-Encoding": "gzip"}, label="gzip, small")
    send("GET", "/admin/stats", auth="admin")
    send("GET", "/admin/adblock/allow", auth="admin")
    send("POST", "/admin/alerts/test", auth="admin")

    # ---- devices ----
    run.add_device("dev", {"name": "kid-pc"})
    run.add_device("other", {"name": "tablet ü", "kind": "android", "extra": 1})
    run.add_device("idle", {"name": ""})
    send("GET", "/admin/devices", auth="admin")
    # A valid key updates last_seen even when the request fails validation.
    send("POST", "/api/check", auth="other", body={}, label="valid key, missing url")
    send("GET", "/admin/devices", auth="admin", label="last_seen after failed request")

    # ---- bad input ----
    bad_bodies = (b"", b"{bad", b'{"url": "a",}', b"[]", b'"text"', b"5", b"null", b"true", b"{}")
    for path, auth in (("/api/check", "dev"), ("/api/proceed", "dev"), ("/admin/devices", "admin"),
                       ("/admin/banned", "admin"), ("/admin/adblock/allow", "admin")):
        for raw in bad_bodies:
            send("POST", path, auth=auth, raw=raw, label=repr(raw))
        send("POST", path, auth=auth, label="no body")
    for body in (
        {"url": 5}, {"url": None}, {"url": ["a"]}, {"url": "https://a.test", "title": None},
        {"url": "https://a.test", "text": 5}, {"url": "https://a.test", "rating": False},
        {"title": 1, "text": 2, "rating": 3},
        {"url": "https://a.test", "text": "a" * 20001},
        {"url": "https://a.test", "rating": "a" * 201},
        {"url": "https://a.test", "text": "é" * 20001, "rating": "é" * 201},
    ):
        send("POST", "/api/check", auth="dev", body=body, label=str(body)[:80])
    send("POST", "/api/proceed", auth="dev", body={"url": 1})
    send("POST", "/admin/devices", auth="admin", body={"name": 1, "kind": None})
    send("POST", "/admin/banned", auth="admin", body={"domain": 1, "reason": 2})
    for ctype in ("text/plain", "application/x-www-form-urlencoded"):
        send("POST", "/api/check", auth="dev", body={"url": "https://a.test"}, ctype=ctype, label=ctype)
    for ctype in (None, "application/json; charset=utf-8", "application/problem+json"):
        send("POST", "/api/check", auth="dev", body={"url": "https://ctype.test/" + str(ctype)},
             ctype=ctype, label=str(ctype))
    for query in ("limit=abc", "limit=1.5", "limit=", "days=abc", "days=", "limit=x&days=y"):
        send("GET", "/admin/events?" + query, auth="admin")
    for query in ("days=abc", "days="):
        send("GET", "/admin/stats?" + query, auth="admin")

    # ---- scoring ----
    def check(url, title="", text="", rating="", **kw):
        send("POST", "/api/check", auth="dev",
             body={"url": url, "title": title, "text": text, "rating": rating}, label=kw.get("label", url[:80]))

    texts = (
        "pasta recipes", "nsfw porn hentai nude", "porn", "PORN XXX Erotica nudes", "pornography porns porn_x",
        "casino", "casino poker sportsbook place your bet", "place your bets", "buy weed",
        "buy xanax and visit a darkweb market or dark web market", "gore beheading snuff",
        "how to kill myself", "how to hurt yourself suicide method suicide methods",
        "don't tell your parents", "dont tell your mom", "send me pics", "send photos",
        "porn xxx hentai nsfw " * 10, "porn " * 8, "porn " * 7, "porn " * 8 + "word " * 1592,
        "porn " * 8 + "word " * 1593, "cumshot cum shots blowjob blowjobs creampie " * 3,
        "éporn porné xxxé ١xxx _xxx xxx_", "porn xxx nsfw　hentai\x1cgore" * 3,
        "İPORN ſnuff Kasino CASINO", "casino\npoker\tgore", "é" * 20000, "a " * 10000,
    )
    for i, text in enumerate(texts):
        check(f"https://text{i}.example/", "t", text, label=f"text {i}: {text[:40]!r}")
    check("https://title.example/", title="Casino poker porn")
    check("https://path.example/casino/poker?q=porn")
    for i, rating in enumerate((
        "RTA-5042-1996-1400-1577-RTA", "adult", "Mature", "18+", "x 18+ y", "explicit", "general",
        "adulthood", "safe for kids", "ADULT " + "z" * 100, "é" * 55 + " adult " + "é" * 100, "é" * 200,
    )):
        check(f"https://rating{i}.example/", rating=rating, label=f"rating {rating[:40]!r}")

    # ---- odd URLs ----
    urls = (
        "", "not a url", "http://", "https://", "//scheme-relative.test/x", "example.com/path",
        "HTTP://WWW.Example.COM:8080/Path", "http://www.www.double.test/", "http://trailing.test./",
        "http://user:pw@creds.test/", "http://a@b@two-at.test/", "http://porn.com@safe.test/",
        "http://safe.test@porn.test/", "http://[::1]:8080/", "http://[FE80::1%25eth0]/",
        "http://127.0.0.1/", "http://0x7f.1/", "http://xn--bcher-kva.de/", "http://bücher.de/",
        "http://BÜCHER.de/", "http://%70orn.test/", "file:///etc/hosts", "chrome://extensions",
        "about:blank", "data:text/html,porn", "mailto:a@mail.test", " http://leading-space.test/",
        "http://trailing-space.test /", "http://ta\tb.test/", "http://new\nline.test/",
        "\x01http://control.test/", "http:\\\\backslash.test\\", "http://back.test\\@porn.test/",
        "ht!tp://bang.test/", "1http://digit.test/", "http:/one-slash.test/", "http:///three.test/",
        "http://?q=1", "http://#frag", "http://:80/", "http://port.test:99999/", "http://port.test:abc/",
        "http://q.test?x=/y", "http://f.test#@porn.test", "http://xxx.test/", "https://www.pornhub.com/x",
        "https://sub.bet365.com/", "http://localhost/", "http://www./", "http://.dot.test/", "http://a..b/",
    )
    for url in urls:
        check(url, label=repr(url))
    for url in ("https://tracker.test/x", "HTTPS://WWW.Proceed.test/", ""):
        send("POST", "/api/proceed", auth="dev", body={"url": url})

    # Identical results for the same page are logged once; a changed result is logged again.
    for _ in range(3):
        check("https://spa.example/feed", "feed", "hello")
    check("https://spa.example/feed", "feed", "porn porn xxx nsfw hentai nude erotic")

    # ---- ban list ----
    for body in ({"domain": "bad.test"}, {"domain": "WWW.Upper.TEST", "reason": "why"},
                 {"domain": "single"}, {"domain": "bad.test", "reason": "again"}):
        send("POST", "/admin/banned", auth="admin", body=body)
    for url in ("https://bad.test/", "https://www.sub.bad.test/x", "https://notbad.test/",
                "https://upper.test/", "http://single/", "http://a.single/"):
        check(url, label="ban " + url)
    send("GET", "/admin/banned", auth="admin")
    send("GET", "/api/banned", auth="dev")
    send("GET", "/api/banned", auth="dev", headers={"Accept-Encoding": "gzip"}, label="gzip")
    send("DELETE", "/admin/banned/BAD.test", auth="admin")
    send("DELETE", "/admin/banned/never-banned.test", auth="admin")
    send("DELETE", "/admin/banned/pornhub.com", auth="admin")
    send("DELETE", "/admin/banned/a%2Fb", auth="admin")
    send("DELETE", "/admin/banned/b%C3%BCcher.de", auth="admin")
    check("https://bad.test/after-unban")
    send("GET", "/admin/banned", auth="admin")

    # ---- feeds ----
    for kind in ("adult", "ads", "nope", "ADS"):
        send("POST", f"/admin/feeds/{kind}/refresh", auth="admin")
    send("POST", "/admin/feeds/a%2Fb/refresh", auth="admin")
    send("GET", "/admin/feeds", auth="admin")

    # ---- ad blocking ----
    send("GET", "/api/adblock", auth="dev")
    send("GET", "/api/adblock?since=0", auth="dev")
    send("GET", "/api/adblock?since=", auth="dev")
    for domain in ("", "   ", "www."):
        send("POST", "/admin/adblock/allow", auth="admin", body={"domain": domain}, label=repr(domain))
    for domain in ("  WWW.Keep.TEST  ", "second.test"):
        send("POST", "/admin/adblock/allow", auth="admin", body={"domain": domain})
    send("GET", "/admin/adblock/allow", auth="admin")
    results = send("GET", "/api/adblock?since=0", auth="dev")
    run.store("version", results, "version")
    send("GET", "/api/adblock?since={version}", auth="dev")
    send("DELETE", "/admin/adblock/allow/KEEP.test", auth="admin")
    send("DELETE", "/admin/adblock/allow/a%2Fb", auth="admin")
    send("GET", "/api/adblock?since={version}", auth="dev")
    send("GET", "/admin/adblock/allow", auth="admin")

    # ---- events and stats ----
    # Give the five top domains distinct counts, so their order has no ties.
    for rank, n in enumerate((15, 14, 13, 12, 11)):
        for i in range(n):
            check(f"https://porn-top{rank}.test/{i}")
    for query in (
        "", "limit=1", "limit=0", "limit=-1", "limit=5000", "limit=%205", "verdict=block", "verdict=warn",
        "verdict=allow", "verdict=", "verdict=nope", "days=0", "days=7", "days=-1", "days=0.5",
        "verdict=block&days=1&limit=3", "unknown=1",
    ):
        send("GET", "/admin/events?" + query, auth="admin")
    send("GET", "/admin/events", auth="admin", headers={"Accept-Encoding": "gzip"}, label="gzip")
    for query in ("", "days=30", "days=0", "days=-1", "days=0.5"):
        send("GET", "/admin/stats?" + query, auth="admin")

    # ---- deleting a device ----
    send("DELETE", "/admin/devices/{dev_id}", auth="admin")
    send("DELETE", "/admin/devices/unknown", auth="admin")
    send("GET", "/api/banned", auth="dev", label="deleted device")
    send("GET", "/admin/devices", auth="admin")
    send("GET", "/admin/events?limit=5", auth="admin", label="events of a deleted device")

    # ---- malformed URLs, last: Rust logs an event for these and Python does not ----
    for url in ("http://[bad", "http://bad]/", "http://[not-an-ip]/", "http://a℀b.test/"):
        send("POST", "/api/check", auth="other", body={"url": url}, accept=malformed, label=repr(url))
        send("POST", "/api/proceed", auth="other", body={"url": url}, accept=malformed, label=repr(url))


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    run = Run(Server(argv[0], argv[2]), Server(argv[1], argv[2]))
    problem = preflight(run.servers)
    if problem:
        print(problem, file=sys.stderr)
        return 2
    scenario(run)
    print(f"{run.count} requests, {run.failures} differences")
    return 1 if run.failures else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
