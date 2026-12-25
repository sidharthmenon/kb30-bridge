const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const NUMBER_FIELDS = ["port", "min_interval_ms", "preset_offset", "pan_max", "tilt_max", "zoom_max", "focus_max"];
const CHECK_FIELDS = ["dry_run", "autostart"];
const MAX_LOG_LINES = 500;

let config = { cameras: [] };
let localIps = []; // [{ name, ip, netmask }]
let running = false;
// Per camera: what the bridge last reported. Indexes follow the saved camera order.
let statuses = [];
// Rows were added or removed since the last save, so bridge indexes no longer match the table.
let rowsChanged = false;

// ---------- messages ----------

function say(text, isError = false) {
  $("message").textContent = text;
  $("message").classList.toggle("error", isError);
}

async function call(command, args) {
  try {
    return await invoke(command, args);
  } catch (error) {
    say(String(error), true);
    throw error;
  }
}

// ---------- cameras table ----------

function emptyStatus() {
  return { listen: null, kb30At: null, camera: null, test: null };
}

function renderCameras() {
  const body = $("cameras");
  body.replaceChildren();
  config.cameras.forEach((camera, index) => {
    const row = $("camera-row").content.firstElementChild.cloneNode(true);
    for (const input of row.querySelectorAll("[data-field]")) {
      const field = input.dataset.field;
      if (input.type === "checkbox") input.checked = camera[field];
      else input.value = camera[field];
      input.addEventListener("input", () => {
        camera[field] = input.type === "checkbox" ? input.checked : input.value;
        say("Unsaved changes");
        if (field === "listen") renderStatus(index);
      });
    }
    row.querySelector(".test").addEventListener("click", () => testCamera(index));
    row.querySelector(".remove").addEventListener("click", () => {
      config.cameras.splice(index, 1);
      statuses.splice(index, 1);
      rowsChanged = true;
      say("Unsaved changes");
      renderCameras();
    });
    row.querySelector(".fix").addEventListener("click", () => showHelp(camera.listen));
    body.append(row);
  });
  $("no-cameras").hidden = config.cameras.length > 0;
  config.cameras.forEach((_, index) => renderStatus(index));
}

function renderStatus(index) {
  const row = $("cameras").children[index];
  if (!row) return;
  const camera = config.cameras[index];
  const status = statuses[index] ?? emptyStatus();
  const text = row.querySelector(".status-text");
  const fix = row.querySelector(".fix");
  const listenIp = camera.listen.trim();
  const missing = listenIp !== "" && listenIp !== "0.0.0.0" && !localIps.some((l) => l.ip === listenIp);

  let parts = [];
  let state = "idle";
  if (status.test) {
    parts = [status.test.text];
    state = status.test.ok ? "ok" : "bad";
  } else if (rowsChanged) {
    parts = ["Save to apply"];
  } else if (!camera.enabled) {
    parts = ["Off"];
  } else if (!running) {
    parts = [missing ? "Listen IP is not on this computer" : "Stopped"];
    if (missing) state = "bad";
  } else if (status.listen && !status.listen.ok) {
    parts = [status.listen.text];
    state = "bad";
  } else if (status.listen) {
    state = "ok";
    parts.push(status.kb30At ? `KB30 ${ago(status.kb30At)}` : "waiting for KB30");
    if (status.camera) {
      parts.push(status.camera.text);
      if (!status.camera.ok) state = "bad";
    }
  }
  text.textContent = parts.join(" · ");
  row.querySelector(".status").dataset.state = state;
  fix.hidden = !missing || !camera.enabled;
}

function ago(time) {
  const seconds = Math.round((Date.now() - time) / 1000);
  if (seconds < 2) return "active";
  if (seconds < 90) return `${seconds}s ago`;
  return `${Math.round(seconds / 60)} min ago`;
}

