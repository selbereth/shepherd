# Shepherd privacy policy

Shepherd is a self-hosted parental web filter: a browser extension and a server that a parent or guardian runs.

## What the extension collects
After the person using the browser agrees on the setup page, for web pages opened in that browser it collects:
- the page address (URL) and title
- text shown on the page, up to 20,000 characters at a time, and the page's content rating label
- clicks on "Proceed anyway" on a warning page

It also stores the server URL, device key and that agreement in the browser. The server URL and device key are kept
in Chrome sync storage, so Google syncs them to the other computers signed into the same Chrome profile (the agreement
is stored per computer and is not synced). The extension also makes a random install ID for each computer and an optional
computer name (default guess such as "Chrome on Mac"), kept on that computer and sent to your server with each
request so the parent can tell computers apart. The last address opened in each tab is held in memory until the browser closes.

## How it is used and shared
The data is sent to the Shepherd server address configured in the extension. Whether it is encrypted in transit
depends on that address: an https:// address is encrypted, while an http:// address sends the data unencrypted.
https is recommended. The server is chosen by whoever sets up the extension, not by Shepherd's developer. The data
is used only to score pages, block sites and tell the parent or guardian. The developer of Shepherd receives none of it.

The server operator (the parent or guardian) can read the log of addresses, titles, scores and reasons, and which computer each came from. Page text
is scored and not saved in that log. If the operator turns on alerts, the address, score and reasons of flagged
pages are sent to the notification service they chose (ntfy, a webhook or email).

The data is not sold, not used for advertising or credit decisions, and not used for any other purpose.
Use of information received from Chrome APIs adheres to the Chrome Web Store User Data Policy, including the
Limited Use requirements.

## Keeping and deleting
Data stays on the operator's server until the operator deletes it. Removing the extension stops collection.

## Contact
Open an issue at https://github.com/selbereth/shepherd/issues.
