// Syncs the banned-domain list into declarativeNetRequest rules and relays
// page reports from the content script to the shepherd server.
importScripts("settings.js");
const SYNC_MINUTES = 5;

const cfg = readConnection;

const consented = async () => Boolean((await chrome.storage.local.get("consent")).consent);

async function showState() {
  const on = await consented();
  await chrome.action.setBadgeText({ text: on ? "ON" : "OFF" });
  await chrome.action.setBadgeBackgroundColor({ color: on ? "#1e7d50" : "#777777" });
}

// Every request to the server goes through here, so nothing is sent without consent.
async function api(path, init = {}) {
  if (!(await consented())) throw new Error("not agreed to yet");
  const { server, key } = await cfg();
  if (!server || !key) throw new Error("not configured");
  const res = await fetch(server.replace(/\/$/, "") + path, {
    ...init,
    headers: { "Content-Type": "application/json", "X-Device-Key": key, ...(await computerHeaders()) },
  });
  if (!res.ok) throw new Error(`${path} -> ${res.status}`);
  return res.json();
}

// Dynamic rule ids: 1..9999 hard-blocked sites (adult/manual bans), 10000+ the ad/tracker/malware list.
// Priorities: allow-list 4 > banned 3 > "proceed anyway" allow 2 > ad/tracker block 1.
const ADS_BASE_ID = 10000;
const ADS_CHUNK = 1000;
const SUB_RESOURCES = ["sub_frame", "stylesheet", "script", "image", "font", "object", "xmlhttprequest", "ping", "media", "websocket", "other"];

async function replaceRules(isMine, addRules) {
  const old = await chrome.declarativeNetRequest.getDynamicRules();
  await chrome.declarativeNetRequest.updateDynamicRules({
    removeRuleIds: old.filter((r) => isMine(r.id)).map((r) => r.id),
    addRules,
  });
}

