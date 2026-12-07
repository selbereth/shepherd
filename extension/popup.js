chrome.storage.local.get("consent").then(({ consent }) => {
  document.getElementById("state").textContent = consent ? "Shepherd is on" : "Shepherd is off";
  document.getElementById("detail").textContent = consent
    ? "Pages you open (address, title and text) are sent to your family's Shepherd server."
    : "Nothing is being sent. Open setup to turn it on.";
});
