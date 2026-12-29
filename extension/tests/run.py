"""Tries the extension in a real Chrome, against stand-ins for the app and for the web.

    python extension/tests/run.py [--work FOLDER] [--headers] [part of a test's name]

Needs Windows, Chrome and Python 3.12, nothing else. Chrome runs unseen with a new profile.
"""

import argparse
import json
import re
import shutil
import sys
import tempfile
import time
import traceback
from pathlib import Path

# Chrome refuses an extension that has a __pycache__ anywhere.
sys.dont_write_bytecode = True

from chrome import Chrome, wait_for  # noqa: E402
from servers import FILE, App, Server, Site  # noqa: E402

EXTENSION = Path(__file__).resolve().parent.parent


class World:
    def __init__(self, work, app, site, in_private=False):
        self.app, self.site = app, site
        folder = Path(tempfile.mkdtemp(dir=work))
        self.chrome = Chrome(folder, copy_for_tests(folder / "extension", [site.port, app.port, 1]), in_private)
        self.page = None
        self.wait_for_icon()

    def url(self, path, host="files.localhost"):
        return f"http://{host}:{self.site.port}{path}"

    def wait_for_icon(self):
        title = "chrome.action.getTitle({})"
        wait_for(lambda: self.inside(title) == "Multi Streams", "the icon to show the app")

    def inside(self, script):
        return self.chrome.inside.run(script)

    def click(self, url, page=None, **attributes):
        attributes = json.dumps({"href": url, **attributes})
        (page or self.page).run(
            "{ const a = document.createElement('a');"
            f"Object.assign(a, {attributes}); document.body.append(a); a.click(); }}"
        )

    def kept(self):
        """What Chrome's list of downloads says."""
        return self.inside("chrome.downloads.search({})")

    def files(self):
        return sorted(p.name for p in self.chrome.downloads.iterdir())

    def notes(self):
        stored = self.inside("chrome.storage.session.get()")
        return [key for key in stored if key.startswith("handoff-")]

    def app_has(self, *urls):
        """The app started these and Chrome has no trace of them."""
        wait_for(lambda: len(self.app.started) >= len(urls), "the app to start it")
        wait_for(lambda: not self.kept() and not self.notes(), "Chrome to let go of it")
        assert sorted(offer["url"] for offer in self.app.started) == sorted(urls)
        assert self.files() == [], self.files()

    def chrome_has(self, *names):
        """Chrome finished these and the app started nothing."""

        def is_done():
            items = [item for item in self.kept() if item["state"] == "complete"]
            return len(items) >= len(names) and not self.notes()

        wait_for(is_done, "Chrome to finish it", 30)
        assert self.files() == sorted(names), self.files()
        assert all((self.chrome.downloads / name).read_bytes() == FILE for name in names)
        assert [item["state"] for item in self.kept()] == ["complete"] * len(names)
        assert self.app.started == []

    def settings(self, **changes):
        self.inside(f"chrome.storage.local.set({json.dumps(changes)})")

    def clean(self):
        # A page that has downloaded once has to ask the user before it does again.
        if self.page:
            self.page.close()
        self.page = self.chrome.open(self.url("/"))
        self.app.reset()
        self.site.asked.clear()
        self.inside("chrome.downloads.erase({}).then(() => chrome.storage.local.clear())")
        self.inside("chrome.storage.session.clear()")
        for file in self.chrome.downloads.iterdir():
            file.unlink()


def copy_for_tests(to, ports):
    """The extension as it is, but for the ports: the real app may be running on this PC. Before
    the app's comes one of another program's, and after it one where nobody listens."""
    shutil.copytree(EXTENSION, to, ignore=shutil.ignore_patterns("tests"))
    script = to / "app.js"
    text, count = re.subn(
        r"const PORTS = \[.*\];", f"const PORTS = {ports};", script.read_text("utf-8")
    )
    assert count == 1
    script.write_text(text, "utf-8")
    # Nothing can click in a menu of Chrome's own.
    with open(to / "background.js", "a", encoding="utf-8") as script:
        script.write("\nglobalThis.clickMenu = sendLink;\n")
    return to


