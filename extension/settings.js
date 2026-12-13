// Where the connection settings live, and what identifies this computer to the server.
// Shared by the background worker (importScripts) and the options page (script tag).
//
// Server and key are read from managed policy, then Chrome sync (so every computer signed into the
// same Chrome profile shares them), then this computer's local storage (where 0.3.1 kept them, and
// where they are mirrored in case sync is unavailable). Consent, the install id and the computer's
// name are per computer and stay in local storage.
const MAX_COMPUTER_NAME = 60;

async function readArea(area, keys) {
  try {
    return (await chrome.storage[area]?.get(keys)) ?? {};
  } catch {
    return {};
  }
}

const complete = (v) => Boolean(v.server && v.key);

async function managedConnection() {
  const v = await readArea("managed", ["server", "key"]);
  return complete(v) ? { server: v.server, key: v.key } : null;
}

// { server, key, source } where source is "managed", "sync", "local" or "none".
async function readConnection() {
  const managed = await managedConnection();
  if (managed) return { ...managed, source: "managed" };
  const sync = await readArea("sync", ["server", "key"]);
  if (complete(sync)) return { server: sync.server, key: sync.key, source: "sync" };
  const local = await readArea("local", ["server", "key"]);
  if (complete(local)) {
    // Set up with 0.3.1: share it with the other computers from now on.
    await chrome.storage.sync?.set({ server: local.server, key: local.key }).catch(() => {});
    return { server: local.server, key: local.key, source: "local" };
  }
  return { server: "", key: "", source: "none" };
}

// Saves to sync and to local. Sync may be unavailable or full; local always gets it.
async function writeConnection(server, key) {
  await chrome.storage.local.set({ server, key });
  try {
    await chrome.storage.sync.set({ server, key });
    return true;
  } catch {
    return false;
  }
}

// A readable guess such as "Chrome on Mac", used when nobody named this computer.
function guessComputerName() {
  const nav = typeof navigator === "undefined" ? {} : navigator;
  const platform = nav.userAgentData?.platform || nav.platform || "";
  const ua = nav.userAgent || "";
  const os = /mac/i.test(platform) ? "Mac" : /win/i.test(platform) ? "Windows"
    : /cros/i.test(ua) ? "ChromeOS" : /android/i.test(ua) ? "Android"
    : /linux/i.test(platform) ? "Linux" : platform;
  const browser = /Edg\//.test(ua) ? "Edge" : /Brave/i.test(ua) ? "Brave" : "Chrome";
  return os ? `${browser} on ${os}` : browser;
}

// Created once per installation and never synced, so each computer has its own.
async function installId() {
  const { installId } = await chrome.storage.local.get("installId");
  if (installId) return installId;
  const fresh = crypto.randomUUID();
  await chrome.storage.local.set({ installId: fresh });
  return fresh;
}

async function computerName() {
  const { computerName } = await chrome.storage.local.get("computerName");
  return (computerName || "").trim().slice(0, MAX_COMPUTER_NAME);
}

// Headers that tell the server which computer a request comes from.
async function computerHeaders() {
  const name = (await computerName()) || guessComputerName();
  return {
    "X-Shepherd-Install": await installId(),
    "X-Shepherd-Computer": encodeURIComponent(name.slice(0, MAX_COMPUTER_NAME)),
  };
}
