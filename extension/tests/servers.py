"""A stand-in for the app, and one for the sites that files come from. On 127.0.0.1 only."""

import gzip
import json
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

FILE = b"multi streams " * 20_000
# One empty page.
PDF = b"""%PDF-1.4
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]>>endobj
trailer<</Root 1 0 R>>
"""


class Quiet(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def answer(self, status, body=b"", **headers):
        self.send_response(status)
        for name, value in headers.items():
            for one in value if isinstance(value, tuple) else (value,):
                self.send_header(name.replace("_", "-"), one)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def body(self):
        return self.rfile.read(int(self.headers.get("Content-Length", 0)))


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, handler, port=0):
        self.asked = []
        super().__init__(("127.0.0.1", port), handler)
        self.port = self.server_address[1]
        threading.Thread(target=self.serve_forever, args=(0.05,), daemon=True).start()

    def handle_error(self, *_):
        """The browser hanging up is part of the tests."""

    def stop(self):
        self.shutdown()
        self.server_close()


class App:
    """Answers as the app does, or as badly as a test wants."""

    def __init__(self):
        self.port = 0
        self.reset()

    def reset(self):
        self.asked = []
        self.offers = {}
        self.ready = {}
        self.confirmed = set()
        self.started = []
        self.refuse = None
        self.think = 0
        self.confirm = lambda token: 200

    def open(self, port=0):
        app = self
        self.closed = False

        class Handler(Quiet):
            def respond(self):
                if app.closed:
                    self.close_connection = True
                else:
                    app.respond(self)

            do_GET = do_POST = do_OPTIONS = respond

        self.server = Server(Handler, port)
        self.port = self.server.port

    def close(self):
        # Also for connections Chrome still holds, as when a program ends.
        self.closed = True
        self.server.stop()

    def respond(self, request):
        body = request.body()
        self.asked.append((request.command, request.path, list(request.headers.items())))
        own = {"Content_Type": "application/json"}
        if origin := request.headers.get("Origin"):
            own |= {"Access_Control_Allow_Origin": origin, "Vary": "Origin"}

        def say(status, content):
            request.answer(status, json.dumps(content).encode(), **own)

        if request.command == "OPTIONS":
            own |= {
                "Access_Control_Allow_Headers": "Content-Type",
                "Access_Control_Allow_Methods": "GET, POST",
                "Access_Control_Allow_Private_Network": "true",
            }
            request.answer(204, **own)
        elif request.path == "/ping":
            say(200, {"app": "multi-streams", "version": "0.0.0", "api": 1})
        elif request.path == "/add":
            offer = json.loads(body)
            assert offer.pop("later") is True
            token = str(uuid.uuid4())
            self.offers[token] = offer
            self.ready[token] = time.monotonic() + self.think
            say(202, {"token": token})
        elif request.path == "/answers":
            tokens = json.loads(body)["tokens"]
            end = time.monotonic() + 0.25
            answers = {}
            while not answers and time.monotonic() < end:
                time.sleep(0.01)
                now = time.monotonic()
                answer = {"reason": self.refuse} if self.refuse else {}
                answers = {token: answer for token in tokens if self.ready[token] <= now}
            say(200, {"answers": answers})
        elif request.path == "/confirm":
            token = json.loads(body)["token"]
            status = self.confirm(token)
            if status == 200 and token in self.offers:
                self.started.append(self.offers.pop(token))
                self.confirmed.add(token)
            if status == 200 and token in self.confirmed:
                return say(200, {})
            request.answer(410 if status == 200 else status, **own)

    def headers_of(self, path):
        return [(how, headers) for how, asked, headers in self.asked if asked == path]


class Site(Quiet):
    """Reached by several names, all of them this PC. Under .localhost, as Chrome holds back files
    from other places without https."""

    def do_GET(self):
        self.server.asked.append(f"{self.command} {self.path}")
        path = self.path.split("?")[0]
        port = self.server.server_address[1]
        if path == "/":
            self.answer(200, b"<!doctype html><title>Files</title>", Content_Type="text/html")
        elif path == "/sign-in":
            name = self.headers["Host"].split(":")[0].split(".")[0]
            cookie = f"session={name}-secret; Path=/; HttpOnly"
            self.answer(200, b"in", Content_Type="text/html", Set_Cookie=cookie)
        elif path == "/moved.zip":
            to = f"http://store.localhost:{port}/signed.zip?key=1"
            self.answer(302, Location=to)
        elif path == "/signed.zip" and "session=store-secret" not in self.headers["Cookie"]:
            self.answer(403)
        elif path == "/library.dll":
            self.file('attachment; filename="Library.DLL"')
        elif path == "/named":
            self.file('attachment; filename="report 2026.pdf"')
        elif path == "/strict":
            cookies = "guarded=yes; Path=/; SameSite=Strict", "loose=yes; Path=/"
            self.answer(200, b"in", Content_Type="text/html", Set_Cookie=cookies)
        elif path == "/apart":
            cookie = "apart=yes; Path=/; Secure; SameSite=None; Partitioned"
            self.answer(200, b"in", Content_Type="text/html", Set_Cookie=cookie)
        elif path == "/secretive":
            head = {"Content_Type": "text/html", "Referrer_Policy": "no-referrer"}
            self.answer(200, b"<!doctype html><title>Files</title>", **head)
        elif path == "/shown.txt":
            self.answer(200, FILE, Content_Type="text/plain")
        elif path == "/packed.csv":
            head = {"Content_Encoding": "gzip", "Content_Disposition": "attachment"}
            self.answer(200, gzip.compress(FILE), Content_Type="text/csv", **head)
        else:
            self.file("attachment")

    def do_POST(self):
        self.server.asked.append(f"{self.command} {self.path}")
        self.body()
        if self.path == "/report.pdf":
            return self.answer(200, PDF, Content_Type="application/pdf")
        self.file('attachment; filename="export.csv"')

    def file(self, disposition):
        kind = "application/octet-stream"
        self.answer(200, FILE, Content_Type=kind, Content_Disposition=disposition)