def a_plain_click_goes_to_the_app(world):
    world.click(world.url("/plain.zip"))
    world.app_has(world.url("/plain.zip"))
    [offer] = world.app.started
    assert offer["fileName"] == "plain.zip"
    assert offer["pageUrl"] == offer["browser"]["referer"] == world.url("/")
    assert offer["browser"]["name"] == "Chrome"
    assert "Chrome/" in offer["browser"]["userAgent"]
    assert "minBytes" not in offer


def only_the_app_is_offered_it_and_it_can_tell_who_asks(world):
    # Downloads close together share what was found out about the ports.
    time.sleep(1.2)
    world.click(world.url("/plain.zip"))
    world.app_has(world.url("/plain.zip"))
    # The other program was asked who it is, and no more.
    assert not [asked for asked in world.site.asked if asked.startswith("POST")]
    assert "GET /ping" in world.site.asked
    origins = {how: dict(headers).get("Origin") for how, _, headers in world.app.asked}
    assert origins == {"GET": None, "POST": f"chrome-extension://{world.chrome.id}"}


def a_redirect_sends_the_final_link_and_the_cookies_of_both_sites(world):
    for host in ("files.localhost", "store.localhost", "other.localhost"):
        world.chrome.open(world.url("/sign-in", host)).close()
    world.click(world.url("/moved.zip"))
    world.app_has(world.url("/signed.zip?key=1", "store.localhost"))
    cookies = world.app.started[0]["browser"]["cookies"]
    assert {(c["domain"], c["value"]) for c in cookies} == {
        ("files.localhost", "files-secret"),
        ("store.localhost", "store-secret"),
    }
    assert set(cookies[0]) == {"name", "value", "domain", "hostOnly", "path", "secure"}


def the_name_the_server_gives_is_sent(world):
    world.click(world.url("/named"))
    world.app_has(world.url("/named"))
    assert world.app.started[0]["fileName"] == "report 2026.pdf"


def the_name_the_page_gives_is_sent(world):
    world.click(world.url("/named-by-page.bin"), download="holiday.zip")
    world.app_has(world.url("/named-by-page.bin"))
    # The server's own Content-Disposition has no name, so the page's counts.
    assert world.app.started[0]["fileName"] == "holiday.zip"


def an_excluded_site_keeps_its_downloads(world):
    world.settings(sites=["localhost"])
    world.click(world.url("/plain.zip"))
    world.chrome_has("plain.zip")
    assert not world.app.headers_of("/add")


def nothing_is_taken_when_turned_off(world):
    world.settings(capture=False)
    world.click(world.url("/plain.zip"))
    world.chrome_has("plain.zip")
    assert not world.app.headers_of("/add")


def small_files_can_stay(world):
    world.settings(skipSmall=True, minMegabytes=1)
    world.click(world.url("/plain.zip"))
    world.chrome_has("plain.zip")
    assert not world.app.headers_of("/add")


def chrome_keeps_it_while_the_app_is_closed(world):
    world.app.close()
    try:
        world.click(world.url("/plain.zip"))
        world.chrome_has("plain.zip")
        title = world.inside("chrome.action.getTitle({})")
        assert "isn’t open" in title, title
    finally:
        world.app.open(world.app.port)
        world.inside("chrome.runtime.sendMessage('look').catch(() => {})")
        world.wait_for_icon()


def chrome_waits_for_a_slow_app(world):
    world.app.think = 6
    world.click(world.url("/plain.zip"))
    time.sleep(4)
    assert "plain.zip" not in world.files()
    world.app_has(world.url("/plain.zip"))


def chrome_keeps_it_when_the_app_takes_too_long(world):
    world.app.think = 13
    world.click(world.url("/plain.zip"))
    world.chrome_has("plain.zip")
    time.sleep(3)
    world.chrome_has("plain.zip")


def chrome_keeps_it_when_the_app_says_no(world):
    world.app.refuse = "The server said no."
    world.click(world.url("/plain.zip"))
    world.chrome_has("plain.zip")
    refused = world.inside("chrome.storage.session.get('refused')")["refused"]
    assert refused == {"host": "files.localhost", "reason": "The server said no."}


def chrome_downloads_it_anew_when_confirming_fails(world):
    world.app.confirm = lambda token: 410
    world.click(world.url("/named"))
    world.chrome_has("report 2026.pdf")
    assert len(world.app.headers_of("/add")) == 1, "it was taken again"


