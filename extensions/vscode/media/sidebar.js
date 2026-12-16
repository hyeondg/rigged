const vscode = acquireVsCodeApi();
const el = (id) => document.getElementById(id);
const send = (type, fields = {}) => vscode.postMessage({ type, ...fields });
let initialized = false;

function updatePort() {
  const port = el("port").value;
  el("callback").value =
    port && el("port").validity.valid ? "http://127.0.0.1:" + port + "/" : "";
  el("hostResult").textContent = "";
}
function updateAuth() {
  const github = el("github").checked;
  el("connect").textContent = github
    ? "Sign in with GitHub"
    : "Connect with token";
  el("hint").textContent = github
    ? "Use a trusted server. Sign in with a GitHub device code."
    : "This sends TEAMMATES_TOKEN to the selected server.";
}
function showAgents(ids) {
  el("agents").textContent = ids.length
    ? "ACP agents · " + ids.join(", ")
    : "No ACP agents configured";
}
function showOwner(status) {
  el("owner").hidden = !status;
  el("ownerStatus").textContent = status || "";
}
function render(state) {
  showOwner(state.ownerStatus);
  showAgents(state.agents);
  const connection = state.connection;
  const { user, code } = connection || {};
  if (!initialized || !state.error) {
    el("server").value = state.server;
    el(state.github ? "github" : "token").checked = true;
  }
  if (!initialized) {
    if (state.host) {
      el("clientId").value = state.host.clientId;
      el("port").value = state.host.port;
    }
    updatePort();
    initialized = true;
  }
  el("method").hidden = !state.tokenAvailable;
  updateAuth();
  el("guest").hidden = !!connection;
  el("active").hidden = !connection;
  el("status").dataset.state = user ? "ready" : connection ? "pending" : "idle";
  el("status").textContent = user
    ? "Signed in as " + user
    : code
      ? "Waiting for GitHub"
      : connection
        ? "Connecting…"
        : "Not signed in";
  el("origin").textContent = connection?.server || "";
  el("code").textContent = code || "";
  el("copy").textContent = "Copy";
  el("verify").hidden = !code;
  el("discussions").hidden = !user;
  el("disconnect").textContent = user ? "Disconnect" : "Cancel";
  el("saved").textContent = "";
  el("error").textContent = state.error;
  el("error").hidden = !state.error;
}

window.addEventListener("message", ({ data }) => {
  switch (data.type) {
    case "agents":
      showAgents(data.agents);
      break;
    case "owner":
      showOwner(data.status);
      break;
    case "state":
      render(data);
      break;
    case "saved":
      el("saved").textContent = "Settings saved.";
      break;
    case "copied":
      el("copy").textContent = "Copied";
      break;
    case "hostCopied":
      el("hostResult").textContent =
        "Saved. Paste the command in your terminal.";
      break;
    case "hostError":
      el("hostResult").textContent = data.error;
      break;
  }
});

for (const id of [
  "settings",
  "guide",
  "copy",
  "device",
  "disconnect",
  "discussions",
])
  el(id).onclick = () => send(id);
function clearFeedback() {
  el("saved").textContent = "";
  el("error").hidden = true;
}
el("server").oninput = clearFeedback;
el("method").onchange = () => {
  clearFeedback();
  updateAuth();
};
el("port").oninput = updatePort;
el("clientId").oninput = () => {
  el("hostResult").textContent = "";
};
el("local").onclick = () => {
  clearFeedback();
  el("server").value =
    "http://127.0.0.1:" + (el("callback").value ? el("port").value : "8787");
  el("server").focus();
};
function submit(type) {
  send(type, {
    server: el("server").value,
    github: el("github").checked,
  });
}
el("guest").onsubmit = (event) => {
  event.preventDefault();
  submit("connect");
};
el("save").onclick = () => submit("save");
el("setup").onsubmit = (event) => {
  event.preventDefault();
  send("host", { clientId: el("clientId").value, port: el("port").value });
};
send("ready");