async function testCamera(index) {
  const camera = config.cameras[index];
  statuses[index] ??= emptyStatus();
  statuses[index].test = { ok: true, text: "Testing…" };
  renderStatus(index);
  let result;
  try {
    const text = await invoke("test_camera", { camera: camera.camera, user: camera.user, password: camera.password });
    result = { ok: true, text };
  } catch (error) {
    result = { ok: false, text: String(error) };
  }
  if (!statuses[index]) return; // row removed meanwhile
  statuses[index].test = result;
  renderStatus(index);
  setTimeout(() => {
    if (statuses[index]?.test === result) {
      statuses[index].test = null;
      renderStatus(index);
    }
  }, 8000);
}

// ---------- setup help ----------

function sameSubnet(a, b, mask) {
  const num = (ip) => ip.split(".").reduce((n, part) => (n << 8) + Number(part), 0) >>> 0;
  return (num(a) & num(mask)) === (num(b) & num(mask));
}

function showHelp(ip) {
  ip = ip.trim();
  // Only ever show an address in a command when it really is one.
  if (!/^\d{1,3}(\.\d{1,3}){3}$/.test(ip)) {
    say("Listen IP is not a valid IPv4 address", true);
    return;
  }
  const adapter = localIps.find((l) => sameSubnet(l.ip, ip, l.netmask)) ?? localIps[0];
  const name = adapter?.name ?? "<adapter>";
  const mask = adapter?.netmask ?? "255.255.255.0";
  const agent = navigator.userAgent;
  let steps;
  if (agent.includes("Windows")) {
    steps = [
      ["Permanent: Settings → Network & internet → your adapter → IP assignment → Edit → Manual, keep the current address, then open Control Panel → Network Connections → adapter → Properties → IPv4 → Advanced → Add, and enter:", `${ip}  ${mask}`],
      ["Or in an Administrator terminal (adapter must use a manual IP):", `netsh interface ipv4 add address "${name}" ${ip} ${mask}`],
    ];
  } else if (agent.includes("Mac")) {
    steps = [
      // Same-subnet alias: ifconfig(8) wants "netmask 0xffffffff"; a bare mask is read as the broadcast address.
      ["Until the next restart, in Terminal:", `sudo ifconfig ${name} alias ${ip} netmask 255.255.255.255`],
      ["Permanent: System Settings → Network → ⋯ → Add Service → same interface → Details → TCP/IP → Configure IPv4: Manually, and enter:", `${ip}  ${mask}`],
    ];
  } else {
    steps = [["In a terminal:", `sudo ip addr add ${ip}/24 dev ${name}`]];
  }
  $("help-intro").textContent =
    `The KB30 reaches this camera at ${ip}, so this computer must own that address in addition to its normal one. ` +
    `Use an address no other device has, outside the router's automatic (DHCP) range. ` +
    `Adding an address needs administrator rights, so the app does not do it for you. Then press Save or Start again.`;
  $("help-steps").replaceChildren(
    ...steps.map(([label, command]) => {
      const item = document.createElement("li");
      const code = document.createElement("code");
      code.textContent = command;
      item.append(label, document.createElement("br"), code);
      return item;
    }),
  );
  $("help").showModal();
}

// ---------- settings ----------

function renderSettings() {
  for (const field of NUMBER_FIELDS) $(field).value = config[field];
  for (const field of CHECK_FIELDS) $(field).checked = config[field];
  $("kb30_ip").value = config.kb30_ip;
}

function readSettings() {
  for (const field of NUMBER_FIELDS) {
    const value = Number($(field).value);
    if ($(field).value.trim() === "" || !Number.isInteger(value)) {
      throw new Error(`${$(field).parentElement.firstChild.textContent.trim()} must be a whole number`);
    }
    config[field] = value;
  }
  for (const field of CHECK_FIELDS) config[field] = $(field).checked;
  config.kb30_ip = $("kb30_ip").value.trim();
}

// ---------- bridge state ----------

function renderRunning() {
  $("run-state").textContent = running ? "Running" : "Stopped";
  $("run-state").classList.toggle("on", running);
  $("toggle").textContent = running ? "Stop" : "Start";
  config.cameras.forEach((_, index) => renderStatus(index));
}

function resetStatuses() {
  statuses = config.cameras.map(emptyStatus);
  rowsChanged = false;
}