def chrome_downloads_it_anew_when_confirming_takes_too_long(world):
    world.app.confirm = lambda token: time.sleep(5) or 410
    world.click(world.url("/plain.zip"))
    world.chrome_has("plain.zip")


def stop_the_worker_while_it_confirms(world):
    waits = []
    world.app.confirm = lambda token: waits.append(token) or time.sleep(2.5) or 503
    world.click(world.url("/plain.zip"))
    wait_for(lambda: waits, "the question")
    world.chrome.stop_worker()
    [item] = world.kept()
    assert (item["state"], item["error"]) == ("interrupted", "USER_CANCELED")
    assert len(world.notes()) == 1


def a_worker_stopped_before_confirming_leaves_it_to_the_next_one(world):
    stop_the_worker_while_it_confirms(world)
    world.app.confirm = lambda token: 200
    world.inside("chrome.runtime.sendMessage('look').catch(() => {})")
    world.app_has(world.url("/plain.zip"))


def a_worker_stopped_for_too_long_gives_it_back(world):
    stop_the_worker_while_it_confirms(world)
    world.app.confirm = lambda token: 410
    # Its own timer wakes it, every 30 s.
    wait_for(lambda: world.files() and not world.notes(), "the timer", 45)
    world.chrome_has("plain.zip")


def a_worker_stopped_while_the_app_thinks_leaves_it_to_chrome(world):
    world.app.think = 3
    world.click(world.url("/plain.zip"))
    wait_for(lambda: world.app.headers_of("/add"), "the question")
    world.chrome.stop_worker()
    world.chrome_has("plain.zip")


def one_that_chrome_drops_while_the_app_thinks_isnt_lost(world):
    for refuse in (None, "No."):
        world.clean()
        world.app.think, world.app.refuse = 2, refuse
        world.click(world.url("/plain.zip"))
        wait_for(lambda: world.app.headers_of("/add"), "the question")
        [item] = world.kept()
        world.inside(f"chrome.downloads.cancel({item['id']})")
        if refuse:
            world.chrome_has("plain.zip")
        else:
            world.app_has(world.url("/plain.zip"))


def one_taken_off_the_list_while_the_app_thinks_is_not_started(world):
    world.app.think = 2
    world.click(world.url("/plain.zip"))
    wait_for(lambda: world.app.headers_of("/add"), "the question")
    [item] = world.kept()
    world.inside(f"chrome.downloads.cancel({item['id']})")
    world.inside(f"chrome.downloads.erase({{ id: {item['id']} }})")
    time.sleep(3)
    assert not world.app.headers_of("/confirm") and world.files() == []


def several_at_once_all_go_to_the_app(world):
    world.app.think = 0.5
    urls = [world.url(f"/file-{at}.zip") for at in range(8)]
    for url in urls:
        # Each in a tab of its own: a second link in one tab takes back the first.
        world.click(url, target="_blank")
    world.app_has(*urls)


def many_at_once_dont_wait_for_one_another(world):
    # Chrome has six connections to the app. These would take 13 s if each kept one.
    world.app.think = 2
    urls = [world.url(f"/file-{at}.zip") for at in range(40)]
    for url in urls:
        world.click(url, target="_blank")
    world.app_has(*urls)


def a_late_yes_is_asked_for_again(world):
    times = []
    world.app.confirm = lambda token: times.append(token) or time.sleep(4 * (len(times) == 1)) or 200
    world.click(world.url("/plain.zip"))
    world.app_has(world.url("/plain.zip"))
    time.sleep(1)
    assert len(times) == 2 and len(world.app.started) == 1
    assert world.site.asked.count("GET /plain.zip") == 1, "Chrome has it too"


def what_chrome_asks_about_first_stays_there(world):
    world.click(world.url("/library.dll"))
    wait_for(world.kept, "Chrome to have it")
    time.sleep(1)
    [item] = world.kept()
    assert item["danger"] == "file", item["danger"]
    assert not world.app.headers_of("/add")


