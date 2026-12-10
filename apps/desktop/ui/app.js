// The Inkbridge window: status, pairing and paired tablets. Talks to the
// app through Tauri commands ("status", "open_pairing", ...) and events.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (id) => document.getElementById(id);

let pairingShown = false;

// Asks for confirmation in the page's own dialog (the web view's built-in
// confirm box renders badly and blocks resizing).
function ask(text, okLabel) {
  const dialog = $("ask");
  $("ask-text").textContent = text;
  $("ask-ok").textContent = okLabel;
  return new Promise((resolve) => {
    $("ask-ok").onclick = () => { dialog.close(); resolve(true); };
    $("ask-cancel").onclick = () => { dialog.close(); resolve(false); };
    dialog.oncancel = () => resolve(false); // Esc
    dialog.showModal();
  });
}

// How a connected tablet is linked: "USB (QUIC) · 4 ms round trip".
function linkLine(t) {
  const rtt = t.rtt_ms != null ? ` · ${t.rtt_ms.toFixed(0)} ms round trip` : "";
  return `${t.link} (${t.protocol})${rtt}`;
}

// What it shows and whether it types here: "Shows: Main display · Keyboard: on".
function useLine(t) {
  const keys = t.keyboard ? "on" : "not available here";
  return `Shows: ${t.display ?? "Main display"} · Keyboard: ${keys}`;
}

function render(s) {
  $("computer").textContent = s.computer;
  // First run: the steps, until a tablet is paired.
  $("guide").hidden = s.paired.length > 0;
  const tablets = s.tablets;
  $("dot").classList.toggle("on", tablets.length > 0);
  // With several tablets each gets a line of its own.
  const list = $("tablets");
  list.replaceChildren();
  list.hidden = tablets.length < 2;
  if (tablets.length === 1) {
    $("status-title").textContent = `Connected: ${tablets[0].name}`;
    $("status-detail").textContent = `${linkLine(tablets[0])}\n${useLine(tablets[0])}`;
  } else if (tablets.length > 1) {
    $("status-title").textContent = `Connected: ${tablets.length} tablets`;
    $("status-detail").textContent = "";
    for (const t of tablets) {
      const li = document.createElement("li");
      const name = document.createElement("div");
      name.className = "name";
      name.textContent = t.name;
      const link = document.createElement("div");
      link.className = "muted small";
      link.textContent = linkLine(t);
      const use = document.createElement("div");
      use.className = "muted small";
      use.textContent = useLine(t);
      li.append(name, link, use);
      list.append(li);
    }
  } else if (s.paired.length === 0) {
    $("status-title").textContent = "No tablet paired yet";
    $("status-detail").textContent = "Pair your tablet below to start.";
  } else {
    $("status-title").textContent = "Waiting for your tablet";
    $("status-detail").textContent =
      "Open Inkbridge on the tablet and tap this computer, or plug in the USB cable.";
  }
  renderProblems(s.problems);
  // The code closes once a tablet used it (or it expired).
  if (pairingShown && !s.pairing_open) showPairing(null);

  const paired = $("paired");
  paired.replaceChildren();
  // Most recently used first; an older pairing of a tablet with the same
  // name (the app was reinstalled) is marked so it can be forgotten.
  const seen = new Set();
  for (const p of s.paired) {
    const li = document.createElement("li");
    const who = document.createElement("div");
    const name = document.createElement("div");
    name.className = "name";
    name.textContent = p.name;
    const when = document.createElement("div");
    when.className = "muted small";
    when.textContent = `Last used ${p.last_used}` +
      (seen.has(p.name) ? " · older pairing" : "");
    seen.add(p.name);
    who.append(name, when);
    const forget = document.createElement("button");
    forget.className = "link";
    forget.textContent = "Forget";
    forget.onclick = async () => {
      if (await ask(`Forget ${p.name}? It will need a new pairing code to connect.`, "Forget")) {
        await invoke("forget", { fingerprint: p.fingerprint });
        refresh();
      }
    };
    li.append(who, forget);
    paired.append(li);
  }
  $("paired-empty").hidden = s.paired.length > 0;
  return s;
}

// What keeps Inkbridge from working fully, each with its fix and, where
// one helps, a button: System Settings (macOS permissions), a restart.
function renderProblems(problems) {
  const list = $("problems");
  list.replaceChildren();
  list.hidden = problems.length === 0;
  $("dot").classList.toggle("warn", problems.length > 0);
  for (const p of problems) {
    const li = document.createElement("li");
    const what = document.createElement("div");
    what.className = "problem-summary";
    what.textContent = p.summary;
    const fix = document.createElement("div");
    fix.className = "muted small";
    fix.textContent = p.fix;
    li.append(what, fix);
    const actions = document.createElement("div");
    if (p.settings) {
      const open = document.createElement("button");
      open.textContent = "Open System Settings";
      open.onclick = () => invoke("open_settings", { kind: p.kind }).catch((e) => { fix.textContent = String(e); });
      actions.append(open);
    }
    if (p.restart) {
      const restart = document.createElement("button");
      restart.textContent = "Restart Inkbridge";
      restart.onclick = () => invoke("restart_app");
      actions.append(restart);
    }
    if (actions.childElementCount > 0) {
      actions.className = "problem-actions";
      li.append(actions);
    }
    list.append(li);
  }
}

