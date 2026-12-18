// Run with: node --test extension-tests/settings.test.js
// Loads settings.js, background.js and options.js against small stand-ins for the chrome API.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const dir = path.join(__dirname, "..", "extension");

function area(initial = {}, { broken = false } = {}) {
  const data = { ...initial };
  return {
    data,
    async get(keys) {
      if (broken) throw new Error("unavailable");
      const out = {};
      for (const k of [].concat(keys)) if (k in data) out[k] = data[k];
      return out;
    },
    async set(values) {
      if (broken) throw new Error("QUOTA_BYTES exceeded");
      Object.assign(data, values);
    },
  };
}

function load(files, { managed = {}, sync = {}, local = {}, syncBroken = false, fetchImpl, dom } = {}) {
  const storage = {
    managed: area(managed), sync: area(sync, { broken: syncBroken }), local: area(local),
    session: area(), onChanged: { addListener() {} },
  };
  const noop = { addListener() {} };
  const sent = [];
  const chrome = {
    storage,
    action: { setBadgeText: async () => {}, setBadgeBackgroundColor: async () => {} },
    alarms: { create() {}, onAlarm: noop },
    runtime: { onInstalled: noop, onStartup: noop, onMessage: noop, openOptionsPage() {} },
    webNavigation: { onBeforeNavigate: noop, onCommitted: noop },
    declarativeNetRequest: {},
  };
  const elements = {};
  const el = (id) => (elements[id] ??= { id, value: "", checked: false, textContent: "", placeholder: "", set onclick(f) { this._c = f; }, addEventListener() {} });
  const context = {
    chrome, console, URL, encodeURIComponent, setTimeout, crypto: { randomUUID: () => "uuid-" + Math.random().toString(16).slice(2) },
    navigator: { userAgentData: { platform: "macOS" }, userAgent: "Mozilla Chrome/120" },
    document: { getElementById: el }, importScripts() {},
    fetch: async (url, init) => { sent.push({ url, init }); return fetchImpl ? fetchImpl(url, init) : { ok: true, json: async () => ({ domains: [], version: "1" }) }; },
  };
  vm.createContext(context);
  for (const f of files) vm.runInContext(fs.readFileSync(path.join(dir, f), "utf8"), context, { filename: f });
  return { context, chrome, storage, sent, elements };
}

const run = (ctx, code) => vm.runInContext(code, ctx.context);

test("read order is managed, then sync, then local", async () => {
  const all = { managed: { server: "m", key: "mk" }, sync: { server: "s", key: "sk" }, local: { server: "l", key: "lk" } };
  assert.deepStrictEqual(
    { ...await run(load(["settings.js"], all), "readConnection()") },
    { server: "m", key: "mk", source: "managed" });
  const noManaged = { ...all, managed: {} };
  assert.strictEqual((await run(load(["settings.js"], noManaged), "readConnection()")).server, "s");
  const onlyLocal = { local: all.local };
  const t = load(["settings.js"], onlyLocal);
  assert.strictEqual((await run(t, "readConnection()")).server, "l");
});

test("a half-filled managed or sync entry is skipped", async () => {
  const t = load(["settings.js"], { managed: { server: "m" }, sync: { key: "k" }, local: { server: "l", key: "lk" } });
  assert.strictEqual((await run(t, "readConnection()")).source, "local");
});

test("values found only in local are copied to sync", async () => {
  const t = load(["settings.js"], { local: { server: "https://x", key: "k1" } });
  await run(t, "readConnection()");
  assert.deepStrictEqual({ ...t.storage.sync.data }, { server: "https://x", key: "k1" });
});

test("managed values are not copied anywhere", async () => {
  const t = load(["settings.js"], { managed: { server: "m", key: "mk" }, local: { server: "l", key: "lk" } });
  await run(t, "readConnection()");
  assert.deepStrictEqual({ ...t.storage.sync.data }, {});
});

test("unavailable sync falls back to local, for reading and writing", async () => {
  const t = load(["settings.js"], { local: { server: "l", key: "lk" }, syncBroken: true });
  assert.strictEqual((await run(t, "readConnection()")).server, "l");
  assert.strictEqual(await run(t, 'writeConnection("https://n", "nk")'), false);
  assert.strictEqual(t.storage.local.data.server, "https://n");
  assert.strictEqual((await run(t, "readConnection()")).key, "nk");
});

test("writeConnection saves to sync and local, and never syncs consent or the install id", async () => {
  const t = load(["settings.js"]);
  assert.strictEqual(await run(t, 'writeConnection("https://n", "nk")'), true);
  await run(t, "computerHeaders()");
  assert.deepStrictEqual({ ...t.storage.sync.data }, { server: "https://n", key: "nk" });
  assert.ok(t.storage.local.data.installId);
});

test("install id is created once and stays the same", async () => {
  const t = load(["settings.js"]);
  const a = await run(t, "installId()");
  const b = await run(t, "installId()");
  assert.strictEqual(a, b);
  assert.strictEqual(t.storage.local.data.installId, a);
  const again = load(["settings.js"], { local: { installId: a } });
  assert.strictEqual(await run(again, "installId()"), a);
});

test("computer name: chosen name wins, guess otherwise, encoded and cut to 60", async () => {
  const t = load(["settings.js"]);
  let h = await run(t, "computerHeaders()");
  assert.strictEqual(decodeURIComponent(h["X-Shepherd-Computer"]), "Chrome on Mac");
  t.storage.local.data.computerName = "Maya's desk é";
  h = await run(t, "computerHeaders()");
  assert.strictEqual(decodeURIComponent(h["X-Shepherd-Computer"]), "Maya's desk é");
  assert.match(h["X-Shepherd-Computer"], /^[\x20-\x7e]*$/);
  t.storage.local.data.computerName = "x".repeat(200);
  h = await run(t, "computerHeaders()");
  assert.strictEqual(decodeURIComponent(h["X-Shepherd-Computer"]).length, 60);
});