def the_app_hears_what_kind_of_file_it_is_and_how_long(world):
    world.click(world.url("/plain.zip"))
    world.app_has(world.url("/plain.zip"))
    [offer] = world.app.started
    assert (offer["totalBytes"], offer["mimeType"]) == (len(FILE), "application/octet-stream")
    world.clean()
    # The length is that of the packed file, and the app will get another.
    world.click(world.url("/packed.csv"))
    world.app_has(world.url("/packed.csv"))
    [offer] = world.app.started
    assert "totalBytes" not in offer and offer["mimeType"] == "text/csv"


def cookies_of(world):
    wait_for(lambda: world.app.started, "the app to start it")
    return {cookie["name"] for cookie in world.app.started[0]["browser"]["cookies"]}


def strict_cookies_go_along_only_from_their_own_site(world):
    def once(page, open_it):
        world.clean()
        open_it(world.url("/plain.zip", "strict.localhost"), page and world.chrome.open(page))
        return cookies_of(world)

    world.chrome.open(world.url("/strict", "strict.localhost")).close()
    both = {"guarded", "loose"}
    assert once(world.url("/", "strict.localhost"), world.click) == both
    assert once(world.url("/"), world.click) == {"loose"}
    # That one can't be told from its referrer.
    assert once(world.url("/secretive"), world.click) == {"loose"}
    typed = lambda url, _: world.inside(f"chrome.tabs.create({{ url: '{url}' }}).then(() => 0)")
    assert once(None, typed) == both


def a_cookie_kept_apart_goes_along_where_chrome_sends_it(world):
    world.chrome.open(world.url("/apart", "apart.localhost")).close()
    url = world.url("/plain.zip", "apart.localhost")
    kept = "chrome.cookies.getAll({ name: 'apart', partitionKey: {} })"
    assert world.inside(kept)[0]["partitionKey"], "Chrome didn't keep it apart"
    world.inside(
        "chrome.cookies.set({ name: 'elsewhere', secure: true, sameSite: 'no_restriction',"
        f"url: '{url}', partitionKey: {{ topLevelSite: 'http://other.localhost' }} }}).then(() => 0)"
    )
    world.click(url)
    assert cookies_of(world) == {"apart"}


def a_tab_opened_only_for_it_is_closed(world):
    before = len(world.chrome.targets("page"))
    world.click(world.url("/plain.zip"), target="_blank")
    world.app_has(world.url("/plain.zip"))
    wait_for(lambda: len(world.chrome.targets("page")) == before, "the tab to close")


def a_tab_that_shows_the_file_stays(world):
    before = len(world.chrome.targets("page"))
    world.click(world.url("/shown.txt"), target="_blank")

    def shown():
        return [t for t in world.chrome.targets("page") if t["url"].endswith("/shown.txt")]

    tab = world.chrome.attach(wait_for(shown, "the tab")[0]["targetId"])
    tab.wait_until_loaded(world.url("/shown.txt"))
    world.click(world.url("/shown.txt"), tab, download="saved.txt")
    world.app_has(world.url("/shown.txt"))
    time.sleep(0.5)
    assert len(world.chrome.targets("page")) == before + 1
    tab.close()


def the_last_tab_of_a_window_stays(world):
    url = world.url("/plain.zip")
    window = world.inside(f"chrome.windows.create({{ url: '{url}' }}).then((made) => made.id)")
    world.app_has(url)
    time.sleep(0.5)
    tabs = world.inside(f"chrome.tabs.query({{ windowId: {window} }})")
    assert len(tabs) == 1, "the window is gone"
    world.inside(f"chrome.windows.remove({window})")


def what_only_the_browser_has_stays_there(world):
    size = len(FILE)
    world.page.run(
        "{ const a = document.createElement('a'); a.download = 'made.txt';"
        f"a.href = URL.createObjectURL(new Blob(['multi streams '.repeat({size // 14})]));"
        "document.body.append(a); a.click(); }"
    )
    world.chrome_has("made.txt")
    assert not world.app.headers_of("/add")


def the_answer_to_a_form_stays_in_the_browser(world):
    # With the worker asleep, as it usually is by then.
    world.chrome.stop_worker()
    world.page.run(
        "{ const form = document.createElement('form'); form.method = 'post';"
        "form.action = '/export'; document.body.append(form); form.submit(); }"
    )
    world.chrome_has("export.csv")
    assert not world.app.headers_of("/add")


