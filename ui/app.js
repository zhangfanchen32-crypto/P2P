// p2p 远程 launcher 前端逻辑（与 Rust 后端通过 IPC 桥通信）

const state = {
  selfDevice: null,
  devices: [],
  config: null,
  passwordVisible: true,
};

let ipcSeq = 0;
const ipcPending = new Map();

// IPC 双桥：wry 的 window.ipc 注入在 WebView2 自定义 scheme 页面上不执行，
// 但原生 window.chrome.webview.postMessage 恒可用
function postRaw(s) {
  if (window.ipc && window.ipc.postMessage) return window.ipc.postMessage(s);
  if (window.chrome && window.chrome.webview) {
    return window.chrome.webview.postMessage(s);
  }
  throw new Error("IPC 桥不存在（window.ipc / chrome.webview 均不可用）");
}

window.__onIpc = (msg) => {
  const p = ipcPending.get(msg.id);
  if (p) {
    ipcPending.delete(msg.id);
    p(msg);
  }
};

// 会话文件事件（进度/完成）
window.__onFileEvent = (e) => {
  if (e.kind === "progress") {
    const pct = e.total > 0 ? Math.round((e.bytes / e.total) * 100) : 0;
    toast(`传输 ${e.name}：${pct}%`, 600);
  } else if (e.kind === "done") {
    toast(e.ok ? `传输完成：${e.path || e.name || ""}` : `传输失败：${e.reason}`, 3000);
  } else if (e.kind === "list") {
    if (!e.ok) toast(`目录列表失败：${e.reason}`, 3000);
  }
};

function ipcCall(cmd, payload = {}) {
  // IPC 走 fetch /api（自定义协议拦截页面上 postMessage 事件链路不可靠）
  const q = new URLSearchParams();
  q.set("cmd", cmd);
  for (const [k, v] of Object.entries(payload)) {
    q.set(k, typeof v === "string" ? v : JSON.stringify(v));
  }
  return fetch("/api?" + q.toString()).then((res) => {
    if (!res.ok) throw new Error("HTTP " + res.status);
    return res.json();
  });
}

// 文件事件轮询（会话活动时拉取进度/完成）
async function pollFileEvents() {
  try {
    const res = await ipcCall("file_events");
    for (const e of res.events || []) window.__onFileEvent(e);
    if (res.session_error) toast(`远程会话结束：${res.session_error}`, 4000);
  } catch (e) {
    /* 会话未连接时静默 */
  }
}
setInterval(pollFileEvents, 500);

async function connect(button, cmd, payload) {
  button.disabled = true;
  try {
    const res = await ipcCall(cmd, payload);
    if (!res.ok) toast(res.message || "连接失败");
  } catch (e) {
    toast(`连接请求失败：${e.message}`);
  } finally {
    button.disabled = false;
  }
}

// ---------- 工具 ----------
const $ = (sel) => document.querySelector(sel);
function toast(text, ms = 2200) {
  const t = $("#toast");
  t.textContent = text;
  t.classList.remove("hidden");
  clearTimeout(t._timer);
  t._timer = setTimeout(() => t.classList.add("hidden"), ms);
}

function copyText(text, tip) {
  navigator.clipboard?.writeText(text).then(
    () => toast(tip || "已复制"),
    () => ipcCall({ cmd: "copy", text }).then(() => toast(tip || "已复制"))
  );
}

// ---------- 页面切换 ----------
let currentPage = "device";
function switchPage(page, deviceId = null) {
  currentPage = page;
  for (const [name, el] of [
    ["device", $("#page-device")],
    ["assist", $("#page-assist")],
    ["settings", $("#page-settings")],
  ]) {
    el.classList.toggle("hidden", name !== page);
  }
  document.querySelectorAll(".sidebar .nav-item").forEach((el) => {
    el.classList.toggle("active", el.dataset.deviceId === deviceId || (!deviceId && el.dataset.page === page));
  });
}

// ---------- 渲染 ----------
function renderDevices() {
  const list = $("#device-list");
  list.innerHTML = "";
  for (const d of state.devices) {
    const item = document.createElement("div");
    item.className = "nav-item";
    item.dataset.deviceId = d.id;
    if (currentPage === "device" && d.id === state.selectedDeviceId) item.classList.add("active");
    item.innerHTML = `
      <svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="13" rx="2" stroke="currentColor" stroke-width="2" fill="none"/><path d="M9 21h6M12 17v4" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>
      <span>${d.name}</span>
      <i class="dot ${d.online ? "on" : "off"}"></i>`;
    item.onclick = () => selectDevice(d.id);
    list.appendChild(item);
  }
}