test("every authenticated request carries the key, install id and computer name", async () => {
  const t = load(["settings.js", "background.js"], {
    sync: { server: "https://srv/", key: "KEY" }, local: { consent: true, computerName: "Desk" },
  });
  await run(t, 'api("/api/banned")');
  await run(t, 'api("/api/check", { method: "POST", body: "{}" })');
  assert.strictEqual(t.sent.length, 2);
  for (const { url, init } of t.sent) {
    assert.ok(url.startsWith("https://srv/api/"));
    assert.strictEqual(init.headers["X-Device-Key"], "KEY");
    assert.strictEqual(init.headers["X-Shepherd-Install"], t.storage.local.data.installId);
    assert.strictEqual(init.headers["X-Shepherd-Computer"], "Desk");
  }
});

test("nothing is sent without consent on this computer, even with synced settings", async () => {
  const t = load(["settings.js", "background.js"], { sync: { server: "https://srv", key: "KEY" } });
  await assert.rejects(run(t, 'api("/api/banned")'));
  assert.strictEqual(t.sent.length, 0);
});

test("options page: save writes sync, local mirror and the computer name", async () => {
  const t = load(["settings.js", "options.js"], { local: { consent: false } });
  await new Promise((r) => setTimeout(r, 10));
  t.elements.server.value = "https://srv.example";
  t.elements.key.value = "KK";
  t.elements.consent.checked = true;
  t.elements.cname.value = " Kitchen PC ";
  await t.elements.save._c();
  assert.deepStrictEqual({ ...t.storage.sync.data }, { server: "https://srv.example", key: "KK" });
  assert.strictEqual(t.storage.local.data.key, "KK");
  assert.strictEqual(t.storage.local.data.computerName, "Kitchen PC");
  assert.strictEqual(t.storage.local.data.consent, true);
  assert.strictEqual(t.elements.cname.placeholder, "Chrome on Mac");
});

test("options page with synced settings shows them and leaves consent unticked", async () => {
  const t = load(["settings.js", "options.js"], { sync: { server: "https://srv", key: "K" } });
  await new Promise((r) => setTimeout(r, 10));
  assert.strictEqual(t.elements.server.value, "https://srv");
  assert.strictEqual(t.elements.consent.checked, false);
});

async function syncedRules(lists, { regexOk = () => true } = {}) {
  const t = load(["settings.js", "background.js"], {
    local: { consent: true, server: "http://s", key: "k" },
    fetchImpl: () => ({ ok: true, json: async () => ({ domains: [], paths: [], allow: [], ...lists }) }),
  });
  let rules = [];
  t.chrome.declarativeNetRequest = {
    getDynamicRules: async () => [],
    updateDynamicRules: async ({ addRules }) => { rules = addRules; },
    isRegexSupported: async ({ regex }) => ({ isSupported: regexOk(regex) }),
  };
  await run(t, "syncBanned()");
  return { t, rules };
}

// What the browser's rules would do with an address (regex rules only).
const blocked = (rules, url) => rules.some((r) => r.condition.regexFilter &&
  new RegExp(r.condition.regexFilter, r.condition.isUrlFilterCaseSensitive ? "" : "i").test(url));

test("route rules cover ports, trailing dots, repeated slashes and any case", async () => {
  const { rules } = await syncedRules({ paths: ["example.com/videos"] });
  for (const url of ["https://example.com/videos", "http://m.example.com:81/videos/1", "https://example.com./videos",
    "https://example.com//videos", "https://example.com/Videos?x", "https://u:p@example.com/videos"]) {
    assert.ok(blocked(rules, url), url);
  }
  for (const url of ["https://example.com/videos-old", "https://notexample.com/videos", "https://example.com/a/videos",
    "https://evil.com/example.com/videos"]) {
    assert.ok(!blocked(rules, url), url);
  }
});

test("a route too long for a regex rule still gets a filter rule", async () => {
  const { rules } = await syncedRules({ paths: ["example.com/videos"] }, { regexOk: () => false });
  assert.deepStrictEqual({ ...rules[0].condition, resourceTypes: undefined },
    { urlFilter: "||example.com/videos^", isUrlFilterCaseSensitive: false, resourceTypes: undefined });
});

test("non-ASCII entries are left out rather than breaking the whole update", async () => {
  const { rules } = await syncedRules({ domains: ["bücher.de", "a.com"], paths: ["bücher.de/x"], allow: ["é.com"] });
  assert.strictEqual(rules.length, 1);
  assert.strictEqual(rules[0].id, 1);
});

test("navigation to a disguised spelling of a banned route is caught, unless allowed", async () => {
  const { t } = await syncedRules({ domains: ["site.test"], paths: ["example.com/videos"], allow: ["kids.example.com"] });
  const hit = async (url) => (await run(t, `bannedEntry(${JSON.stringify(url)})`)) || null;
  assert.strictEqual(await hit("https://example.com/%76ideos"), "example.com/videos");
  assert.strictEqual(await hit("https://www.example.com.//%56IDEOS/1"), "example.com/videos");
  assert.strictEqual(await hit("https://example.com/news"), null);
  assert.strictEqual(await hit("https://kids.example.com/%76ideos"), null);
});