async function refreshLocalIps() {
  localIps = await invoke("list_local_ips");
  $("local-ips").replaceChildren(
    ...localIps.map((l) => {
      const option = document.createElement("option");
      option.value = l.ip;
      option.label = l.name;
      return option;
    }),
  );
}

async function startBridge() {
  await refreshLocalIps();
  resetStatuses();
  await call("start_bridge");
  running = true;
  renderRunning();
}

async function save() {
  try {
    readSettings();
  } catch (error) {
    say(error.message, true);
    return;
  }
  await refreshLocalIps();
  // Reset before the call: the restarted bridge reports its status while the call is still open.
  const before = { statuses, rowsChanged };
  resetStatuses();
  renderCameras();
  try {
    await call("save_config", { config });
  } catch {
    // Nothing was saved or restarted, so the old statuses still describe the running bridge.
    ({ statuses, rowsChanged } = before);
    renderCameras();
    return;
  }
  say(running ? "Saved. Bridge restarted with the new settings." : "Saved.");
}

// ---------- log ----------

function addLog(camera, text, raw) {
  const log = $("log");
  const atBottom = log.scrollHeight - log.scrollTop - log.clientHeight < 30;
  const line = document.createElement("div");
  if (raw) line.className = "raw";
  line.textContent = `${new Date().toLocaleTimeString([], { hour12: false })}  ${camera}  ${text}`;
  log.append(line);
  while (log.childElementCount > MAX_LOG_LINES) log.firstElementChild.remove();
  if (atBottom) log.scrollTop = log.scrollHeight;
}

async function copyLog() {
  const showRaw = $("raw").checked;
  const text = [...$("log").children]
    .filter((line) => showRaw || !line.classList.contains("raw"))
    .map((line) => line.textContent)
    .join("\n");
  try {
    await navigator.clipboard.writeText(text);
    say("Log copied");
  } catch {
    say("Could not copy; select the log text and copy it manually", true);
  }
}

function onBridgeEvent({ payload }) {
  if (payload.kind === "log") {
    addLog(payload.camera, payload.text, payload.raw);
    return;
  }
  if (rowsChanged) return;
  const status = (statuses[payload.index] ??= emptyStatus());
  if (payload.field === "kb30") status.kb30At = Date.now();
  else status[payload.field] = { ok: payload.ok, text: payload.text };
  renderStatus(payload.index);
}

// ---------- start ----------

$("add").addEventListener("click", () => {
  config.cameras.push({ name: `Cam ${config.cameras.length + 1}`, listen: "", camera: "", user: "", password: "", enabled: true });
  rowsChanged = true;
  say("Unsaved changes");
  renderCameras();
  $("cameras").lastElementChild.querySelector('[data-field="listen"]').focus();
});
$("save").addEventListener("click", () => save().catch(() => {}));
$("toggle").addEventListener("click", async () => {
  try {
    if (running) {
      await call("stop_bridge");
      running = false;
      renderRunning();
    } else {
      await startBridge();
    }
    say("");
  } catch {
    /* shown by call() */
  }
});
$("raw").addEventListener("change", () => $("log").classList.toggle("hide-raw", !$("raw").checked));
$("copy").addEventListener("click", copyLog);
$("clear").addEventListener("click", () => $("log").replaceChildren());
document.querySelector("main").addEventListener("input", (event) => {
  if (event.target.closest(".grid, .check") && event.target.id !== "raw") say("Unsaved changes");
});
// Keeps "KB30 12s ago" current.
setInterval(() => running && config.cameras.forEach((_, index) => renderStatus(index)), 1000);

async function init() {
  await listen("bridge", onBridgeEvent);
  config = await invoke("get_config");
  await refreshLocalIps();
  running = await invoke("is_running");
  resetStatuses();
  renderSettings();
  renderCameras();
  renderRunning();
  if (!running && config.autostart && config.cameras.some((c) => c.enabled)) {
    await startBridge().catch(() => {});
  }
}

init().catch((error) => say(String(error), true));
