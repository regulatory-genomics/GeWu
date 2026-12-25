// GeWu web GUI client.
//
// The server renders all transcript HTML; this script only manages sessions,
// applies snapshots/deltas, and forwards user actions. Model-authored text is
// inserted with textContent, never innerHTML.

import {panelHost} from './panels.mjs';
import {mountChat} from '/chat-ui/chat.js';

(() => {
  "use strict";

  const TOKEN_KEY = "gewu-gui-token";
  const SIDEBAR_KEY = "gewu-gui-sidebar";
  const SESSIONS_KEY = "gewu-gui-sessions";
  const GROUPS_KEY = "gewu-gui-session-visible-counts";
  const SESSION_PAGE = 5;
  const SESSION_ALL = -1;
  const SESSIONS_WIDTH_KEY = "gewu-gui-session-sidebar-width";
  const MAX_RECONNECT_MS = 60000;
  const OPEN_VIEWS_KEY = endpoint => `gewu-open-views.v2:${endpoint}`;
  const LAST_VIEWS_KEY = endpoint => `gewu-last-views.v2:${endpoint}`;

  const el = {
    app: document.getElementById("app"),
    offline: document.getElementById("offline"),
    offlineText: document.getElementById("offline-text"),
    retry: document.getElementById("retry"),
    interrupt: document.getElementById("interrupt"),
    transcript: document.getElementById("transcript"),
    scrollBottom: document.getElementById("scroll-bottom"),
    status: document.getElementById("status"),
    composer: document.getElementById("composer"),
    modelControl: document.getElementById("model-control"),
    modelMenu: document.getElementById("model-menu"),
    prompt: document.getElementById("prompt"),
    toasts: document.getElementById("toasts"),
    alerts: document.getElementById("alerts"),
    jobsChip: document.getElementById("jobs-chip"),
    jobsMenu: document.getElementById("jobs-menu"),
    login: document.getElementById("login"),
    loginForm: document.getElementById("login-form"),
    loginError: document.getElementById("login-error"),
    token: document.getElementById("token"),
    sidebar: document.getElementById("sidebar"),
    sessionSidebar: document.getElementById("session-sidebar"),
    sessionsResizer: document.getElementById("sessions-resizer"),
    sessionsExpand: document.getElementById("sessions-expand"),
    filesExpand: document.getElementById("files-expand"),
    drawerBackdrop: document.getElementById("drawer-backdrop"),
    filePreview: document.getElementById("file-preview"),
    fileMenu: document.getElementById("file-menu"),
    sessionMenu: document.getElementById("session-menu"),
    renameDialog: document.getElementById("rename-dialog"),
    renameForm: document.getElementById("rename-form"),
    renameName: document.getElementById("rename-name"),
    deleteDialog: document.getElementById("delete-dialog"),
    deleteForm: document.getElementById("delete-form"),
    deleteMessage: document.getElementById("delete-message"),
    workflowZoom: document.getElementById("workflow-zoom"),
    pluginHost: document.getElementById("plugin-host"),
    sidebarResizer: document.getElementById("sidebar-resizer"),
  };

  const state = {
    ws: null,
    connected: false,
    ready: false,
    authRequired: false,
    token: loadToken(),
    viewsKey: "",
    active: 0,
    transcriptTab: null,
    stuck: true,
    smooth: null,
    scrollTops: new Map(),
    busy: false,
    attempt: 0,
    reconnectTimer: null,
    countdownTimer: null,
    reconnectAt: 0,
    refreshTimer: null,
    lastToast: { text: "", at: 0 },
    lastAlert: { text: "", at: 0 },
    loadingEarlier: false,
    follow: new Map(),
    workflowZoom: { runId: null, scale: 1, x: 0, y: 0 },
    fileMenu: { path: null, entry: null },
    previewWindow: null,
    sidebarTab: "files",
    // Files attached to the next ask: {name, mime_type, data?|path?} with
    // base64 `data` for inline media or a workspace-relative `path` for
    // uploaded references.
    attachments: [],
    drafts: new Map(),
    revisions: new Map(),
    pendingInputs: new Map(),
    pendingStops: new Map(),
    taskRequest: 0,
    parentCanvasFocus: false,
  };
  const chat = mountChat(el.composer.closest(".gewu-chat"), {onSend: submitPrompt});

  function loadToken() {
    try {
      return localStorage.getItem(TOKEN_KEY) || "";
    } catch {
      return "";
    }
  }

  function saveToken(token) {
    try {
      localStorage.setItem(TOKEN_KEY, token);
    } catch {
      // Storage can be unavailable in private modes; the token still works
      // for this page.
    }
  }

  function forgetToken() {
    try {
      localStorage.removeItem(TOKEN_KEY);
    } catch {
      // Ignore.
    }
  }

  // -- sidebar ------------------------------------------------------------

  // The files sidebar starts closed; the sessions sidebar starts open except
  // on narrow screens where it covers the transcript.
  function loadSidebarOpen() {
    try {
      const saved = localStorage.getItem(SIDEBAR_KEY);
      if (saved === "open") return true;
      if (saved === "closed") return false;
    } catch {
      // Fall through to the default.
    }
    return false;
  }

  function sidebarExplicitlyClosed() {
    try {
      return localStorage.getItem(SIDEBAR_KEY) === "closed";
    } catch {
      return false;
    }
  }

  function loadSessionsOpen() {
    try {
      const saved = localStorage.getItem(SESSIONS_KEY);
      if (saved === "open") return true;
      if (saved === "closed") return false;
    } catch {
      // Fall through to the default.
    }
    return !window.matchMedia("(max-width: 800px)").matches;
  }

  function narrowScreen() {
    return window.matchMedia("(max-width: 800px)").matches;
  }

  function setSidebarOpen(open, remember) {
    if (!open) setCanvasFocus(false);
    el.app.classList.toggle("sidebar-collapsed", !open);
    el.filesExpand.setAttribute("aria-expanded", String(open));
    el.filesExpand.setAttribute("aria-label", open ? "Hide files" : "Show files");
    el.filesExpand.title = open ? "Hide files (Ctrl+B)" : "Show files (Ctrl+B)";
    if (open && !narrowScreen()) setPanelWidth(loadPanelWidth(), false);
    if (!remember) return;
    try {
      localStorage.setItem(SIDEBAR_KEY, open ? "open" : "closed");
    } catch {
      // The state still applies to this page.
    }
  }

  const PANEL_WIDTH_KEY = "gewu-gui-panel-width";
  const PANEL_MIN = 240;
  const PANEL_APP_MIN = 720;

  // The dock can never eat the composer: the transcript keeps its own room,
  // and hiding the sessions sidebar gives the dock what it frees.
  const TRANSCRIPT_MIN = 320;

  function panelWidthMax() {
    const sessions = parseFloat(getComputedStyle(el.app).getPropertyValue("--session-sidebar-width")) || 0;
    return Math.max(PANEL_MIN, Math.round(window.innerWidth - sessions - TRANSCRIPT_MIN));
  }

  function setPanelWidth(px, remember) {
    if (el.app.classList.contains('canvas-focus')) {
      setCanvasChatWidth(px, remember);
      return;
    }
    const width = Math.min(Math.max(PANEL_MIN, Math.round(px)), panelWidthMax());
    el.app.style.setProperty("--panel-width", `${width}px`);
    el.sidebarResizer.setAttribute('aria-valuemin', String(PANEL_MIN));
    el.sidebarResizer.setAttribute('aria-valuemax', String(panelWidthMax()));
    el.sidebarResizer.setAttribute('aria-valuenow', String(width));
    if (!remember) return;
    try {
      localStorage.setItem(PANEL_WIDTH_KEY, String(width));
    } catch {
      // The width still applies to this page.
    }
  }

  function loadPanelWidth() {
    const saved = Number(localStorage.getItem(PANEL_WIDTH_KEY));
    return Number.isFinite(saved) && saved >= PANEL_MIN ? saved : 240;
  }

  function loadSessionsWidth() {
    try {
      const width = Number(localStorage.getItem(SESSIONS_WIDTH_KEY));
      if (Number.isFinite(width) && width >= 200) return width;
    } catch {}
    return 280;
  }

  function sessionsWidthMax() {
    const dock = el.app.classList.contains("sidebar-collapsed") ? 0
      : el.sidebar.getBoundingClientRect().width;
    return Math.max(200, Math.min(560, Math.floor(window.innerWidth - dock - TRANSCRIPT_MIN)));
  }

  function setSessionsWidth(px, remember) {
    const max = sessionsWidthMax();
    const width = px <= 0 ? 0 : Math.min(max, Math.max(200, Math.round(px)));
    el.app.style.setProperty("--session-sidebar-width", `${width}px`);
    el.sessionsResizer.setAttribute("aria-valuemax", String(max));
    el.sessionsResizer.setAttribute("aria-valuenow", String(width));
    if (remember && width > 0) {
      try { localStorage.setItem(SESSIONS_WIDTH_KEY, String(width)); } catch {}
    }
  }

  function installSessionsResizer() {
    const handle = el.sessionsResizer;
    let startX = 0, startWidth = 0;
    const move = event => setSessionsWidth(startWidth + event.clientX - startX, false);
    const stop = () => {
      if (!handle.classList.contains("dragging")) return;
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", stop);
      handle.classList.remove("dragging");
      el.app.classList.remove("resizing");
      setSessionsWidth(el.sessionSidebar.getBoundingClientRect().width, true);
    };
    handle.addEventListener("pointerdown", event => {
      if (event.button !== 0 || el.app.classList.contains("sessions-collapsed")) return;
      event.preventDefault();
      handle.setPointerCapture(event.pointerId);
      startX = event.clientX;
      startWidth = el.sessionSidebar.getBoundingClientRect().width;
      handle.classList.add("dragging");
      el.app.classList.add("resizing");
      window.addEventListener("pointermove", move);
      window.addEventListener("pointerup", stop, {once:true});
    });
    handle.addEventListener("pointercancel", stop);
    handle.addEventListener("lostpointercapture", stop);
    handle.addEventListener("keydown", event => {
      if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
      event.preventDefault();
      setSessionsWidth(el.sessionSidebar.getBoundingClientRect().width
        + (event.key === "ArrowRight" ? 24 : -24), true);
    });
    window.addEventListener("resize", () => {
      if (narrowScreen() || el.app.classList.contains("canvas-focus")) return;
      if (!el.app.classList.contains("sessions-collapsed")) setSessionsWidth(loadSessionsWidth(), false);
      if (!el.app.classList.contains("sidebar-collapsed")) setPanelWidth(loadPanelWidth(), false);
    });
  }

  function installSidebarResizer() {
    setPanelWidth(loadPanelWidth(), false);
    const handle = el.sidebarResizer;
    if (!handle) return;
    let startX = 0;
    let startWidth = 0;
    const move = (event) => {
      setPanelWidth(startWidth + (startX - event.clientX), false);
    };
    const stop = () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", stop);
      handle.classList.remove("dragging");
      el.app.classList.remove("resizing");
      setPanelWidth(el.app.classList.contains('canvas-focus') ? el.transcript.getBoundingClientRect().width : parseFloat(getComputedStyle(el.app).getPropertyValue("--panel-width")) || 420, true);
    };
    handle.addEventListener("pointerdown", (event) => {
      if (event.button !== 0) return;
      event.preventDefault();
      handle.setPointerCapture(event.pointerId);
      startX = event.clientX;
      startWidth = el.app.classList.contains('canvas-focus') ? el.transcript.getBoundingClientRect().width : el.sidebar.getBoundingClientRect().width;
      handle.classList.add("dragging");
      el.app.classList.add("resizing");
      window.addEventListener("pointermove", move);
      window.addEventListener("pointerup", stop, {once: true});
    });
    handle.addEventListener('pointercancel', stop);
    handle.addEventListener('lostpointercapture', () => { if (handle.classList.contains('dragging')) stop(); });
    handle.addEventListener("keydown", (event) => {
      const current = el.app.classList.contains('canvas-focus') ? el.transcript.getBoundingClientRect().width : el.sidebar.getBoundingClientRect().width;
      if (event.key === "ArrowLeft") setPanelWidth(current + 24, true);
      else if (event.key === "ArrowRight") setPanelWidth(current - 24, true);
      else return;
      event.preventDefault();
    });
  }

  function setSessionsOpen(open, remember) {
    el.app.classList.toggle("sessions-collapsed", !open);
    el.sessionsExpand.setAttribute("aria-expanded", String(open));
    el.sessionsExpand.setAttribute("aria-label", open ? "Close sidebar" : "Open sidebar");
    setSessionsWidth(open ? loadSessionsWidth() : 0, false);
    if (!narrowScreen() && !el.app.classList.contains("sidebar-collapsed")
        && !el.app.classList.contains("canvas-focus")) setPanelWidth(loadPanelWidth(), false);
    if (!remember) return;
    try {
      localStorage.setItem(SESSIONS_KEY, open ? "open" : "closed");
    } catch {
      // The state still applies to this page.
    }
  }

  const visibleCounts = (() => {
    try {
      const saved = JSON.parse(localStorage.getItem(GROUPS_KEY) || "[]");
      if (Array.isArray(saved)) return new Map(saved.filter(entry =>
        Array.isArray(entry) && typeof entry[0] === "string"
        && Number.isSafeInteger(entry[1]) && (entry[1] >= 0 || entry[1] === SESSION_ALL)));
    } catch {}
    return new Map();
  })();

  // Child summaries start collapsed; this set only keeps the reader's
  // expansion while the page is open, and survives sidebar redraws.
  const expandedChildren = new Set();

  function setChildrenExpanded(toggle, expanded) {
    const list = document.getElementById(toggle.getAttribute("aria-controls"));
    const row = toggle.closest(".session-row");
    const open = expanded && !!row && !row.hidden;
    toggle.setAttribute("aria-expanded", String(open));
    toggle.textContent = open ? "−" : "+";
    const label = open ? "Collapse subsessions" : "Expand subsessions";
    toggle.setAttribute("aria-label", label);
    toggle.title = label;
    if (list) list.hidden = !open;
  }

  function toggleChildren(toggle) {
    const id = toggle.dataset.childrenToggle;
    if (expandedChildren.has(id)) expandedChildren.delete(id);
    else expandedChildren.add(id);
    setChildrenExpanded(toggle, expandedChildren.has(id));
  }

  function applySessionFoldState() {
    for (const group of el.sessionSidebar.querySelectorAll("[data-session-workspace-group]")) {
      const count = visibleCounts.get(group.dataset.sessionWorkspaceGroup) ?? SESSION_PAGE;
      const all = count === SESSION_ALL;
      const rows = [...group.querySelectorAll(".session-list > .session-row")];
      group.classList.toggle("collapsed", count === 0);
      group.querySelector("[data-session-workspace-toggle]").setAttribute("aria-expanded", String(count !== 0));
      group.querySelector(".session-list").hidden = count === 0;
      rows.forEach((row,index) => { row.hidden = !all && index >= count && !row.classList.contains("active"); });
      for (const toggle of group.querySelectorAll("[data-children-toggle]")) {
        setChildrenExpanded(toggle, expandedChildren.has(toggle.dataset.childrenToggle));
      }
      const remaining = rows.filter(row => row.hidden).length;
      const more = group.querySelector("[data-session-more]");
      more.hidden = remaining === 0;
      more.textContent = `Show ${remaining} more`;
      group.querySelector("[data-session-less]").hidden = !all && count <= SESSION_PAGE;
    }
  }

  function setVisibleCount(id, count) {
    visibleCounts.set(id, count);
    try { localStorage.setItem(GROUPS_KEY, JSON.stringify([...visibleCounts])); } catch {}
    applySessionFoldState();
  }

  function setSessionSidebarHtml(html) {
    // The sidebar is server-rendered and swaps the whole subtree; carry the
    // session list's scroll position across so switching tabs (which resends
    // the active highlight) does not jump the reader back to the top.
    const scroller = el.sessionSidebar.querySelector(".session-workspace-groups");
    const scrollTop = scroller ? scroller.scrollTop : 0;
    el.sessionSidebar.innerHTML = html || "";
    applySessionFoldState();
    if (sessionMenuTarget) {
      const target = sessionTargetElement(sessionMenuTarget);
      if (!target) closeSessionMenu();
      else target.closest(".session-row, .session-workspace-group")
        .querySelector('[aria-controls="session-menu"]').setAttribute("aria-expanded", "true");
    }
    const replaced = el.sessionSidebar.querySelector(".session-workspace-groups");
    if (replaced) replaced.scrollTop = scrollTop;
  }

  function toggleWorkspaceGroup(id) {
    setVisibleCount(id, (visibleCounts.get(id) ?? SESSION_PAGE) === 0 ? SESSION_PAGE : 0);
  }

  function expandWorkspace(id) {
    if (visibleCounts.get(id) === 0) setVisibleCount(id, SESSION_PAGE);
  }

  function toggleSessions() {
    const open = el.app.classList.contains("sessions-collapsed");
    if (open && narrowScreen()) setSidebarOpen(false, false);
    setSessionsOpen(open, true);
  }

  function toggleSidebar() {
    const open = el.app.classList.contains("sidebar-collapsed");
    if (open && narrowScreen()) setSessionsOpen(false, false);
    setSidebarOpen(open, true);
  }

  el.drawerBackdrop.addEventListener("click", () => {
    setSessionsOpen(false, false);
    setSidebarOpen(false, false);
  });

  document.addEventListener("keydown", (event) => {
    if (document.querySelector("dialog[open]")) return;
    if (event.key !== "Escape" || !narrowScreen()) return;
    if (!el.app.classList.contains("sessions-collapsed")) {
      setSessionsOpen(false, false);
      event.preventDefault();
      event.stopImmediatePropagation();
    } else if (!el.app.classList.contains("sidebar-collapsed")) {
      setSidebarOpen(false, false);
      event.preventDefault();
      event.stopImmediatePropagation();
    }
  });

  window.matchMedia("(max-width: 800px)").addEventListener("change", (event) => {
    if (el.app.classList.contains('canvas-focus')) return;
    if (!event.matches) return;
    setSessionsOpen(false, false);
    setSidebarOpen(false, false);
  });

  // -- connection ---------------------------------------------------------

  // Accepts a stored view snapshot, or null when it is unusable.
  function storedViews(saved) {
    if (Array.isArray(saved?.tabs) && saved.tabs.length <= 256
        && Number.isSafeInteger(saved.active) && saved.active >= 0
        && saved.tabs.every(tab => tab && typeof tab.workspace === "string"
          && (tab.session_id === null || typeof tab.session_id === "string")
          && (tab.parent_session_id == null || typeof tab.parent_session_id === "string")
          && (tab.local == null || typeof tab.local === "boolean"))) return saved;
    return null;
  }

  function readViews(storage, key) {
    try { return storedViews(JSON.parse(storage.getItem(key))); } catch { return null; }
  }

  async function boot() {
    try {
      const response = await fetch("/api/config", { cache: "no-store" });
      const config = await response.json();
      state.authRequired = Boolean(config.auth_required);
      // The GUI keys its remembered set by the server's session store, so a
      // new server port or a GUI restart reopens the same views.
      state.viewsKey = config.views_key || location.origin;
      // This browser tab's live views win; a fresh tab or window reopens the
      // last set any window left behind instead of a default view.
      state.openViews = readViews(sessionStorage, OPEN_VIEWS_KEY(state.viewsKey))
        || readViews(localStorage, LAST_VIEWS_KEY(state.viewsKey));
    } catch (error) {
      showAlert(`Could not reach gewu-gui: ${error.message}`);
    }

    if (state.authRequired && !state.token) {
      showLogin();
      return;
    }
    connect();
  }

  function connect() {
    if (
      state.ws &&
      (state.ws.readyState === WebSocket.OPEN ||
        state.ws.readyState === WebSocket.CONNECTING)
    ) {
      return;
    }
    clearReconnect();

    const scheme = location.protocol === "https:" ? "wss:" : "ws:";
    const url = new URL(`${scheme}//${location.host}/ws`);
    const ws = new WebSocket(url);
    state.ws = ws;

    ws.addEventListener("open", () => {
      if (state.ws !== ws) return;
      state.connected = true;
      state.ready = false;
      for (const entry of pluginPending.values()) entry.reject(Error('Disconnected'));
      pluginPending.clear();
      state.attempt = 0;
      state.follow.clear();
      state.loadingEarlier = false;
      setOffline(false);
      updateComposer();
      if (state.authRequired) {
        send({ op: "auth", token: state.token });
      }
      send({op:"initialize", views:state.openViews || null});
    });

    ws.addEventListener("message", (event) => {
      if (state.ws !== ws) return;
      let message;
      try {
        message = JSON.parse(event.data);
      } catch (error) {
        showAlert("Received an invalid message from gewu-gui");
        return;
      }
      handle(message);
    });

    ws.addEventListener("close", () => {
      if (state.ws !== ws) return;
      state.ws = null;
      state.connected = false;
      state.ready = false;
      state.follow.clear();
      state.loadingEarlier = false;
      closePendingPreview();
      closeObservation();
      pendingDetach.clear();
      for (const pending of state.pendingInputs.values()) {
        clearTimeout(pending.timer);pending.inflight=false;
      }
      for (const pending of state.pendingStops.values()) clearTimeout(pending.timer);
      state.pendingStops.clear();
      closeSessionMenu();
      el.renameDialog.close();
      el.deleteDialog.close();
      document.getElementById("session-history")?.close();
      updateComposer();
      if (state.authRequired && !state.token) {
        setOffline(false);
        return;
      }
      setOffline(true);
      scheduleReconnect();
    });

    ws.addEventListener("error", () => {
      // The close handler owns reconnection.
    });
  }

  // Cancel a pending reconnect and stop the countdown.
  function clearReconnect() {
    clearTimeout(state.reconnectTimer);
    state.reconnectTimer = null;
    clearInterval(state.countdownTimer);
    state.countdownTimer = null;
  }

  // Render the remaining whole seconds from the fixed deadline, so the label
  // stays correct even when background tabs throttle timers.
  function renderCountdown() {
    const seconds = Math.max(0, Math.ceil((state.reconnectAt - Date.now()) / 1000));
    el.offlineText.textContent = `Disconnected — reconnecting in ${seconds}s…`;
  }

  function scheduleReconnect() {
    if (state.reconnectTimer) return;
    const delay = Math.min(MAX_RECONNECT_MS, 500 * 2 ** state.attempt);
    state.attempt += 1;
    state.reconnectAt = Date.now() + delay;
    renderCountdown();
    // Tick faster than once a second so whole-second values never skip.
    state.countdownTimer = setInterval(renderCountdown, 250);
    state.reconnectTimer = setTimeout(() => {
      clearReconnect();
      connect();
    }, delay);
  }

  function setOffline(offline) {
    el.offline.classList.toggle("hidden", !offline);
    if (!offline) {
      clearReconnect();
      el.offlineText.textContent = "Disconnected";
    }
  }

  function send(message) {
    if (!state.ws || state.ws.readyState !== WebSocket.OPEN) {
      showAlert("Not connected to gewu-gui");
      return false;
    }
    state.ws.send(JSON.stringify(message));
    return true;
  }

  const agentProfilesLoaded = new Set();
  function loadAgentProfiles(tab) {
    if (!tab || agentProfilesLoaded.has(tab)) return;
    agentProfilesLoaded.add(tab);
    send({op: "list_profiles", tab});
  }

  const pluginPending = new Map();
  let pluginRequest = 0;
  let pluginTabs = [];
  let panelSyncTimer;
  // Bundled runtimes can be hundreds of MB and managed environments may solve
  // packages for several minutes; the host request remains transactional while
  // it installs, so the GUI must not discard the response after 65 seconds.
  const MARKETPLACE_INSTALL_TIMEOUT_MS = 30 * 60 * 1000;
  const canvasControls = document.getElementById('canvas-controls');
  const canvasExpand = document.getElementById('canvas-expand');
  const canvasDock = document.getElementById('canvas-dock');
  const canvasHistory = document.getElementById('canvas-history');
  const canvasNotice = document.getElementById('canvas-notice');
  const canvasStop = document.getElementById('canvas-stop');
  let canvasAvailable = false;

  function setCanvasFocus(on) {
    on = Boolean(on && canvasAvailable && state.sidebarTab === 'preview');
    el.app.classList.toggle('canvas-focus', on);
    canvasExpand.textContent = on ? 'Restore layout' : 'Expand editor';
    canvasExpand.setAttribute('aria-pressed', String(on));
    document.getElementById('canvas-dock-label').hidden = !on;
    el.sidebarResizer.setAttribute('aria-label', on ? 'Resize conversation' : 'Resize panels');
    if (!on) {
      el.app.classList.remove('canvas-history-open');
      canvasHistory.setAttribute('aria-expanded', 'false');
      el.sidebarResizer.setAttribute('aria-valuemin', String(PANEL_MIN));
      el.sidebarResizer.setAttribute('aria-valuemax', String(panelWidthMax()));
      el.sidebarResizer.setAttribute('aria-valuenow', getComputedStyle(el.app).getPropertyValue('--panel-width').trim().replace('px',''));
      if (!narrowScreen()) {
        if (!el.app.classList.contains('sessions-collapsed')) setSessionsWidth(loadSessionsWidth(), false);
        if (!el.app.classList.contains('sidebar-collapsed')) setPanelWidth(loadPanelWidth(), false);
      }
    }
    syncCanvasDock();
    return {maximized:on};
  }

  function syncCanvasDock() {
    const on = el.app.classList.contains('canvas-focus');
    el.app.dataset.chatDock = canvasDock.value === 'right' && innerWidth < 900 ? 'bottom' : canvasDock.value;
    syncCanvasNotice();
    if (on) {
      let width = 360;
      try { width = Number(localStorage.getItem('gewu-gui-canvas-chat-width')) || width; } catch {}
      setCanvasChatWidth(width, false);
    }
  }

  function setCanvasChatWidth(px, remember) {
    const max = Math.max(320, Math.min(560, innerWidth - 480));
    const width = Math.round(Math.max(320, Math.min(max, px)));
    el.app.style.setProperty('--canvas-chat-width', `${width}px`);
    el.sidebarResizer.setAttribute('aria-valuemin', '320');
    el.sidebarResizer.setAttribute('aria-valuemax', String(max));
    el.sidebarResizer.setAttribute('aria-valuenow', String(width));
    if (remember) { try { localStorage.setItem('gewu-gui-canvas-chat-width', String(width)); } catch {} }
  }

  try {
    const saved = localStorage.getItem('gewu-gui-canvas-chat-dock');
    if (['right','bottom','hidden'].includes(saved)) canvasDock.value = saved;
  } catch {}
  canvasExpand.addEventListener('click', () => setCanvasFocus(!el.app.classList.contains('canvas-focus')));
  canvasDock.addEventListener('change', () => {
    try { localStorage.setItem('gewu-gui-canvas-chat-dock', canvasDock.value); } catch {}
    syncCanvasDock();
  });
  canvasHistory.addEventListener('click', () => {
    const wasHidden = el.app.dataset.chatDock === 'hidden';
    if (wasHidden) {
      canvasDock.value = 'bottom';
      syncCanvasDock();
    }
    const expanded = el.app.classList.toggle('canvas-history-open', wasHidden || !el.app.classList.contains('canvas-history-open'));
    canvasHistory.setAttribute('aria-expanded', String(expanded));
    syncCanvasNotice();
  });
  function syncCanvasNotice() {
    const on = el.app.classList.contains('canvas-focus');
    const waiting = Boolean(el.transcript.querySelector('.question-form'));
    canvasNotice.hidden = !on;
    canvasNotice.textContent = waiting ? 'Waiting for your answer' : state.busy ? 'Running' : 'Idle';
    canvasStop.hidden = !on || !state.busy;
    const expanded = el.app.classList.contains('canvas-history-open');
    canvasHistory.textContent = waiting && (!expanded || el.app.dataset.chatDock === 'hidden') ? 'Answer question' : expanded ? 'Hide conversation' : 'Show conversation';
    canvasHistory.hidden = !on || el.app.dataset.chatDock === 'right' || (el.app.dataset.chatDock === 'hidden' && !waiting);
  }
  canvasStop.addEventListener('click', () => el.interrupt.click());
  new MutationObserver(syncCanvasNotice).observe(el.transcript,{childList:true,subtree:true});
  window.addEventListener('resize', syncCanvasDock);

  const panels = panelHost(document.getElementById('plugin-host'), (tab, plugin) => {
    return new Promise((resolve,reject) => {
      if (!Number.isSafeInteger(tab) || !state.ready) {reject(Error('No connected workspace'));return;}
      const request=++pluginRequest;
      const timeout = plugin.action === 'marketplace_install' ? MARKETPLACE_INSTALL_TIMEOUT_MS : 65000;
      const timer=setTimeout(()=>{pluginPending.delete(request);reject(Error(timeout === MARKETPLACE_INSTALL_TIMEOUT_MS ? 'Marketplace install timed out; the host may still be finishing the transaction' : 'Plugin request timed out'));},timeout);
      pluginPending.set(request,{tab,resolve:value=>{clearTimeout(timer);resolve(value);},reject:error=>{clearTimeout(timer);reject(error);}});
      if (!send({op:'plugin',tab,request,plugin})) {
        pluginPending.get(request).reject(Error('Disconnected'));
        pluginPending.delete(request);
      }
    });
  }, {
    onActiveView: (available) => {
      canvasAvailable = available;
      canvasControls.hidden = !available;
      if (!available) setCanvasFocus(false);
    },
    onMaximize: () => setCanvasFocus(!el.app.classList.contains('canvas-focus')),
    onExpert: (expert, tab) => expertRequest(expert, tab),
    onExpertInstalled: (tab) => send({op: 'list_profiles', tab}),
    onSelectExpert: (reference, tab) => {
      // The prepared reference is host-issued and validated by the server; the
      // panel refreshes profiles so the status picker shows it as selected.
      const base = document.querySelector('[data-mode][aria-pressed="true"]')?.dataset.mode || 'build';
      send({op: 'switch_agent', tab, agent: reference, base});
      send({op: 'list_profiles', tab});
    },
    onShow: ({automatic = false} = {}) => {
      if (automatic && (narrowScreen() || sidebarExplicitlyClosed())) return;
      setSidebarOpen(true, false);
      setSidebarTab("preview");
      // An application needs room: at the default Files width its canvas is
      // unusable. On a narrow window the session list steps aside, since the
      // application is what the reader just opened. A width the user chose on
      // purpose is left alone.
      if (panelWidthMax() < PANEL_APP_MIN) setSessionsOpen(false, false);
      const dock = parseFloat(getComputedStyle(el.app).getPropertyValue("--panel-width")) || 0;
      if (dock <= 440) setPanelWidth(Math.min(900, panelWidthMax()), true);
    },
    onHide: () => setSidebarTab("files"),
  });

  // Replacing or moving an iframe's ancestors reloads it and loses its port.
  // Keep Preview mounted; snapshots only replace the server-rendered panes.
  function updateSidebar(html) {
    if (!el.sidebar.querySelector('#sidebar-preview')) {
      el.sidebar.innerHTML = html;
      return;
    }
    const next = document.createElement('template');
    next.innerHTML = html;
    for (const selector of ['.sidebar-head', '#sidebar-files']) {
      const current = el.sidebar.querySelector(selector);
      const fresh = next.content.querySelector(selector);
      if (current && fresh) current.replaceWith(fresh);
    }
  }

  function mountPanels() {
    const slot = el.sidebar.querySelector('#sidebar-preview');
    const host = el.pluginHost;
    if (!slot || !host) return;
    if (canvasControls.parentNode !== slot) slot.prepend(canvasControls);
    if (host.parentNode !== slot) slot.append(host);
    host.hidden = false;
    setSidebarTab(state.sidebarTab || 'files');
  }

  function rememberViews(tabs, active) {
    state.openViews = {
      tabs: tabs.map(tab => ({
        session_id: tab.session_id,
        workspace: tab.workspace,
        parent_session_id: tab.parent_session_id ?? null,
        // A draft stays in this window; the server never shares it.
        local: Boolean(tab.local),
      })),
      active: tabs.findIndex(tab => tab.id === active),
    };
    const serialized = JSON.stringify(state.openViews);
    try { sessionStorage.setItem(OPEN_VIEWS_KEY(state.viewsKey), serialized); } catch {}
    try { localStorage.setItem(LAST_VIEWS_KEY(state.viewsKey), serialized); } catch {}
  }

  function syncPanels(message) {
    rememberViews(message.tabs, message.active);
    pluginTabs = message.tabs;
    if (activeView()?.parent_session_id) {
      clearTimeout(panelSyncTimer);
      return;
    }
    panels.switchTab(activeView());
    mountPanels();
    // A running turn can open or close instances from the agent side, so its
    // tab updates must list again instead of reusing the switch's snapshot.
    schedulePanelSync(message.tabs.some((tab) => tab.id === message.active && tab.busy));
  }

  let panelSyncFresh = false;
  /// `fresh` asks the sync to list again instead of reusing the render that
  /// preceded it. Agent turns and tool results change instances without the
  /// panel hearing about it, so their syncs must not be served from cache;
  /// a pending request must not be downgraded by a later cached one.
  function schedulePanelSync(fresh = false) {
    clearTimeout(panelSyncTimer);
    panelSyncFresh ||= fresh;
    if (activeView()?.parent_session_id) { panelSyncFresh = false; return; }
    panelSyncTimer = setTimeout(() => {
      const live = panelSyncFresh;
      panelSyncFresh = false;
      panels.sync(live);
    }, 120);
  }

  function activeView() { return pluginTabs.find(tab=>tab.id===state.active); }

  function selectView(message) {
    if (state.active && state.active !== message.active) {
      state.drafts.set(state.active, {
        text:el.prompt.value,start:el.prompt.selectionStart,end:el.prompt.selectionEnd,
        attachments:state.attachments,revision:state.revisions.get(state.active)||0,
      });
      if (state.transcriptTab != null) state.scrollTops.set(state.transcriptTab,el.transcript.scrollTop);
      const draft=state.drafts.get(message.active);
      el.prompt.value=draft?.text||'';
      state.attachments=draft?.attachments||[];
      el.prompt.setSelectionRange(draft?.start||0,draft?.end||0);
      renderAttachments();autosize();
    }
    state.active=message.active;
    pluginTabs=message.tabs;
    syncJobsChip();
    const child=!!activeView()?.parent_session_id, wasChild=el.app.classList.contains('child-view');
    if (child && !wasChild) {
      state.parentCanvasFocus=el.app.classList.contains('canvas-focus');
      if (state.parentCanvasFocus) setCanvasFocus(false);
    } else if (!child && wasChild && state.parentCanvasFocus) setCanvasFocus(true);
    el.app.classList.toggle('child-view',child);
    el.prompt.placeholder=activeView()?.parent_session_id?'Follow-up instructions for this child':'Message GeWu…';
  }

  // -- server messages ----------------------------------------------------

  function handle(message) {
    switch (message.type) {
      case "snapshot":
        if (observation?.tab && observation.tab !== message.active) closeObservation();
        selectView(message);
        state.ready = true;
        state.transcriptTab = message.active;
        state.loadingEarlier = false;
        setTranscript(message.transcript, true);
        markWorkflowShows();
        setStatus(message.status);
        updateSidebar(message.sidebar || "");
        setSessionSidebarHtml(message.session_sidebar);
        setBusy(message.tabs.some((tab) => tab.id === message.active && tab.busy));
        syncPanels(message);
        loadAgentProfiles(message.active);
        break;
      case "tabs": {
        if (observation?.tab && observation.tab !== message.active) closeObservation();
        if (state.active !== message.active) {
          const active = message.tabs.find((tab) => tab.id === message.active);
          if (active) expandWorkspace(active.workspace);
        }
        selectView(message);
        const alive = new Set(message.tabs.map((tab) => tab.id));
        for (const id of state.scrollTops.keys()) {
          if (!alive.has(id)) state.scrollTops.delete(id);
        }
        for (const id of state.follow.keys()) {
          if (!alive.has(id)) state.follow.delete(id);
        }
        setBusy(message.tabs.some((tab) => tab.id === message.active && tab.busy));
        syncPanels(message);
        for (const id of state.drafts.keys()) if (!alive.has(id)) state.drafts.delete(id);
        for (const [id,pending] of state.pendingInputs) if (!alive.has(id)) {
          clearTimeout(pending.timer);state.pendingInputs.delete(id);
        }
        for (const [id,pending] of state.pendingStops) if (!alive.has(id)) {
          clearTimeout(pending.timer);state.pendingStops.delete(id);
        }
        break;
      }
      case 'task_reply': {
        if (!pluginTabs.some(tab=>tab.id===message.tab)) break;
        const pending=state.pendingInputs.get(message.tab);
        if (pending?.request===message.request) {
          clearTimeout(pending.timer);
          pending.inflight=false;
          if (message.accepted) {
            if (message.tab===state.active) {
              if ((state.revisions.get(message.tab)||0)===pending.revision && el.prompt.value===pending.draft) {
                el.prompt.value='';autosize();
              }
            } else {
              const draft=state.drafts.get(message.tab);
              if (draft?.revision===pending.revision && draft.text===pending.draft) {
                draft.text='';draft.start=0;draft.end=0;
              }
            }
            state.pendingInputs.delete(message.tab);
          }
        }
        const stop=state.pendingStops.get(message.tab);
        if (stop?.request===message.request) {
          clearTimeout(stop.timer);state.pendingStops.delete(message.tab);
        }
        if (message.error) showAlert(message.error,'error');
        updateComposer();
        break;
      }
      case 'plugin': {
        const entry=pluginPending.get(message.request);
        if (!entry) break;
        pluginPending.delete(message.request);
        const tab=pluginTabs.find(tab=>tab.id===entry.tab);
        if (tab && !tab.session_id && message.session_id) {
          const bound={...tab,session_id:message.session_id};
          pluginTabs=pluginTabs.map(item=>item.id===bound.id ? bound : item);
          rememberViews(pluginTabs, state.active);
          if (state.active===entry.tab) panels.switchTab(bound);
        }
        if (message.error) entry.reject(Error(message.error)); else entry.resolve(message.result);
        break;
      }
      case 'workflow':
        coreWorkflowReply(message);
        break;
      case 'expert':
        expertReply(message);
        break;
      case "bash_detached":
        pendingDetach.delete(`${message.tab}:${message.invocation_id}`);
        syncLiveWork();
        break;
      case "bash_jobs":
        receiveBashJobs(message);
        break;
      case "observation": {
        if (!observation || message.request !== observation.request) break;
        if (message.tab !== state.active) { closeObservation(); break; }
        observation.tab = message.tab;
        observation.busy = false;
        const old = document.getElementById('observation');
        const scroll = old?.querySelector('pre')?.scrollTop || 0;
        const focus = document.activeElement?.dataset.observe;
        old?.remove();
        el.app.insertAdjacentHTML('beforeend', message.html);
        const panel = document.getElementById('observation');
        if (panel?.querySelector('pre')) panel.querySelector('pre').scrollTop = scroll;
        if (focus) [...panel.querySelectorAll('[data-observe]')].find(button => button.dataset.observe === focus)?.focus();
        observation.query.stop = false;
        observation.follow = message.follow;
        if (message.follow) observationTimer = setTimeout(pollObservation, 450);
        break;
      }
      case "workflow_completed": {
        const seenKey = String(message.notification_id || message.run_id);
        if (workflowCompletionSeen.has(seenKey)) break;
        workflowCompletionSeen.add(seenKey);
        const node = document.createElement("button");
        node.type = "button";
        node.className = `toast completion ${message.outcome === "accepted" ? "finished" : "failed"}`;
        node.textContent = message.summary || `Workflow ${message.run_id} · ${message.outcome}`;
        node.addEventListener("click", () => {
          node.remove();
          panels.openWorkflow({kind: "run", run_id: message.run_id}, null).catch(error => toast(error.message));
        });
        el.toasts.appendChild(node);
        setTimeout(() => {node.classList.add("leaving");setTimeout(() => node.remove(), 260);}, 20000);
        break;
      }
      case "session_sidebar":
        setSessionSidebarHtml(message.html);
        break;
      case "rename_saved":
        el.renameDialog.close();
        break;
      case "session_history": {
        document.getElementById("session-history")?.remove();
        if (message.html) el.app.insertAdjacentHTML("beforeend", message.html);
        const dialog = document.getElementById("session-history");
        if (dialog) {
          dialog.addEventListener("close", () => {
            dialog.remove();
            el.sessionSidebar.querySelector("[data-session-history]")?.focus();
          }, {once:true});
          dialog.showModal();
        }
        break;
      }
      case "transcript":
        state.loadingEarlier = false;
        setTranscript(message.html, false);
        markWorkflowShows();
        break;
      case "transcript_prepend":
        prependTranscript(message.html);
        break;
      case "transcript_merge":
        mergeTranscript(message.html);
        break;
      case "tool_card":
        replaceToolCard(message.first, message.html);
        revealWorkflowShows();
        // plugin_open can open an instance before the agent turn finishes, and
        // nothing else would ask for the new list.
        schedulePanelSync(true);
        break;
      case "tool_card_start":
        startToolCard(message.first, message.html, message.assistant);
        break;
      case "block_append":
        appendBlock(message.index, message.html);
        break;
      case "streaming_body":
        updateStreamingBody(message.index, message.html);
        break;
      case "block_replace":
        replaceBlock(message.index, message.html);
        break;
      case "status":
        setStatus(message.html);
        break;
      case "error":
        if (el.renameDialog.open) {
          const error = document.getElementById("rename-error");
          error.textContent = message.message;
          error.hidden = false;
          el.renameForm.querySelector('[type="submit"]').disabled = false;
        }
        state.loadingEarlier = false;
        closePendingPreview();
        if (isUnauthorized(message.message)) {
          handleUnauthorized();
        } else {
          showAlert(message.message, "error", message.key || null);
        }
        break;
      case "retry_wait":
        showRetryWait(message.key, message.prefix, message.attempt, message.delay_secs);
        break;
      case "notice":
        toast(message.message);
        break;
      case "file_tree":
        const tree = document.getElementById("file-tree");
        if (tree) tree.outerHTML = message.html;
        break;
      case "workspace_browser": {
        document.getElementById("workspace-browser")?.remove();
        if (message.html) el.app.insertAdjacentHTML("beforeend", message.html);
        break;
      }
      case "workspace_picker":
        document.getElementById("session-workspace-picker")?.remove();
        if (message.html) el.app.insertAdjacentHTML("beforeend", message.html);
        break;
      case "close_workspace_browser":
        document.getElementById("workspace-browser")?.remove();
        document.getElementById("session-workspace-picker")?.remove();
        break;
      case "file_preview":
        el.filePreview.innerHTML = message.html;
        el.filePreview.classList.remove("hidden");
        break;
      case "download_ready": {
        if (typeof message.url !== "string" || !message.url.startsWith("/download/")) break;
        void startDownload(message.url);
        break;
      }
      case "upload_ready":
        uploadReadyReply(message);
        break;
      case "preview_ready": {
        if (typeof message.url !== "string" || !message.url.startsWith("/preview/")) break;
        const pending = state.previewWindow;
        state.previewWindow = null;
        if (pending && !pending.closed) {
          pending.location.replace(message.url);
          break;
        }
        const opened = window.open(message.url, "_blank");
        if (!opened) {
          showAlert("Allow popups for this site to preview files", "error");
          break;
        }
        // The new window starts as a same-origin blank page; drop the opener
        // before it navigates to the sandboxed preview document.
        opened.opener = null;
        break;
      }
      case "close_preview":
        el.filePreview.classList.add("hidden");
        el.filePreview.textContent = "";
        break;
      case "workflow_zoom": {
        const keep =
          !el.workflowZoom.classList.contains("hidden") &&
          state.workflowZoom.runId === message.run_id;
        if (!keep) state.workflowZoom = { runId: message.run_id, scale: 1, x: 0, y: 0 };
        zoomDrag = null;
        el.workflowZoom.innerHTML = message.html;
        el.workflowZoom.classList.remove("hidden");
        if (keep) applyWorkflowZoom();
        else fitWorkflowZoom();
        break;
      }
      case "close_workflow_zoom":
        hideWorkflowZoom();
        break;
      case "composer_draft":
        restoreComposerDraft(message.tab, message.text);
        break;
      default:
        break;
    }
  }

  function isUnauthorized(message) {
    return String(message || "").trim().toLowerCase() === "unauthorized";
  }

  function handleUnauthorized() {
    state.token = "";
    forgetToken();
    setOffline(false);
    if (state.ws) state.ws.close();
    showLogin("That token was not accepted.");
  }

  // -- workflow graph zoom panel ------------------------------------------

  const ZOOM_MIN = 0.1;
  const ZOOM_MAX = 4;
  const ZOOM_STEP = 1.25;
  let zoomDrag = null;

  function workflowZoomParts() {
    return {
      viewport: el.workflowZoom.querySelector("[data-zoom-viewport]"),
      stage: el.workflowZoom.querySelector("[data-zoom-stage]"),
      level: el.workflowZoom.querySelector("[data-zoom-level]"),
    };
  }

  function workflowZoomSize(stage) {
    const previous = stage.style.transform;
    stage.style.transform = "none";
    const size = stage.getBoundingClientRect();
    stage.style.transform = previous;
    return size;
  }

  function applyWorkflowZoom() {
    const { stage, level } = workflowZoomParts();
    if (!stage) return;
    const { scale, x, y } = state.workflowZoom;
    stage.style.transform = `translate(${x}px, ${y}px) scale(${scale})`;
    if (level) level.textContent = `${Math.round(scale * 100)}%`;
  }

  function fitWorkflowZoom() {
    const { viewport, stage } = workflowZoomParts();
    if (!viewport || !stage) return;
    const view = viewport.getBoundingClientRect();
    if (!view.width || !view.height) return;
    const natural = workflowZoomSize(stage);
    if (!natural.width || !natural.height) return;
    const padding = 24;
    const fit = Math.min(
      1,
      (view.width - padding) / natural.width,
      (view.height - padding) / natural.height,
    );
    const scale = Math.max(ZOOM_MIN, Math.round(fit * 100) / 100);
    state.workflowZoom.scale = scale;
    state.workflowZoom.x = (view.width - natural.width * scale) / 2;
    state.workflowZoom.y = (view.height - natural.height * scale) / 2;
    applyWorkflowZoom();
  }

  function resetWorkflowZoom() {
    const { viewport, stage } = workflowZoomParts();
    if (!viewport || !stage) return;
    const view = viewport.getBoundingClientRect();
    const natural = workflowZoomSize(stage);
    state.workflowZoom.scale = 1;
    state.workflowZoom.x = Math.max(12, (view.width - natural.width) / 2);
    state.workflowZoom.y = Math.max(12, (view.height - natural.height) / 2);
    applyWorkflowZoom();
  }

  function zoomWorkflowBy(factor, originX, originY) {
    const { viewport, stage } = workflowZoomParts();
    if (!viewport || !stage) return;
    const view = viewport.getBoundingClientRect();
    const px = originX ?? view.width / 2;
    const py = originY ?? view.height / 2;
    const before = state.workflowZoom.scale;
    const after = Math.min(ZOOM_MAX, Math.max(ZOOM_MIN, before * factor));
    if (after === before) return;
    const k = after / before;
    state.workflowZoom.x = px - k * (px - state.workflowZoom.x);
    state.workflowZoom.y = py - k * (py - state.workflowZoom.y);
    state.workflowZoom.scale = after;
    applyWorkflowZoom();
  }

  function hideWorkflowZoom() {
    el.workflowZoom.classList.add("hidden");
    el.workflowZoom.textContent = "";
    state.workflowZoom = { runId: null, scale: 1, x: 0, y: 0 };
  }

  function setBusy(busy) {
    state.busy = busy;
    updateComposer();
    syncCanvasNotice();
  }

  // -- transcript ---------------------------------------------------------

  function nearBottom() {
    const node = el.transcript;
    return node.scrollHeight - node.scrollTop - node.clientHeight < 96;
  }

  // While the arrow's animated jump is in flight this is a no-op: the frame
  // loop re-reads `scrollHeight`, so growing output still lands on the live
  // edge without yanking the animation forward.
  function scrollToBottom() {
    if (state.smooth) return;
    el.transcript.scrollTop = el.transcript.scrollHeight;
  }

  function prefersReducedMotion() {
    return window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  }

  function stopSmoothScroll() {
    if (!state.smooth) return;
    cancelAnimationFrame(state.smooth.raf);
    state.smooth = null;
  }

  // A user gesture takes the viewport back from an animated jump; follow
  // follows whatever the reader is now looking at.
  function takeOverScroll() {
    if (!state.smooth) return;
    stopSmoothScroll();
    state.stuck = nearBottom();
    syncFollow();
  }

  // Animated jump to the live edge, used only by the arrow button. The
  // follow path keeps the instant `scrollToBottom` above so streamed output
  // never animates.
  function scrollToLatest() {
    stopSmoothScroll();
    const node = el.transcript;
    const start = node.scrollTop;
    const distance = node.scrollHeight - node.clientHeight - start;
    if (distance <= 4 || prefersReducedMotion()) {
      node.scrollTop = node.scrollHeight;
      return;
    }
    const duration = Math.min(520, Math.max(180, Math.sqrt(distance) * 14));
    const startedAt = performance.now();
    const animation = { raf: 0 };
    state.smooth = animation;
    const step = (now) => {
      if (state.smooth !== animation) return;
      const t = Math.min(1, (now - startedAt) / duration);
      const eased = 1 - (1 - t) ** 3;
      const target = node.scrollHeight - node.clientHeight;
      node.scrollTop = start + (target - start) * eased;
      if (t < 1) {
        animation.raf = requestAnimationFrame(step);
        return;
      }
      state.smooth = null;
      node.scrollTop = node.scrollHeight;
      if (state.transcriptTab != null) {
        state.scrollTops.set(state.transcriptTab, node.scrollTop);
      }
      syncFollow();
    };
    animation.raf = requestAnimationFrame(step);
  }

  // A user gesture or a transcript swap takes the viewport back from the
  // animation rather than fighting it. Transcript swaps stop the animation
  // without rewriting the follow intent, so a jump requested by the arrow
  // still lands at the live edge after the swap.
  for (const type of ["wheel", "touchstart", "keydown"]) {
    el.transcript.addEventListener(type, takeOverScroll, { passive: true });
  }

  function syncScrollCue() {
    el.scrollBottom.hidden = state.smooth != null || nearBottom();
  }

  // Stick-to-bottom: follow new content until the user scrolls away, and
  // resume when they return. Only real scroll events move the flag, so
  // content that grows without a scroll (tool output, late images) never
  // unsticks; the next update re-anchors to the bottom instead. The live
  // offset is also recorded per tab so switching back restores it.
  el.transcript.addEventListener("scroll", () => {
    if (state.smooth) {
      // Frames of our own animation must not unstick the view or trigger
      // `maybeLoadEarlier` on the way past the top.
      if (state.transcriptTab != null) {
        state.scrollTops.set(state.transcriptTab, el.transcript.scrollTop);
      }
      return;
    }
    const wasStuck = state.stuck;
    state.stuck = nearBottom();
    syncScrollCue();
    if (state.transcriptTab != null) {
      state.scrollTops.set(state.transcriptTab, el.transcript.scrollTop);
    }
    if (wasStuck !== state.stuck) syncFollow();
    maybeLoadEarlier();
  });

  el.scrollBottom.addEventListener("click", () => {
    scrollToLatest();
    state.stuck = true;
    if (state.transcriptTab != null) {
      state.scrollTops.set(state.transcriptTab, el.transcript.scrollTop);
    }
    syncFollow();
  });

  // Sending a prompt is an explicit return to the live edge, even when the
  // reader had scrolled into history.
  function followLatest() {
    stopSmoothScroll();
    state.stuck = true;
    scrollToBottom();
    if (state.transcriptTab != null) {
      state.scrollTops.set(state.transcriptTab, el.transcript.scrollTop);
    }
    syncFollow();
  }

  function setTranscript(html, forceScroll) {
    const switched = state.transcriptTab !== state.active;
    const previousTop = el.transcript.scrollTop;
    const following = state.stuck;
    stopSmoothScroll();
    if (!switched && state.transcriptTab != null) {
      state.scrollTops.set(state.transcriptTab, el.transcript.scrollTop);
    }
    state.transcriptTab = state.active;
    const thoughts = switched ? [] : thoughtScrolls();
    el.transcript.innerHTML = html;
    restoreThoughtScrolls(thoughts);
    if (switched && !forceScroll && state.scrollTops.has(state.active)) {
      // Returning to a visited tab: put the viewport back where it was.
      el.transcript.scrollTop = state.scrollTops.get(state.active);
      state.stuck = nearBottom();
    } else {
      if (forceScroll || switched) state.stuck = true;
      if (!forceScroll && !switched) {
        // Same-tab refresh: keep the reader's approximate position.
        if (!following) el.transcript.scrollTop = previousTop;
        state.stuck = following;
      }
      if (state.stuck) {
        scrollToBottom();
        if (state.transcriptTab != null) {
          state.scrollTops.set(state.transcriptTab, el.transcript.scrollTop);
        }
      }
    }
    syncFollow();
    maybeLoadEarlier();
  }

  function mergeTranscript(html) {
    const top=el.transcript.getBoundingClientRect().top;
    const anchor=[...el.transcript.querySelectorAll('[data-anchor]')].find(node=>node.getBoundingClientRect().bottom>top);
    const key=anchor?.dataset.anchor, offset=anchor?.getBoundingClientRect().top-top;
    const previous=el.transcript.scrollTop, following=state.stuck;
    stopSmoothScroll();
    state.loadingEarlier=false;
    el.transcript.innerHTML=html;
    const next=key && [...el.transcript.querySelectorAll('[data-anchor]')].find(node=>node.dataset.anchor===key);
    if (following) scrollToBottom();
    else if (next) el.transcript.scrollTop+=next.getBoundingClientRect().top-top-offset;
    else el.transcript.scrollTop=previous;
    state.stuck=following;syncFollow();maybeLoadEarlier();
  }

  // Auto-load the previous page when the top sentinel comes into view. The
  // server caps each request, so repeated calls while the transcript is
  // shorter than the viewport fill the page a step at a time.
  function maybeLoadEarlier() {
    if (!state.ready || state.loadingEarlier) return;
    if (state.transcriptTab !== state.active) return;
    if (el.transcript.scrollTop > 80) return;
    if (!el.transcript.querySelector("[data-load-earlier]")) return;
    state.loadingEarlier = true;
    if (!send({ op: "load_earlier", tab: state.active })) {
      state.loadingEarlier = false;
    }
  }

  // Tell the server whether new output should evict old rendered blocks.
  function syncFollow() {
    syncScrollCue();
    if (!state.connected || !state.ready) return;
    if (state.transcriptTab !== state.active) return;
    const following = state.stuck;
    if (state.follow.get(state.active) === following) return;
    state.follow.set(state.active, following);
    if (!send({ op: "set_follow", tab: state.active, follow: following })) {
      state.follow.delete(state.active);
    }
  }

  // Insert a rendered older page above the transcript without moving the
  // content the reader is looking at.
  function prependTranscript(html) {
    const following=state.stuck;
    stopSmoothScroll();
    state.loadingEarlier = false;
    if (state.transcriptTab !== state.active) {
      requestRefresh();
      return;
    }
    const sentinel = el.transcript.querySelector(".load-earlier");
    if (!sentinel) {
      requestRefresh();
      return;
    }
    const beforeHeight = el.transcript.scrollHeight;
    const beforeTop = el.transcript.scrollTop;
    sentinel.remove();
    const template = document.createElement("template");
    template.innerHTML = html;
    el.transcript.insertBefore(template.content, el.transcript.firstChild);
    el.transcript.scrollTop = beforeTop + (el.transcript.scrollHeight - beforeHeight);
    if (state.transcriptTab != null) {
      state.scrollTops.set(state.transcriptTab, el.transcript.scrollTop);
    }
    state.stuck = following;
    if (following) scrollToBottom();
    state.follow.delete(state.active);
    syncFollow();
    maybeLoadEarlier();
  }

  // A replaced block gets a fresh DOM subtree, so an expanded thought body
  // would jump back to its first line on every reasoning delta. Capture the
  // scroller before the swap and replay it afterwards, following the stream
  // only when the reader was already parked at the bottom.
  function thoughtScroll(block) {
    const body = block.querySelector(".thought-body");
    if (!body) return null;
    return {
      top: body.scrollTop,
      follow: body.scrollHeight - body.scrollTop - body.clientHeight <= 24,
    };
  }

  function restoreThoughtScroll(block, saved) {
    if (!saved) return;
    const body = block.querySelector(".thought-body");
    if (!body) return;
    if (saved.follow) {
      body.scrollTop = body.scrollHeight;
      return;
    }
    const limit = Math.max(0, body.scrollHeight - body.clientHeight);
    body.scrollTop = Math.min(saved.top, limit);
  }

  // A full transcript refresh rebuilds the subtree too, so capture every open
  // thought scroller before the swap and replay it afterwards.
  function thoughtScrolls() {
    const saved = [];
    for (const block of el.transcript.querySelectorAll(".block.thought")) {
      if (!block.querySelector(".thought-body")) continue;
      saved.push({block: block.dataset.block, ...thoughtScroll(block)});
    }
    return saved;
  }

  function restoreThoughtScrolls(saved) {
    for (const entry of saved) {
      const block = el.transcript.querySelector(
        `.block[data-block="${entry.block}"]`,
      );
      if (block) restoreThoughtScroll(block, entry);
    }
  }

  // Replace one streaming block's rendered Markdown body in place: keeping
  // the `.block` node avoids re-triggering its entry animation or moving the
  // transcript's scroll position.
  function updateStreamingBody(index, html) {
    const block = el.transcript.querySelector(
      `.block[data-block="${Number(index)}"]`,
    );
    if (!block) {
      requestRefresh();
      return;
    }
    const body = fromHtml(html);
    if (!body) {
      requestRefresh();
      return;
    }
    const saved = thoughtScroll(block);
    block.replaceChildren(body);
    restoreThoughtScroll(block, saved);
    if (state.stuck) scrollToBottom();
  }

  // Replace one rendered block in place (e.g. a steered message settling
  // out of its queued state): swapping the node keeps the surrounding
  // transcript and scroll position intact.
  function replaceBlock(index, html) {
    const block = el.transcript.querySelector(
      `.block[data-block="${Number(index)}"]`,
    );
    if (!block) {
      requestRefresh();
      return;
    }
    const node = fromHtml(html);
    if (!node) {
      requestRefresh();
      return;
    }
    const saved = thoughtScroll(block);
    block.replaceWith(node);
    restoreThoughtScroll(node, saved);
  }

  function updateExpertTitle(picker) {
    picker.title = `Select Expert: ${picker.selectedOptions[0].label}`;
  }

  const {modelControl, modelMenu} = el;
  let models, efforts, modelMarkup, thinking = false;

  function closeModelMenu(restore = true) {
    modelMenu.hidden = true;
    modelControl.setAttribute("aria-expanded", "false");
    if (restore) modelControl.focus();
  }

  function syncModelControl(template) {
    if (modelMarkup === template?.innerHTML) return;
    modelMarkup = template?.innerHTML;
    const oldTab = (models || efforts)?.dataset.tab;
    models = template?.content.querySelector("[data-model-picker]");
    efforts = template?.content.querySelector("[data-effort-picker]");
    const label = models?.selectedOptions[0]?.label || template?.content.querySelector(".model")?.textContent;
    modelControl.hidden = !label;
    modelControl.disabled = (!models || models.disabled) && (!efforts || efforts.disabled);
    modelControl.querySelector("span").textContent = label || "";
    modelControl.title = `Model: ${label}${efforts && !efforts.disabled ? ` · Thinking level: ${efforts.selectedOptions[0].label}` : ""}`;
    modelControl.setAttribute("aria-label", modelControl.title);
    if (modelMenu.hidden) return;
    if (modelControl.hidden || modelControl.disabled || oldTab !== (models || efforts)?.dataset.tab) closeModelMenu(false);
    else openModelMenu(thinking && efforts && !efforts.disabled);
  }

  function positionModelMenu() {
    if (modelMenu.hidden) return;
    const box = modelControl.getBoundingClientRect();
    const above = box.top - 14, below = innerHeight - box.bottom - 14;
    const up = above >= below;
    modelMenu.style.maxHeight = `${Math.max(0, up ? above : below)}px`;
    modelMenu.style.left = `${Math.max(8, Math.min(box.right, innerWidth - 8) - modelMenu.offsetWidth)}px`;
    modelMenu.style.top = `${up ? box.top - 6 - modelMenu.offsetHeight : box.bottom + 6}px`;
  }

  function openModelMenu(levels = false, focusThinking = false) {
    thinking = levels;
    modelMenu.replaceChildren();
    modelMenu.setAttribute("aria-label", levels ? "Thinking level" : "Model");
    function row(label, action, checked, parent = modelMenu) {
      const button = document.createElement("button");
      button.type = "button";
      button.tabIndex = -1;
      button.textContent = label;
      button.setAttribute("role", checked === undefined ? "menuitem" : "menuitemradio");
      if (checked !== undefined) button.setAttribute("aria-checked", checked);
      button.addEventListener("click", action);
      parent.append(button);
      return button;
    }
    if (levels) row("Back", () => openModelMenu(false, true)).className = "model-back";
    const picker = levels ? efforts : models;
    if (!picker) row(modelControl.textContent.trim(), () => closeModelMenu(), true).disabled = true;
    const choose = option => {
      closeModelMenu();
      if (option.selected) return;
      const tab = Number(picker.dataset.tab);
      send(levels ? {op:"switch_reasoning_effort", tab, effort:option.value} : {op:"switch_model", tab, model:option.value});
    };
    if (levels) {
      for (const option of picker?.options || []) {
        const button = row(option.label, () => choose(option), option.selected);
        button.disabled = picker.disabled || option.disabled;
      }
    } else {
      const groups = new Map();
      for (const option of picker?.options || []) {
        const slash = option.value.indexOf("/");
        const endpoint = slash > 0 ? option.value.slice(0, slash) : "";
        if (!groups.has(endpoint)) groups.set(endpoint, []);
        groups.get(endpoint).push(option);
      }
      let index = 0;
      for (const [endpoint, options] of groups) {
        let parent = modelMenu;
        if (groups.size > 1) {
          parent = document.createElement("div");
          parent.className = "model-group";
          parent.setAttribute("role", "group");
          const heading = document.createElement("div");
          heading.className = "model-group-label";
          heading.id = `model-group-${index++}`;
          heading.textContent = endpoint || "Other";
          parent.setAttribute("aria-labelledby", heading.id);
          parent.append(heading);
          modelMenu.append(parent);
        }
        for (const option of options) {
          const button = row(option.label, () => choose(option), option.selected, parent);
          button.disabled = picker.disabled || option.disabled;
        }
      }
    }
    let next;
    if (!levels) {
      modelMenu.append(document.createElement("hr"));
      next = row("Thinking level", () => openModelMenu(true));
      next.className = "model-thinking";
      next.disabled = !efforts || efforts.disabled;
    }
    modelMenu.hidden = false;
    modelControl.setAttribute("aria-expanded", "true");
    positionModelMenu();
    const target = focusThinking ? next : modelMenu.querySelector('[aria-checked="true"]:enabled');
    (target || modelMenu.querySelector("button:enabled"))?.focus();
  }

  modelControl.addEventListener("click", () => modelMenu.hidden ? openModelMenu() : closeModelMenu());
  modelControl.addEventListener("keydown", event => {
    if (!["ArrowDown", "ArrowUp"].includes(event.key)) return;
    event.preventDefault();
    openModelMenu();
  });
  modelMenu.addEventListener("keydown", event => {
    const items = [...modelMenu.querySelectorAll("button:enabled")];
    const index = items.indexOf(document.activeElement);
    const positions = {Home:0, End:items.length - 1, ArrowUp:index - 1, ArrowDown:index + 1};
    if (event.key === "Tab") return closeModelMenu();
    if (event.key === "Escape") closeModelMenu();
    else if (event.key === "ArrowLeft" && thinking) openModelMenu(false, true);
    else if (event.key === "ArrowRight" && event.target.matches(".model-thinking")) openModelMenu(true);
    else if (Object.hasOwn(positions, event.key)) items[(positions[event.key] + items.length) % items.length].focus();
    else return;
    event.preventDefault();
    event.stopPropagation();
  });
  for (const type of ["pointerdown", "focusin"]) {
    document.addEventListener(type, event => {
      if (!modelMenu.hidden && !modelMenu.contains(event.target) && !modelControl.contains(event.target)) closeModelMenu(false);
    }, true);
  }
  window.addEventListener("resize", positionModelMenu);
  new ResizeObserver(positionModelMenu).observe(el.composer);

  let pendingStatus = null;
  function setStatus(html) {
    const fragment = document.createElement("template");
    fragment.innerHTML = html;
    const template = fragment.content.querySelector("[data-composer-model]");
    syncModelControl(template);
    template?.remove();
    const expert = fragment.content.querySelector("[data-expert-picker]");
    if (expert) updateExpertTitle(expert);
    renderStatus(fragment.content);
  }
  function renderStatus(content) {
    const focused = el.status.querySelector("select:focus");
    if (focused && focused.dataset.tab === content.querySelector("select:enabled")?.dataset.tab) {
      pendingStatus = content;
      syncJobsChip();
      return;
    }
    pendingStatus = null;
    const refocus = document.activeElement === el.jobsChip;
    el.status.replaceChildren(content);
    syncJobsChip();
    if (el.status.querySelector(".phase[data-retry-remaining]")) startRetryTicker();
    if (refocus && !el.jobsChip.hidden) el.jobsChip.focus();
  }
  el.status.addEventListener("focusout", (event) => {
    if (!pendingStatus || !event.target.matches("select")) return;
    requestAnimationFrame(() => {
      if (pendingStatus) renderStatus(pendingStatus);
    });
  });

  // Swap one card's contents in place: keeping the `.tool-card` node avoids
  // re-triggering its entry animation or moving the scroll position.
  function replaceToolCard(first, html) {
    const card = el.transcript.querySelector(
      `.tool-card[data-card="${Number(first)}"]`,
    );
    if (!card) {
      requestRefresh();
      return;
    }
    const template = document.createElement("template");
    template.innerHTML = html;
    const fresh = template.content.firstElementChild;
    if (!fresh) {
      requestRefresh();
      return;
    }
    card.replaceChildren(...fresh.childNodes);
    if (state.stuck) scrollToBottom();
  }

  // Append one rendered block (user message, streaming assistant block,
  // error note) at the end of the transcript.
  function appendBlock(index, html) {
    // A block that is already there means the DOM has drifted.
    if (el.transcript.querySelector(`.block[data-block="${Number(index)}"]`)) {
      requestRefresh();
      return;
    }
    const node = fromHtml(html);
    if (!node) {
      requestRefresh();
      return;
    }
    el.transcript.querySelector(".empty")?.remove();
    node.classList.add("enter");
    el.transcript.appendChild(node);
    if (state.stuck) scrollToBottom();
  }

  // Start of a new tool run: convert the preceding assistant block out of
  // its streaming form, then append the card at the end of the transcript.
  function startToolCard(first, html, assistant) {
    if (assistant) {
      const [index, bodyHtml] = assistant;
      const block = el.transcript.querySelector(
        `.block[data-block="${Number(index)}"]`,
      );
      const body = fromHtml(bodyHtml);
      if (!block || !body) {
        requestRefresh();
        return;
      }
      // Swap only the body: keeping the `.block` node avoids re-triggering
      // its entry animation.
      block.replaceChildren(body);
    }
    const card = fromHtml(html);
    if (!card) {
      requestRefresh();
      return;
    }
    el.transcript.querySelector(".empty")?.remove();
    card.classList.add("enter");
    el.transcript.appendChild(card);
    if (state.stuck) scrollToBottom();
  }

  // Parse trusted server-rendered HTML into the first element.
  function fromHtml(html) {
    const template = document.createElement("template");
    template.innerHTML = html;
    return template.content.firstElementChild;
  }

  // The streaming block can be missing if a delta raced a tab switch.
  function requestRefresh() {
    if (state.refreshTimer) return;
    state.refreshTimer = setTimeout(() => {
      state.refreshTimer = null;
      send({ op: "refresh" });
    }, 150);
  }

  // -- composer -----------------------------------------------------------

  function updateComposer() {
    const view=activeView(), child=!!view?.parent_session_id;
    if (state.ready) el.prompt.disabled = false;
    chat.setEnabled(state.connected && state.ready && !(child && (!view.child_available || state.pendingInputs.get(state.active)?.inflight)));
    const stoppable=child && view.child_available && ['queued','running','waiting','cleanup_pending'].includes(view.task_status);
    el.interrupt.classList.toggle("hidden", child ? !stoppable : !state.busy);
    el.interrupt.disabled = !state.connected || state.pendingStops.has(state.active);
    el.interrupt.setAttribute('aria-label',child?'Stop task':'Interrupt');
    el.interrupt.title=child?'Stop task':'Interrupt (Esc)';
    el.prompt.classList.toggle("locked", false);
  }

  function autosize() {
    el.prompt.style.height = "auto";
    el.prompt.style.height = `${Math.min(el.prompt.scrollHeight, 220)}px`;
  }

  let promptWidth = 0;
  new ResizeObserver(([{contentRect}]) => {
    if (promptWidth === contentRect.width) return;
    promptWidth = contentRect.width;
    if (promptWidth) autosize();
  }).observe(el.prompt);

  // Put a canceled or reverted prompt back above whatever draft remains:
  // the restored text is the next thing to edit, so it goes first.
  function restoreComposerDraft(tab, text) {
    const value = String(text ?? "").replace(/\s+$/, "");
    if (!value) return;
    if (tab === state.active) {
      el.prompt.value = el.prompt.value ? `${value}\n\n${el.prompt.value}` : value;
      state.revisions.set(tab, (state.revisions.get(tab) || 0) + 1);
      autosize();
      el.prompt.focus();
      el.prompt.setSelectionRange(value.length, value.length);
      return;
    }
    const draft = state.drafts.get(tab) || {
      text: "", start: 0, end: 0, attachments: [],
      revision: state.revisions.get(tab) || 0,
    };
    draft.text = draft.text ? `${value}\n\n${draft.text}` : value;
    draft.start = draft.end = value.length;
    draft.revision = (draft.revision || 0) + 1;
    state.drafts.set(tab, draft);
  }

  function submitPrompt(text) {
    if (!text && !state.attachments.length) return false;
    if (!state.ready) {
      showAlert("Still loading the session; try again in a moment");
      return false;
    }
    const view=activeView();
    if (view?.parent_session_id) {
      if (!view.child_available || state.pendingInputs.get(state.active)?.inflight || !text) return false;
      const revision=state.revisions.get(state.active)||0;
      let pending=state.pendingInputs.get(state.active);
      if (!pending || pending.prompt!==text || pending.revision!==revision || pending.task!==view.session_id || pending.owner!==view.parent_session_id)
        pending={id:crypto.randomUUID(),prompt:text,revision,draft:el.prompt.value,task:view.session_id,owner:view.parent_session_id};
      pending.request=++state.taskRequest;
      pending.inflight=true;
      state.pendingInputs.set(state.active,pending);
      if (!send({op:'task',tab:state.active,request:pending.request,action:{action:'submit',input_id:pending.id,request:{
        task_id:view.session_id,subagent_type:view.task_profile,description:'Follow-up instructions',prompt:text,
      }}})) pending.inflight=false;
      else followLatest();
      if (pending.inflight) pending.timer=setTimeout(()=>{
        pending.inflight=false;updateComposer();
        showAlert('Admission reply not received. Retry explicitly; the same input ID will be reused.','warning');
      },10000);
      updateComposer();return false;
    }
    const message = { op: "ask", tab: state.active, prompt: text };
    if (state.attachments.length) {
      message.attachments = state.attachments.map((attachment) => ({
        name: attachment.name,
        mime_type: attachment.mime_type,
        ...(attachment.data !== undefined ? { data: attachment.data } : { path: attachment.path }),
      }));
    }
    if (!send(message)) return false;
    followLatest();
    clearAttachments();
    el.prompt.focus();
    return true;
  }

  // -- events -------------------------------------------------------------

  el.prompt.addEventListener("input", () => {
    state.revisions.set(state.active,(state.revisions.get(state.active)||0)+1);autosize();
  });

  document.addEventListener("keydown", (event) => {
    if (document.querySelector("dialog[open]")) return;
    // Escape inside a question form must not interrupt the ask that is
    // waiting for it.
    if (event.key === "Escape" && event.target.closest(".question-form")) return;
    if (event.key === "Escape" && !el.workflowZoom.classList.contains("hidden")) {
      send({ op: "close_workflow_zoom" });
    } else if (event.key === "Escape" && !el.filePreview.classList.contains("hidden")) {
      send({ op: "close_preview" });
    } else if (event.key === "Escape" && activeView()?.parent_session_id) {
      event.preventDefault();
      send({op:'return_parent',tab:state.active});
    } else if (event.key === "Escape" && state.busy && el.login.classList.contains("hidden")) {
      send({ op: "interrupt", tab: state.active });
    } else if (
      (event.ctrlKey || event.metaKey) &&
      !event.altKey &&
      !event.shiftKey &&
      event.key.toLowerCase() === "b" &&
      el.login.classList.contains("hidden")
    ) {
      event.preventDefault();
      toggleSidebar();
    }
  });

  el.sessionsExpand.addEventListener("click", toggleSessions);

  let coreWorkflowId=1000000000;
  const coreWorkflowPending=new Map();
  function coreWorkflow(workflow,tab=state.active) {
    return new Promise((resolve,reject)=>{
      const request=coreWorkflowId++;
      const timer=setTimeout(()=>{coreWorkflowPending.delete(request);reject(Error('Workflow request timed out'));},65000);
      coreWorkflowPending.set(request,{resolve,reject,timer});
      if(!send({op:'workflow',tab,request,workflow})) {clearTimeout(timer);coreWorkflowPending.delete(request);reject(Error('Disconnected'));}
    });
  }
  function coreWorkflowReply(message) {
    const pending=coreWorkflowPending.get(message.request);if(!pending)return false;
    coreWorkflowPending.delete(message.request);clearTimeout(pending.timer);
    if(message.error || !message.result?.ok) pending.reject(Error(message.error??message.result?.error?.message??'Workflow unavailable'));
    else pending.resolve(message);
    return true;
  }
  let expertId=1000000000;
  const expertPending=new Map();
  /// Expert browse/ensure runs on the host: a middle selection downloads and
  /// verifies archives, so the wait is longer than an ordinary op.
  function expertRequest(expert,tab=state.active) {
    return new Promise((resolve,reject)=>{
      const request=expertId++;
      const timer=setTimeout(()=>{expertPending.delete(request);reject(Error('Expert request timed out; the host may still be finishing the install'));},180000);
      expertPending.set(request,{resolve,reject,timer});
      if(!send({op:'expert',tab,request,expert})) {clearTimeout(timer);expertPending.delete(request);reject(Error('Disconnected'));}
    });
  }
  function expertReply(message) {
    const pending=expertPending.get(message.request);if(!pending)return;
    expertPending.delete(message.request);clearTimeout(pending.timer);
    if(message.error || !message.result?.ok) pending.reject(Error(message.error??message.result?.error?.message??'Expert operation failed'));
    else pending.resolve(message.result);
  }
  const workflowCompletionSeen=new Set();
  const pendingDetach = new Set();
  const bashJobs = new Map();
  const knownJobOwners = new Set();
  let jobEndpoint = '';
  let bashCompletionSeen;
  try { bashCompletionSeen = new Set(JSON.parse(sessionStorage.getItem('gewu-bash-completions') || '[]').slice(-256)); }
  catch { bashCompletionSeen = new Set(); }
  let observation = null;
  let observationTimer;
  let observationRequest = 0;
  let observationFocus;

  function syncLiveWork() {
    for (const button of el.transcript.querySelectorAll('[data-bash-detach]')) button.disabled = pendingDetach.has(`${button.dataset.tab}:${button.dataset.bashDetach}`);
    for (const badge of el.transcript.querySelectorAll('[data-job-status]')) {
      const status = bashJobs.get(badge.dataset.jobStatus)?.status || (knownJobOwners.has(badge.dataset.jobOwner) ? 'unavailable' : 'check status');
      if (badge.textContent !== status) badge.textContent = status;
    }
  }

  function receiveBashJobs(message) {
    if (jobEndpoint && jobEndpoint !== message.endpoint) { bashJobs.clear(); knownJobOwners.clear(); }
    jobEndpoint = message.endpoint;
    if (message.full) {
      knownJobOwners.add(message.session_id);
      while (knownJobOwners.size > 1024) knownJobOwners.delete(knownJobOwners.values().next().value);
      const retained = new Set(message.jobs.map(job => job.job_id));
      for (const [id, job] of bashJobs) if (job.session_id === message.session_id && !retained.has(id)) bashJobs.delete(id);
    }
    for (const job of message.jobs) {
      const previous = bashJobs.get(job.job_id);
      if (previous && previous.status !== 'running' && job.status === 'running') continue;
      job.received_at = Date.now();
      bashJobs.set(job.job_id, job);
      while (bashJobs.size > 1024) bashJobs.delete(bashJobs.keys().next().value);
      if (job.status === 'running') continue;
      const key = JSON.stringify([message.endpoint, job.session_id, job.job_id]);
      if (bashCompletionSeen.has(key)) continue;
      const label = document.querySelector(`[data-session-tab="${message.tab}"] .session-label`)?.textContent || job.session_id.slice(0, 8);
      const level = job.status === 'succeeded' ? 'finished' : job.status === 'canceled' ? 'canceled' : 'failed';
      const text = `${label.slice(0,48)} · Background task ${job.status.replaceAll('_', ' ')}${job.cleanup_pending ? ' (cleanup pending)' : ''}`;
      const open = () => requestObservation({kind:'bash',job_id:job.job_id,stderr:false,cursor:0,stop:false}, {session_id:job.session_id});
      showAlert(text, level, `bash:${key}`, {label: 'View output', onClick: open});
      const notice = el.alerts.querySelector(`.alert[data-alert-key="${CSS.escape(`bash:${key}`)}"]`);
      if (notice) {
        notice.dataset.bashCompletion = job.job_id;
        // The whole notice opens the output, like the badge it replaces; the
        // action and dismiss buttons keep their own handlers.
        notice.addEventListener('click', (event) => {
          if (event.target.closest('button')) return;
          removeAlert(notice);
          open();
        });
      }
      while (el.alerts.querySelectorAll('[data-bash-completion]').length > 32) el.alerts.querySelector('[data-bash-completion]').remove();
      bashCompletionSeen.add(key);
      while (bashCompletionSeen.size > 256) bashCompletionSeen.delete(bashCompletionSeen.values().next().value);
      try { sessionStorage.setItem('gewu-bash-completions', JSON.stringify([...bashCompletionSeen])); } catch {}
    }
    syncLiveWork();
    syncJobsChip();
  }

  const jobIsActive = (job) => job.status === 'running' || job.cleanup_pending;
  let jobsTicker = null;

  function jobSessionLabel(session_id) {
    const label = pluginTabs.find(tab => tab.session_id === session_id)?.label?.trim();
    return label || session_id.slice(0, 8);
  }

  function formatJobElapsed(job) {
    const elapsed = Math.max(0, job.elapsed_ms + (Date.now() - (job.received_at || Date.now())));
    const seconds = Math.round(elapsed / 1000);
    if (seconds < 60) return `${seconds}s`;
    const minutes = Math.floor(seconds / 60);
    if (minutes < 60) return `${minutes}m ${seconds % 60}s`;
    return `${Math.floor(minutes / 60)}h ${minutes % 60}m`;
  }

  function runningJobs() {
    const alive = new Set(pluginTabs.filter(tab => !tab.parent_session_id).map(tab => tab.session_id).filter(Boolean));
    const jobs = [];
    for (const [id, job] of bashJobs) {
      if (alive.size && !alive.has(job.session_id)) { bashJobs.delete(id); continue; }
      if (jobIsActive(job)) jobs.push(job);
    }
    return jobs.sort((left, right) => jobSessionLabel(left.session_id).localeCompare(jobSessionLabel(right.session_id)) || left.job_id.localeCompare(right.job_id));
  }

  // The status strip describes the active conversation, so its chip follows
  // that conversation's jobs; other rows show their own sidebar pulse.
  function activeSessionJobs() {
    const session_id = activeView()?.session_id;
    return session_id ? runningJobs().filter(job => job.session_id === session_id) : [];
  }

  // Keep the chip in the phase slot, replacing "idle" while a background job
  // runs. Server status updates rebuild #status, so this re-mounts the node
  // after every swap; the node and its handlers survive the move.
  function mountJobsChip() {
    const inner = el.status.querySelector('.status-inner');
    if (!inner) return;
    const phase = inner.querySelector('.phase');
    if (phase) {
      phase.hidden = !el.jobsChip.hidden;
      if (phase.nextElementSibling !== el.jobsChip) phase.after(el.jobsChip);
    } else if (el.jobsChip.parentNode !== inner) {
      inner.prepend(el.jobsChip);
    }
  }

  function syncJobsChip() {
    const jobs = activeSessionJobs();
    el.jobsChip.hidden = jobs.length === 0 || !!activeView()?.busy;
    mountJobsChip();
    if (!jobs.length) { closeJobsMenu(); return; }
    const text = `${jobs.length} background job${jobs.length === 1 ? '' : 's'}`;
    const count = el.jobsChip.querySelector('.jobs-chip-count');
    if (count.textContent !== text) count.textContent = text;
    const label = `${text} running`;
    if (el.jobsChip.getAttribute('aria-label') !== label) el.jobsChip.setAttribute('aria-label', label);
    const title = jobs.map(job => `${jobSessionLabel(job.session_id)} · ${job.status.replaceAll('_', ' ')}`).join('\n');
    if (el.jobsChip.title !== title) el.jobsChip.title = title;
    if (!el.jobsMenu.hidden) renderJobsMenu();
  }

  function renderJobsMenu() {
    const jobs = activeSessionJobs();
    if (!jobs.length) { closeJobsMenu(); return; }
    const focused = document.activeElement?.closest?.('.jobs-menu-row')?.dataset.jobId;
    el.jobsMenu.replaceChildren();
    const head = document.createElement('div');
    head.className = 'jobs-menu-head';
    head.textContent = `Running · ${jobs.length}`;
    el.jobsMenu.append(head);
    for (const job of jobs) {
      const row = document.createElement('button');
      row.type = 'button';
      row.className = 'jobs-menu-row';
      row.setAttribute('role', 'menuitem');
      row.dataset.jobId = job.job_id;
      const label = document.createElement('span');
      label.className = 'jobs-menu-label';
      label.textContent = jobSessionLabel(job.session_id);
      const meta = document.createElement('span');
      meta.className = 'jobs-menu-meta';
      const status = job.status === 'running' && job.cleanup_pending ? 'cleanup pending' : job.status.replaceAll('_', ' ');
      meta.textContent = `${status} · ${formatJobElapsed(job)}`;
      row.append(label, meta);
      row.addEventListener('click', () => {
        closeJobsMenu();
        requestObservation({kind:'bash',job_id:job.job_id,stderr:false,cursor:0,stop:false}, {session_id:job.session_id});
      });
      el.jobsMenu.append(row);
    }
    if (focused) el.jobsMenu.querySelector(`.jobs-menu-row[data-job-id="${CSS.escape(focused)}"]`)?.focus();
  }

  function openJobsMenu() {
    const rect = el.jobsChip.getBoundingClientRect();
    el.jobsMenu.style.left = `${rect.left}px`;
    el.jobsMenu.style.top = `${rect.top}px`;
    el.jobsMenu.hidden = false;
    renderJobsMenu();
    if (el.jobsMenu.hidden) return;
    el.jobsChip.setAttribute('aria-expanded', 'true');
    const menu = el.jobsMenu.getBoundingClientRect();
    el.jobsMenu.style.left = `${Math.max(8, Math.min(rect.right - menu.width, window.innerWidth - menu.width - 8))}px`;
    el.jobsMenu.style.top = `${Math.max(8, rect.top - menu.height - 8)}px`;
    el.jobsMenu.querySelector('.jobs-menu-row')?.focus();
    clearInterval(jobsTicker);
    jobsTicker = setInterval(() => { if (!el.jobsMenu.hidden) renderJobsMenu(); }, 1000);
  }

  function closeJobsMenu(restoreFocus = false) {
    clearInterval(jobsTicker);
    jobsTicker = null;
    if (el.jobsMenu.hidden) return;
    el.jobsMenu.hidden = true;
    el.jobsChip.setAttribute('aria-expanded', 'false');
    if (restoreFocus) el.jobsChip.focus();
  }

  function closeObservation() {
    clearTimeout(observationTimer);
    observation = null;
    document.getElementById('observation')?.remove();
    if (observationFocus?.isConnected) observationFocus.focus();
    observationFocus = null;
  }

  function requestObservation(query, target = {tab:state.active}) {
    if (query.kind==='subagent') {
      send({op:'open_child',tab:target.tab||state.active,child_session_id:query.child_session_id});return;
    }
    clearTimeout(observationTimer);
    observation = {...target, query, request:++observationRequest, busy:true};
    document.querySelectorAll('#observation [data-observe]').forEach(button => { button.disabled = true; });
    send({op:'observe', ...target, request:observation.request, query});
  }

  function pollObservation() {
    if (!observation || observation.busy || !observation.follow || document.hidden || !state.connected) return;
    requestObservation(observation.query, {tab:observation.tab});
  }

  document.addEventListener('visibilitychange', () => { if (!document.hidden) pollObservation(); });
  document.addEventListener('keydown', event => {
    if (event.key === 'Escape' && document.getElementById('observation')) {
      closeObservation(); event.preventDefault(); event.stopPropagation();
    }
  }, true);
  new MutationObserver(syncLiveWork).observe(el.transcript, {childList:true,subtree:true});
  el.app.addEventListener('click', event => {
    const child=event.target.closest('[data-open-child]'), back=event.target.closest('[data-return-parent]');
    const more=event.target.closest('[data-more-children]');
    const retry=event.target.closest('[data-retry-child]');
    const closeChild=activeView()?.parent_session_id && event.target.closest('#status [data-session-close]');
    if (child || back || more || retry || closeChild) {
      event.preventDefault();event.stopPropagation();
      if (child) send({op:'open_child',tab:Number(child.dataset.parentTab),child_session_id:child.dataset.openChild});
      else if(back) send({op:'return_parent',tab:Number(back.dataset.returnParent)});
      else if(more) send({op:'load_children',tab:Number(more.dataset.moreChildren),cursor:Number(more.dataset.cursor)});
      else if(retry) send({op:'retry_child',tab:Number(retry.dataset.retryChild)});
      else send({op:'close_tab',tab:Number(closeChild.dataset.sessionClose)});
      return;
    }
    const detach = event.target.closest('[data-bash-detach]');
    const inspect = event.target.closest('[data-observe]');
    const close = event.target.closest('[data-observation-close]');
    if (!detach && !inspect && !close) return;
    event.preventDefault(); event.stopPropagation();
    if (close) { closeObservation(); return; }
    if (detach) {
      const key = `${detach.dataset.tab}:${detach.dataset.bashDetach}`;
      if (pendingDetach.has(key)) return;
      pendingDetach.add(key); syncLiveWork();
      send({op:'bash_detach',tab:Number(detach.dataset.tab),invocation_id:detach.dataset.bashDetach});
    } else if (!inspect.disabled) {
      if (!inspect.closest('#observation')) observationFocus = inspect;
      requestObservation(JSON.parse(inspect.dataset.observe), {tab:observation?.tab || state.active});
    }
  }, true);
  const workflowCardCache=new Map();
  const workflowShows=new Set();
  function workflowShowKey(card){return JSON.stringify([card.dataset.tab,card.closest('[data-card]')?.dataset.card,card.dataset.workflowCard,card.dataset.workflowNode]);}
  function markWorkflowShows(){for(const card of document.querySelectorAll('[data-workflow-reveal="true"]'))workflowShows.add(workflowShowKey(card));}
  function revealWorkflowShows(){for(const card of document.querySelectorAll('[data-workflow-reveal="true"]')){const key=workflowShowKey(card);if(workflowShows.has(key))continue;workflowShows.add(key);panels.openWorkflow(JSON.parse(card.dataset.workflowCard),card.dataset.workflowNode||null).catch(error=>{card.querySelector('[data-workflow-state]').textContent=error.message;});}}
  async function hydrateWorkflowCard(card) {
    if(card.dataset.loading || !card.isConnected || !card.getClientRects().length)return;
    const target=JSON.parse(card.dataset.workflowCard),tab=Number(card.dataset.tab);
    const key=JSON.stringify([tab,target]);
    let saved=workflowCardCache.get(key);
    if(saved && (!saved.active || Date.now()-saved.time<1000) && card.dataset.hydrated)return;
    card.dataset.loading='true';
    try {
      if(!saved || (saved.active && Date.now()-saved.time>=1000)) {
        const workflow=target.kind==='definition'?{action:'get_definition',workflow_id:target.workflow_id,revision:target.revision}:{action:'get',run_id:target.run_id,compact:true};
        const promise=coreWorkflow(workflow,tab);
        saved={promise,time:Date.now(),active:false};workflowCardCache.set(key,saved);
        const reply=await promise;saved.reply=reply;saved.active=reply.result.data.run?.status==='running';
      }
      const reply=saved.reply??await saved.promise;
      if(!card.isConnected)return;
      const data=reply.result.data;
      card.querySelector('[data-workflow-state]').textContent=data.run?`${target.run_id} · ${data.run.status}`:`Revision ${data.revision} · ${data.execution_check}`;
      const thumbnail=card.querySelector('[data-workflow-thumbnail]');
      if(reply.graph && thumbnail.dataset.graph!==reply.graph) {thumbnail.innerHTML=reply.graph;thumbnail.dataset.graph=reply.graph;}
      card.dataset.hydrated='true';
    } catch(error) {
      workflowCardCache.set(key,{active:true,time:Date.now(),error:true});
      if(card.isConnected)card.querySelector('[data-workflow-state]').textContent=error.message;
      card.dataset.hydrated='true';
    } finally {delete card.dataset.loading;}
  }
  function hydrateWorkflowCards(){for(const card of document.querySelectorAll('[data-workflow-card]'))hydrateWorkflowCard(card);}
  let workflowCardsQueued=false;
  new MutationObserver(()=>{if(workflowCardsQueued)return;workflowCardsQueued=true;requestAnimationFrame(()=>{workflowCardsQueued=false;hydrateWorkflowCards();});}).observe(document.body,{childList:true,subtree:true});
  setInterval(()=>{if(!document.hidden)hydrateWorkflowCards();},1500);
  el.filesExpand.addEventListener("click", toggleSidebar);
  el.status.addEventListener("mousedown", (event) => {
    if (event.target.closest("[data-mode]")) event.preventDefault();
  });
  el.status.addEventListener("click", (event) => {
    const button = event.target.closest("[data-mode]");
    if (button) {
      // An active Expert is kept: switching mode only retargets its base.
      const tab = state.active;
      const expert = document.querySelector(`[data-expert-picker][data-tab="${tab}"]`)?.value;
      if (expert) send({op:"switch_agent", tab, agent: expert, base: button.dataset.mode});
      else send({op:"switch_agent", tab, agent: button.dataset.mode});
    }
    if (!event.target.closest("select, #jobs-chip")) el.prompt.focus();
  });
  el.status.addEventListener("change", (event) => {
    const agent = event.target.closest("[data-expert-picker]");
    if (agent) {
      updateExpertTitle(agent);
      const tab = Number(agent.dataset.tab);
      const mode = document.querySelector('[data-mode][aria-pressed="true"]')?.dataset.mode || "build";
      if (agent.value) send({op:"switch_agent", tab, agent: agent.value, base: mode});
      else send({op:"switch_agent", tab, agent: mode});
    }
  });

  el.interrupt.addEventListener("click", () => {
    const view=activeView();
    if (view?.parent_session_id) {
      if (state.pendingStops.has(state.active)) return;
      const tab=state.active, request=++state.taskRequest;
      const timer=setTimeout(()=>{
        state.pendingStops.delete(tab);updateComposer();
        showAlert('Stop reply not received. Retry explicitly to check or finish cancellation.','warning');
      },10000);
      state.pendingStops.set(tab,{request,timer});
      if (!send({op:'task',tab,request,action:{action:'cancel',task_id:view.session_id}})) {
        clearTimeout(timer);state.pendingStops.delete(tab);
      }
      updateComposer();
    } else send({ op: "interrupt", tab: state.active });
  });

  el.retry.addEventListener("click", () => {
    clearReconnect();
    connect();
  });

  el.transcript.addEventListener("click", (event) => {
    const pluginResult=event.target.closest('[data-plugin-result]');
    if (pluginResult) { panels.agentResult(pluginResult.dataset.pluginResult); return; }
    const workflowRun=event.target.closest('[data-workflow-run]');
    if(workflowRun){
      event.stopPropagation();workflowRun.disabled=true;
      const card=workflowRun.closest('[data-workflow-card]'),target=JSON.parse(workflowRun.dataset.workflowRun),tab=Number(card.dataset.tab);
      (async()=>{
        const checked=(await coreWorkflow({action:'check_definition',workflow_id:target.workflow_id,revision:target.revision},tab)).result.data;
        if(checked.execution_check!=='ready')throw Error(checked.diagnostics?.map(d=>d.message).join('\n')||'Workflow is blocked');
        const run_id=`wf-${Date.now()}-${Math.random().toString(16).slice(2,10)}`;
        await coreWorkflow({action:'run',workflow_id:target.workflow_id,revision:target.revision,run_id,expected_package_digest:checked.package_digest},tab);
        await panels.openWorkflow({kind:'run',run_id});
      })().catch(error=>{card.querySelector('[data-workflow-state]').textContent=error.message;}).finally(()=>{workflowRun.disabled=false;});return;
    }
    const workflowOpen=event.target.closest('[data-workflow-open]');
    if(workflowOpen){event.stopPropagation();const card=workflowOpen.closest('[data-workflow-card]');panels.openWorkflow(JSON.parse(workflowOpen.dataset.workflowOpen),card.dataset.workflowNode||null).catch(error=>{card.querySelector('[data-workflow-state]').textContent=error.message;});return;}
    const loadEarlier = event.target.closest("[data-load-earlier]");
    if (loadEarlier) {
      if (state.loadingEarlier) return;
      state.loadingEarlier = true;
      if (!send({ op: "load_earlier", tab: state.active })) {
        state.loadingEarlier = false;
      }
      return;
    }
    const revert = event.target.closest("[data-revert-block]");
    if (revert) {
      closeMessageMenus();
      if (!state.busy) {
        send({ op: "revert_chat", tab: state.active, block: Number(revert.dataset.revertBlock), undo: false });
      }
      return;
    }
    const trigger = event.target.closest(".message-menu-trigger");
    if (trigger) {
      const open = trigger.getAttribute("aria-expanded") !== "true";
      closeMessageMenus();
      if (open) {
        trigger.setAttribute("aria-expanded", "true");
        const menu = document.getElementById(trigger.getAttribute("aria-controls"));
        if (menu) {
          menu.hidden = false;
          const item = menu.querySelector("button");
          item.disabled = state.busy;
          item.focus();
        }
      }
      return;
    }
    if (!event.target.closest(".message-menu")) closeMessageMenus();
    // Tool images sit inside a click-to-toggle card; clicking the picture
    // itself should not collapse it (right-click still saves the image).
    if (event.target.closest(".tool-image")) return;
    const qtab = event.target.closest("[data-qtab]");
    if (qtab) {
      const form = qtab.closest(".question-form");
      if (form) activateQuestionTab(form, qtab.dataset.qtab);
      return;
    }
    const dismiss = event.target.closest("[data-question-dismiss]");
    if (dismiss) {
      const form = dismiss.closest(".question-form");
      if (form) {
        const controls = Array.from(form.querySelectorAll("button, input"));
        for (const control of controls) control.disabled = true;
        // A rejected dismissal (or a failed send) leaves the form in place;
        // re-enable it instead of stranding a disabled card.
        setTimeout(() => {
          if (!form.isConnected) return;
          for (const control of controls) control.disabled = false;
        }, 4000);
        send({
          op: "reject_question",
          tab: Number(form.dataset.tab),
          request_id: form.dataset.request,
        });
      }
      return;
    }
    const button = event.target.closest("[data-action]");
    if (!button) return;
    const tab = Number(button.dataset.tab);
    const block = Number(button.dataset.block);
    if (!Number.isInteger(tab) || !Number.isInteger(block)) return;
    if (button.dataset.action === "toggle_tool") {
      send({ op: "toggle_tool", tab, block });
    } else if (button.dataset.action === "toggle_group") {
      send({ op: "toggle_group", tab, block });
    } else if (button.dataset.action === "toggle_thought") {
      send({ op: "toggle_thought", tab, block });
    } else if (button.dataset.action === "zoom_workflow") {
      send({ op: "zoom_workflow", tab, block });
    }
  });

  // One answer list per question, in tab order: selected labels plus an
  // optional typed answer. A single-select question with a typed answer
  // uses only that answer.
  function questionAnswers(form) {
    return Array.from(form.querySelectorAll("[data-qpanel]")).map((panel) => {
      const selected = Array.from(
        panel.querySelectorAll("input[type=radio]:checked, input[type=checkbox]:checked"),
      ).map((input) => input.value);
      const custom = panel.querySelector("[data-custom]");
      const typed = custom ? custom.value.trim() : "";
      if (!typed) return selected;
      const multiple = !!panel.querySelector("input[type=checkbox]");
      if (!multiple) return [typed];
      return selected.includes(typed) ? selected : selected.concat(typed);
    });
  }

  // Applies the same tab/panel switch as a manual question-tab click.
  function activateQuestionTab(form, number) {
    for (const button of form.querySelectorAll("[data-qtab]")) {
      const active = button.dataset.qtab === number;
      button.classList.toggle("active", active);
      button.setAttribute("aria-selected", String(active));
    }
    for (const panel of form.querySelectorAll("[data-qpanel]")) {
      const active = panel.dataset.qpanel === number;
      panel.classList.toggle("active", active);
      panel.hidden = !active;
    }
  }

  function panelAnswered(panel) {
    if (panel.querySelector("input[type=radio]:checked, input[type=checkbox]:checked")) return true;
    const custom = panel.querySelector("[data-custom]");
    return !!custom && custom.value.trim() !== "";
  }

  // First panel after `current` (a question number) still missing an
  // answer, or null when every later panel is answered.
  function nextUnansweredPanel(form, current) {
    for (const panel of form.querySelectorAll("[data-qpanel]")) {
      if (Number(panel.dataset.qpanel) <= current) continue;
      if (!panelAnswered(panel)) return panel.dataset.qpanel;
    }
    return null;
  }

  el.transcript.addEventListener("submit", (event) => {
    const form = event.target.closest(".question-form");
    if (!form) return;
    event.preventDefault();
    const submit = form.querySelector(".question-submit");
    if (submit) {
      submit.disabled = true;
      setTimeout(() => {
        if (submit.isConnected) submit.disabled = false;
      }, 4000);
    }
    send({
      op: "answer_question",
      tab: Number(form.dataset.tab),
      request_id: form.dataset.request,
      answers: questionAnswers(form),
    });
  });

  // Typing a custom answer replaces a single-select radio choice, and
  // choosing a radio clears the typed answer, so the two never conflict.
  el.transcript.addEventListener("input", (event) => {
    const custom = event.target.closest("[data-custom]");
    if (!custom) return;
    const panel = custom.closest("[data-qpanel]");
    if (!panel) return;
    for (const radio of panel.querySelectorAll("input[type=radio]")) radio.checked = false;
  });

  el.transcript.addEventListener("change", (event) => {
    const radio = event.target.closest('input[type="radio"]');
    if (!radio) return;
    const panel = radio.closest("[data-qpanel]");
    const custom = panel && panel.querySelector("[data-custom]");
    if (custom) custom.value = "";
    // A radio pick completes a single-select question, so move on to the
    // next tab that still needs an answer (multi-select checkboxes do not
    // advance: the user may want to tick several).
    const form = radio.closest(".question-form");
    if (!form || !panel) return;
    const next = nextUnansweredPanel(form, Number(panel.dataset.qpanel));
    if (next != null) activateQuestionTab(form, next);
  });

  function closeMessageMenus(restoreFocus = false) {
    for (const trigger of el.transcript.querySelectorAll('.message-menu-trigger[aria-expanded="true"]')) {
      trigger.setAttribute("aria-expanded", "false");
      const menu = document.getElementById(trigger.getAttribute("aria-controls"));
      if (menu) menu.hidden = true;
      if (restoreFocus) trigger.focus();
    }
  }

  let sessionMenuTarget = null;
  let renameTarget = null;
  let deleteTarget = null;

  function sessionTarget(node) {
    const group = node.closest("[data-session-workspace-group]");
    if (!group) return null;
    const row = node.closest(".session-row");
    return {
      tab: row ? Number(row.querySelector("[data-session-tab]").dataset.sessionTab) : null,
      workspace: group.dataset.sessionWorkspaceGroup,
      path: group.dataset.workspacePath,
      name: (row ? row.querySelector(".session-label") : group.querySelector("strong")).textContent,
    };
  }

  function sessionTargetElement(target) {
    if (!target) return null;
    const selector = target.tab !== null ? `[data-session-tab="${target.tab}"]`
      : `[data-session-workspace-toggle="${CSS.escape(target.workspace)}"]`;
    return el.sessionSidebar.querySelector(selector);
  }

  function focusSessionTarget(target) {
    sessionTargetElement(target)?.focus({preventScroll:true});
  }

  function closeSessionMenu(restoreFocus = false) {
    if (el.sessionMenu.hidden) return;
    el.sessionMenu.hidden = true;
    for (const trigger of el.sessionSidebar.querySelectorAll('[aria-controls="session-menu"]')) {
      trigger.setAttribute("aria-expanded", "false");
    }
    if (restoreFocus) focusSessionTarget(sessionMenuTarget);
    sessionMenuTarget = null;
  }

  function openSessionMenu(node, x, y) {
    const target = sessionTarget(node);
    if (!target) return;
    closeSessionMenu();
    closeFileMenu();
    sessionMenuTarget = target;
    el.sessionMenu.setAttribute("aria-label", target.tab === null ? "Workspace actions" : "Session actions");
    el.sessionMenu.querySelector('[data-session-action="new"]').hidden = target.tab !== null;
    el.sessionMenu.querySelector('[data-session-action="fork"]').hidden = target.tab === null;
    el.sessionMenu.querySelector('[data-session-action="delete"]').hidden = target.tab === null;
    el.sessionMenu.hidden = false;
    const rect = el.sessionMenu.getBoundingClientRect();
    el.sessionMenu.style.left = `${Math.max(8, Math.min(x, window.innerWidth-rect.width-8))}px`;
    el.sessionMenu.style.top = `${Math.max(8, Math.min(y, window.innerHeight-rect.height-8))}px`;
    node.closest('[aria-controls="session-menu"]')?.setAttribute("aria-expanded", "true");
    el.sessionMenu.querySelector("button:not([hidden])").focus();
  }

  function openFileMenu(entry, x, y) {
    state.fileMenu = { path: entry.dataset.path, entry };
    const preview = el.fileMenu.querySelector("[data-file-preview]");
    if (preview) preview.hidden = !isPreviewableEntry(entry);
    el.fileMenu.hidden = false;
    el.fileMenu.style.left = "0px";
    el.fileMenu.style.top = "0px";
    const rect = el.fileMenu.getBoundingClientRect();
    const left = Math.max(8, Math.min(x, window.innerWidth - rect.width - 8));
    const top = Math.max(8, Math.min(y, window.innerHeight - rect.height - 8));
    el.fileMenu.style.left = `${left}px`;
    el.fileMenu.style.top = `${top}px`;
    const item = el.fileMenu.querySelector("button:not([hidden])");
    if (item) item.focus({ preventScroll: true });
  }

  function isPreviewableEntry(entry) {
    return entry.classList.contains("tree-file") &&
      /\.(html?|svg|png|jpe?g|gif|webp)$/i.test(entry.dataset.path || "");
  }

  // The preview window is opened inside the click gesture because popup
  // blockers reject opens that follow an async round trip. Navigate it once
  // the ticket URL arrives; close it if the request fails or the socket drops.
  function closePendingPreview() {
    const win = state.previewWindow;
    state.previewWindow = null;
    if (win && !win.closed) win.close();
  }

  function closeFileMenu(restoreFocus = false) {
    if (el.fileMenu.hidden) return;
    el.fileMenu.hidden = true;
    const entry = state.fileMenu.entry;
    state.fileMenu = { path: null, entry: null };
    if (restoreFocus && entry) entry.focus({ preventScroll: true });
  }

  async function startDownload(url) {
    try {
      const head = await fetch(url, { method: "HEAD", credentials: "same-origin" });
      if (!head.ok) {
        const message = await head.text();
        showAlert(message || `Download failed (${head.status})`, "error");
        return;
      }
    } catch (error) {
      showAlert(`Download failed: ${error}`, "error");
      return;
    }
    const link = document.createElement("a");
    link.href = url;
    link.download = "";
    link.rel = "noopener";
    link.hidden = true;
    document.body.appendChild(link);
    link.click();
    link.remove();
  }

  document.addEventListener("click", (event) => {
    if (!event.target.closest(".block.user")) closeMessageMenus();
    if (!event.target.closest("#session-menu") && !event.target.closest('[aria-controls="session-menu"]')) {
      closeSessionMenu();
    }
    if (!event.target.closest("#file-menu")) closeFileMenu();
    if (!event.target.closest("#jobs-menu") && !event.target.closest("#jobs-chip")) closeJobsMenu();
  });
  document.addEventListener("contextmenu", (event) => {
    if (!event.target.closest("#session-menu, #session-sidebar")) closeSessionMenu();
    if (event.target.closest("#file-menu")) return;
    if (event.target.closest("[data-path].tree-file, [data-path].tree-dir")) return;
    closeFileMenu();
  });
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && el.renameDialog.open) {
      el.renameDialog.close();
      event.preventDefault();
      event.stopImmediatePropagation();
      return;
    }
    if (event.key === "Escape" && el.deleteDialog.open) {
      el.deleteDialog.close();
      event.preventDefault();
      event.stopImmediatePropagation();
      return;
    }
    if (event.key === "Escape" && !el.sessionMenu.hidden) {
      closeSessionMenu(true);
      event.preventDefault();
      event.stopImmediatePropagation();
      return;
    }
    if (event.key === "Escape" && !el.fileMenu.hidden) {
      closeFileMenu(true);
      event.preventDefault();
      event.stopImmediatePropagation();
      return;
    }
    if (event.key === "Escape" && !el.jobsMenu.hidden) {
      closeJobsMenu(true);
      event.preventDefault();
      event.stopImmediatePropagation();
      return;
    }
    if (event.key === "Escape" && el.transcript.querySelector('.message-menu-trigger[aria-expanded="true"]')) {
      closeMessageMenus(true);
      event.preventDefault();
      event.stopImmediatePropagation();
    }
  }, true);

  el.sessionSidebar.addEventListener("contextmenu", event => {
    if (!sessionTarget(event.target)) return;
    event.preventDefault();
    openSessionMenu(event.target, event.clientX, event.clientY);
  });
  el.sessionSidebar.addEventListener("keydown", event => {
    if (event.key !== "ContextMenu" && !(event.shiftKey && event.key === "F10")) return;
    if (!sessionTarget(event.target)) return;
    event.preventDefault();
    const rect = event.target.getBoundingClientRect();
    openSessionMenu(event.target, rect.left+12, rect.bottom);
  });
  el.sessionMenu.addEventListener("keydown", event => {
    const items = [...el.sessionMenu.querySelectorAll("button:not([hidden])")];
    const index = items.indexOf(document.activeElement);
    if (event.key === "ArrowDown") items[(index+1)%items.length].focus();
    else if (event.key === "ArrowUp") items[(index+items.length-1)%items.length].focus();
    else if (event.key === "Home") items[0].focus();
    else if (event.key === "End") items.at(-1).focus();
    else { if (event.key === "Tab") closeSessionMenu(); return; }
    event.preventDefault();
  });
  el.sessionMenu.addEventListener("click", event => {
    const action = event.target.closest("[data-session-action]")?.dataset.sessionAction;
    const target = sessionMenuTarget;
    if (!action || !target) return;
    closeSessionMenu();
    if (action === "rename") {
      renameTarget = target;
      document.getElementById("rename-title").textContent = target.tab === null ? "Rename workspace" : "Rename session";
      el.renameName.value = target.name;
      document.getElementById("rename-error").hidden = true;
      el.renameForm.querySelector('[type="submit"]').disabled = false;
      el.renameDialog.showModal();
      el.renameName.focus();
      el.renameName.select();
    } else if (action === "close") {
      send(target.tab === null ? {op:"close_workspace", workspace:target.workspace} : {op:"close_tab", tab:target.tab});
    } else if (action === "delete") {
      if (target.tab !== null) confirmDelete(target.tab, target.name);
    } else if (action === "fork") {
      if (target.tab !== null) send({op:"fork_session", tab:target.tab});
    } else if (action === "new") {
      expandWorkspace(target.workspace);
      send({op:"create_tab", workspace:target.workspace, path:target.path});
    }
  });
  el.renameForm.addEventListener("submit", event => {
    event.preventDefault();
    if (!renameTarget || !el.renameForm.reportValidity()) return;
    const name = el.renameName.value;
    el.renameForm.querySelector('[type="submit"]').disabled = true;
    send(renameTarget.tab === null ? {op:"rename_workspace", workspace:renameTarget.workspace, name}
      : {op:"rename_session", tab:renameTarget.tab, name});
  });
  el.renameDialog.querySelector("[data-rename-cancel]").addEventListener("click", () => el.renameDialog.close());
  el.renameDialog.addEventListener("close", () => { focusSessionTarget(renameTarget); renameTarget = null; });

  function confirmDelete(tab, label) {
    deleteTarget = {tab, label: label || ""};
    el.deleteMessage.textContent = deleteTarget.label
      ? `Deleting ${deleteTarget.label} permanently removes its stored conversation and its subagent sessions.`
      : "Deleting this session permanently removes its stored conversation and its subagent sessions.";
    el.deleteDialog.showModal();
    el.deleteDialog.querySelector("[data-delete-cancel]").focus();
  }
  el.deleteForm.addEventListener("submit", (event) => {
    event.preventDefault();
    const target = deleteTarget;
    el.deleteDialog.close();
    if (target) send({op:"delete_session", tab:target.tab});
  });
  el.deleteDialog.querySelector("[data-delete-cancel]").addEventListener("click", () => el.deleteDialog.close());
  el.deleteDialog.addEventListener("close", () => { focusSessionTarget(deleteTarget); deleteTarget = null; });
  window.addEventListener("resize", () => closeSessionMenu());
  el.sessionSidebar.addEventListener("scroll", () => closeSessionMenu(), true);

  el.sidebar.addEventListener("click", (event) => {
    if (event.target.closest("[data-sidebar-collapse]")) {
      setSidebarOpen(false, true);
      return;
    }
    const sidebarTab = event.target.closest("[data-sidebar-tab]");
    if (sidebarTab) {
      setSidebarTab(sidebarTab.dataset.sidebarTab);
      return;
    }
    const dir = event.target.closest("[data-path].tree-dir");
    if (dir) { send({ op: "toggle_dir", path: dir.dataset.path }); return; }
    const file = event.target.closest("[data-path].tree-file");
    if (file) { send({ op: "read_file", path: file.dataset.path }); return; }
    if (event.target.closest("[data-tree-upload]")) {
      el.fileUpload.click();
      return;
    }
    if (event.target.closest("[data-tree-refresh]")) { send({ op: "refresh_tree" }); }
  });

  el.sidebar.addEventListener("contextmenu", (event) => {
    const entry = event.target.closest("[data-path].tree-file, [data-path].tree-dir");
    if (!entry) return;
    event.preventDefault();
    openFileMenu(entry, event.clientX, event.clientY);
  });

  el.sidebar.addEventListener("keydown", (event) => {
    if (event.key !== "ContextMenu" && !(event.shiftKey && event.key === "F10")) return;
    const entry = event.target.closest("[data-path].tree-file, [data-path].tree-dir");
    if (!entry) return;
    event.preventDefault();
    const rect = entry.getBoundingClientRect();
    openFileMenu(entry, rect.left + 16, rect.bottom);
  });

  el.jobsChip.addEventListener("click", () => {
    if (el.jobsMenu.hidden) openJobsMenu();
    else closeJobsMenu(true);
  });

  el.fileMenu.addEventListener("click", (event) => {
    if (event.target.closest("[data-file-preview]")) {
      const path = state.fileMenu.path;
      closeFileMenu();
      if (!path) return;
      const win = window.open("", "_blank");
      if (win) win.opener = null;
      state.previewWindow = win;
      send({ op: "preview_file", path });
      return;
    }
    if (!event.target.closest("[data-file-download]")) return;
    const path = state.fileMenu.path;
    closeFileMenu();
    if (path) send({ op: "download", path });
  });

  window.addEventListener("resize", () => { closeFileMenu(); closeJobsMenu(); });
  el.sidebar.addEventListener("scroll", () => closeFileMenu(), true);

  el.sessionSidebar.addEventListener("click", (event) => {
    if (event.target.closest("[data-session-history]")) {
      send({op:"open_session_history"});
      return;
    }
    const more = event.target.closest("[data-session-more]");
    if (more) {
      setVisibleCount(more.dataset.sessionMore, SESSION_ALL);
      return;
    }
    const less = event.target.closest("[data-session-less]");
    if (less) {
      setVisibleCount(less.dataset.sessionLess, SESSION_PAGE);
      return;
    }
    const childrenToggle = event.target.closest("[data-children-toggle]");
    if (childrenToggle) {
      const expanding = childrenToggle.getAttribute("aria-expanded") !== "true";
      const list = document.getElementById(childrenToggle.getAttribute("aria-controls"));
      toggleChildren(childrenToggle);
      const tab = Number(childrenToggle.dataset.childrenTab);
      if (expanding && list?.dataset.childrenLoaded !== "true") {
        send({op:"load_children", tab, cursor:null});
      } else if (!expanding) {
        send({op:"collapse_children", tab});
      }
      return;
    }
    if (event.target.closest("[data-sessions-collapse]")) {
      setSessionsOpen(false, true);
      return;
    }
    if (event.target.closest("[data-session-new]")) {
      send({ op: "open_tab" });
      return;
    }
    const workspaceMenu = event.target.closest("[data-session-workspace-menu], [data-session-menu]");
    if (workspaceMenu) {
      if (workspaceMenu.getAttribute("aria-expanded") === "true") closeSessionMenu(true);
      else {
        const rect = workspaceMenu.getBoundingClientRect();
        openSessionMenu(workspaceMenu, rect.left, rect.bottom);
      }
      return;
    }
    const workspaceToggle = event.target.closest("[data-session-workspace-toggle]");
    if (workspaceToggle) {
      toggleWorkspaceGroup(workspaceToggle.dataset.sessionWorkspaceToggle);
      return;
    }
    const create = event.target.closest("[data-session-new-workspace]");
    if (create) {
      expandWorkspace(create.dataset.sessionNewWorkspace);
      send({
        op: "create_tab",
        workspace: create.dataset.sessionNewWorkspace,
        path: create.dataset.sessionNewPath,
      });
      if (narrowScreen()) setSessionsOpen(false, false);
      return;
    }
    const tab = event.target.closest("[data-session-tab]");
    if (tab) {
      const id = Number(tab.dataset.sessionTab);
      if (id !== state.active) send({ op: "switch_tab", tab: id });
      if (narrowScreen()) setSessionsOpen(false, false);
    }
  });

  el.app.addEventListener("click", (event) => {
    if (event.target.closest("[data-session-history-close]")) {
      document.getElementById("session-history")?.close();
      return;
    }
    const reopen = event.target.closest("[data-session-reopen]");
    if (reopen) {
      document.getElementById("session-history")?.close();
      send({op:"reopen_session", session_id:reopen.dataset.sessionReopen});
      return;
    }
    const closeNewSession = event.target.closest("[data-new-session-close]");
    if (closeNewSession) {
      send({ op: "close_workspace_browser" });
      return;
    }
    const createTab = event.target.closest("[data-new-session-create]");
    if (createTab) {
      expandWorkspace(createTab.dataset.newSessionWorkspace);
      send({
        op: "create_tab",
        workspace: createTab.dataset.newSessionWorkspace,
        path: createTab.dataset.newSessionPath,
      });
      return;
    }
    const browseNewSession = event.target.closest("[data-new-session-browse-path]");
    if (browseNewSession) {
      send({ op: "browse_new_session", path: browseNewSession.dataset.newSessionBrowsePath });
      return;
    }
    const close = event.target.closest("[data-workspace-browser-close]");
    if (close) {
      send({ op: "close_workspace_browser" });
      return;
    }
    const add = event.target.closest("[data-workspace-add-path]");
    if (add) {
      send({ op: "add_workspace", tab: state.active, path: add.dataset.workspaceAddPath });
      return;
    }
    const browse = event.target.closest("[data-workspace-browse-path]");
    if (browse) {
      send({ op: "browse_workspace", path: browse.dataset.workspaceBrowsePath });
    }
  });

  // -- file upload ---------------------------------------------------------

  // Uploads always land in the working-directory root; the server sanitizes
  // names and enforces the size cap. The body streams over HTTP so large
  // files never ride the WebSocket's frame limit.
  const MAX_UPLOAD_BYTES = 50 * 1024 * 1024;

  function bytesToBase64(buffer) {
    const bytes = new Uint8Array(buffer);
    let binary = "";
    const chunk = 0x8000;
    for (let offset = 0; offset < bytes.length; offset += chunk) {
      binary += String.fromCharCode(...bytes.subarray(offset, offset + chunk));
    }
    return btoa(binary);
  }

  const uploadPending = new Map();
  let uploadRequest = 0;

  function prepareUpload(name, attachment) {
    return new Promise((resolve, reject) => {
      const request = ++uploadRequest;
      const timer = setTimeout(() => {
        uploadPending.delete(request);
        reject(Error("Upload preparation timed out"));
      }, 30000);
      uploadPending.set(request, { resolve, reject, timer });
      if (!send({ op: "prepare_upload", request, name, attachment: !!attachment })) {
        clearTimeout(timer);
        uploadPending.delete(request);
        reject(Error("Not connected to gewu-gui"));
      }
    });
  }

  function uploadReadyReply(message) {
    const pending = uploadPending.get(message.request);
    if (!pending) return;
    uploadPending.delete(message.request);
    clearTimeout(pending.timer);
    if (message.error || typeof message.url !== "string") {
      pending.reject(Error(message.error || "Upload preparation failed"));
    } else {
      pending.resolve(message.url);
    }
  }

  async function streamUpload(name, file, attachment) {
    const url = await prepareUpload(name, attachment);
    const response = await fetch(url, {
      method: "POST",
      headers: { "Content-Type": "application/octet-stream" },
      body: file,
    });
    if (!response.ok) {
      const message = (await response.text()).trim() || `Upload failed (${response.status})`;
      throw Error(message);
    }
    const result = await response.json().catch(() => ({}));
    return { name: result.name || name, bytes: Number.isFinite(result.bytes) ? result.bytes : file.size };
  }

  async function uploadFiles(fileList) {
    const files = [...fileList].filter((file) => file.size <= MAX_UPLOAD_BYTES);
    const skipped = fileList.length - files.length;
    if (skipped > 0) {
      showAlert(`Skipped ${skipped} file(s) over the 50 MB upload limit`, "warning");
    }
    if (!files.length) return;
    let uploaded = 0;
    for (const file of files) {
      try {
        const result = await streamUpload(file.name, file, false);
        toast(`Uploaded ${result.name} (${Math.floor(result.bytes / 1024)} kB)`);
        uploaded++;
      } catch (error) {
        showAlert(`Could not upload '${file.name}': ${error.message}`, "error");
      }
    }
    if (uploaded) send({ op: "refresh_tree" });
  }

  el.fileUpload = document.getElementById("file-upload");
  el.fileUpload.addEventListener("change", () => {
    if (el.fileUpload.files.length) uploadFiles(el.fileUpload.files);
    el.fileUpload.value = "";
  });

  // -- ask attachments -----------------------------------------------------

  // Inline base64 rides the WebSocket ask frame (capped at 1 MiB upstream),
  // so only small images/PDFs ride inline and the inline total stays under
  // half that cap; everything else streams to the session's attachment store
  // and is referenced by name instead.
  const MAX_INLINE_ATTACHMENT_BYTES = 256 * 1024;
  const MAX_INLINE_TOTAL_BASE64 = 512 * 1024;
  const MAX_ATTACHMENT_BYTES = 50 * 1024 * 1024;
  const ATTACHMENT_MEDIA_TYPES = (mime) =>
    mime === "application/pdf" || mime.startsWith("image/");
  const inlineAttachmentBytes = () =>
    state.attachments.reduce((total, attachment) => total + (attachment.data?.length || 0), 0);

  function renderAttachments() {
    el.attachments.classList.toggle("hidden", !state.attachments.length);
    el.attachments.replaceChildren(
      ...state.attachments.map((attachment, index) => {
        const chip = document.createElement("span");
        chip.className = "attachment";
        chip.title = attachment.name;
        // The name shrinks inside its own span (min-width: 0) so a long
        // file name ellipsizes instead of pushing the remove button out of
        // the chip's clipped box.
        const name = document.createElement("span");
        name.className = "attachment-name";
        name.textContent =
          attachment.name +
          (attachment.data !== undefined ? "" : " (stored)");
        const remove = document.createElement("button");
        remove.type = "button";
        remove.className = "attachment-remove";
        remove.setAttribute("aria-label", `Remove ${attachment.name}`);
        remove.textContent = "×";
        remove.addEventListener("click", () => {
          state.attachments.splice(index, 1);
          renderAttachments();
          el.prompt.focus();
        });
        chip.append(name, remove);
        return chip;
      }),
    );
  }

  function clearAttachments() {
    state.attachments = [];
    renderAttachments();
  }

  async function addAttachmentFiles(fileList) {
    if (activeView()?.parent_session_id) {showAlert('Attachments are unavailable in child views');return;}
    for (const file of [...fileList]) {
      const name = file.name || "pasted-image.png";
      const mime = file.type || "application/octet-stream";
      if (file.size > MAX_ATTACHMENT_BYTES) {
        showAlert(
          `Can't attach ${name} — over the ${MAX_ATTACHMENT_BYTES / (1024 * 1024)} MB attachment limit`,
          "warning",
        );
        continue;
      }
      const encodedSize = Math.ceil(file.size / 3) * 4;
      if (
        file.size <= MAX_INLINE_ATTACHMENT_BYTES &&
        inlineAttachmentBytes() + encodedSize <= MAX_INLINE_TOTAL_BASE64 &&
        ATTACHMENT_MEDIA_TYPES(mime)
      ) {
        // Small images and PDFs ride inline so the model sees them directly.
        state.attachments.push({
          name,
          mime_type: mime,
          data: bytesToBase64(await file.arrayBuffer()),
        });
      } else {
        // Large or non-media files are stored in the session's attachment
        // store (outside every workspace) and referenced by name; the agent
        // inspects them via the path the server resolves. Wait for the
        // streamed upload so the file exists before a later ask resolves it.
        try {
          const result = await streamUpload(name, file, true);
          state.attachments.push({
            name: result.name,
            mime_type: mime,
            path: result.name,
          });
        } catch (error) {
          showAlert(`Could not attach '${name}': ${error.message}`, "error");
        }
      }
    }
    renderAttachments();
  }

  el.attachments = document.getElementById("attachments");
  el.attach = document.getElementById("attach");
  el.attachmentUpload = document.getElementById("attachment-upload");
  el.attach.addEventListener("click", () => el.attachmentUpload.click());
  el.attachmentUpload.addEventListener("change", () => {
    if (el.attachmentUpload.files.length) addAttachmentFiles(el.attachmentUpload.files);
    el.attachmentUpload.value = "";
  });

  // Pasted screenshots (and copied files) become attachments.
  el.prompt.addEventListener("paste", (event) => {
    if (!event.clipboardData?.files?.length) return;
    event.preventDefault();
    addAttachmentFiles(event.clipboardData.files);
  });

  // Dropping files onto the composer attaches them, with a visible cue
  // while the drag hovers; the app-level drop handler (tree upload) must
  // not also run.
  const composerDropCue = () => el.composer.classList.add("drag-over");
  const composerDropCueOff = () => el.composer.classList.remove("drag-over");
  for (const type of ["dragenter", "dragover"]) {
    el.composer.addEventListener(type, (event) => {
      if (!event.dataTransfer?.types?.includes("Files")) return;
      event.preventDefault();
      event.stopPropagation();
      composerDropCue();
    });
  }
  el.composer.addEventListener("dragleave", (event) => {
    if (!event.dataTransfer?.types?.includes("Files")) return;
    if (el.composer.contains(event.relatedTarget)) return;
    composerDropCueOff();
  });
  el.composer.addEventListener("drop", (event) => {
    composerDropCueOff();
    if (!event.dataTransfer?.types?.includes("Files")) return;
    event.preventDefault();
    event.stopPropagation();
    if (event.dataTransfer.files.length) {
      addAttachmentFiles(event.dataTransfer.files);
    }
  });

  const fileTreeHost = document.getElementById("app");
  fileTreeHost.addEventListener("dragover", (event) => {
    if (!event.dataTransfer?.types?.includes("Files")) return;
    event.preventDefault();
    fileTreeHost.classList.add("drag-over");
  });
  fileTreeHost.addEventListener("dragleave", (event) => {
    if (event.target === fileTreeHost) fileTreeHost.classList.remove("drag-over");
  });
  fileTreeHost.addEventListener("drop", (event) => {
    fileTreeHost.classList.remove("drag-over");
    if (!event.dataTransfer?.files?.length) return;
    event.preventDefault();
    if (!state.ready) {
      showAlert("Still loading the session; try again in a moment");
      return;
    }
    uploadFiles(event.dataTransfer.files);
  });

  function setSidebarTab(name) {
    if (name !== 'preview') setCanvasFocus(false);
    state.sidebarTab = name;
    const tabs = el.sidebar.querySelectorAll("[data-sidebar-tab]");
    const panes = el.sidebar.querySelectorAll(".sidebar-panel");
    for (const tab of tabs) {
      const active = tab.dataset.sidebarTab === name;
      tab.classList.toggle("active", active);
      tab.setAttribute("aria-selected", String(active));
    }
    for (const pane of panes) {
      const active = pane.id === `sidebar-${name}`;
      pane.classList.toggle("active", active);
      pane.hidden = !active;
    }
    el.app.classList.toggle("preview-open", name === "preview");
    el.pluginHost.hidden = name !== "preview";
    panels.setVisible(name === "preview");
  }

  el.filePreview.addEventListener("click", (event) => {
    if (event.target.closest("[data-preview-close]")) send({ op: "close_preview" });
  });

  el.workflowZoom.addEventListener("click", (event) => {
    if (event.target.closest("[data-zoom-close]")) {
      send({ op: "close_workflow_zoom" });
      return;
    }
    const control = event.target.closest("[data-zoom]");
    if (control) {
      const action = control.dataset.zoom;
      if (action === "in") zoomWorkflowBy(ZOOM_STEP);
      else if (action === "out") zoomWorkflowBy(1 / ZOOM_STEP);
      else if (action === "fit") fitWorkflowZoom();
      else if (action === "reset") resetWorkflowZoom();
      return;
    }
    if (event.target === el.workflowZoom) send({ op: "close_workflow_zoom" });
  });

  el.workflowZoom.addEventListener(
    "wheel",
    (event) => {
      const viewport = event.target.closest("[data-zoom-viewport]");
      if (!viewport) return;
      event.preventDefault();
      const rect = viewport.getBoundingClientRect();
      const delta =
        event.deltaMode === 1
          ? event.deltaY * 16
          : event.deltaMode === 2
            ? event.deltaY * rect.height
            : event.deltaY;
      zoomWorkflowBy(
        Math.exp(-delta * 0.0015),
        event.clientX - rect.left,
        event.clientY - rect.top,
      );
    },
    { passive: false },
  );

  el.workflowZoom.addEventListener("pointerdown", (event) => {
    if (event.button !== 0) return;
    const viewport = event.target.closest("[data-zoom-viewport]");
    if (!viewport) return;
    zoomDrag = {
      id: event.pointerId,
      x: event.clientX,
      y: event.clientY,
      originX: state.workflowZoom.x,
      originY: state.workflowZoom.y,
    };
    viewport.classList.add("dragging");
    viewport.setPointerCapture(event.pointerId);
  });

  el.workflowZoom.addEventListener("pointermove", (event) => {
    if (!zoomDrag || event.pointerId !== zoomDrag.id) return;
    state.workflowZoom.x = zoomDrag.originX + event.clientX - zoomDrag.x;
    state.workflowZoom.y = zoomDrag.originY + event.clientY - zoomDrag.y;
    applyWorkflowZoom();
  });

  function endZoomDrag(event) {
    if (!zoomDrag || event.pointerId !== zoomDrag.id) return;
    el.workflowZoom.querySelector("[data-zoom-viewport]")?.classList.remove("dragging");
    zoomDrag = null;
  }

  el.workflowZoom.addEventListener("pointerup", endZoomDrag);
  el.workflowZoom.addEventListener("pointercancel", endZoomDrag);

  // -- login --------------------------------------------------------------

  function showLogin(message) {
    el.login.classList.remove("hidden");
    el.loginError.textContent = message || "";
    el.loginError.classList.toggle("hidden", !message);
    el.loginForm.classList.toggle("shake", Boolean(message));
    el.token.focus();
    el.token.select();
  }

  el.loginForm.addEventListener("submit", (event) => {
    event.preventDefault();
    const token = el.token.value.trim();
    if (!token) return;
    state.token = token;
    saveToken(token);
    el.login.classList.add("hidden");
    el.loginError.classList.add("hidden");
    state.attempt = 0;
    connect();
  });

  // -- toasts -------------------------------------------------------------

  function toast(text) {
    const value = String(text || "").trim();
    if (!value) return;
    const now = Date.now();
    if (state.lastToast.text === value && now - state.lastToast.at < 8000) return;
    state.lastToast = { text: value, at: now };

    const node = document.createElement("div");
    node.className = "toast";
    node.textContent = value;
    el.toasts.appendChild(node);
    setTimeout(() => {
      node.classList.add("leaving");
      setTimeout(() => node.remove(), 250);
    }, 5000);
  }

  // -- floating alert box --------------------------------------------------
  //
  // Errors and warnings surface in a dedicated floating box instead of
  // vanishing toasts: errors stay until dismissed, warnings auto-expire.
  // Keyed alerts (e.g. retries of one failure) update a single entry in
  // place instead of stacking.

  // Levels decide how long a notice stays: problems and failed background
  // tasks wait for a dismissal, warnings and routine completions expire.
  const ALERT_LIFETIME = {warning: 10000, finished: 15000, canceled: 15000};

  function showAlert(text, level = "error", key = null, action = null) {
    const value = String(text || "").trim();
    if (!value) return;
    if (key) {
      const existing = el.alerts.querySelector(
        `.alert[data-alert-key="${CSS.escape(key)}"]`,
      );
      if (existing) {
        const label = existing.querySelector(".alert-text");
        if (label.textContent !== value) {
          label.textContent = value;
          // Re-trigger the pulse so an in-place update is noticeable.
          existing.classList.remove("updated");
          void existing.offsetWidth;
          existing.classList.add("updated");
        }
        return;
      }
    } else {
      const now = Date.now();
      if (state.lastAlert.text === value && now - state.lastAlert.at < 8000) return;
      state.lastAlert = { text: value, at: now };
    }

    const entry = document.createElement("div");
    entry.className = `alert ${level}`;
    if (key) entry.dataset.alertKey = key;
    const label = document.createElement("span");
    label.className = "alert-text";
    label.textContent = value;
    if (action) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "alert-action";
      button.textContent = action.label;
      button.addEventListener("click", () => {
        removeAlert(entry);
        action.onClick?.();
      });
      entry.append(button);
    }
    const dismiss = document.createElement("button");
    dismiss.type = "button";
    dismiss.className = "alert-dismiss";
    dismiss.setAttribute("aria-label", "Dismiss");
    dismiss.textContent = "×";
    dismiss.addEventListener("click", () => removeAlert(entry));
    entry.append(label, dismiss);
    el.alerts.appendChild(entry);
    refreshAlerts();

    const lifetime = ALERT_LIFETIME[level];
    if (lifetime) setTimeout(() => removeAlert(entry), lifetime);
  }

  function removeAlert(entry) {
    if (!entry.isConnected) return;
    entry.classList.add("leaving");
    setTimeout(() => {
      entry.remove();
      refreshAlerts();
    }, 250);
  }

  function refreshAlerts() {
    const entries = el.alerts.querySelectorAll(".alert");
    el.alerts.hidden = entries.length === 0;
    // With several problems at once, offer a one-click clear.
    let head = el.alerts.querySelector(".alerts-head");
    if (entries.length > 1 && !head) {
      head = document.createElement("div");
      head.className = "alerts-head";
      const title = document.createElement("span");
      title.className = "alerts-title";
      const dismissAll = document.createElement("button");
      dismissAll.type = "button";
      dismissAll.className = "alerts-dismiss-all";
      dismissAll.textContent = "Dismiss all";
      dismissAll.addEventListener("click", () => {
        el.alerts.querySelectorAll(".alert").forEach((entry) => removeAlert(entry));
      });
      head.append(title, dismissAll);
      el.alerts.prepend(head);
    } else if (entries.length <= 1 && head) {
      head.remove();
      head = null;
    }
    if (head) {
      const problems = [...entries].some((entry) =>
        entry.classList.contains("error") ||
        entry.classList.contains("warning") ||
        entry.classList.contains("failed"),
      );
      head.querySelector(".alerts-title").textContent = problems ? "Problems" : "Notifications";
    }
  }

  // Provider retry waits: a keyed entry with a live countdown that
  // dismisses itself when it reaches zero (the request then restarts).
  function showRetryWait(key, prefix, attempt, delaySecs) {
    if (delaySecs < 1) return; // nothing visible to count down
    let entry = el.alerts.querySelector(
      `.alert[data-alert-key="${CSS.escape(key)}"]`,
    );
    if (!entry) {
      entry = document.createElement("div");
      entry.className = "alert error";
      entry.dataset.alertKey = key;
      const label = document.createElement("span");
      label.className = "alert-text";
      const dismiss = document.createElement("button");
      dismiss.type = "button";
      dismiss.className = "alert-dismiss";
      dismiss.setAttribute("aria-label", "Dismiss");
      dismiss.textContent = "×";
      dismiss.addEventListener("click", () => removeAlert(entry));
      entry.append(label, dismiss);
      el.alerts.appendChild(entry);
    } else {
      // Re-trigger the pulse so the fresh attempt is noticeable.
      entry.classList.remove("updated");
      void entry.offsetWidth;
      entry.classList.add("updated");
    }
    entry.dataset.retryRemaining = String(delaySecs);
    entry.dataset.retryAttempt = String(attempt);
    entry.dataset.retryPrefix = prefix;
    renderRetryWait(entry);
    refreshAlerts();
    startRetryTicker();
  }

  function renderRetryWait(entry) {
    entry.querySelector(".alert-text").textContent =
      `${entry.dataset.retryPrefix} ${entry.dataset.retryRemaining}s` +
      ` (attempt ${entry.dataset.retryAttempt})`;
  }

  let retryTicker = null;
  function startRetryTicker() {
    if (retryTicker) return;
    retryTicker = setInterval(() => {
      for (const entry of el.alerts.querySelectorAll(".alert[data-retry-remaining]")) {
        const remaining = Number(entry.dataset.retryRemaining) - 1;
        if (remaining <= 0) {
          // The wait is over and the request restarts; drop the notice.
          removeAlert(entry);
        } else {
          entry.dataset.retryRemaining = String(remaining);
          renderRetryWait(entry);
        }
      }
      const phase = el.status.querySelector(".phase[data-retry-remaining]");
      if (phase) {
        const remaining = Number(phase.dataset.retryRemaining) - 1;
        if (remaining <= 0) {
          // The wait is over and the request restarts; back to busy.
          const dot = phase.querySelector(".dot");
          phase.className = "phase busy";
          delete phase.dataset.retryRemaining;
          phase.replaceChildren(...(dot ? [dot] : []), "Busy");
        } else {
          phase.dataset.retryRemaining = String(remaining);
          const label = phase.querySelector("[data-retry-label]");
          if (label) label.textContent = `Retry in ${remaining}s`;
        }
      }
      if (!el.alerts.querySelector(".alert[data-retry-remaining]") &&
          !el.status.querySelector(".phase[data-retry-remaining]")) {
        clearInterval(retryTicker);
        retryTicker = null;
      }
    }, 1000);
  }

  setSessionsOpen(loadSessionsOpen(), false);
  setSidebarOpen(loadSidebarOpen(), false);
  installSidebarResizer();
  installSessionsResizer();
  requestAnimationFrame(() => {
    requestAnimationFrame(() => el.app.classList.remove("preload"));
  });
  boot();
})();
