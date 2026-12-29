// Hands the browser's downloads to Multi Streams.
//
// A download must never end up in neither place, and Chrome may stop this worker at any moment. So
// the browser's own copy is cancelled only after the app said yes, and what was agreed is stored
// before that. A worker that finds such a note finishes the job, or gives the download back.

import { add, confirm, findApp, isWeb, signIn } from "./app.js";
import { isExcluded, loadSettings } from "./settings.js";

const MENU = "download";
// The app can't tell the browser that it was closed, so the icon looks on a timer.
const LOOK = "look";
const NOTE = "handoff-";
const POSTED = "posted";
const MOST_POSTED = 200;
const MOST_REQUESTS = 200;

// Chrome holds files with these endings back until the user presses Keep, however they came. A
// download is taken before it gets to that, and any page can start one. Programs load a .dll from
// their own folder without being told to. The app refuses the same.
const ASKED_ABOUT = [".dll"];

const ICON = { 16: "/icons/icon-16.png", 32: "/icons/icon-32.png" };
const ICON_OFF = { 16: "/icons/icon-off-16.png", 32: "/icons/icon-off-32.png" };

/** The downloads this worker is handing over, so that it doesn't take its own notes for old ones. */
const inHand = new Set();
/** When tabs were opened, to know one that was only opened for its download. */
const tabsOpened = new Map();
/** What is known of the last requests, by link. A download begins right after its own. */
const requests = new Map();
/**
 * Links whose answer came to a form that was sent. Stored, as one shown in a tab may be saved from
 * there much later.
 */
const posted = chrome.storage.session
  .get({ [POSTED]: [] })
  .then((stored) => new Set(stored[POSTED]));
/** Links given back in a private tab, which must not be taken again. */
const givenBack = new Set();

// Answering later holds the download, and with it Chrome's own Save As, until the app has decided.
chrome.downloads.onDeterminingFilename.addListener((item, suggest) => {
  // Its own are what the app didn't take. Others may have sent a form or a header of their own,
  // which nobody can see here.
  if (item.byExtensionId) return false;
  // blob: and data: only exist inside the browser.
  if (!isWeb(linkOf(item))) return false;
  take(item)
    .catch(() => false)
    .then((taken) => taken || suggest())
    // Chrome went on without an answer.
    .catch(() => {});
  return true;
});

function linkOf(item) {
  return item.finalUrl || item.url;
}

/** True when the app has the download, or the browser was given it anew. */
async function take(item) {
  const url = linkOf(item);
  if (givenBack.delete(url)) return false;
  // The app can only ask for a link, not send the form again, and would get some other page.
  if ((await posted).has(url)) return false;
  const name = item.filename.split(/[\\/]/).pop();
  if (ASKED_ABOUT.some((ending) => name.toLowerCase().endsWith(ending))) return false;
  const settings = await loadSettings();
  if (!settings.capture) return false;
  const request = requests.get(url);
  // A page can keep itself out of the referrer, but not out of here.
  if (isExcluded(settings.sites, [item.url, url, item.referrer, request?.from])) return false;
  const minBytes = settings.skipSmall ? settings.minMegabytes * 1024 * 1024 : undefined;
  if (minBytes && item.totalBytes > 0 && item.totalBytes < minBytes) return false;

  const answer = await add({
    url,
    browser: await signIn([item.url, url], {
      incognito: item.incognito,
      referrer: item.referrer,
      // Without anything that led there the user did: typed it, or came from another program.
      from: request ? (request.from ?? url) : item.referrer,
      page: request?.isFrame ? await pageOf(request.tab) : undefined,
    }),
    pageUrl: isWeb(item.referrer) ? item.referrer : undefined,
    minBytes,
    fileName: name && name.length <= 255 ? name : undefined,
    // So that the app can tell whether it is given the same file.
    totalBytes: item.totalBytes > 0 && !request?.isPacked ? item.totalBytes : undefined,
    mimeType: item.mime && item.mime.length <= 255 ? item.mime : undefined,
  });
  if (!answer.token) {
    if (!item.incognito) await rememberRefusal(url, answer.refused);
    await showState(answer);
    if (!(await isDropped(item))) return false;
    await giveBack({ url, name, incognito: item.incognito });
    await chrome.downloads.erase({ id: item.id });
    return true;
  }

  // Gone from the list, or with the private window it came from.
  if (!(await find(item.id)) || (item.incognito && (await isDropped(item)))) return false;
  const note = { ...answer, id: item.id, url, name, incognito: item.incognito };
  inHand.add(item.id);
  try {
    await chrome.storage.session.set({ [NOTE + item.id]: note });
    await chrome.downloads.cancel(item.id).catch(() => {});
    const taken = await finish(note);
    if (taken) await closeEmptyTab([item.url, url]);
    return taken;
  } finally {
    inHand.delete(item.id);
  }
}

