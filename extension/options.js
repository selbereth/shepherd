const $ = (id) => document.getElementById(id);

Promise.all([
  chrome.storage.local.get(["server", "key", "consent"]),
  chrome.storage.managed.get(["server", "key"]).catch(() => ({})),
]).then(([local, managed]) => {
  const isManaged = Boolean(managed.server && managed.key);
  const v = isManaged ? managed : local;
  $("server").value = v.server || "";
  $("key").value = v.key || "";
  $("server").disabled = $("key").disabled = isManaged;
  $("consent").checked = Boolean(local.consent);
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

$("save").onclick = async () => {
  const server = $("server").value.trim();
  const consent = $("consent").checked;
  const parsed = parseServer(server);
  if (!parsed) {
    $("ok").textContent = "The server URL must be a full http:// or https:// address.";
    return;
  }
  const values = $("server").disabled ? { consent } : { server, key: $("key").value.trim(), consent };
  await chrome.storage.local.set(values);
  let msg = consent ? "Saved. Shepherd is on." : "Saved. Shepherd stays off until you agree.";
  if (parsed.plainHttp) {
    msg = "Warning: this address uses http://, so the data is sent unencrypted. https is recommended. " + msg;
  }
  $("ok").textContent = msg;
};