def the_answer_to_a_form_stays_there_when_it_is_saved_later(world):
    world.page.run(
        "{ const form = document.createElement('form'); form.method = 'post';"
        "form.action = '/report.pdf'; document.body.append(form); form.submit(); }"
    )
    save = (
        "document.querySelector('pdf-viewer')?.shadowRoot?.querySelector('viewer-toolbar')"
        "?.shadowRoot?.querySelector('viewer-download-controls')?.shadowRoot?.querySelector('#save')"
    )

    def viewer():
        for kind in ("iframe", "webview", "other"):
            for target in world.chrome.targets(kind):
                if target["url"].startswith("chrome-extension://mhjfbmdgcfjbbpaeojofohoefgiehjai"):
                    tab = world.chrome.attach(target["targetId"])
                    if tab.run(f"!!({save})"):
                        return tab

    tab = wait_for(viewer, "Chrome's viewer")
    world.chrome.stop_worker()
    tab.run(f"({save}).click()")
    wait_for(lambda: world.kept(), "Chrome to save it")
    time.sleep(1)
    assert not world.app.headers_of("/add") and len(world.kept()) == 1


def helper(world):
    """Another extension, which can switch this one off."""
    if not hasattr(world, "helper"):
        folder = world.chrome.downloads.parent / "helper"
        folder.mkdir()
        manifest = {
            "manifest_version": 3,
            "name": "Helper",
            "version": "1",
            "permissions": ["downloads", "management"],
            "host_permissions": ["<all_urls>"],
        }
        (folder / "manifest.json").write_text(json.dumps(manifest))
        (folder / "page.html").write_text("<!doctype html><title>Helper</title>")
        loaded = world.chrome.ask("Extensions.loadUnpacked", path=str(folder))
        world.helper = world.chrome.open(f"chrome-extension://{loaded['id']}/page.html")
    return world.helper


def what_another_extension_downloads_stays_there(world):
    options = json.dumps({"url": world.url("/export"), "method": "POST", "body": "a=b"})
    helper(world).run(f"chrome.downloads.download({options})")
    world.chrome_has("export.csv")
    assert not world.app.headers_of("/add")


def the_menu_comes_back_when_it_is_switched_on_again(world):
    page = helper(world)
    for on in ("false", "true"):
        page.run(f"chrome.management.setEnabled('{world.chrome.id}', {on})")
    options = f"chrome-extension://{world.chrome.id}/options.html"
    world.chrome.inside = world.chrome.open(options)
    there = "chrome.contextMenus.update('download', {}).then(() => true, () => false)"
    # A click wakes the worker, as its own timer would within half a minute.
    world.page = None
    world.clean()
    world.click(world.url("/plain.zip"))
    world.app_has(world.url("/plain.zip"))
    wait_for(lambda: world.inside(there), "the menu")


def an_excluded_site_that_hides_itself_keeps_its_downloads(world):
    world.settings(sites=["files.localhost"])
    for path, attributes in (("/secretive", {}), ("/", {"rel": "noreferrer"})):
        for more in ({}, {"download": "plain.zip"}):
            page = world.chrome.open(world.url(path))
            world.click(world.url("/plain.zip", "cdn.localhost"), page, **attributes, **more)
            world.chrome_has("plain.zip")
            assert not world.app.headers_of("/add"), (path, more)
            page.close()
            world.inside("chrome.downloads.erase({})")
            (world.chrome.downloads / "plain.zip").unlink()


def a_sleeping_worker_wakes_for_a_download(world):
    world.chrome.stop_worker()
    world.click(world.url("/plain.zip"))
    world.app_has(world.url("/plain.zip"))


def click_menu(world, *arguments):
    assert world.inside("chrome.contextMenus.update('download', {}).then(() => true)")
    workers = world.chrome.targets("service_worker")
    [worker] = [worker for worker in workers if world.chrome.id in worker["url"]]
    arguments = ", ".join(map(json.dumps, arguments))
    world.chrome.attach(worker["targetId"]).run(f"clickMenu({arguments})")