async function pageOf(tab) {
  return (await chrome.tabs.get(tab).catch(() => undefined))?.url;
}

async function find(id) {
  const [item] = await chrome.downloads.search({ id });
  return item;
}

/**
 * Whether Chrome let go of a download while the app was looking, as it does now and then when many
 * come at once. It calls that cancelled by the user, but shows nobody a download whose name isn't
 * settled yet, so nobody can have cancelled it.
 */
async function isDropped({ id }) {
  return (await find(id))?.error === "USER_CANCELED";
}

/** The second half, once the browser's copy was to be cancelled. False if the browser kept it. */
async function finish(note) {
  const forget = () => chrome.storage.session.remove(NOTE + note.id);
  // It was complete before it could be cancelled, or wasn't cancelled: both would have it.
  const item = await find(note.id);
  if (item && item.state !== "interrupted") {
    await forget();
    return false;
  }
  const confirmed = await confirm(note);
  if (!confirmed) await giveBack(note);
  await forget();
  // Only now: until here a cancelled entry in the browser's list is better than none.
  await chrome.downloads.erase({ id: note.id });
  await showState(confirmed ? { state: "ok" } : undefined);
  return true;
}

/** Hand-overs that a stopped worker left half done. */
async function finishOld() {
  const stored = await chrome.storage.session.get();
  for (const [key, note] of Object.entries(stored)) {
    if (!key.startsWith(NOTE) || inHand.has(note.id)) continue;
    // One that can't be given back now stays noted, and must not keep the others from it.
    await finish(note).catch(() => {});
  }
}

/** The browser downloads it after all. `take` leaves alone what this extension starts. */
async function giveBack({ url, name, incognito }) {
  if (incognito) {
    // An extension's own download would land in the normal profile's list, without the sign-in.
    const windows = await chrome.windows.getAll({ windowTypes: ["normal"] });
    const windowId = windows.find((window) => window.incognito)?.id;
    if (windowId === undefined) return;
    givenBack.add(url);
    await chrome.tabs.create({ windowId, url, active: false });
    return;
  }
  try {
    await chrome.downloads.download({ url, filename: name || undefined });
  } catch {
    // Most likely the name.
    await chrome.downloads.download({ url });
  }
}

/** One after the other, as two at once would each take the other's tab for one that stays. */
let closing = Promise.resolve();

/** A link that opens a tab only to download leaves that tab empty once the app has it. */
function closeEmptyTab(urls) {
  closing = closing.then(() => closeEmptyTabs(urls)).catch(() => {});
  return closing;
}

async function closeEmptyTabs(urls) {
  const recently = Date.now() - 30_000;
  for (const tab of await chrome.tabs.query({})) {
    if (!(tabsOpened.get(tab.id) > recently)) continue;
    // One that ever showed anything has an address of its own.
    if (tab.url || !urls.includes(tab.pendingUrl)) continue;
    // The window would go with its last tab, and Chrome with its last window.
    const beside = await chrome.tabs.query({ windowId: tab.windowId });
    if (beside.length > 1) await chrome.tabs.remove(tab.id).catch(() => {});
  }
}