function showPairing(p) {
  pairingShown = !!p;
  $("pair-idle").hidden = !!p;
  $("pair-open").hidden = !p;
  if (p) {
    $("qr").innerHTML = p.svg; // generated by the app from the pairing code
    $("pair-note").textContent = `The code works once, for ${p.minutes} minutes.`;
    // The firewall keeps tablets out: the tablet's code is the way in.
    $("firewall-note").hidden = !p.firewall;
    $("firewall-note").textContent = p.firewall ? `${p.firewall} Enter it below.` : "";
    $("tablet-code-note").textContent = "";
  }
}

async function openPairing() {
  try {
    showPairing(await invoke("open_pairing"));
  } catch (e) {
    $("pair-note").textContent = String(e);
  }
}

async function refresh() {
  return render(await invoke("status"));
}

// The tablet couldn't reach this computer (its firewall) and shows a code:
// the app dials the tablet at that address (ADR-0017).
$("tablet-code-form").onsubmit = async (e) => {
  e.preventDefault();
  const code = $("tablet-code").value.trim();
  if (!code) return;
  const note = $("tablet-code-note");
  $("tablet-code-button").disabled = true;
  note.textContent = "Connecting to the tablet…";
  try {
    await invoke("tablet_code", { code });
    note.textContent = "Connected: the tablet pairs now.";
    $("tablet-code").value = "";
  } catch (err) {
    note.textContent = String(err);
  } finally {
    $("tablet-code-button").disabled = false;
  }
};

$("pair-button").onclick = openPairing;
$("pair-cancel").onclick = async () => {
  await invoke("close_pairing");
  showPairing(null);
};
$("quit").onclick = () => invoke("quit");

// Advanced options and autostart.
async function loadAdvanced() {
  const a = await invoke("advanced");
  $("autostart").checked = a.autostart;
  $("adb").checked = a.adb;
  $("several-tablets").checked = a.several_tablets;
  $("direct-capture-option").hidden = !a.screen_picker;
  $("direct-capture").checked = a.direct_capture;
  const enc = $("encoder");
  enc.replaceChildren();
  const auto = new Option("Automatic (recommended)", "auto");
  enc.add(auto);
  for (const e of a.encoders) enc.add(new Option(e.label, e.id));
  enc.value = a.encoders.some((e) => e.id === a.encoder) ? a.encoder : "auto";
  const win = a.os === "windows";
  $("extra-screen-win").hidden = !win;
  $("extra-screen-mac").hidden = !(a.os === "macos" && a.extra_screen_installed);
  $("usb-routing").hidden = !win;
  $("extra-screen-state").textContent = a.extra_screen_installed ? "Installed." : "Not installed.";
  $("extra-screen-install").hidden = a.extra_screen_installed;
  $("extra-screen-remove").hidden = !a.extra_screen_installed;
}

async function run(button, command, done) {
  const note = $("advanced-note");
  button.disabled = true;
  note.textContent = "Waiting for the admin prompt…";
  try {
    await invoke(command);
    note.textContent = done;
  } catch (e) {
    note.textContent = String(e);
  }
  button.disabled = false;
  loadAdvanced();
}

$("autostart").onchange = (e) =>
  invoke("set_autostart", { enabled: e.target.checked }).catch((err) => {
    $("advanced-note").textContent = String(err);
    loadAdvanced();
  });
$("adb").onchange = async (e) => {
  $("advanced-note").textContent = "Restarting Inkbridge…";
  try {
    await invoke("set_adb", { enabled: e.target.checked });
    $("advanced-note").textContent = e.target.checked
      ? "USB through adb is on. Plug the tablet in with USB debugging allowed."
      : "USB through adb is off.";
  } catch (err) {
    $("advanced-note").textContent = String(err);
  }
  loadAdvanced();
};
$("several-tablets").onchange = async (e) => {
  $("advanced-note").textContent = "Restarting Inkbridge…";
  try {
    await invoke("set_several_tablets", { enabled: e.target.checked });
    $("advanced-note").textContent = e.target.checked
      ? "Several tablets at once is on. Open Inkbridge on each tablet."
      : "One tablet at a time: a tablet you open takes over from the other.";
  } catch (err) {
    $("advanced-note").textContent = String(err);
  }
  loadAdvanced();
};
$("direct-capture").onchange = async (e) => {
  $("advanced-note").textContent = "Restarting Inkbridge…";
  try {
    await invoke("set_direct_capture", { enabled: e.target.checked });
    $("advanced-note").textContent = e.target.checked
      ? "Inkbridge captures the screen without asking. Allow Screen Recording when macOS asks."
      : "This Mac asks which screen to show when a tablet first needs one.";
  } catch (err) {
    $("advanced-note").textContent = String(err);
  }
  loadAdvanced();
};
$("encoder").onchange = async (e) => {
  $("advanced-note").textContent = "Restarting Inkbridge…";
  try {
    const id = e.target.value === "auto" ? null : e.target.value;
    await invoke("set_encoder", { id });
    $("advanced-note").textContent = id
      ? "Tablets now use " + e.target.selectedOptions[0].text + "."
      : "Tablets now use the automatic choice.";
  } catch (err) {
    $("advanced-note").textContent = String(err);
  }
  loadAdvanced();
};
$("extra-screen-install").onclick = (e) =>
  run(e.target, "install_extra_screen", "Installed. Choose \"Extra screen\" in the tablet's Screen menu.");
$("extra-screen-remove").onclick = (e) => run(e.target, "remove_extra_screen", "Removed.");
$("usb-routing-fix").onclick = (e) => run(e.target, "fix_usb_routing", "Done.");
loadAdvanced();

listen("status", (e) => render(e.payload));
listen("pair", () => openPairing());

refresh().then((s) => {
  // First start: nothing paired, so begin with the code.
  if (s.paired.length === 0) openPairing();
});
