import { findApp, isWeb } from "./app.js";
import { covers, hostOf, isExcluded, loadSettings, saveSettings } from "./settings.js";

const byId = (id) => document.getElementById(id);

const STATES = {
  ok: ["Connected", ""],
  closed: ["Not open", "Downloads stay in the browser until you open Multi Streams."],
  update: ["Too old", "Update Multi Streams to use this extension."],
};

async function hostShown() {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  return isWeb(tab?.url) ? hostOf(tab.url) : "";
}

async function render() {
  const [settings, host] = await Promise.all([loadSettings(), hostShown()]);
  byId("capture").checked = settings.capture;
  byId("site-row").hidden = !host;
  byId("host").textContent = host;
  byId("exclude").checked = isExcluded(settings.sites, [`https://${host}/`]);
  byId("exclude").disabled = !settings.capture;
}

async function renderApp() {
  const { state } = await findApp();
  const [name, advice] = STATES[state];
  byId("state").textContent = name;
  byId("state").classList.toggle("on", state === "ok");
  byId("advice").textContent = advice;
  byId("advice").hidden = !advice;
}

async function renderRefused() {
  const { refused } = await chrome.storage.session.get("refused");
  byId("refused").hidden = !refused;
  if (!refused) return;
  byId("refused").textContent =
    `The last download the browser kept was from ${refused.host}: ${refused.reason}`;
}

byId("capture").addEventListener("change", ({ target }) => {
  saveSettings({ capture: target.checked });
});

byId("exclude").addEventListener("change", async ({ target }) => {
  const host = await hostShown();
  const { sites } = await loadSettings();
  // A rule for the domain above covers this site too, so that one has to go as well.
  const others = sites.filter((site) => !covers(site, host));
  await saveSettings({ sites: target.checked ? [...others, host] : others });
});

byId("options").addEventListener("click", () => chrome.runtime.openOptionsPage());

chrome.storage.local.onChanged.addListener(render);
render();
renderApp();
renderRefused();
// The icon should agree now, not at its next look.
chrome.runtime.sendMessage("look").catch(() => {});