function selectDevice(id) {
  state.selectedDeviceId = id;
  const d = state.devices.find((x) => x.id === id);
  if (!d) return;
  $("#device-name").textContent = d.name;
  const pill = $("#device-status");
  pill.classList.toggle("offline", !d.online);
  pill.querySelector("span").textContent = d.online ? "在线" : "离线";
  // 点击局域网内的其他设备 → 跳到远程协助页并预填 ID
  if (state.selfDevice && id !== state.selfDevice.id) {
    $("#peer-id").value = id;
    switchPage("assist", id);
  } else {
    switchPage("device", id);
  }
  renderDevices();
}

function renderPresets() {
  const row = $("#preset-row");
  row.innerHTML = "";
  const presets = [
    { name: "流畅", fps: 30, bitrate_kbps: 6000, desc: "1080p 30fps · 低带宽优先" },
    { name: "高清", fps: 60, bitrate_kbps: 12000, desc: "1080p 60fps · 日常推荐" },
    { name: "超清", fps: 60, bitrate_kbps: 20000, desc: "1080p 60fps · 高画质" },
  ];
  for (const p of presets) {
    const card = document.createElement("div");
    card.className = "preset-card";
    const sel =
      state.config.preset.fps === p.fps && state.config.preset.bitrate_kbps === p.bitrate_kbps;
    card.classList.toggle("selected", sel);
    card.innerHTML = `<h3>${p.name}</h3><p>${p.desc}</p>`;
    card.onclick = async () => {
      await ipcCall("set_preset", { preset: { name: p.name, fps: p.fps, bitrate_kbps: p.bitrate_kbps } });
      state.config.preset = { name: p.name, fps: p.fps, bitrate_kbps: p.bitrate_kbps };
      renderPresets();
      toast(`已切换到「${p.name}」档位`);
    };
    row.appendChild(card);
  }
}

function renderAssist() {
  $("#self-id").textContent = state.selfDevice.id;
  $("#self-password").textContent = state.passwordVisible
    ? state.config.assist_password
    : "••••••••";
  $("#allow-assist").checked = state.config.allow_assist;
  $("#about-id").textContent = state.selfDevice.id;
}

// ---------- 事件 ----------
try {
$("#btn-min").onclick = () => ipcCall("minimize");
$("#btn-close").onclick = () => ipcCall("close");
$("#titlebar").addEventListener("mousedown", (e) => {
  if (e.target.closest(".tb-btn")) return;
  ipcCall("drag");
});

$("#btn-enter").onclick = (event) => {
  const d = state.devices.find((x) => x.id === state.selectedDeviceId);
  if (!d) return;
  return connect(event.currentTarget, "connect", { device_id: d.id });
};

document.querySelector('[data-action="file"]').onclick = async () => {
  const res = await ipcCall("file_transfer");
  if (!res.ok) toast(res.message || "文件传输不可用");
};
document.querySelector('[data-action="terminal"]').onclick = () =>
  toast("远程终端：Phase 1 实装（会话内）");

$("#btn-eye").onclick = () => {
  state.passwordVisible = !state.passwordVisible;
  renderAssist();
};
$("#btn-regen").onclick = async () => {
  const res = await ipcCall("regen_password");
  state.config.assist_password = res.password;
  state.passwordVisible = true;
  renderAssist();
  toast("验证码已重新生成");
};
$("#btn-copy-share").onclick = () =>
  copyText(`${state.selfDevice.id}\n验证码 ${state.config.assist_password}`, "已复制 ID 与验证码");

$("#allow-assist").onchange = async (e) => {
  const value = e.target.checked;
  await ipcCall("set_allow_assist", { value });
  state.config.allow_assist = value;
  toast(value ? "已允许远程协助" : "已拒绝远程协助");
};

$("#btn-connect").onclick = (event) => {
  const peerId = $("#peer-id").value.trim();
  const password = $("#peer-password").value.trim();
  if (!peerId) return toast("请输入设备 ID");
  if (!password) return toast("请输入验证码");
  return connect(event.currentTarget, "connect_manual", { peer_id: peerId, password });
};
} catch (e) {
  console.error("绑定界面操作失败", e);
}

// ---------- 初始化 ----------
(async function init() {
  const res = await ipcCall("init");
  state.selfDevice = res.self_device;
  state.devices = res.devices;
  state.config = res.config;
  state.selectedDeviceId = res.devices[0]?.id;
  $("#device-name").textContent = res.devices[0]?.name || "本机";
  renderDevices();
  renderPresets();
  renderAssist();
})();
