"""Tries the extension in a real Chrome with the real program, which stays in the tray, and a server
of files. Everything is on this PC, and nothing is shown on the desktop.

    python extension/tests/app.py --program multi-streams.exe [--work FOLDER] [part of a test's name]

Needs Windows, Chrome and Python 3.12. Ends with 77 where there is no Chrome.
"""

import argparse
import ctypes
import json
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.request
from ctypes import wintypes
from pathlib import Path

# Chrome refuses an extension that has a __pycache__ anywhere.
sys.dont_write_bytecode = True

from chrome import CHROME, wait_for  # noqa: E402
from run import World  # noqa: E402
from servers import Quiet, Server  # noqa: E402

SKIPPED = 77
SIZE = 3 * 1024 * 1024 + 11


def contents(name):
    """Each file has its own, so that a mix-up shows."""
    line = f"multi streams, {name}\n".encode()
    return (line * (SIZE // len(line) + 1))[:SIZE]


class Files(Quiet):
    """Under the two names this PC has everywhere, so that a redirect leads to another site. Each
    asks for its own cookie."""

    def do_GET(self):
        path, _, query = self.path.partition("?")
        is_app = "Sec-Fetch-Mode" not in self.headers
        self.server.asked.append(("app" if is_app else "chrome", path))
        if self.server.on_app and is_app:
            self.server.on_app(path)
        if is_app:
            time.sleep(self.server.slowness)
        host = self.headers["Host"].split(":")[0]
        port = self.server.server_address[1]
        if path == "/":
            self.answer(200, b"<!doctype html><title>Files</title>", Content_Type="text/html")
        elif path == "/sign-in":
            cookie = f"session={host}-secret; Path=/; HttpOnly"
            self.answer(200, b"in", Content_Type="text/html", Set_Cookie=cookie)
        elif path.startswith("/moved/"):
            name = path.removeprefix("/moved/")
            self.answer(302, Location=f"http://localhost:{port}/members/{name}?key=1")
        elif path.startswith("/members/") and (
            f"session={host}-secret" not in self.headers.get("Cookie", "")
        ):
            self.answer(403)
        elif path.startswith("/once/") and is_app:
            page = b"<!doctype html>This link has run out. Please sign in."
            self.answer(200, page, Content_Type="text/html")
        else:
            self.file(path.rsplit("/", 1)[1])

    do_HEAD = do_GET

    def file(self, name):
        whole = contents(name)
        head = {
            "Content_Type": "application/octet-stream",
            "Content_Disposition": f'attachment; filename="{name}"',
            "ETag": f'"{name}"',
            "Accept_Ranges": "bytes",
        }
        asked = re.fullmatch(r"bytes=(\d+)-(\d*)", self.headers.get("Range", ""))
        if not asked:
            return self.answer(200, whole, **head)
        first, last = int(asked[1]), min(int(asked[2] or SIZE), SIZE - 1)
        if first >= SIZE:
            return self.answer(416, Content_Range=f"bytes */{SIZE}")
        head["Content_Range"] = f"bytes {first}-{last}/{SIZE}"
        self.answer(206, whole[first : last + 1], **head)


user32 = ctypes.WinDLL("user32")
user32.FindWindowExW.argtypes = [wintypes.HWND, wintypes.HWND, wintypes.LPCWSTR, wintypes.LPCWSTR]
user32.FindWindowExW.restype = wintypes.HWND
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
on_window = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)


def process_of(window):
    process = wintypes.DWORD()
    user32.GetWindowThreadProcessId(wintypes.HWND(window), ctypes.byref(process))
    return process.value


class App:
    """The program, with data and downloads folders of its own."""

    def __init__(self, program, folder):
        self.program = program
        self.data, self.out = folder / "data", folder / "out"
        self.data.mkdir(parents=True)
        self.out.mkdir()
        settings = {"welcomeDone": True, "defaultDestinationDir": str(self.out)}
        (self.data / "app-settings.json").write_text(json.dumps(settings), "utf-8")
        with socket.socket() as free:
            free.bind(("127.0.0.1", 0))
            self.port = free.getsockname()[1]
        self.process = None
        self.has_shown = False

    def reset(self):
        """What the stand-in for the app needs between two tests."""

    def open(self):
        self.process = subprocess.Popen(
            [
                self.program,
                f"--data-folder={self.data}",
                f"--browser-port={self.port}",
                "--started-by-windows",
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        def answers():
            assert self.process.poll() is None, "the program ended"
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/ping", timeout=2) as ping:
                    return json.load(ping)["app"] == "multi-streams"
            except OSError:
                return False

        wait_for(answers, "the program to answer")

    def kill(self):
        self.process.kill()
        self.process.wait(20)

    def quit(self):
        """As when the user signs out."""
        window = None
        while window := user32.FindWindowExW(None, window, "MultiStreams.Notices", None):
            if process_of(window) == self.process.pid:
                user32.PostMessageW(window, 0x0016, 1, 0)
                assert self.process.wait(20) == 0
                return
        raise AssertionError("the program doesn't listen")

    def look_at_windows(self):
        def look(window, _):
            if process_of(window) == self.process.pid and user32.IsWindowVisible(window):
                self.has_shown = True
            return True

        user32.EnumWindows(on_window(look), 0)

    def files(self):
        return sorted(file.name for file in self.out.iterdir())

    def knows(self, name):
        """Whether it goes on with this at its next start, or is done with it."""
        saved = [*self.data.glob("downloads/*/manifest.json"), self.data / "history.json"]
        return any(name in file.read_text("utf-8") for file in saved if file.exists())

    def waiting(self):
        """How many links it will ask the user about. Which, nobody can read."""
        file = self.data / "waiting.json"
        return len(json.loads(file.read_text("utf-8"))) if file.exists() else 0


class RealWorld(World):
    """Everything the app gets is new for each test, as its list of downloads stays."""

    def url(self, path, host="127.0.0.1"):
        return super().url(path, host)

    def click(self, url, **attributes):
        # Each in a page of its own, as Chrome asks before a second download of the same one.
        page = self.chrome.open(self.url("/"))
        super().click(url, page, **attributes)

    def arrive(self, *names):
        """Whole and in the app's folder, and nothing of them in Chrome."""
        wait_for(lambda: set(names) <= set(self.app.files()), f"{names} to arrive", 60)
        for name in names:
            assert self.read(name) == contents(name), f"{name} is not whole"
        wait_for(lambda: not self.kept() and not self.notes(), "Chrome to let go")
        assert self.files() == [], self.files()

    def read(self, name):
        """The app may still have it open for a moment after it got its name."""
        end = time.monotonic() + 5
        while True:
            try:
                return (self.app.out / name).read_bytes()
            except PermissionError:
                if time.monotonic() > end:
                    raise
                time.sleep(0.05)

    def stays(self, name):
        """In Chrome, whole."""

        def is_done():
            return [item["state"] for item in self.kept()] == ["complete"] and not self.notes()

        wait_for(is_done, f"Chrome to finish {name}", 60)
        assert self.files() == [name], self.files()
        assert (self.chrome.downloads / name).read_bytes() == contents(name)

    def has_it(self, name):
        kept = self.chrome.downloads / name
        return kept.exists() and kept.read_bytes() == contents(name)


def a_click_arrives_in_the_apps_folder_by_itself(world):
    world.click(world.url("/plain.zip"))
    world.arrive("plain.zip")


def it_is_there_with_the_sites_sign_in(world):
    world.chrome.open(world.url("/sign-in")).close()
    world.click(world.url("/members/private.zip"))
    world.arrive("private.zip")


def it_is_there_after_a_redirect_to_a_site_with_a_sign_in(world):
    world.chrome.open(world.url("/sign-in", "localhost")).close()
    world.click(world.url("/moved/moved.zip"))
    world.arrive("moved.zip")


def twenty_clicks_at_once_all_arrive(world):
    names = [f"many-{at}.zip" for at in range(20)]
    # From one page, as a user would, so that they are as close together as can be.
    world.page = world.chrome.open(world.url("/"))
    for name in names:
        World.click(world, world.url(f"/{name}"), world.page, target="_blank")
    world.arrive(*names)


def fifty_clicks_on_a_slow_site_all_arrive(world):
    names = [f"slow-{at}.zip" for at in range(50)]
    world.page = world.chrome.open(world.url("/"))
    world.site.slowness = 0.5
    try:
        for name in names:
            World.click(world, world.url(f"/{name}"), world.page, target="_blank")
        wait_for(lambda: set(names) <= set(world.app.files()), "all to arrive", 120)
    finally:
        world.site.slowness = 0
    world.arrive(*names)


def a_page_in_place_of_the_file_leaves_it_to_chrome(world):
    world.click(world.url("/once/once.zip"))
    world.stays("once.zip")
    assert "once.zip" not in world.app.files()
    assert "web page" in world.inside("chrome.storage.session.get('refused')")["refused"]["reason"]


def a_page_cant_put_a_library_into_the_folder(world):
    world.click(world.url("/version.dll"))
    wait_for(lambda: [i["danger"] for i in world.kept()] == ["file"], "Chrome to ask the user")
    time.sleep(1)
    assert "version.dll" not in world.app.files() + world.files()


def what_explorer_would_act_on_is_made_harmless(world):
    world.click(world.url("/a.library-ms"))
    wait_for(lambda: "a.library-ms.download" in world.app.files(), "it to arrive")
    assert "a.library-ms" not in world.app.files()


def one_that_the_app_cannot_have_stays_in_chrome(world):
    # Chrome has it by now, and nobody else gets it.
    world.click(world.url("/plain-2.zip"))
    world.arrive("plain-2.zip")
    world.site.on_app = lambda path: world.app.kill()
    world.click(world.url("/taken-away.zip"))
    world.stays("taken-away.zip")
    world.site.on_app = None
    world.app.open()
    assert not world.app.knows("taken-away.zip")


def a_closed_app_leaves_it_to_chrome(world):
    world.app.quit()
    world.click(world.url("/closed.zip"))
    world.stays("closed.zip")
    world.app.open()
    assert not world.app.knows("closed.zip")
    # And the next one goes to the app again, without anything done in Chrome.
    world.clean()
    world.click(world.url("/open-again.zip"))
    world.arrive("open-again.zip")


def killed_at_any_moment_one_of_them_has_it(world):
    ends = {"app": 0, "Chrome": 0, "both": 0}
    for at in range(30):
        world.clean()
        name = f"killed-{at}.zip"
        begun = threading.Event()
        world.site.on_app = lambda path: begun.set()
        waiting = world.app.waiting()
        world.click(world.url(f"/{name}"))
        # From the app's first question to the site on, which comes before its answer to Chrome.
        assert begun.wait(20), "the app never asked for it"
        time.sleep(at * 0.002)
        world.app.kill()
        world.site.on_app = None
        wait_for(lambda: not world.notes(), "the extension to settle it", 60)

        def app_has_it():
            # Taken, but not begun: it is offered to the user from then on.
            return world.app.knows(name) or world.app.waiting() > waiting

        def is_settled():
            return app_has_it() or world.has_it(name)

        try:
            wait_for(is_settled, f"anybody to have {name}", 40)
        except AssertionError:
            raise AssertionError(f"neither has {name}, killed after {at * 2} ms") from None
        # Chrome may be about to have it as well.
        time.sleep(0.3)
        found = app_has_it(), world.has_it(name)
        ends["both" if all(found) else "app" if found[0] else "Chrome"] += 1
        world.app.open()
    print("  who had it:", ends)
    assert ends["app"] and ends["Chrome"], "it was always killed at the same moment"


TESTS = [
    a_click_arrives_in_the_apps_folder_by_itself,
    it_is_there_with_the_sites_sign_in,
    it_is_there_after_a_redirect_to_a_site_with_a_sign_in,
    twenty_clicks_at_once_all_arrive,
    fifty_clicks_on_a_slow_site_all_arrive,
    a_page_in_place_of_the_file_leaves_it_to_chrome,
    a_page_cant_put_a_library_into_the_folder,
    what_explorer_would_act_on_is_made_harmless,
    one_that_the_app_cannot_have_stays_in_chrome,
    a_closed_app_leaves_it_to_chrome,
    killed_at_any_moment_one_of_them_has_it,
]


def main():
    options = argparse.ArgumentParser()
    options.add_argument("--program", required=True, help="multi-streams.exe")
    options.add_argument("--work", type=Path, help="where the profile and the data go")
    options.add_argument("part", nargs="?", default="")
    options = options.parse_args()
    sys.stdout.reconfigure(encoding="utf-8")
    if not Path(CHROME).exists():
        print("There is no Chrome on this PC, so this can't be tried:", CHROME)
        return SKIPPED
    if options.work:
        options.work.mkdir(parents=True, exist_ok=True)

    site = Server(Files)
    site.on_app = None
    site.slowness = 0
    app = App(options.program, Path(tempfile.mkdtemp(dir=options.work)))
    app.open()
    is_over = threading.Event()

    def watch():
        while not is_over.wait(0.05):
            app.look_at_windows()

    failed = 0
    world = None
    try:
        threading.Thread(target=watch, daemon=True).start()
        world = RealWorld(options.work, app, site)
        print(world.chrome.version, world.chrome.id)
        for test in (test for test in TESTS if options.part in test.__name__):
            world.clean()
            began = time.monotonic()
            try:
                test(world)
                assert not app.has_shown, "a window came"
                result = "ok"
            except Exception:
                traceback.print_exc(file=sys.stdout)
                print("  Chrome's list:", json.dumps(world.kept())[:1500])
                print("  The app's folder:", app.files())
                result = "FAILED"
                failed += 1
            print(f"{result} {test.__name__} ({time.monotonic() - began:.1f} s)", flush=True)
        if not failed:
            app.quit()
    finally:
        is_over.set()
        if world:
            world.chrome.close()
        if app.process.poll() is None:
            app.kill()
    print(f"{failed} failed" if failed else "all passed")
    return failed > 0


if __name__ == "__main__":
    sys.exit(main())