// Allow-list pattern -> DNR condition. Plain "example.com" covers subdomains; "*" matches any characters.
function allowCondition(p) {
  if (!p.includes("*")) return { requestDomains: [p], resourceTypes: ["main_frame"] };
  const host = p.split("*").map((x) => x.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("[^/:?#]*");
  return { regexFilter: `^https?://([^/:?#]*\\.)?${host}(:[0-9]+)?([/?#]|$)`, resourceTypes: ["main_frame"] };
}

// Chrome refuses a whole rule update if one filter in it is not ASCII.
const isAscii = (s) => /^[\x21-\x7e]+$/.test(s);
const escapeRegex = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
// Chrome's limit for regex rules is 1000; the rest is left for wildcard allow entries.
const MAX_ROUTE_REGEXES = 900;

// Banned route ("example.com/videos") -> DNR condition: that path and everything under it, in any case,
// also with a port, a trailing dot on the host or repeated slashes. Chrome limits how big a regex may
// be, so a long route gets the plain filter; the navigation check below still sees the other spellings.
async function routeCondition(route, useRegex) {
  const host = route.slice(0, route.indexOf("/"));
  const [, path, query] = route.slice(host.length + 1).match(/^([^?]*)(.*)$/);
  const regexFilter = `^https?://(?:[^/?#]*@)?(?:[^/?#:@]*\\.)?${escapeRegex(host)}\\.?(?::[0-9]+)?/+` +
    `${path.split("/").map(escapeRegex).join("/+")}${escapeRegex(query)}(?:[^A-Za-z0-9_.%-]|$)`;
  const shared = { isUrlFilterCaseSensitive: false, resourceTypes: ["main_frame"] };
  const fits = useRegex &&
    (await chrome.declarativeNetRequest.isRegexSupported({ regex: regexFilter, isCaseSensitive: false })).isSupported;
  return fits ? { regexFilter, ...shared } : { urlFilter: `||${route}^`, ...shared };
}

// The same spelling the server compares (ban.rs): no needless percent-encoding or repeated slashes.
function canonicalAddress(url) {
  const u = new URL(url);
  const plain = (s) => s.replace(/%([0-9a-f]{2})/gi, (all, hex) => {
    const c = String.fromCharCode(parseInt(hex, 16));
    return /[A-Za-z0-9._~-]/.test(c) ? c : all.toUpperCase();
  });
  const hostname = u.hostname.replace(/\.+$/, "");
  return { u, hostname, path: (plain(u.pathname).replace(/\/{2,}/g, "/") + plain(u.search)).slice(1).toLowerCase() };
}

const onSite = (hostname, site) => hostname === site || hostname.endsWith("." + site);

// The banned route that covers this address, if any. The browser's rules compare the address as it is
// written, so this catches spellings they miss, such as "/%76ideos".
async function bannedEntry(url) {
  const { routeBans } = await chrome.storage.local.get("routeBans");
  if (!routeBans) return;
  const { u, hostname, path } = canonicalAddress(url);
  const allowed = routeBans.allow.some((p) => p.includes("*")
    ? new RegExp(allowCondition(p).regexFilter, "i").test(`${u.protocol}//${hostname}/${path}`)
    : onSite(hostname, p));
  if (allowed) return;
  return routeBans.paths.find((entry) => {
    const host = entry.slice(0, entry.indexOf("/"));
    const wanted = entry.slice(host.length + 1).toLowerCase();
    return onSite(hostname, host) && path.startsWith(wanted) && !/^[a-z0-9_.%-]/.test(path.slice(wanted.length));
  });
}

async function blockIfBanned(d) {
  if (d.frameId !== 0 || !/^https?:/.test(d.url)) return;
  const entry = await bannedEntry(d.url);
  if (entry) chrome.tabs.update(d.tabId, { url: chrome.runtime.getURL(`blocked.html?domain=${encodeURIComponent(entry)}`) });
}

async function syncBanned() {
  try {
    const lists = await api("/api/banned");
    const [domains, paths, allow] = [lists.domains, lists.paths ?? [], lists.allow ?? []].map((l) => l.filter(isAscii));
    const bans = domains.map((d, i) => ({
      id: i + 1,
      priority: 3,
      action: { type: "redirect", redirect: { extensionPath: `/blocked.html?domain=${encodeURIComponent(d)}` } },
      condition: { requestDomains: [d], resourceTypes: ["main_frame"] },
    }));
    // Banned routes ("example.com/videos"): that path and everything under it.
    const routes = await Promise.all(paths.map(async (p, i) => ({
      id: domains.length + i + 1,
      priority: 3,
      action: { type: "redirect", redirect: { extensionPath: `/blocked.html?domain=${encodeURIComponent(p)}` } },
      condition: await routeCondition(p, i < MAX_ROUTE_REGEXES),
    })));
    // The parent's allow-list beats every ban (priority 4), so un-banning a site or part of one works.
    const allows = allow.map((p, i) => ({
      id: domains.length + paths.length + i + 1, priority: 4, action: { type: "allow" }, condition: allowCondition(p),
    }));
    await replaceRules((id) => id < ADS_BASE_ID, [...bans, ...routes, ...allows]);
    await chrome.storage.local.set({ routeBans: { paths, allow } });
  } catch (e) {
    console.warn("shepherd sync failed", e);
  }
}

// uBlock-style: ad/tracker/malware requests are dropped silently; navigating straight to one of
// those domains shows a warning page with "proceed anyway".
async function syncAdblock() {
  try {
    const { adblockVersion } = await chrome.storage.local.get("adblockVersion");
    const { version, domains } = await api("/api/adblock?since=" + encodeURIComponent(adblockVersion ?? ""));
    if (domains === null) return; // unchanged
    const rules = [];
    for (let i = 0; i * ADS_CHUNK < domains.length; i++) {
      const requestDomains = domains.slice(i * ADS_CHUNK, (i + 1) * ADS_CHUNK);
      const id = ADS_BASE_ID + i * 2;
      rules.push(
        { id, priority: 1, action: { type: "block" }, condition: { requestDomains, resourceTypes: SUB_RESOURCES } },
        {
          id: id + 1, priority: 1,
          action: { type: "redirect", redirect: { extensionPath: "/blocked.html?kind=ads" } },
          condition: { requestDomains, resourceTypes: ["main_frame"] },
        },
      );
    }
    await replaceRules((id) => id >= ADS_BASE_ID, rules);
    await chrome.storage.local.set({ adblockVersion: version });
  } catch (e) {
    console.warn("shepherd adblock sync failed", e);
  }
}

const syncAll = () => Promise.all([syncBanned(), syncAdblock()]);

// onBeforeNavigate stops an address before it shows; onCommitted also sees where a redirect ended up.
chrome.webNavigation.onBeforeNavigate.addListener(blockIfBanned);
chrome.webNavigation.onCommitted.addListener(blockIfBanned);

// Remember the last real page each tab tried to open, so the warning page can offer to continue to it.
chrome.webNavigation.onBeforeNavigate.addListener(async (d) => {
  if (d.frameId !== 0 || !/^https?:/.test(d.url)) return;
  const { lastUrl = {} } = await chrome.storage.session.get("lastUrl");
  lastUrl[d.tabId] = d.url;
  await chrome.storage.session.set({ lastUrl });
});

async function proceedPast(tabId) {
  const { lastUrl = {}, allowSeq = 0 } = await chrome.storage.session.get(["lastUrl", "allowSeq"]);
  const url = lastUrl[tabId];
  if (!url) throw new Error("no page to continue to");
  const domain = new URL(url).hostname;
  await chrome.storage.session.set({ allowSeq: allowSeq + 1 });
  // Session rules last until the browser restarts, like uBlock's temporary "allow".
  await chrome.declarativeNetRequest.updateSessionRules({
    addRules: [{
      id: allowSeq + 1, priority: 2, action: { type: "allow" },
      condition: { requestDomains: [domain], resourceTypes: ["main_frame", ...SUB_RESOURCES] },
    }],
  });
  api("/api/proceed", { method: "POST", body: JSON.stringify({ url }) }).catch(() => {});
  return url;
}

chrome.runtime.onInstalled.addListener(async () => {
  chrome.alarms.create("sync", { periodInMinutes: SYNC_MINUTES });
  showState();
  if (await consented()) syncAll();
  else chrome.runtime.openOptionsPage();
});
chrome.runtime.onStartup.addListener(() => { showState(); syncAll(); });
chrome.storage.onChanged.addListener((changes, area) => {
  if ((area === "local" || area === "sync") && (changes.consent || changes.server || changes.key)) { showState(); syncAll(); }
});
chrome.alarms.onAlarm.addListener((a) => a.name === "sync" && syncAll());

chrome.runtime.onMessage.addListener((msg, sender, reply) => {
  if (msg.type === "blocked-info") {
    chrome.storage.session.get("lastUrl").then(({ lastUrl = {} }) => {
      const url = lastUrl[sender.tab?.id];
      reply({ url: url || "", domain: url ? new URL(url).hostname : "" });
    });
    return true;
  }
  if (msg.type === "proceed") {
    proceedPast(sender.tab?.id).then((url) => reply({ url })).catch((e) => reply({ error: String(e) }));
    return true;
  }
  if (msg.type !== "page") return;
  api("/api/check", { method: "POST", body: JSON.stringify(msg.report) })
    .then(async (r) => {
      if (r.verdict === "block" && sender.tab?.id != null) {
        chrome.tabs.update(sender.tab.id, {
          url: chrome.runtime.getURL(`blocked.html?domain=${encodeURIComponent(new URL(msg.report.url).hostname)}`),
        });
        syncBanned(); // pick up auto-bans immediately
      }
      reply(r);
    })
    .catch((e) => reply({ error: String(e) }));
  return true;
});
