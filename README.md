# Shepherd

Self-hosted child filter. Clients (Chrome/Brave extension now, Android app later) report
pages to your server; the server scores them, stores everything, and pushes a domain ban list back.

- `server/` – Rust + SQLite. Rule-based page scoring, device keys, ban list, event log.
- `extension/` – MV3 extension: sends page text for scoring, blocks banned domains via declarativeNetRequest.

## Run the server
Create a `docker-compose.yml` (this repo's file builds from source; this one uses the published image):

```yaml
services:
  shepherd:
    image: ghcr.io/selbereth/shepherd-server:main
    container_name: shepherd
    restart: unless-stopped
    ports:
      - "8080:8080"
    environment:
      PUID: 1000                     # run as this user id (match your host user: `id -u`)
      PGID: 1000                     # run as this group id (`id -g`)
      SHEPHERD_ADMIN_KEY: change-me  # long random string, e.g. `openssl rand -hex 24`
      SHEPHERD_AUTO_BAN: "false"     # starting value of the auto-ban setting; the dashboard switch overrides it
      SHEPHERD_WARN_SCORE: "5"
      SHEPHERD_BLOCK_SCORE: "10"
      # Alerts: set any of these. ntfy is the simplest (install the ntfy app, subscribe to your topic).
      SHEPHERD_NTFY_URL: ""          # e.g. https://ntfy.sh/pick-a-long-random-topic
      SHEPHERD_WEBHOOK_URL: ""       # Slack/Discord/any JSON webhook
      SHEPHERD_ALERT_ON: "block"     # "block" or "warn" (warn also alerts on suspicious pages)
      SHEPHERD_OFFLINE_MINUTES: "15" # alert if a device stops checking in; 0 disables
      SHEPHERD_FEED_DAYS: "7"        # re-download the published adult-site list this often
      SHEPHERD_MCP_TOKEN: ""         # optional: lets Claude read activity, see "Ask Claude" below
    volumes:
      - ./data:/data                 # SQLite database lives here
```

Then `docker compose up -d`. The container starts as root only to fix ownership of `/data`,
then drops to `PUID:PGID`, so files in `./data` belong to your user.

To build from source instead, put `SHEPHERD_ADMIN_KEY`, `PUID` and `PGID` in a `.env` file and run
`docker compose up -d --build` with the compose file in this repo.

### Upgrading from the Python server
The server has been rewritten in Rust. **If you already run Shepherd, edit your compose file or
Portainer stack before starting the new image: delete the old `healthcheck:` block.** It runs Python,
which the image no longer contains, and it overrides the image's own health check, so the container
would be reported unhealthy.

Then `docker compose pull && docker compose up -d` (or `docker compose up -d --build` from source).
Your `./data` folder, settings, device keys and extensions need no change. The generated API pages
(`/docs`, `/redoc`, `/openapi.json`) are gone, and the SMTP server's certificate is now verified, so
a mail relay with a self-signed certificate stops working.

To roll back, set the image to the previous `sha-...` tag and restore the old `healthcheck:` block.

## Dashboard
Open `http://<server>:8080/` and sign in with your admin key. It shows what was blocked or flagged,
lets you ban or unban sites, add and remove devices, name and remove the computers behind each device, and send a test alert. Put it behind HTTPS
(a reverse proxy) if you expose it beyond your home network.

## Ask Claude what your kids have been up to
The server has a read-only [MCP](https://modelcontextprotocol.io) endpoint at `/mcp`, so you can ask
Claude things like "what have my kids been up to this week?". It can list devices and their computers, summarise activity
and list visited pages (tools `list_devices`, `list_computers`, `activity_summary`, `list_events`). It cannot change anything. It is off until you set a token.

> **Warning:** anyone who has this token can read your children's browsing history: every logged
> URL and page title. Treat it like a password, only send it over HTTPS, and change it if it leaks.
> What Claude reads is sent to Anthropic as part of your conversation.

1. Make a token: `openssl rand -hex 32`
2. Set it as `SHEPHERD_MCP_TOKEN` (in `.env` with this repo's compose file) and run
   `docker compose up -d`. It must be at least 32 characters and differ from the admin key, or the
   server will not start. Leave it empty to turn `/mcp` off.
3. Connect Claude.

**Claude Code:**

    claude mcp add --transport http shepherd <url>/mcp --header "Authorization: Bearer <token>"

`<url>` is your server, for example `https://shepherd.example.com`, or `http://localhost:8080` on the
same machine.

**claude.ai (web):** add a custom connector with the URL `https://<your host>/mcp`, choose API key
authentication, and have the key sent as the header `Authorization: Bearer <token>`. Claude connects
from Anthropic's servers, so the address must be reachable from the internet over HTTPS. In your
reverse proxy, forward **only** the path `/mcp`, so the dashboard and admin API stay private.

## Computers, tags and settings sync
**Settings sync (extension 0.3.2 and later).** The server address and device key are saved in Chrome sync, so every
computer signed into the same Chrome profile picks them up: set Shepherd up once and the other computers need no
pairing. The agreement to the data notice is **not** synced: tick it once on each computer, and nothing is sent from a
computer until you do. If Chrome sync is unavailable the settings stay on that computer only. Settings made by a
managed policy still take priority, and a 0.3.1 setup stored locally keeps working and is copied to sync.

**Computer tags.** Each installation makes a random install ID (kept on that computer only, never synced) and has an
optional name, "This computer's name" on the options page (default guess such as "Chrome on Mac"). Both are sent as the
headers `X-Shepherd-Install` and `X-Shepherd-Computer` with every request to your server, so the activity log can say
which computer a visit came from. Nothing else about the computer is sent.

**Computers list.** The first request from a new install ID adds a computer to its device (Devices tab, "new computer"
for 24 hours). Give it your own name there; your name wins over the one the browser reports. Removing a computer keeps
its past activity, and it reappears if it checks in again. A request with a missing or invalid install ID simply has no computer.

## Alerts
Configure one or more channels; unset ones are skipped.

| Variable | Purpose |
|---|---|
| `SHEPHERD_NTFY_URL`, `SHEPHERD_NTFY_TOKEN` | [ntfy](https://ntfy.sh) topic URL (optional access token) |
| `SHEPHERD_WEBHOOK_URL` | POSTs JSON with `title`, `body`, `text`, `content` |
| `SHEPHERD_SMTP_HOST`, `_PORT`, `_USER`, `_PASS`, `_FROM`, `SHEPHERD_EMAIL_TO` | Email over STARTTLS |
| `SHEPHERD_ALERT_ON` | `block` (default) or `warn` |
| `SHEPHERD_ALERT_COOLDOWN` | Seconds before repeating the same alert, default 600 |
| `SHEPHERD_OFFLINE_MINUTES` | Alert when a device hasn't checked in, default 15 (0 = off) |
| `SHEPHERD_FEED_URL` | Published adult-site list (hosts or one-domain-per-line format). Default: StevenBlack/hosts porn-only. `""` disables. Larger alternative: `https://raw.githubusercontent.com/blocklistproject/Lists/master/porn.txt` |
| `SHEPHERD_FEED_DAYS` | How often to re-download the published lists, default 7 |
| `SHEPHERD_ADS_FEED_URL` | Ad/tracker/malware list for uBlock-style blocking in the extension. Default: StevenBlack/hosts. `""` disables. Manage exceptions on the "Ad & tracker blocking" tab |
| `SHEPHERD_BUILTIN_BLOCKLIST` | Seed the ban list with well-known adult/gambling sites, default true |

The offline alert catches a laptop that is off, off the network, or whose extension was disabled or removed.

## Register a device
**Pairing (extension 0.3.2 and later), nothing to copy:**
1. In the dashboard, open Devices, type a name and press **Add device**. It shows the server address and a 6-digit code.
2. On the device, open the Shepherd extension's options, agree to the data notice, enter the server address and press **Connect**.
3. The options page shows the same code. If it matches, press **Accept** in the dashboard. The extension stores its key itself and the dashboard closes when the device reports in.

Security: the pairing window exists only while the dashboard dialog is open (at most 5 minutes, `SHEPHERD_PAIRING_SECONDS`) and
is kept in memory only. It takes one request, so the first device to ask wins and any other gets a 409. Nothing happens
without your Accept, so check the code: if it differs, someone else got in first, so press Reject. The key is handed to the device that asked,
exactly once, and never appears in the dashboard or any admin response. Cancelling or closing the dialog closes the window.
The admin endpoints are `POST/GET/DELETE /admin/pairing` and `POST /admin/pairing/accept|reject`; the device uses the unauthenticated
`POST /api/pair` and `GET /api/pair/status` (header `X-Pair-Token`).

**By hand (older extensions):** use "Set up by hand" in the Add device dialog, or

    curl -X POST localhost:8080/admin/devices -H "X-Admin-Key: $KEY" \
         -H 'Content-Type: application/json' -d '{"name":"kid-pc"}'
Load `extension/` unpacked, open its options page, enter the server URL and the returned key, and agree to the
data notice. Any `http://` or `https://` address is accepted. A plain `http://` address (other than `localhost`) still saves, but with a warning that the data is unencrypted, so `https://` is recommended.

## Admin
- `POST /admin/banned {"domain": "..."}` / `DELETE /admin/banned/{entry}`. An entry is a whole site (`example.com`), a
  subdomain (`news.example.com`) or a route (`example.com/videos`, which covers everything under it). The dashboard's **Ban**
  button asks which, with a slider and a box to type your own. Routes are blocked by extension 0.3.4 and later before the
  page loads; older versions block them once the page has been scored.
  Routes ignore upper and lower case (ASCII letters), a trailing dot on the host, repeated slashes and needless percent-encoding.
  Limits: a route with a query (`example.com/watch?v=abc`) matches only when the parameters come in that order, with nothing
  before them. A single-page app that changes its address without loading a new page is blocked only by the server check,
  once the content is reported. Addresses that differ only after `#` cannot be banned.
- Un-ban with the allow list (dashboard tab "Allowed sites"): `GET/POST /admin/allowed {"domain": "..."}` / `DELETE /admin/allowed/{pattern}`.
  `example.com` allows the site and its subdomains, `kids.example.com` carves one part out of a ban,
  `*.example.com` allows subdomains only, `*` matches any characters (`*.edu`, `example.*`). An allow entry
  beats manual and automatic bans, the built-in list and the published adult-site list, and skips content scoring.
  Use it instead of `DELETE /admin/banned/...` for sites banned through a parent domain or the published list.
- `GET /admin/events?verdict=block` (each event has `computer`, the display name or null)
- `GET /admin/devices/{id}/computers`, `PATCH /admin/computers/{id} {"name": "..." | null}` (max 60 characters; null clears it), `DELETE /admin/computers/{id}`
- `GET /admin/settings` / `PUT /admin/settings {"auto_ban": true}`: auto-ban, also a switch on the dashboard's Banned sites tab. When on, a page that scores as block bans its whole site (reason `auto: ...`). `SHEPHERD_AUTO_BAN` is only the starting value; once the setting is saved in the dashboard, the saved value wins and takes effect at once, without a restart.

## Develop the server
From `server/`, with Rust installed:

    cargo test
    cargo clippy --all-targets -- -D warnings
    SHEPHERD_ADMIN_KEY=dev cargo run --bin shepherd     # http://localhost:8080, data in ./data
    cargo run --bin score_pages -- https://example.com/page saved_page.html

`score_pages` shows which scoring rule would catch a page. It prints scores and counts, never page text.

Extension tests (Node, no browser): `node --test extension-tests/settings.test.js` from the repo root.

## Extension releases
Every push to `main` that builds the extension publishes a GitHub release `extension-v<version>`
(from `extension/manifest.json`) with `shepherd-extension-<version>.zip` attached. If that version
already has a release the step is skipped, so bump the version when you change the extension.
