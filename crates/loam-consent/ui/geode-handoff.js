"use strict";
const form = document.getElementById("handoff");
form.addEventListener("submit", async (event) => {
  event.preventDefault();
  const secret = document.getElementById("secret").value;
  const response = await fetch(form.action, {
    method: "POST",
    credentials: "same-origin",
    headers: { "content-type": "application/json", "x-geode-handoff": "1" },
    body: JSON.stringify({ secret, approved_by: document.getElementById("approval").value })
  });
  document.getElementById("secret").value = "";
  if (!response.ok) { alert("The handoff was refused."); return; }
  const result = await response.json();
  document.getElementById("request-id").textContent = result.reference || "sealed";
  form.hidden = true;
});
