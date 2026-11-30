// app.vrspi.com device chooser and terminal.
//
// Served with a strict CSP (script-src 'self'): no inline handlers, no
// innerHTML with markup, no eval. Device names come from users, so they are
// only ever inserted as text.
(async () => {
  const listEl = document.getElementById("list");
  const errorEl = document.getElementById("error");

  function emptyState() {
    listEl.className = "empty";
    const command = document.createElement("code");
    command.textContent = "vrspi device connect";
    listEl.replaceChildren(
      "No devices yet. On the machine you want to reach, run ",
      command,
      ", then reload this page.",
    );
  }

  async function load() {
    const res = await fetch("api/devices", { credentials: "same-origin" });
    const data = await res.json().catch(() => ({}));
    if (!res.ok) {
      listEl.className = "empty";
      listEl.textContent = data.error || "Could not load your devices.";
      return;
    }
    document.getElementById("who").textContent = data.user || "";
    if (!data.devices.length) {
      emptyState();
      return;
    }
    listEl.className = "";
    listEl.replaceChildren();
    for (const device of data.devices) {
      const row = document.createElement("div");
      row.className = "row";
      const button = document.createElement("button");
      button.className = "device";
      button.disabled = !device.connected;
      const dot = document.createElement("span");
      dot.className = "dot" + (device.connected ? " on" : "");
      const name = document.createElement("span");
      name.textContent = device.name;
      const meta = document.createElement("span");
      meta.className = "meta";
      meta.textContent = device.connected ? "connected" : "offline";
      button.append(dot, name, meta);
      button.addEventListener("click", () => attach(device.id));
      row.appendChild(button);
      if (device.removable) row.appendChild(removeButton(device));
      listEl.appendChild(row);
    }
  }

  // Two clicks, not a dialog: the first arms the button, the second removes.
  function removeButton(device) {
    const remove = document.createElement("button");
    remove.className = "remove";
    remove.textContent = "Remove";
    remove.title = "Stop this machine from reaching the relay";
    let timer = null;
    remove.addEventListener("click", async () => {
      if (!remove.classList.contains("armed")) {
        remove.classList.add("armed");
        remove.textContent = "Confirm remove";
        timer = setTimeout(() => {
          remove.classList.remove("armed");
          remove.textContent = "Remove";
        }, 4000);
        return;
      }
      clearTimeout(timer);
      remove.disabled = true;
      errorEl.textContent = "";
      const res = await fetch("api/devices/" + encodeURIComponent(device.id), {
        method: "DELETE",
        credentials: "same-origin",
      });
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        errorEl.textContent = data.error || "Could not remove " + device.name + ".";
      }
      await load();
    });
    return remove;
  }

  await load();

  function attach(id) {
    document.getElementById("chooser").classList.add("hidden");
    const host = document.getElementById("term");
    host.classList.add("live");
    const term = new Terminal({
      cursorBlink: true,
      fontFamily: "ui-monospace, Menlo, Consolas, monospace",
      theme: { background: "#0e1210", foreground: "#e6ede9" },
    });
    const fit = new FitAddon.FitAddon();
    term.loadAddon(fit);
    term.open(host);
    fit.fit();
    const scheme = location.protocol === "https:" ? "wss" : "ws";
    const base = location.pathname.replace(/\/?$/, "");
    const socket = new WebSocket(
      `${scheme}://${location.host}${base}/attach?device=${encodeURIComponent(id)}` +
        `&cols=${term.cols}&rows=${term.rows}`,
    );
    socket.binaryType = "arraybuffer";
    socket.onmessage = (event) => term.write(new Uint8Array(event.data));
    socket.onclose = () => term.write("\r\n\x1b[31mdisconnected\x1b[0m\r\n");
    term.onData((data) => socket.readyState === 1 && socket.send(new TextEncoder().encode(data)));
    const resize = () => {
      fit.fit();
      if (socket.readyState === 1) {
        socket.send(new TextEncoder().encode("\x00resize:" + term.cols + "," + term.rows));
      }
    };
    addEventListener("resize", resize);
  }
})();
