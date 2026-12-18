const $ = (id) => document.getElementById(id);

$("cname").placeholder = guessComputerName();
Promise.all([
  chrome.storage.local.get(["consent"]),
  readConnection(),
  computerName(),
]).then(([local, conn, cname]) => {
  const isManaged = conn.source === "managed";
  $("server").value = conn.server || "";
  $("key").value = conn.key || "";
  $("server").disabled = $("key").disabled = isManaged;
  if (isManaged) {
    $("pair").hidden = true;
  }
  $("consent").checked = Boolean(local.consent);
  $("cname").value = cname;
});

// The server is chosen by whoever sets up the extension, so any valid http:// or https:// address is accepted.
// Returns null for anything else; plainHttp is true when data would travel unencrypted to a non-local address.
function parseServer(url) {
  let u;
  try {
    u = new URL(url);
  } catch {
    return null;
  }
  if (u.protocol !== "https:" && u.protocol !== "http:") return null;
  const local = ["localhost", "127.0.0.1"].includes(u.hostname);
  return { plainHttp: u.protocol === "http:" && !local };
}

// Writes the settings and says what happened. Used by Save and by pairing.
async function saveSettings(server, key, consent) {
  const parsed = parseServer(server);
  if (!parsed) {
    $("ok").textContent = "The server URL must be a full http:// or https:// address.";
    return false;
  }
  await chrome.storage.local.set({ consent, computerName: $("cname").value.trim().slice(0, MAX_COMPUTER_NAME) });
  let synced = true;
  if (!$("server").disabled) synced = await writeConnection(server, key);
  let msg = consent ? "Saved. Shepherd is on." : "Saved. Shepherd stays off until you agree.";
  if (!synced) msg += " (Chrome sync is not available, so this is saved on this computer only.)";
  if (parsed.plainHttp) {
    msg = "Warning: this address uses http://, so the data is sent unencrypted. https is recommended. " + msg;
  }
  $("ok").textContent = msg;
  return true;
}

// The message can be the same as last time, so the button itself also shows each press.
$("save").onclick = async () => {
  const button = $("save");
  button.disabled = true;
  button.textContent = "Saving...";
  $("ok").textContent = "";
  let saved = false;
  try {
    saved = await saveSettings($("server").value.trim(), $("key").value.trim(), $("consent").checked);
  } catch (e) {
    $("ok").textContent = "Not saved: " + e.message;
  }
  button.disabled = false;
  button.textContent = saved ? "Saved" : "Not saved";
  setTimeout(() => { button.textContent = "Save"; }, 2000);
};

// Pairing: ask the server to let this device join, show a code for the admin to compare, then
// collect the key once the admin accepts. No key is ever typed or copied.
const PAIR_POLL_MS = 2000;
const PAIR_MAX_MS = 5 * 60 * 1000;
let pairing = false;

async function pairJson(res) {
  const body = await res.json().catch(() => ({}));
  return { status: res.status, body };
}

async function connect(wait = (ms) => new Promise((r) => setTimeout(r, ms))) {
  if (pairing) return;
  const say = (t) => { $("pairmsg").textContent = t; };
  const entered = $("pserver").value.trim();
  const consent = $("consent").checked;
  const parsed = parseServer(entered);
  if (!parsed) return say("The server address must be a full http:// or https:// address.");
  if (!consent) return say("Tick the box to agree to the data notice first.");
  const server = new URL(entered).origin;
  pairing = true;
  $("connect").disabled = true;
  try {
    let r;
    try {
      r = await pairJson(await fetch(server + "/api/pair", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ label: $("cname").value.trim().slice(0, MAX_COMPUTER_NAME) || "Shepherd extension" }),
      }));
    } catch {
      return say("Could not reach the server. Check the address.");
    }
    if (r.status === 404) return say("The server is not waiting for a device. In the dashboard, press Add device first.");
    if (r.status === 409) return say("Another device is already pairing. Try again in a few minutes.");
    if (r.status !== 200 || !r.body.poll_token) return say("The server did not accept the request (" + r.status + ").");
    say(`Check that the dashboard shows ${r.body.code}, then press Accept there.`);
    const token = r.body.poll_token;
    const end = Date.now() + PAIR_MAX_MS;
    while (Date.now() < end) {
      await wait(PAIR_POLL_MS);
      let s;
      try {
        s = await pairJson(await fetch(server + "/api/pair/status", { headers: { "X-Pair-Token": token } }));
      } catch {
        continue; // a network blip: keep trying until the time is up
      }
      if (s.status === 200 && s.body.state === "accepted" && s.body.key) {
        $("server").value = server;
        $("key").value = s.body.key;
        $("consent").checked = true;
        if (await saveSettings(server, s.body.key, true)) say("Connected.");
        return;
      }
      if (s.status === 200 && s.body.state === "rejected") return say("The request was rejected in the dashboard.");
      if (s.status === 200 && s.body.state === "expired") return say("The pairing window closed. Press Add device again.");
      if (s.status >= 400) return say("Pairing ended. Press Add device in the dashboard and try again.");
    }
    say("Timed out waiting for the dashboard. Try again.");
  } finally {
    pairing = false;
    $("connect").disabled = false;
  }
}

$("connect").onclick = () => connect();