def the_menu_sends_a_link_whatever_the_settings_say(world):
    world.settings(capture=False, sites=["localhost"])
    click_menu(world, world.url("/plain.zip"), world.url("/"), False)
    world.app_has(world.url("/plain.zip"))
    [offer] = world.app.started
    assert offer["pageUrl"] == world.url("/") and "fileName" not in offer


def the_menu_falls_back_to_chrome(world):
    world.app.refuse = "The server said no."
    click_menu(world, world.url("/named"), world.url("/"), False)
    world.chrome_has("report 2026.pdf")
    assert len(world.app.headers_of("/add")) == 1, "it was taken again"


def the_popup_and_options_show_and_save(world):
    world.settings(sites=["old.example"])
    popup = world.chrome.open(f"chrome-extension://{world.chrome.id}/popup.html")
    state = "document.getElementById('state').textContent"
    wait_for(lambda: popup.run(state) == "Connected", "the popup to find the app")
    popup.run("document.getElementById('capture').click()")
    wait_for(lambda: not world.inside("chrome.storage.local.get()")["capture"], "saving")
    world.inside(
        "document.getElementById('site').value = 'https://Files.Example.com/x';"
        "document.querySelector('#add button').click()"
    )
    rows = "[...document.querySelectorAll('#sites .text')].map((row) => row.textContent)"
    both = ["old.example", "files.example.com"]
    wait_for(lambda: world.inside(rows) == both, "the new site")
    world.inside("document.querySelector('#sites button').click()")
    wait_for(lambda: world.inside(rows) == both[1:], "the site to go")
    popup.close()


def only_names_that_a_site_can_have_are_taken(world):
    names = {
        " Files.Example.com ": "files.example.com",
        "https://files.example.com:81/x": "files.example.com",
        "*.example.com": "example.com",
        ".example.com": "example.com",
        "example.com.": "example.com",
        "localhost": "localhost",
        "http://nas/x": "nas",
        "http://[::1]:80/": "[::1]",
        "10.0.0.1": "10.0.0.1",
        "nas": None,
        "": None,
        ".": None,
        "a b.com": None,
        "a..com": None,
        "*.*.com": None,
        "ftp://a.com": None,
    }
    found = world.inside(
        "import('./settings.js').then(({ siteOf }) =>"
        f"{json.dumps(list(names))}.map((typed) => siteOf(typed)))"
    )
    assert dict(zip(names, found)) == names, found


def private_page(world):
    """A tab in a private window."""
    before = {target["targetId"] for target in world.chrome.targets("page")}
    url = world.url("/", "private.localhost")
    world.inside(f"chrome.windows.create({{ incognito: true, url: '{url}' }}).then(() => 0)")

    def new():
        return [t for t in world.chrome.targets("page") if t["targetId"] not in before]

    tab = world.chrome.attach(wait_for(new, "the private window")[0]["targetId"])
    tab.wait_until_loaded(url)
    return tab


# Chrome asks where to save what is downloaded in private, and unseen it takes that for a no. So
# these can only look at who asked for the file.
def private_windows_are_left_alone(world):
    page = private_page(world)
    world.click(world.url("/secret.zip", "private.localhost"), page)
    wait_for(lambda: "GET /secret.zip" in world.site.asked, "Chrome to ask for it")
    time.sleep(1)
    assert not world.app.headers_of("/add")
    page.close()


def a_private_window_is_taken_from_when_allowed(world):
    page = private_page(world)
    page.go(world.url("/sign-in", "private.localhost"))
    world.click(world.url("/secret.zip", "private.localhost"), page)
    world.app_has(world.url("/secret.zip", "private.localhost"))
    cookies = world.app.started[0]["browser"]["cookies"]
    assert [cookie["value"] for cookie in cookies] == ["private-secret"]
    page.close()


def a_private_download_is_given_back_in_private(world):
    page = private_page(world)
    world.app.confirm = lambda token: 410
    world.click(world.url("/secret.zip", "private.localhost"), page)
    times = lambda: world.site.asked.count("GET /secret.zip")
    wait_for(lambda: times() == 2 and not world.notes(), "Chrome to ask for it anew")
    assert [item["incognito"] for item in world.kept()] == [True]
    assert len(world.app.headers_of("/add")) == 1, "it was taken again"
    page.close()


