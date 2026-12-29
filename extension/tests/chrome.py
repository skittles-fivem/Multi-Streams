"""Starts a real Chrome of its own, unseen, and talks to it over a pipe.

A pipe, as Chrome only loads an unpacked extension on request that way: it ignores
--load-extension.
"""

import json
import msvcrt
import os
import queue
import subprocess
import threading
import time
from pathlib import Path

CHROME = r"C:\Program Files\Google\Chrome\Application\chrome.exe"


class Chrome:
    def __init__(self, folder: Path, extension: Path, in_private=False):
        self.downloads = folder / "downloads"
        self.downloads.mkdir(parents=True)
        profile = folder / "profile"
        (profile / "Default").mkdir(parents=True)
        preferences = {
            "download": {"default_directory": str(self.downloads), "prompt_for_download": False}
        }
        (profile / "Default" / "Preferences").write_text(json.dumps(preferences))

        to_chrome, self._write = os.pipe()
        self._read, from_chrome = os.pipe()
        handles = [msvcrt.get_osfhandle(end) for end in (to_chrome, from_chrome)]
        for handle in handles:
            os.set_handle_inheritable(handle, True)
        start = subprocess.STARTUPINFO(lpAttributeList={"handle_list": handles})
        self.process = subprocess.Popen(
            [
                CHROME,
                "--headless=new",
                f"--user-data-dir={profile}",
                "--remote-debugging-pipe",
                f"--remote-debugging-io-pipes={handles[0]},{handles[1]}",
                "--enable-unsafe-extension-debugging",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                # Nothing but this PC, whatever Chrome wants to look up.
                "--host-resolver-rules=MAP *.localhost 127.0.0.1, MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE localhost",
                "about:blank",
            ],
            startupinfo=start,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        os.close(to_chrome)
        os.close(from_chrome)
        self._answers: dict[int, queue.Queue] = {}
        self._last = 0
        self._lock = threading.Lock()
        threading.Thread(target=self._listen, daemon=True).start()

        self.version = self.ask("Browser.getVersion")["product"]
        self.id = self.ask(
            "Extensions.loadUnpacked", path=str(extension), enableInIncognito=in_private
        )["id"]
        # One of the extension's own pages, to look at Chrome's downloads from.
        self.inside = self.open(f"chrome-extension://{self.id}/options.html")

    def _listen(self):
        rest = b""
        while True:
            try:
                piece = os.read(self._read, 1 << 16)
            except OSError:
                piece = b""
            if not piece:
                return
            *whole, rest = (rest + piece).split(b"\0")
            for message in map(json.loads, whole):
                if waiting := self._answers.pop(message.get("id"), None):
                    waiting.put(message)

    def ask(self, method, session=None, **params):
        with self._lock:
            self._last += 1
            answer = self._answers[self._last] = queue.Queue()
            message = {"id": self._last, "method": method, "params": params}
            if session:
                message["sessionId"] = session
            os.write(self._write, json.dumps(message).encode() + b"\0")
        message = answer.get(timeout=30)
        if "error" in message:
            raise RuntimeError(f"{method}: {message['error']['message']}")
        return message["result"]

    def targets(self, kind):
        found = self.ask("Target.getTargets", filter=[{}])["targetInfos"]
        return [target for target in found if target["type"] == kind]

    def attach(self, target_id):
        return Tab(self, target_id)

    def open(self, url):
        tab = self.attach(self.ask("Target.createTarget", url=url)["targetId"])
        tab.wait_until_loaded(url)
        return tab

    def stop_worker(self):
        """As Chrome does when a worker was idle for a while, or when memory is short."""

        def running():
            return [t["targetId"] for t in self.targets("service_worker") if self.id in t["url"]]

        for worker in running():
            self.ask("Target.closeTarget", targetId=worker)
        wait_for(lambda: not running(), "the worker to stop")

    def close(self):
        try:
            self.ask("Browser.close")
            self.process.wait(20)
        except Exception:
            # This one only, and what it started.
            pid = str(self.process.pid)
            subprocess.run(["taskkill", "/F", "/T", "/PID", pid], capture_output=True)
            self.process.wait(20)
        os.close(self._write)


class Tab:
    def __init__(self, chrome, target_id):
        self.chrome = chrome
        self.target_id = target_id
        answer = chrome.ask("Target.attachToTarget", targetId=target_id, flatten=True)
        self.session = answer["sessionId"]

    def run(self, script):
        """What the script comes to. As if the user had just clicked."""
        answer = self.chrome.ask(
            "Runtime.evaluate",
            self.session,
            expression=script,
            awaitPromise=True,
            returnByValue=True,
            userGesture=True,
        )
        if "exceptionDetails" in answer:
            raise RuntimeError(json.dumps(answer["exceptionDetails"])[:600])
        return answer["result"].get("value")

    def wait_until_loaded(self, url):
        script = f"location.href.startsWith({json.dumps(url)}) && document.readyState"
        wait_for(lambda: self.run(script) == "complete", f"{url} to load")

    def go(self, url):
        self.chrome.ask("Page.navigate", self.session, url=url)
        self.wait_until_loaded(url)

    def close(self):
        self.chrome.ask("Target.closeTarget", targetId=self.target_id)


def wait_for(is_so, what, seconds=20):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if found := is_so():
            return found
        time.sleep(0.05)
    raise AssertionError(f"waited {seconds} s for {what}")
