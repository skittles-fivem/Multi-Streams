// What the user chose. It lives in the browser: the app neither reads nor needs it.

const DEFAULTS = {
  /** Whether downloads go to the app at all. */
  capture: true,
  /** Sites whose downloads stay in the browser, their subdomains included. */
  sites: [],
  skipSmall: false,
  minMegabytes: 1,
};

export function loadSettings() {
  return chrome.storage.local.get(DEFAULTS);
}

export function saveSettings(changes) {
  return chrome.storage.local.set(changes);
}

/** The host of a link, or "" for one without. */
export function hostOf(url) {
  try {
    // A dot at the end changes nothing about where it leads.
    return new URL(url).hostname.replace(/\.$/, "");
  } catch {
    return "";
  }
}

/**
 * The site somebody typed or pasted ("https://Files.Example.com/x", "*.example.com"), or null. A
 * single word is only taken in a whole address ("http://nas/"), as it is more likely a slip.
 */
export function siteOf(typed) {
  // Subdomains are always included.
  const text = typed.trim().toLowerCase().replace(/^(https?:\/\/)?\*?\./, "$1");
  const isAddress = /^https?:\/\//.test(text);
  const host = hostOf(isAddress ? text : `https://${text}`);
  const isName = !/[%*]/.test(host) && host.split(".").every((label) => label !== "");
  const isWhole = isAddress || host.includes(".") || host === "localhost";
  return isName && isWhole ? host : null;
}

export function covers(site, host) {
  return host === site || host.endsWith(`.${site}`);
}

/** Whether any of these links is on a site that keeps its downloads. */
export function isExcluded(sites, urls) {
  return urls.map(hostOf).some((host) => sites.some((site) => covers(site, host)));
}
