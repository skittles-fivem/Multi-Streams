// Talks to Multi Streams, which listens on this PC only.

import { covers, hostOf } from "./settings.js";

// In this order, as the app tries them.
const PORTS = [19388, 19389, 19390];
const API = 1;
// For one request each. Chrome has only six connections to the app, and all requests have to share
// them, so none may take long: looking at a link does, and is asked about in between.
const PING_MS = 1500;
const ADD_MS = 3000;
const ANSWERS_MS = 3000;
const CONFIRM_MS = 3000;
// The app gives up on checking a link after 8 s, and Chrome holds a download for 15 s at most.
const LOOK_MS = 10_000;
const CONFIRM_TRIES = 4;
const PAUSE_MS = 500;

const UNUSABLE = "Multi Streams couldn’t use the link.";
const TOO_SLOW = "Multi Streams took too long to answer.";

/** The last answer to who is there, or the question under way. */
let found;

/**
 * `{ state: "ok", port }`, `{ state: "closed" }` or `{ state: "update" }`. Downloads that come
 * together share an answer.
 */
export function findApp() {
  found ??= lookForApp().then((app) => {
    setTimeout(() => (found = undefined), app.state === "ok" ? 1000 : 0);
    return app;
  });
  return found;
}

async function lookForApp() {
  // All at once, but an answer is used as soon as it is known which one comes first: a port
  // nobody listens on can take its full time.
  const answers = PORTS.map(ping);
  let state = "closed";
  for (const [at, answer] of answers.entries()) {
    const found = await answer;
    if (found === "ok") return { state: "ok", port: PORTS[at] };
    if (found === "update") state = "update";
  }
  return { state };
}

/** Another program on the port counts as closed. */
async function ping(port) {
  try {
    const response = await fetch(`http://127.0.0.1:${port}/ping`, {
      cache: "no-store",
      redirect: "error",
      signal: AbortSignal.timeout(PING_MS),
    });
    const { app, api } = await response.json();
    if (!response.ok || app !== "multi-streams") return "closed";
    return api === API ? "ok" : "update";
  } catch {
    return "closed";
  }
}

/**
 * Offers a download. `{ port, token }` if the app would take it, and does once confirmed.
 * Otherwise `{ refused, state }`: why not, for the user.
 */
export async function add(request) {
  // Asked first, so that a sign-in only goes where Multi Streams has just answered. Any program on
  // this PC could give that answer while the app is closed: this keeps out mistakes, not those.
  const { state, port } = await findApp();
  if (state === "update") return { state, refused: "Multi Streams needs an update." };
  if (state !== "ok") return { state, refused: "Multi Streams isn’t open." };
  try {
    const response = await post(port, "/add", { ...request, later: true }, ADD_MS);
    const { token, reason } = await response.json().catch(() => ({}));
    const isTaken = response.ok && typeof token === "string";
    const refused = isTaken ? await lookedAt(port, token) : reason || UNUSABLE;
    return refused === undefined ? { port, token } : { state, refused };
  } catch (error) {
    if (error.name === "TimeoutError") return { state, refused: TOO_SLOW };
    found = undefined;
    return { state: "closed", refused: "Multi Streams stopped answering." };
  }
}

/** The links the app is looking at, by token: at which port, and who waits for the answer. */
const looks = new Map();
/** The ports that are being asked for answers. */
const asking = new Set();

/** Once the app has looked at the link: why it doesn't want it, or undefined if it does. */
function lookedAt(port, token) {
  return new Promise((answer, fail) => {
    const timer = setTimeout(() => settle(token, TOO_SLOW), LOOK_MS);
    looks.set(token, { port, answer, fail, timer });
    askForAnswers(port);
  });
}

function settle(token, refused, error) {
  const look = looks.get(token);
  if (!look) return;
  looks.delete(token);
  clearTimeout(look.timer);
  if (error) look.fail(error);
  else look.answer(refused);
}

