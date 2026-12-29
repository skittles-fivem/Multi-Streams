import { loadSettings, saveSettings, siteOf } from "./settings.js";

const byId = (id) => document.getElementById(id);

async function render() {
  const settings = await loadSettings();
  byId("capture").checked = settings.capture;
  byId("skip").checked = settings.skipSmall;
  byId("size").value = settings.minMegabytes;
  byId("size").disabled = !settings.skipSmall;
  byId("sites").replaceChildren(...settings.sites.map(siteRow));
}

function siteRow(site) {
  const row = document.createElement("li");
  row.className = "row";
  const name = document.createElement("span");
  name.className = "text";
  name.textContent = site;
  const remove = document.createElement("button");
  remove.type = "button";
  remove.textContent = "Remove";
  remove.setAttribute("aria-label", `Remove ${site}`);
  remove.addEventListener("click", async () => {
    const { sites } = await loadSettings();
    await saveSettings({ sites: sites.filter((other) => other !== site) });
  });
  row.append(name, remove);
  return row;
}

byId("capture").addEventListener("change", ({ target }) => {
  saveSettings({ capture: target.checked });
});
byId("skip").addEventListener("change", ({ target }) => {
  saveSettings({ skipSmall: target.checked });
});
byId("size").addEventListener("change", ({ target }) => {
  const megabytes = Math.round(Number(target.value));
  // The app takes a whole number of bytes, up to what JavaScript counts exactly.
  if (megabytes >= 1 && megabytes <= 1_000_000) saveSettings({ minMegabytes: megabytes });
  else render();
});

byId("add").addEventListener("submit", async (event) => {
  event.preventDefault();
  const typed = byId("site").value;
  const site = siteOf(typed);
  byId("wrong").hidden = site !== null || typed.trim() === "";
  if (!site) return;
  const { sites } = await loadSettings();
  if (!sites.includes(site)) await saveSettings({ sites: [...sites, site] });
  byId("site").value = "";
});

chrome.storage.local.onChanged.addListener(render);
render();