USUAL = [
    a_plain_click_goes_to_the_app,
    only_the_app_is_offered_it_and_it_can_tell_who_asks,
    a_redirect_sends_the_final_link_and_the_cookies_of_both_sites,
    the_name_the_server_gives_is_sent,
    the_name_the_page_gives_is_sent,
    an_excluded_site_keeps_its_downloads,
    nothing_is_taken_when_turned_off,
    small_files_can_stay,
    chrome_keeps_it_while_the_app_is_closed,
    chrome_waits_for_a_slow_app,
    chrome_keeps_it_when_the_app_takes_too_long,
    chrome_keeps_it_when_the_app_says_no,
    chrome_downloads_it_anew_when_confirming_fails,
    chrome_downloads_it_anew_when_confirming_takes_too_long,
    a_worker_stopped_before_confirming_leaves_it_to_the_next_one,
    a_worker_stopped_for_too_long_gives_it_back,
    a_worker_stopped_while_the_app_thinks_leaves_it_to_chrome,
    one_that_chrome_drops_while_the_app_thinks_isnt_lost,
    one_taken_off_the_list_while_the_app_thinks_is_not_started,
    several_at_once_all_go_to_the_app,
    many_at_once_dont_wait_for_one_another,
    a_late_yes_is_asked_for_again,
    what_chrome_asks_about_first_stays_there,
    the_app_hears_what_kind_of_file_it_is_and_how_long,
    strict_cookies_go_along_only_from_their_own_site,
    a_cookie_kept_apart_goes_along_where_chrome_sends_it,
    a_tab_opened_only_for_it_is_closed,
    a_tab_that_shows_the_file_stays,
    the_last_tab_of_a_window_stays,
    what_only_the_browser_has_stays_there,
    the_answer_to_a_form_stays_in_the_browser,
    the_answer_to_a_form_stays_there_when_it_is_saved_later,
    what_another_extension_downloads_stays_there,
    an_excluded_site_that_hides_itself_keeps_its_downloads,
    a_sleeping_worker_wakes_for_a_download,
    the_menu_sends_a_link_whatever_the_settings_say,
    the_menu_falls_back_to_chrome,
    the_popup_and_options_show_and_save,
    only_names_that_a_site_can_have_are_taken,
    the_menu_comes_back_when_it_is_switched_on_again,
    private_windows_are_left_alone,
]
WITH_PRIVATE = [
    a_private_window_is_taken_from_when_allowed,
    a_private_download_is_given_back_in_private,
]


def show_headers(app):
    """What Chrome sent to the app. The values here are the tests' own."""
    for path in ("/ping", "/add", "/confirm"):
        for how, headers in app.headers_of(path)[-1:]:
            print(f"\n{how} {path}")
            for name, value in headers:
                print(f"  {name}: {value}")
    print("\nPreflights:", [asked[:2] for asked in app.asked if asked[0] == "OPTIONS"])


def main():
    options = argparse.ArgumentParser()
    options.add_argument("--work", type=Path, help="where Chrome's profiles go")
    options.add_argument("--headers", action="store_true", help="show what Chrome sent")
    options.add_argument("part", nargs="?", default="")
    options = options.parse_args()
    sys.stdout.reconfigure(encoding="utf-8")
    if options.work:
        options.work.mkdir(parents=True, exist_ok=True)

    app, site = App(), Server(Site)
    app.open()
    failed = 0
    for tests, in_private in ((USUAL, False), (WITH_PRIVATE, True)):
        tests = [test for test in tests if options.part in test.__name__]
        if not tests:
            continue
        world = World(options.work, app, site, in_private)
        print(world.chrome.version, world.chrome.id)
        try:
            for test in tests:
                world.clean()
                began = time.monotonic()
                try:
                    test(world)
                    result = "ok"
                except Exception:
                    traceback.print_exc()
                    print("  Chrome's list:", json.dumps(world.kept())[:1500])
                    result = "FAILED"
                    failed += 1
                print(f"{result} {test.__name__} ({time.monotonic() - began:.1f} s)", flush=True)
                if options.headers:
                    show_headers(app)
                    options.headers = False
        finally:
            world.chrome.close()
    print(f"{failed} failed" if failed else "all passed")
    return failed > 0


if __name__ == "__main__":
    sys.exit(main())