/** One request for all links there are, again and again until each has its answer. */
async function askForAnswers(port) {
  if (asking.has(port)) return;
  asking.add(port);
  const open = () => [...looks].filter(([, look]) => look.port === port).map(([token]) => token);
  for (let tokens = open(); tokens.length > 0; tokens = open()) {
    try {
      const response = await post(port, "/answers", { tokens }, ANSWERS_MS);
      const { answers } = await response.json();
      for (const [token, { reason }] of Object.entries(answers)) settle(token, reason);
    } catch (error) {
      // The links have their own time limit.
      if (error.name === "TimeoutError") continue;
      for (const token of tokens) settle(token, undefined, error);
    }
  }
  asking.delete(port);
}

/** True once the app has the download. */
export async function confirm({ port, token }) {
  for (let left = CONFIRM_TRIES; left > 0; left -= 1) {
    try {
      return (await post(port, "/confirm", { token }, CONFIRM_MS)).ok;
    } catch {
      // It may have the download all the same, and says so when asked again.
      if (left > 1) await new Promise((done) => setTimeout(done, PAUSE_MS));
    }
  }
  return false;
}

function post(port, path, body, timeout) {
  return fetch(`http://127.0.0.1:${port}${path}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
    redirect: "error",
    signal: AbortSignal.timeout(timeout),
  });
}

/**
 * What the app needs to ask for the links as the browser would. The cookies of all of them: a
 * download can start on one site and end on another, and the app sends each only its own.
 *
 * `from` is what led to the links, `page` the one a frame was in, both as far as they are known.
 */
export async function signIn(urls, { incognito, referrer, from, page }) {
  const cookies = new Map();
  for (const url of new Set(urls)) {
    // Chrome's own names for its two cookie stores. With an empty key also those that a site keeps
    // apart for each site it is shown in.
    const details = { url, storeId: incognito ? "1" : "0", partitionKey: {} };
    for (const cookie of await chrome.cookies.getAll(details).catch(() => [])) {
      if (!isSent(cookie, url, from, page)) continue;
      const { name, value, domain, hostOnly, path, secure, partitionKey } = cookie;
      const key = [domain, path, name, partitionKey?.topLevelSite].join("\n");
      cookies.set(key, { name, value, domain, hostOnly, path, secure });
    }
  }
  return {
    cookies: [...cookies.values()],
    referer: isWeb(referrer) ? referrer : undefined,
    userAgent: navigator.userAgent,
    name: browserName(),
  };
}

/** Whether the browser would send it there itself, going by what the cookie's site asked for. */
function isSent({ sameSite, hostOnly, domain, partitionKey }, url, from, page) {
  const site = partitionKey?.topLevelSite;
  if (site && !isWithin(site, page ?? url)) return false;
  if (sameSite !== "strict") return true;
  // Which names belong to one site takes a list that extensions can't see. So a few that do are
  // taken for strangers, and then a download that needs the cookie stays in the browser. A cookie
  // for a whole domain shows that all of it is one site.
  if (!from) return false;
  const whole = hostOnly ? url : `${new URL(url).protocol}//${domain.replace(/^\./, "")}`;
  return isWithin(url, from) || isWithin(from, url) || isWithin(whole, from);
}

/** Whether a link is at the host of `site` or below it, with the same encryption or lack of it. */
function isWithin(site, url) {
  if (!isWeb(site) || !isWeb(url)) return false;
  return new URL(site).protocol === new URL(url).protocol && covers(hostOf(site), hostOf(url));
}

export function isWeb(url) {
  return /^https?:\/\//i.test(url ?? "");
}

function browserName() {
  if (navigator.brave) return "Brave";
  const names = [["Edg/", "Edge"], ["OPR/", "Opera"], ["Vivaldi/", "Vivaldi"]];
  return names.find(([mark]) => navigator.userAgent.includes(mark))?.[1] ?? "Chrome";
}
