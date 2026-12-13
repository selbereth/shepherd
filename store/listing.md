# Chrome Web Store submission text

## Listing
Name: Shepherd
Category: Privacy & Security (or the closest offered)
Description:
> Shepherd is a self-hosted parental web filter for families who run their own server.
> It requires a Shepherd server (https://github.com/selbereth/shepherd). The server is not included: the user supplies their own, and the developer does not run it. An http:// address sends data unencrypted; https is recommended.
> After the user agrees on the setup page, Shepherd sends the address, title and visible text of pages
> to your family's server, which scores them, blocks banned and adult sites, blocks ads, trackers and
> malware, and lets the parent review activity and receive alerts. A badge shows when it is on.
> Nothing is sent to the developer.

## Privacy tab
Single purpose: Parental web filtering: check the pages opened in this browser with the family's own server and block unsafe sites.

Justifications:
- storage: saves the server URL and device key (in Chrome sync, so the family's other computers share them), the agreement, a random install ID, an optional computer name and the block-list version; reads managed policy settings.
- declarativeNetRequest: blocks banned, adult, ad, tracker and malware domains.
- alarms: refreshes the block lists every 5 minutes.
- webNavigation: remembers the address a tab tried to open so the warning page can offer to continue to it.
- host permissions (<all_urls>): any site may be unsafe, so every page must be checked and blockable. The server address is chosen by the user, so it cannot be listed in advance.

Remote code: No. (The server returns domain lists and verdicts, never code.)

Data collected: Web history; Website content. Also tick any other type the form says page text can include.
The extension also sends a random install ID and an optional computer name to the user's own server. Certify all the Limited Use statements.
Privacy policy URL: https://selbereth.github.io/shepherd/privacy.html

## Distribution
Visibility: Unlisted. Regions: All.

## Test instructions (fill in with a throwaway server, never the home one)
> 1. The options page opens on install. Tick the agreement.
> 2. Server URL: <https URL of test server>   Device key: <test device key>
> 3. Save. The badge shows ON.
> 4. Open <a domain banned on the test server>: the "This site is blocked" page appears.