/** From the menu: sent whatever the settings say, as the user asked for it. */
async function sendLink(url, pageUrl, incognito) {
  const answer = await add({
    url,
    browser: await signIn([url], { incognito, referrer: pageUrl, from: pageUrl }),
    pageUrl: isWeb(pageUrl) ? pageUrl : undefined,
  });
  const confirmed = answer.token !== undefined && (await confirm(answer));
  if (!confirmed) {
    if (answer.refused && !incognito) await rememberRefusal(url, answer.refused);
    await giveBack({ url, incognito });
  }
  await showState(confirmed ? { state: "ok" } : undefined);
}

/** For the popup, which otherwise couldn't say why a download stayed in the browser. */
function rememberRefusal(url, reason) {
  return chrome.storage.session.set({ refused: { host: new URL(url).hostname, reason } });
}

async function showState(app) {
  const { capture } = await loadSettings();
  const { state } = app ?? (await findApp());
  const titles = {
    ok: "Multi Streams",
    update: "Update Multi Streams to use this extension",
    closed: "Multi Streams isn’t open: downloads stay in the browser",
  };
  // A grey icon rather than a badge, which is too small to notice.
  await chrome.action.setIcon({ path: capture && state === "ok" ? ICON : ICON_OFF });
  await chrome.action.setTitle({ title: capture ? titles[state] : "Multi Streams: off" });
}

/** Neither survives everything: switching the extension off and on again drops the menu, say. */
async function setUp() {
  const menu = {
    title: "Download with Multi Streams",
    contexts: ["link"],
    targetUrlPatterns: ["http://*/*", "https://*/*"],
  };
  try {
    await chrome.contextMenus.update(MENU, menu);
  } catch {
    chrome.contextMenus.create({ id: MENU, ...menu }, () => void chrome.runtime.lastError);
  }
  if (!(await chrome.alarms.get(LOOK))) {
    await chrome.alarms.create(LOOK, { periodInMinutes: 0.5 });
  }
  await showState();
}

/** Remembers what a download that may follow doesn't say of itself. */
function noteRequest({ url, method, type, tabId, initiator, responseHeaders }) {
  requests.delete(url);
  requests.set(url, {
    from: initiator,
    isFrame: type === "sub_frame",
    tab: tabId,
    // The size is then that of the packed file, and the app never asks for one.
    isPacked: responseHeaders?.some(({ name }) => name.toLowerCase() === "content-encoding"),
  });
  if (requests.size > MOST_REQUESTS) requests.delete(requests.keys().next().value);
  notePosted(url, method !== "GET");
}

async function notePosted(url, isPosted) {
  const links = await posted;
  if (links.has(url) === isPosted) return;
  if (isPosted) links.add(url);
  else links.delete(url);
  if (links.size > MOST_POSTED) links.delete(links.values().next().value);
  await chrome.storage.session.set({ [POSTED]: [...links] });
}

// For the worker to run once, and so set up what is missing.
chrome.runtime.onInstalled.addListener(() => {});
chrome.runtime.onStartup.addListener(() => {});
chrome.alarms.onAlarm.addListener(() => showState());
chrome.storage.local.onChanged.addListener(() => showState());
// The popup, when it opens.
chrome.runtime.onMessage.addListener(() => void showState());
chrome.contextMenus.onClicked.addListener((info, tab) => {
  sendLink(info.linkUrl, info.pageUrl, tab?.incognito ?? false);
});
chrome.tabs.onCreated.addListener((tab) => tabsOpened.set(tab.id, Date.now()));
chrome.tabs.onRemoved.addListener((id) => tabsOpened.delete(id));
chrome.webRequest.onHeadersReceived.addListener(
  noteRequest,
  // "other" is what a link with a name for its file is asked for as, and what is saved by hand.
  { urls: ["http://*/*", "https://*/*"], types: ["main_frame", "sub_frame", "other"] },
  ["responseHeaders"],
);

setUp();
finishOld();
