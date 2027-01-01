/* Atrium mesh hub frontend — vanilla JS, no build step. */
(() => {
  "use strict";

  const $ = (sel, root = document) => root.querySelector(sel);
  const $$ = (sel, root = document) => Array.from(root.querySelectorAll(sel));

  const state = {
    user: null,
    mesh: null,
    overview: null,
    images: [],
    view: "instances",
    kind: "container",
    selectedImage: "debian/13",
    createBusy: false,
    loading: false,
    activeJobs: new Map(),
    jobTimer: null,
    detailName: null,
    detailSnapshots: [],
    detailLoading: false,
    consoleName: null,
    term: null,
    fitAddon: null,
    ws: null,
    consoleResizeObserver: null,
    consoleWindowResize: null,
    inviteToken: null,
    inviteLinks: {},
    users: [],
    invites: [],
    refreshTimer: null,
  };

  const PERM = () => state.user?.permissions || {};
  const isOwner = () => state.user?.role === "owner";

  // ---------- helpers ----------
  function escapeHtml(value) {
    return String(value ?? "").replace(/[&<>"']/g, (ch) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[ch]));
  }
  function formatBytes(bytes, digits = 1) {
    const n = Number(bytes);
    if (!Number.isFinite(n) || n <= 0) return "0 B";
    const units = ["B", "KiB", "MiB", "GiB", "TiB"];
    const i = Math.min(units.length - 1, Math.floor(Math.log(n) / Math.log(1024)));
    return `${(n / 1024 ** i).toFixed(i === 0 ? 0 : digits)} ${units[i]}`;
  }
  function formatMemory(value) {
    if (!value) return "—";
    return String(value).replace(/iB$/, "B").replace(/MiB$/, " MiB").replace(/GiB$/, " GiB").replace(/MB$/, " MB").replace(/GB$/, " GB");
  }
  function formatMbps(value) {
    const n = Number(value);
    if (!Number.isFinite(n) || n <= 0) return "Unlimited";
    return `${Number.isInteger(n) ? n : n.toFixed(1)} Mbps`;
  }
  function formatAllocMbps(value) {
    const n = Number(value) || 0;
    return `${Number.isInteger(n) ? n : n.toFixed(1)} Mbps`;
  }
  function relativeTime(iso) {
    if (!iso) return "—";
    const date = new Date(iso);
    if (Number.isNaN(date.getTime())) return String(iso);
    const seconds = Math.max(0, Math.floor((Date.now() - date.getTime()) / 1000));
    if (seconds < 45) return "just now";
    if (seconds < 3600) return `${Math.floor(seconds / 60)}m ago`;
    if (seconds < 86400) return `${Math.floor(seconds / 3600)}h ago`;
    if (seconds < 86400 * 14) return `${Math.floor(seconds / 86400)}d ago`;
    return date.toLocaleDateString(undefined, { month: "short", day: "numeric", year: "numeric" });
  }
  function statusClass(status) {
    const s = String(status || "").toLowerCase();
    if (s === "running") return "running";
    if (s === "stopped") return "stopped";
    if (s === "frozen") return "frozen";
    return "other";
  }
  function showToast(message, kind = "info", timeout = 4500) {
    const el = document.createElement("div");
    el.className = `toast ${kind}`;
    el.textContent = message;
    $("#toasts").appendChild(el);
    setTimeout(() => el.remove(), timeout);
  }
  function showAuthMessage(message) {
    const el = $("#auth-message");
    if (!message) { el.classList.add("hidden"); return; }
    el.textContent = message;
    el.classList.remove("hidden");
  }

  async function api(path, options = {}) {
    const opts = { credentials: "same-origin", ...options, headers: { ...(options.body ? { "Content-Type": "application/json" } : {}), ...(options.headers || {}) } };
    let res;
    try {
      res = await fetch(path, opts);
    } catch (err) {
      throw new Error("Cannot reach the Atrium hub. Is it running?");
    }
    let data = null;
    try { data = await res.json(); } catch (err) { throw new Error(`Unexpected response from server (HTTP ${res.status})`); }
    if (!res.ok || data.ok === false) {
      const error = new Error(data && data.error ? data.error : `Request failed (HTTP ${res.status})`);
      error.status = res.status;
      if (res.status === 401 && !path.startsWith("/api/auth") && !path.startsWith("/api/invites")) {
        state.user = null;
        showAuth("login");
      }
      throw error;
    }
    return data;
  }

  function findInstance(name) {
    return (state.overview?.instances || []).find((inst) => inst.name === name) || null;
  }
  function canCreateKind(kind) {
    if (isOwner()) return true;
    const p = PERM();
    return kind === "container" ? !!p.allow_containers : !!p.allow_vms;
  }
  function canCreateAny() { return canCreateKind("container") || canCreateKind("vm"); }
  function canConsole() { return isOwner() || !!PERM().allow_console; }
  function canSnapshots() { return isOwner() || !!PERM().allow_snapshots; }
  function nodeById(id) { return (state.overview?.nodes || []).find((n) => n.id === id) || null; }

  // ---------- auth ----------
  function hideAuthForms() {
    for (const id of ["#setup-form", "#login-form", "#invite-form", "#invite-error"]) $(id).classList.add("hidden");
    showAuthMessage("");
  }
  function showAuth(mode, meshName = "") {
    $("#app-screen").classList.add("hidden");
    $("#auth-screen").classList.remove("hidden");
    hideAuthForms();
    if (mode === "setup") {
      $("#setup-form").classList.remove("hidden");
      $("#setup-mesh").focus();
    } else if (mode === "login") {
      $("#login-form").classList.remove("hidden");
      $("#login-sub").textContent = meshName ? `Sign in to ${meshName}.` : "Welcome back to your mesh.";
      $("#login-email").focus();
    }
  }

  async function bootstrap() {
    const path = decodeURIComponent(window.location.pathname);
    if (path.startsWith("/invite/")) {
      const token = path.split("/")[2] || "";
      await showInvite(token);
      return;
    }
    try {
      const data = await api("/api/auth/me");
      if (data.setup_required) {
        showAuth("setup");
      } else if (data.user) {
        state.user = data.user;
        state.mesh = data.mesh;
        await enterApp();
      } else {
        state.mesh = data.mesh;
        showAuth("login", data.mesh?.name || "");
      }
    } catch (err) {
      showAuth("login");
      showAuthMessage(err.message);
    }
  }

  async function showInvite(token) {
    $("#app-screen").classList.add("hidden");
    $("#auth-screen").classList.remove("hidden");
    hideAuthForms();
    state.inviteToken = token;
    try {
      const data = await api(`/api/invites/${encodeURIComponent(token)}`);
      const inv = data.invite;
      $("#invite-title").textContent = `Join ${inv.mesh_name}`;
      const bits = [];
      if (inv.permissions?.allow_containers) bits.push("containers");
      if (inv.permissions?.allow_vms) bits.push("VMs");
      $("#invite-sub").textContent = `Create a guest account${bits.length ? ` to provision ${bits.join(" and ")}` : ""} on this mesh.`;
      const emailInput = $("#invite-email");
      if (inv.email) {
        emailInput.value = inv.email;
        emailInput.readOnly = true;
      } else {
        emailInput.value = "";
        emailInput.readOnly = false;
      }
      $("#invite-form").classList.remove("hidden");
      $("#invite-name").focus();
    } catch (err) {
      $("#invite-error-text").textContent = err.message;
      $("#invite-error").classList.remove("hidden");
    }
  }

  async function handleSetup(event) {
    event.preventDefault();
    showAuthMessage("");
    try {
      const data = await api("/api/setup", {
        method: "POST",
        body: JSON.stringify({
          mesh_name: $("#setup-mesh").value.trim(),
          display_name: $("#setup-name").value.trim(),
          email: $("#setup-email").value.trim(),
          password: $("#setup-password").value,
        }),
      });
      state.user = data.user;
      state.mesh = data.mesh;
      await enterApp();
    } catch (err) {
      showAuthMessage(err.message);
    }
  }

  async function handleLogin(event) {
    event.preventDefault();
    showAuthMessage("");
    try {
      const data = await api("/api/auth/login", {
        method: "POST",
        body: JSON.stringify({ email: $("#login-email").value.trim(), password: $("#login-password").value }),
      });
      state.user = data.user;
      state.mesh = data.mesh;
      await enterApp();
    } catch (err) {
      showAuthMessage(err.message);
    }
  }

  async function handleInviteAccept(event) {
    event.preventDefault();
    try {
      const data = await api(`/api/invites/${encodeURIComponent(state.inviteToken)}/accept`, {
        method: "POST",
        body: JSON.stringify({
          display_name: $("#invite-name").value.trim(),
          email: $("#invite-email").value.trim(),
          password: $("#invite-password").value,
        }),
      });
      state.user = data.user;
      state.mesh = data.mesh;
      window.history.replaceState(null, "", "/");
      await enterApp();
    } catch (err) {
      showAuthMessage(err.message);
    }
  }

  async function handleLogout() {
    try { await api("/api/auth/logout", { method: "POST", body: "{}" }); } catch (err) { /* ignore */ }
    state.user = null;
    state.overview = null;
    state.activeJobs.clear();
    if (state.refreshTimer) { clearInterval(state.refreshTimer); state.refreshTimer = null; }
    showAuth("login", state.mesh?.name || "");
  }

  async function enterApp() {
    $("#auth-screen").classList.add("hidden");
    $("#app-screen").classList.remove("hidden");
    if (!state.mesh) state.mesh = { name: "Atrium" };
    $("#mesh-name").textContent = state.mesh.name || "Atrium";
    $("#mesh-sub").textContent = `${isOwner() ? "Owner" : "Guest"} · mesh console`;
    const name = state.user.display_name || state.user.email;
    $("#user-name").textContent = name;
    $("#user-role").textContent = state.user.role;
    $("#user-avatar").textContent = name.slice(0, 1).toUpperCase();
    $("#footer-user").textContent = `${state.user.email} · ${state.user.role}`;
    $$(".owner-only").forEach((el) => el.classList.toggle("hidden", !isOwner()));
    state.view = "instances";
    renderNav();
    await loadOverview();
    if (state.refreshTimer) clearInterval(state.refreshTimer);
    state.refreshTimer = setInterval(() => {
      if (!document.hidden && $("#app-screen").classList.contains("hidden") === false) loadOverview({ quiet: true });
    }, 6000);
  }

  function renderNav() {
    $$(".nav-tab").forEach((tab) => {
      tab.classList.toggle("active", tab.dataset.view === state.view);
      if (tab.dataset.view !== "instances") tab.classList.toggle("hidden", !isOwner());
    });
    $$(".view").forEach((view) => view.classList.toggle("hidden", view.id !== `view-${state.view}`));
  }

  function setView(view) {
    if (view !== "instances" && !isOwner()) return;
    state.view = view;
    renderNav();
    if (view === "guests") loadGuestsData();
    if (view === "nodes") loadOverview({ quiet: true });
  }

  // ---------- overview ----------
  async function loadOverview({ quiet = false } = {}) {
    if (state.loading || !state.user) return;
    state.loading = true;
    if (!quiet) $("#refresh-btn").classList.add("spinning");
    try {
      const data = await api("/api/overview");
      state.overview = data;
      state.mesh = data.mesh || state.mesh;
      state.user = data.user || state.user;
      if (Array.isArray(data.images) && data.images.length) state.images = data.images;
      $("#mesh-name").textContent = state.mesh.name || "Atrium";
      $("#error-banner").classList.add("hidden");
      renderAll();
      if (state.view === "guests") loadGuestsData(true);
    } catch (err) {
      const banner = $("#error-banner");
      banner.textContent = err.message;
      banner.classList.remove("hidden");
    } finally {
      state.loading = false;
      $("#refresh-btn").classList.remove("spinning");
    }
  }

  function renderAll() {
    if (!state.overview) return;
    renderStats();
    renderInstances();
    renderPermissions();
    renderNodes();
    renderCreateHints();
    if (state.detailName) {
      const inst = findInstance(state.detailName);
      if (inst) renderDetail(inst);
      else closeModal("detail-modal");
    }
  }

  function renderStats() {
    const data = state.overview;
    if (!data) return;
    const counts = data.counts || {};
    $("#stat-instances").textContent = counts.total ?? 0;
    $("#stat-running").textContent = `${counts.running ?? 0} running`;
    $("#stat-containers").textContent = counts.containers ?? 0;
    $("#stat-vms").textContent = counts.vms ?? 0;
    const isOwn = isOwner();
    $("#stat-owner-foot").textContent = isOwn ? `${data.guest_count ?? 0} guest account${data.guest_count === 1 ? "" : "s"}` : "Owned by you";
    $("#stat-role-label").textContent = isOwn ? "Mesh role" : "Your role";
    $("#stat-role").textContent = isOwn ? "Owner" : "Guest";
    $("#stat-role-foot").textContent = isOwn ? "You manage the infrastructure" : "Scoped access from the owner";
    const nodes = data.nodes || [];
    if (isOwn) {
      const online = nodes.filter((n) => n.online).length;
      $("#stat-nodes").textContent = `${online}/${nodes.length}`;
      $("#stat-nodes-foot").textContent = nodes.length ? `${nodes.length - online} offline` : "No nodes registered yet";
    } else {
      const p = PERM();
      $("#stat-nodes").textContent = "—";
      $("#stat-nodes-foot").textContent = "Managed by the mesh owner";
      $("#stat-role-foot").textContent = `Up to ${p.max_instances} instance${p.max_instances === 1 ? "" : "s"}`;
    }
    $("#stat-mesh").textContent = data.mesh?.name || "Atrium";
    $("#stat-mesh-foot").textContent = `Created ${relativeTime(data.mesh?.created_at)}`;
    $("#hero-eyebrow").textContent = isOwn ? "OWNER · YOUR MESH · YOUR RULES" : "GUEST ACCESS · SCOPED PERMISSIONS";
    $("#hero-copy-text").textContent = isOwn
      ? "Spin up lightweight system containers or full virtual machines on nodes in this mesh. Share access with guests when you want."
      : "Spin up lightweight system containers or full virtual machines using the permissions the mesh owner granted you.";
    $("#empty-copy").textContent = canCreateAny()
      ? "Create a system container for something light, or a VM when you want a full isolated machine."
      : "Your account doesn’t currently allow creating instances. Ask the mesh owner for access.";
    $("#new-instance-btn").classList.toggle("hidden", !canCreateAny());
    $("#new-instance-btn-2").classList.toggle("hidden", !canCreateAny());
    $("#empty-create-btn").classList.toggle("hidden", !canCreateAny());
  }

  function renderPermissions() {
    const p = PERM();
    const chips = [];
    const add = (label, on = true) => chips.push(`<span class="perm-chip ${on ? "" : "off"}"><span class="mini-dot"></span>${escapeHtml(label)}</span>`);
    if (isOwner()) {
      add("Mesh admin · full control");
      add("Add and manage nodes");
      add("Invite and revoke guests");
      add("All instances on the mesh");
    } else {
      add(p.allow_containers ? "Containers allowed" : "Containers disabled", !!p.allow_containers);
      add(p.allow_vms ? "VMs allowed" : "VMs disabled", !!p.allow_vms);
      add(`Max ${p.max_instances} instance${p.max_instances === 1 ? "" : "s"}`);
      add(`Per instance: ${p.max_cpus} vCPU · ${p.max_memory_mb} MiB · ${p.max_disk_gb} GiB`);
      add(`Total: ${p.max_cpus_total} vCPU · ${p.max_memory_mb_total} MiB · ${p.max_disk_gb_total} GiB`);
      add(p.allow_console ? "Console access" : "Console disabled", !!p.allow_console);
      add(p.allow_snapshots ? "Snapshots allowed" : "Snapshots disabled", !!p.allow_snapshots);
      add(`Bandwidth cap: ↓ ${p.max_ingress_mbps > 0 ? `${p.max_ingress_mbps} Mbps` : "none"} · ↑ ${p.max_egress_mbps > 0 ? `${p.max_egress_mbps} Mbps` : "none"}`);
    }
    $("#permissions-list").innerHTML = chips.join("");
  }

  function renderInstanceCard(inst) {
    const isVm = inst.kind === "vm";
    const st = statusClass(inst.status);
    const spec = inst.spec || {};
    const image = inst.image_desc || inst.image || (isVm ? "Virtual machine" : "System container");
    const cpus = inst.cpu || spec.cpus || "";
    const memory = inst.memory || (spec.memory_mb ? `${spec.memory_mb}MiB` : "");
    const disk = inst.disk || (spec.disk_gb ? `${spec.disk_gb}GiB` : "");
    const ip = (inst.ips && inst.ips[0]) || "";
    const meta = [];
    if (inst.node_name) meta.push(`<span class="meta-chip"><span class="chip-key">Node</span> ${escapeHtml(inst.node_name)}</span>`);
    if (isOwner() && inst.owner_name) meta.push(`<span class="meta-chip"><span class="chip-key">Owner</span> ${escapeHtml(inst.owner_name)}</span>`);
    if (cpus) meta.push(`<span class="meta-chip"><span class="chip-key">CPU</span> ${escapeHtml(cpus)}</span>`);
    if (memory) meta.push(`<span class="meta-chip"><span class="chip-key">RAM</span> ${escapeHtml(formatMemory(memory))}</span>`);
    if (disk) meta.push(`<span class="meta-chip"><span class="chip-key">Disk</span> ${escapeHtml(formatMemory(disk))}</span>`);
    if (inst.ingress_mbps > 0) meta.push(`<span class="meta-chip" title="Download limit">↓ ${escapeHtml(formatMbps(inst.ingress_mbps))}</span>`);
    if (inst.egress_mbps > 0) meta.push(`<span class="meta-chip" title="Upload limit">↑ ${escapeHtml(formatMbps(inst.egress_mbps))}</span>`);
    if (ip) meta.push(`<span class="meta-chip mono" title="${escapeHtml((inst.ips || []).join(", "))}">${escapeHtml(ip)}</span>`);
    meta.push(`<span class="meta-chip"><span class="chip-key">Created</span> ${escapeHtml(relativeTime(inst.created_at))}</span>`);

    const s = String(inst.status).toLowerCase();
    const isRunning = s === "running";
    const isStopped = s === "stopped";
    const isFrozen = s === "frozen";
    const toggle = isRunning ? "stop" : isFrozen ? "unfreeze" : "start";
    const label = isRunning ? "Stop" : isFrozen ? "Unfreeze" : "Start";

    return `
      <article class="instance-card ${isVm ? "vm" : ""}">
        <div class="inst-top">
          <div class="inst-id">
            <div class="instance-icon ${isVm ? "vm" : ""}">${isVm ? "▣" : "⬡"}</div>
            <div style="min-width:0">
              <div class="inst-name" title="${escapeHtml(inst.name)}">${escapeHtml(inst.name)}</div>
              <div class="inst-image">${escapeHtml(inst.description || image)}</div>
            </div>
          </div>
          <span class="status-pill ${st}"><span class="dot"></span>${escapeHtml(inst.status)}</span>
        </div>
        <div class="inst-meta">${meta.join("")}</div>
        <div class="inst-actions">
          <button class="btn subtle small" type="button" data-action="details" data-name="${escapeHtml(inst.name)}">Manage</button>
          <span class="spacer"></span>
          ${isRunning && canConsole() ? `<button class="icon-action console-action" type="button" title="Console" aria-label="Open console" data-action="console" data-name="${escapeHtml(inst.name)}">&gt;_</button>` : ""}
          ${isStopped || isFrozen ? `<button class="icon-action" type="button" title="${label}" aria-label="${label}" data-action="${toggle}" data-name="${escapeHtml(inst.name)}">▶</button>` : ""}
          ${isRunning ? `<button class="icon-action" type="button" title="Stop" aria-label="Stop" data-action="stop" data-name="${escapeHtml(inst.name)}">■</button>` : ""}
          ${isRunning || isFrozen ? `<button class="icon-action" type="button" title="Restart" aria-label="Restart" data-action="restart" data-name="${escapeHtml(inst.name)}">↻</button>` : ""}
          <button class="icon-action danger" type="button" title="Delete" aria-label="Delete" data-action="delete" data-name="${escapeHtml(inst.name)}">✕</button>
        </div>
      </article>`;
  }

  function renderInstances() {
    const data = state.overview;
    if (!data) return;
    const instances = data.instances || [];
    const counts = data.counts || {};
    $("#instances-sub").textContent = counts.total
      ? `${counts.total} instance${counts.total === 1 ? "" : "s"} · ${counts.running} running · ${counts.containers} container${counts.containers === 1 ? "" : "s"} · ${counts.vms} VM${counts.vms === 1 ? "" : "s"}`
      : "Nothing provisioned yet — your mesh is ready.";
    if (!instances.length) {
      $("#instances-empty").classList.remove("hidden");
      $("#instances-grid").innerHTML = "";
      return;
    }
    $("#instances-empty").classList.add("hidden");
    $("#instances-grid").innerHTML = instances.map(renderInstanceCard).join("");
  }

  // ---------- create flow ----------
  function randomName() {
    const chars = "abcdefghjkmnpqrstuvwxyz23456789";
    let suffix = "";
    for (let i = 0; i < 5; i++) suffix += chars[Math.floor(Math.random() * chars.length)];
    return `atrium-${suffix}`;
  }

  function allowedKinds() {
    return ["container", "vm"].filter(canCreateKind);
  }

  function openCreate() {
    if (!state.images.length) {
      showToast("Images are still loading — try again in a second.", "error");
      return;
    }
    if (!canCreateAny()) {
      showToast("Your account is not allowed to create instances.", "error");
      return;
    }
    const kinds = allowedKinds();
    state.kind = kinds.includes("container") ? "container" : kinds[0];
    state.selectedImage = "debian/13";
    if (!state.images.some((img) => img.id === state.selectedImage)) state.selectedImage = state.images[0].id;
    $("#create-name").value = randomName();
    $("#create-cpus").value = 1;
    $("#create-memory").value = isOwner() ? 512 : Math.min(512, PERM().max_memory_mb);
    $("#create-disk").value = isOwner() ? 8 : Math.min(8, PERM().max_disk_gb);
    $("#create-ingress").value = "";
    $("#create-egress").value = "";
    $("#create-start").checked = true;
    $("#create-submit").disabled = false;
    state.createBusy = false;
    $("#create-submit").querySelector(".btn-label").textContent = "Create instance";
    const nodeWrap = $("#create-node-wrap");
    if (isOwner()) {
      nodeWrap.classList.remove("hidden");
      const nodes = state.overview?.nodes || [];
      $("#create-node").innerHTML = `<option value="">Auto (first available)</option>` + nodes
        .filter((n) => n.online)
        .map((n) => `<option value="${n.id}">${escapeHtml(n.name)}${n.zone ? ` · ${escapeHtml(n.zone)}` : ""}</option>`)
        .join("");
    } else {
      nodeWrap.classList.add("hidden");
    }
    renderCreateForm();
    renderCreateHints();
    openModal("create-modal");
    setTimeout(() => $("#create-name").focus(), 50);
  }

  function renderCreateForm() {
    const isVm = state.kind === "vm";
    const kinds = allowedKinds();
    $$("#kind-segmented .segment").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.kind === state.kind);
      btn.disabled = !kinds.includes(btn.dataset.kind);
      btn.style.opacity = btn.disabled ? "0.45" : "1";
      btn.style.cursor = btn.disabled ? "not-allowed" : "pointer";
    });
    $("#kind-hint").textContent = isVm
      ? "Virtual machines boot their own kernel with KVM. Stronger isolation, but they need more RAM and disk."
      : "System containers share the host kernel, start in seconds and use very little overhead.";
    $("#create-disk").min = isVm ? 8 : 2;
    const p = PERM();
    if (!isOwner()) {
      $("#create-cpus").max = p.max_cpus;
      $("#create-memory").max = p.max_memory_mb;
      $("#create-disk").max = p.max_disk_gb;
    } else {
      $("#create-cpus").max = 64;
      $("#create-memory").max = 65536;
      $("#create-disk").max = 1000;
    }
    const images = (state.images || []).filter((img) => (img.kinds || ["container", "vm"]).includes(state.kind));
    if (!images.some((img) => img.id === state.selectedImage) && images.length) state.selectedImage = images[0].id;
    $("#image-grid").innerHTML = images
      .map((img) => {
        const selected = img.id === state.selectedImage;
        const kindsText = (img.kinds || []).map((k) => (k === "vm" ? "VM" : "container")).join(" + ");
        return `
          <button type="button" class="image-card ${selected ? "selected" : ""}" data-image="${escapeHtml(img.id)}" title="${escapeHtml(img.desc || img.name)}">
            <span class="image-dot" style="background:${escapeHtml(img.accent || "#5eead4")}"></span>
            <span><span class="image-name">${escapeHtml(img.name)}</span><span class="image-meta">${escapeHtml(img.codename || "")} · ${escapeHtml(kindsText)}</span></span>
          </button>`;
      })
      .join("");
  }

  function renderCreateHints() {
    const hint = $("#limit-hint");
    if (!hint) return;
    const nodes = state.overview?.nodes || [];
    if (isOwner()) {
      const withBudget = nodes.filter((n) => (n.bandwidth?.ingress_mbps || 0) > 0 || (n.bandwidth?.egress_mbps || 0) > 0);
      if (withBudget.length) {
        hint.textContent = "Node bandwidth budgets apply: blank limits receive the remaining budget on the chosen node; requests over the remaining budget are rejected.";
      } else {
        hint.textContent = "Leave blank for unlimited bandwidth. You can change this later from the instance’s Manage view.";
      }
      return;
    }
    const p = PERM();
    const bits = [];
    bits.push(`Per instance: ${p.max_cpus} vCPU · ${p.max_memory_mb} MiB RAM · ${p.max_disk_gb} GiB disk`);
    if (p.max_ingress_mbps > 0) bits.push(`download cap ${p.max_ingress_mbps} Mbps`);
    if (p.max_egress_mbps > 0) bits.push(`upload cap ${p.max_egress_mbps} Mbps`);
    hint.textContent = `${bits.join(" · ")}. Blank bandwidth uses your cap or the node’s remaining budget.`;
  }

  async function submitCreate(event) {
    event.preventDefault();
    if (state.createBusy) return;
    const nodeVal = isOwner() ? $("#create-node").value : "";
    const payload = {
      name: $("#create-name").value.trim(),
      kind: state.kind,
      image: state.selectedImage,
      cpus: Number($("#create-cpus").value),
      memory_mb: Number($("#create-memory").value),
      disk_gb: Number($("#create-disk").value),
      ingress_mbps: $("#create-ingress").value.trim() === "" ? 0 : Number($("#create-ingress").value),
      egress_mbps: $("#create-egress").value.trim() === "" ? 0 : Number($("#create-egress").value),
      start: $("#create-start").checked,
    };
    if (nodeVal) payload.node_id = Number(nodeVal);
    state.createBusy = true;
    const submit = $("#create-submit");
    submit.disabled = true;
    submit.querySelector(".btn-label").textContent = "Starting…";
    try {
      const data = await api("/api/instances", { method: "POST", body: JSON.stringify(payload) });
      closeModal("create-modal");
      trackJob(data.job);
      showToast(`Creating ${state.kind === "vm" ? "VM" : "container"} “${payload.name}”…`, "info");
    } catch (err) {
      showToast(err.message, "error", 6500);
    } finally {
      state.createBusy = false;
      submit.disabled = false;
      submit.querySelector(".btn-label").textContent = "Create instance";
    }
  }

  // ---------- instance actions / jobs ----------
  async function doAction(name, action) {
    if (action === "delete") {
      if (!window.confirm(`Delete “${name}” and its disks?\n\nThis cannot be undone.`)) return;
    }
    try {
      const data = await api(`/api/instances/${encodeURIComponent(name)}/action`, { method: "POST", body: JSON.stringify({ action }) });
      trackJob(data.job);
    } catch (err) {
      showToast(err.message, "error", 6000);
    }
  }

  function trackJob(job) {
    if (!job || !job.id) return;
    state.activeJobs.set(job.id, job);
    renderJobs();
    pollJobs();
    if (!state.jobTimer) state.jobTimer = setInterval(pollJobs, 850);
  }

  let pollingJobs = false;
  async function pollJobs() {
    if (pollingJobs) return;
    pollingJobs = true;
    try {
      const jobs = Array.from(state.activeJobs.values()).filter((job) => job.status === "running");
      for (const job of jobs) {
        try {
          const data = await api(`/api/jobs/${encodeURIComponent(job.id)}`);
          const updated = data.job;
          const prev = state.activeJobs.get(job.id);
          state.activeJobs.set(job.id, updated);
          if (prev?.status === "running" && updated.status !== "running") onJobFinished(updated);
        } catch (err) { /* keep polling */ }
      }
      renderJobs();
      if (!Array.from(state.activeJobs.values()).some((job) => job.status === "running")) {
        clearInterval(state.jobTimer);
        state.jobTimer = null;
      }
    } finally {
      pollingJobs = false;
    }
  }

  function onJobFinished(job) {
    if (job.status === "success") {
      showToast(`${job.title} — done.`, "success");
      setTimeout(() => {
        if (state.activeJobs.get(job.id)?.status !== "running") {
          state.activeJobs.delete(job.id);
          renderJobs();
        }
      }, 4200);
    } else {
      showToast(`${job.title} failed.`, "error", 7000);
    }
    loadOverview({ quiet: true });
    if (state.detailName) {
      const inst = findInstance(state.detailName);
      if (inst) {
        renderDetail(inst);
        if (job.kind === "snapshot") loadSnapshots(state.detailName);
      } else if (job.kind === "action") {
        closeModal("detail-modal");
      }
    }
  }

  function renderJobs() {
    const jobs = Array.from(state.activeJobs.values());
    $("#job-area").innerHTML = jobs
      .map((job) => {
        const statusText = job.status === "running" ? "Working…" : job.status === "success" ? "Completed" : "Failed";
        return `
          <div class="job-card ${escapeHtml(job.status)}">
            <div class="job-top">
              <span class="job-spinner"></span>
              <div style="flex:1;min-width:0">
                <div class="job-title">${escapeHtml(job.title)}</div>
                <div class="job-status">${statusText}</div>
              </div>
              ${job.status !== "running" ? `<button class="icon-action" type="button" title="Dismiss" aria-label="Dismiss" data-dismiss-job="${escapeHtml(job.id)}">✕</button>` : ""}
            </div>
            ${job.error ? `<div class="job-error">${escapeHtml(job.error)}</div>` : ""}
          </div>`;
      })
      .join("");
  }

  // ---------- detail ----------
  async function openDetail(name) {
    const inst = findInstance(name);
    if (!inst) { showToast("That instance no longer exists.", "error"); return; }
    state.detailName = name;
    state.detailSnapshots = [];
    $("#snap-name").value = "";
    renderDetail(inst);
    openModal("detail-modal");
    if (canSnapshots()) await loadSnapshots(name);
    else $("#snapshots-list").innerHTML = `<p class="muted" style="font-size:12px;margin:0">Snapshots are not enabled for your account.</p>`;
  }

  async function loadSnapshots(name) {
    if (!name) return;
    state.detailLoading = true;
    $("#snapshots-list").innerHTML = `<p class="muted">Loading snapshots…</p>`;
    try {
      const data = await api(`/api/instances/${encodeURIComponent(name)}/snapshots`);
      if (state.detailName !== name) return;
      state.detailSnapshots = data.snapshots || [];
      renderSnapshots();
    } catch (err) {
      if (state.detailName !== name) return;
      $("#snapshots-list").innerHTML = `<p class="muted">${escapeHtml(err.message)}</p>`;
    } finally {
      state.detailLoading = false;
    }
  }

  function renderSnapshots() {
    const snaps = state.detailSnapshots || [];
    const list = $("#snapshots-list");
    if (!snaps.length) {
      list.innerHTML = `<p class="muted" style="font-size:12px;margin:0">No snapshots yet. Create one before risky changes.</p>`;
      return;
    }
    list.innerHTML = snaps
      .map((snap) => {
        const name = snap.name || snap.snapshot || "";
        return `
          <div class="snapshot-row">
            <div style="min-width:0">
              <div class="snapshot-name">${escapeHtml(name)}</div>
              <div class="snapshot-date">${snap.created_at ? escapeHtml(new Date(snap.created_at).toLocaleString()) : "—"}${snap.stateful ? " · stateful" : ""}</div>
            </div>
            <div class="snapshot-actions">
              <button class="btn subtle small" type="button" data-snap-action="restore" data-snap="${escapeHtml(name)}">Restore</button>
              <button class="icon-action danger" type="button" title="Delete snapshot" aria-label="Delete snapshot" data-snap-action="delete" data-snap="${escapeHtml(name)}">✕</button>
            </div>
          </div>`;
      })
      .join("");
  }

  function renderDetail(inst) {
    const isVm = inst.kind === "vm";
    const st = statusClass(inst.status);
    const spec = inst.spec || {};
    $("#detail-name").textContent = inst.name;
    const icon = $("#detail-kind-icon");
    icon.textContent = isVm ? "▣" : "⬡";
    icon.className = `instance-icon large ${isVm ? "vm" : ""}`;
    const badges = [
      `<span class="status-pill ${st}"><span class="dot"></span>${escapeHtml(inst.status)}</span>`,
      `<span class="meta-chip">${isVm ? "Virtual machine" : "System container"}</span>`,
    ];
    if (inst.node_name) badges.push(`<span class="meta-chip">Node: ${escapeHtml(inst.node_name)}</span>`);
    if (isOwner() && inst.owner_name) badges.push(`<span class="meta-chip">Owner: ${escapeHtml(inst.owner_name)}</span>`);
    $("#detail-badges").innerHTML = badges.join("");

    const s = String(inst.status).toLowerCase();
    const isRunning = s === "running";
    const isStopped = s === "stopped";
    const isFrozen = s === "frozen";
    const buttons = [];
    if (isRunning && canConsole()) buttons.push(`<button class="btn primary small" type="button" data-detail-action="console">&gt;_ Console</button>`);
    if (isRunning) buttons.push(`<button class="btn subtle small" type="button" data-detail-action="stop">■ Stop</button>`, `<button class="btn subtle small" type="button" data-detail-action="restart">↻ Restart</button>`, `<button class="btn subtle small" type="button" data-detail-action="freeze">❄ Freeze</button>`);
    if (isStopped) buttons.push(`<button class="btn primary small" type="button" data-detail-action="start">▶ Start</button>`);
    if (isFrozen) buttons.push(`<button class="btn subtle small" type="button" data-detail-action="unfreeze">▶ Unfreeze</button>`, `<button class="btn subtle small" type="button" data-detail-action="restart">↻ Restart</button>`);
    buttons.push(`<span style="flex:1"></span>`, `<button class="btn danger small" type="button" data-detail-action="delete">Delete instance</button>`);
    $("#detail-actions").innerHTML = buttons.join("");

    const cells = [
      ["Image", inst.image_desc || inst.image || "—"],
      ["Node", inst.node_name || "—"],
      ["vCPUs", inst.cpu || String(spec.cpus || "—")],
      ["Memory", formatMemory(inst.memory || (spec.memory_mb ? `${spec.memory_mb}MiB` : ""))],
      ["Disk", formatMemory(inst.disk || (spec.disk_gb ? `${spec.disk_gb}GiB` : ""))],
      ["Download limit", inst.ingress_mbps > 0 ? formatMbps(inst.ingress_mbps) : "Unlimited"],
      ["Upload limit", inst.egress_mbps > 0 ? formatMbps(inst.egress_mbps) : "Unlimited"],
      ["IP address", (inst.ips && inst.ips.length ? inst.ips.join(", ") : "—")],
      ["Created", inst.created_at ? new Date(inst.created_at).toLocaleString() : "—"],
      ["Snapshots", String(inst.snapshot_count ?? 0)],
    ];
    if (isOwner()) cells.splice(2, 0, ["Owner", inst.owner_name || "—"]);
    $("#detail-info").innerHTML = cells
      .map(([k, v]) => `<div class="detail-cell"><div class="k">${escapeHtml(k)}</div><div class="v">${escapeHtml(v)}</div></div>`)
      .join("");

    const node = nodeById(inst.node_id);
    const p = PERM();
    const limitIngress = $("#limit-ingress");
    const limitEgress = $("#limit-egress");
    if (document.activeElement !== limitIngress) limitIngress.value = inst.ingress_mbps > 0 ? String(inst.ingress_mbps) : "";
    if (document.activeElement !== limitEgress) limitEgress.value = inst.egress_mbps > 0 ? String(inst.egress_mbps) : "";
    if (!isOwner()) {
      limitIngress.placeholder = p.max_ingress_mbps > 0 ? `Up to ${p.max_ingress_mbps}` : "Unlimited";
      limitEgress.placeholder = p.max_egress_mbps > 0 ? `Up to ${p.max_egress_mbps}` : "Unlimited";
    } else {
      limitIngress.placeholder = "Unlimited";
      limitEgress.placeholder = "Unlimited";
    }
    const budgetBits = [];
    if (node?.bandwidth?.ingress_mbps > 0) budgetBits.push(`download budget ${formatAllocMbps(node.bandwidth.ingress_mbps)}`);
    if (node?.bandwidth?.egress_mbps > 0) budgetBits.push(`upload budget ${formatAllocMbps(node.bandwidth.egress_mbps)}`);
    $("#limits-note").textContent = budgetBits.length ? `Mbps · node ${budgetBits.join(" / ")}` : "Mbps from the instance’s point of view";
  }

  async function saveLimits(event) {
    event.preventDefault();
    const name = state.detailName;
    if (!name) return;
    const ingressRaw = $("#limit-ingress").value.trim();
    const egressRaw = $("#limit-egress").value.trim();
    const btn = $("#limits-form button");
    btn.disabled = true;
    try {
      const data = await api(`/api/instances/${encodeURIComponent(name)}/limits`, {
        method: "POST",
        body: JSON.stringify({ ingress_mbps: ingressRaw === "" ? 0 : Number(ingressRaw), egress_mbps: egressRaw === "" ? 0 : Number(egressRaw) }),
      });
      trackJob(data.job);
    } catch (err) {
      showToast(err.message, "error", 6000);
    } finally {
      btn.disabled = false;
    }
  }

  async function createSnapshot() {
    const name = state.detailName;
    if (!name) return;
    const snap = $("#snap-name").value.trim();
    try {
      const data = await api(`/api/instances/${encodeURIComponent(name)}/snapshots`, { method: "POST", body: JSON.stringify(snap ? { name: snap } : {}) });
      $("#snap-name").value = "";
      trackJob(data.job);
    } catch (err) {
      showToast(err.message, "error", 6000);
    }
  }

  async function snapshotAction(action, snap) {
    const name = state.detailName;
    if (!name) return;
    if (action === "delete" && !window.confirm(`Delete snapshot “${snap}”?`)) return;
    if (action === "restore" && !window.confirm(`Restore “${name}” to snapshot “${snap}”?\n\nCurrent state since that snapshot will be lost.`)) return;
    try {
      let data;
      if (action === "restore") data = await api(`/api/instances/${encodeURIComponent(name)}/snapshots/${encodeURIComponent(snap)}/restore`, { method: "POST", body: "{}" });
      else data = await api(`/api/instances/${encodeURIComponent(name)}/snapshots/${encodeURIComponent(snap)}`, { method: "DELETE" });
      trackJob(data.job);
    } catch (err) {
      showToast(err.message, "error", 6000);
    }
  }

  // ---------- web console ----------
  function setConsoleStatus(kind, text) {
    const badge = $("#console-status");
    badge.classList.remove("ok", "bad");
    if (kind) badge.classList.add(kind);
    $("#console-status-text").textContent = text;
  }
  function fitTerminal() {
    if (!state.term || !state.fitAddon) return;
    try {
      state.fitAddon.fit();
      if (state.ws && state.ws.readyState === WebSocket.OPEN) state.ws.send(JSON.stringify({ type: "resize", cols: state.term.cols, rows: state.term.rows }));
    } catch (err) { /* ignore */ }
  }
  function teardownTerminal() {
    if (state.consoleResizeObserver) { state.consoleResizeObserver.disconnect(); state.consoleResizeObserver = null; }
    if (state.consoleWindowResize) { window.removeEventListener("resize", state.consoleWindowResize); state.consoleWindowResize = null; }
    if (state.term) { try { state.term.dispose(); } catch (err) { /* ignore */ } state.term = null; }
    state.fitAddon = null;
    const host = $("#terminal");
    if (host) host.innerHTML = "";
  }
  function stopConsole() {
    if (state.ws) { const ws = state.ws; state.ws = null; try { ws.close(); } catch (err) { /* ignore */ } }
    teardownTerminal();
    state.consoleName = null;
  }
  function setupTerminal() {
    teardownTerminal();
    if (!window.Terminal) { showToast("Terminal assets failed to load.", "error"); return false; }
    const term = new window.Terminal({
      cursorBlink: true, cursorStyle: "bar",
      fontFamily: '"JetBrains Mono", "SFMono-Regular", ui-monospace, Menlo, Consolas, monospace',
      fontSize: 13, lineHeight: 1.25, scrollback: 4000,
      theme: {
        background: "#05080c", foreground: "#dbe4ee", cursor: "#5eead4", cursorAccent: "#05080c", selectionBackground: "rgba(94, 234, 212, 0.25)",
        black: "#0b1118", red: "#fb7185", green: "#4ade80", yellow: "#fbbf24", blue: "#60a5fa", magenta: "#c084fc", cyan: "#5eead4", white: "#dbe4ee",
        brightBlack: "#64748b", brightRed: "#fda4af", brightGreen: "#86efac", brightYellow: "#fde68a", brightBlue: "#93c5fd", brightMagenta: "#d8b4fe", brightCyan: "#99f6e4", brightWhite: "#f8fafc",
      },
    });
    const fitAddon = new window.FitAddon.FitAddon();
    term.loadAddon(fitAddon);
    term.open($("#terminal"));
    term.onData((data) => { if (state.ws && state.ws.readyState === WebSocket.OPEN) state.ws.send(JSON.stringify({ type: "input", data })); });
    state.term = term;
    state.fitAddon = fitAddon;
    state.consoleResizeObserver = new ResizeObserver(() => fitTerminal());
    state.consoleResizeObserver.observe($("#terminal"));
    state.consoleWindowResize = () => fitTerminal();
    window.addEventListener("resize", state.consoleWindowResize);
    requestAnimationFrame(() => { fitTerminal(); term.focus(); });
    setTimeout(fitTerminal, 80);
    setTimeout(fitTerminal, 260);
    return true;
  }
  function connectConsole(name) {
    if (state.ws) { const old = state.ws; state.ws = null; old.onclose = null; old.onerror = null; try { old.close(); } catch (err) { /* ignore */ } }
    const cols = state.term?.cols || 100;
    const rows = state.term?.rows || 30;
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    const url = `${proto}//${window.location.host}/api/instances/${encodeURIComponent(name)}/console?cols=${cols}&rows=${rows}`;
    setConsoleStatus("", "Connecting…");
    let opened = false;
    let ws;
    try { ws = new WebSocket(url); } catch (err) { setConsoleStatus("bad", "Connection error"); state.term?.write(`\r\n\x1b[31mCould not open console: ${err.message}\x1b[0m\r\n`); return; }
    state.ws = ws;
    ws.onopen = () => { if (state.ws !== ws) return; opened = true; setConsoleStatus("ok", "Connected"); fitTerminal(); state.term?.focus(); };
    ws.onmessage = (event) => {
      if (state.ws !== ws) return;
      let message;
      try { message = JSON.parse(event.data); } catch (err) { return; }
      if (message.type === "output") state.term?.write(message.data);
      else if (message.type === "ready") $("#console-sub").textContent = `${message.kind === "vm" ? "serial console" : "shell"} · ${message.name}`;
      else if (message.type === "exit") { const detail = message.code != null ? `exit ${message.code}` : "session ended"; state.term?.write(`\r\n\x1b[90m[${detail}]\x1b[0m\r\n`); setConsoleStatus("", "Disconnected"); }
      else if (message.type === "error") { state.term?.write(`\r\n\x1b[31m${message.message}\x1b[0m\r\n`); setConsoleStatus("bad", "Error"); }
    };
    ws.onclose = () => {
      if (state.ws !== ws) return;
      state.ws = null;
      if (!opened) { state.term?.write("\r\n\x1b[31mCould not connect to the instance console.\x1b[0m\r\n"); setConsoleStatus("bad", "Connection failed"); }
      else if (["Connected", "Connecting…"].includes($("#console-status-text").textContent)) setConsoleStatus("", "Disconnected");
    };
    ws.onerror = () => { if (state.ws !== ws) return; setConsoleStatus("bad", "Connection error"); };
  }
  function openConsole(name) {
    const inst = findInstance(name);
    if (!inst) { showToast("That instance no longer exists.", "error"); return; }
    if (String(inst.status).toLowerCase() !== "running") { showToast("Start the instance before opening its console.", "error"); return; }
    if (!canConsole()) { showToast("Console access is not enabled for your account.", "error"); return; }
    if (!window.Terminal || !window.FitAddon) { showToast("Terminal assets failed to load. Try refreshing the page.", "error", 6000); return; }
    state.consoleName = name;
    const isVm = inst.kind === "vm";
    $("#console-title").textContent = name;
    $("#console-sub").textContent = isVm ? "Serial console · VM" : "Interactive shell · system container";
    const icon = $("#console-icon");
    icon.textContent = isVm ? "▣" : "⬡";
    icon.className = `instance-icon ${isVm ? "vm" : ""}`;
    setConsoleStatus("", "Connecting…");
    openModal("console-modal");
    if (!setupTerminal()) return;
    connectConsole(name);
  }

  // ---------- nodes view ----------
  function renderNodes() {
    if (!state.overview || !isOwner()) return;
    const nodes = state.overview.nodes || [];
    const online = nodes.filter((n) => n.online).length;
    $("#nodes-sub").textContent = nodes.length ? `${nodes.length} node${nodes.length === 1 ? "" : "s"} · ${online} online` : "No nodes registered";
    if (!nodes.length) {
      $("#nodes-empty").classList.remove("hidden");
      $("#nodes-grid").innerHTML = "";
      return;
    }
    $("#nodes-empty").classList.add("hidden");
    $("#nodes-grid").innerHTML = nodes
      .map((node) => {
        const info = node.info || {};
        const host = info.host || {};
        const incus = info.incus || {};
        const bw = node.bandwidth || {};
        const mem = host.memory || {};
        const meta = [];
        if (node.zone) meta.push(`<span class="meta-chip"><span class="chip-key">Zone</span> ${escapeHtml(node.zone)}</span>`);
        if (host.architecture) meta.push(`<span class="meta-chip">${escapeHtml(host.architecture)}</span>`);
        if (host.cpus) meta.push(`<span class="meta-chip">${escapeHtml(host.cpus)} CPU</span>`);
        if (mem.total) meta.push(`<span class="meta-chip"><span class="chip-key">RAM</span> ${escapeHtml(formatBytes(mem.total))}</span>`);
        if (incus.server_version) meta.push(`<span class="meta-chip">Incus ${escapeHtml(incus.server_version)}</span>`);
        if (info.kvm) meta.push(`<span class="meta-chip">KVM</span>`);
        if (info.incus_error) meta.push(`<span class="badge bad">Incus error</span>`);
        return `
          <article class="node-card" data-node-id="${node.id}">
            <div class="node-top">
              <div class="node-title">
                <div class="instance-icon">▣</div>
                <div><div class="node-name">${escapeHtml(node.name)}</div><div class="node-url">${escapeHtml(node.url)}</div></div>
              </div>
              <span class="badge ${node.online ? "ok" : "bad"}"><span class="mini-dot" style="background:currentColor"></span>${node.online ? "online" : "offline"}</span>
            </div>
            <div class="node-meta">${meta.join("")}</div>
            <div class="node-bw">
              <label class="bw-field"><span>Download budget (Mbps)</span><span class="bw-input"><input type="number" min="0" step="1" data-node-bw="ingress" data-node-id="${node.id}" value="${Number(bw.ingress_mbps) > 0 ? escapeHtml(bw.ingress_mbps) : ""}" placeholder="0" /><em>Mbps</em></span></label>
              <label class="bw-field"><span>Upload budget (Mbps)</span><span class="bw-input"><input type="number" min="0" step="1" data-node-bw="egress" data-node-id="${node.id}" value="${Number(bw.egress_mbps) > 0 ? escapeHtml(bw.egress_mbps) : ""}" placeholder="0" /><em>Mbps</em></span></label>
            </div>
            <div class="node-actions">
              <span class="tiny-note">${node.last_seen_at ? `seen ${escapeHtml(relativeTime(node.last_seen_at))}` : "never seen"}</span>
              <span class="spacer"></span>
              <button class="btn subtle small" type="button" data-node-save="${node.id}">Save budgets</button>
              <button class="btn danger small" type="button" data-node-remove="${node.id}">Remove</button>
            </div>
          </article>`;
      })
      .join("");
  }

  async function submitNodeForm(event) {
    event.preventDefault();
    const payload = {
      name: $("#node-name").value.trim(),
      url: $("#node-url").value.trim(),
      token: $("#node-token").value.trim(),
      zone: $("#node-zone").value.trim(),
      ingress_mbps: $("#node-ingress").value.trim() === "" ? 0 : Number($("#node-ingress").value),
      egress_mbps: $("#node-egress").value.trim() === "" ? 0 : Number($("#node-egress").value),
    };
    const btn = $("#node-form button[type=submit]");
    btn.disabled = true;
    try {
      await api("/api/nodes", { method: "POST", body: JSON.stringify(payload) });
      showToast("Node added.", "success");
      event.target.reset();
      await loadOverview({ quiet: true });
    } catch (err) {
      showToast(err.message, "error", 7000);
    } finally {
      btn.disabled = false;
    }
  }

  async function saveNodeBudget(nodeId) {
    const ingress = $(`[data-node-bw="ingress"][data-node-id="${nodeId}"]`).value.trim();
    const egress = $(`[data-node-bw="egress"][data-node-id="${nodeId}"]`).value.trim();
    try {
      await api(`/api/nodes/${nodeId}`, {
        method: "POST",
        body: JSON.stringify({ ingress_mbps: ingress === "" ? 0 : Number(ingress), egress_mbps: egress === "" ? 0 : Number(egress) }),
      });
      showToast("Node bandwidth budgets saved.", "success");
      await loadOverview({ quiet: true });
    } catch (err) {
      showToast(err.message, "error", 6000);
    }
  }

  async function removeNode(nodeId) {
    if (!window.confirm("Remove this node from the mesh?\n\nIts instance records will be removed from the hub. Running instances on the machine are not stopped.")) return;
    try {
      await api(`/api/nodes/${nodeId}`, { method: "DELETE" });
      showToast("Node removed.", "success");
      await loadOverview({ quiet: true });
    } catch (err) {
      showToast(err.message, "error", 6000);
    }
  }

  // ---------- guests view ----------
  async function loadGuestsData(quiet = false) {
    if (!isOwner()) return;
    try {
      const [usersData, invitesData] = await Promise.all([api("/api/users"), api("/api/invites")]);
      state.users = usersData.users || [];
      state.invites = invitesData.invites || [];
      renderGuests();
    } catch (err) {
      if (!quiet) showToast(err.message, "error", 6000);
    }
  }

  function summarizePermissions(perms) {
    const bits = [];
    if (perms.allow_containers) bits.push("containers");
    if (perms.allow_vms) bits.push("VMs");
    bits.push(`${perms.max_instances} inst max`);
    bits.push(`${perms.max_cpus} vCPU / ${perms.max_memory_mb} MiB / ${perms.max_disk_gb} GiB`);
    if (!perms.allow_console) bits.push("no console");
    if (!perms.allow_snapshots) bits.push("no snapshots");
    if (perms.max_ingress_mbps > 0) bits.push(`↓${perms.max_ingress_mbps} Mbps`);
    if (perms.max_egress_mbps > 0) bits.push(`↑${perms.max_egress_mbps} Mbps`);
    if (perms.allowed_node_ids?.length) bits.push(`${perms.allowed_node_ids.length} node(s)`);
    return bits.join(" · ");
  }

  function renderGuests() {
    if (!isOwner()) return;
    const nodes = state.overview?.nodes || [];
    const nodeChecks = $("#invite-node-checks");
    if (nodeChecks && !nodeChecks.dataset.ready) {
      nodeChecks.innerHTML = nodes.length
        ? nodes.map((n) => `<label class="node-check"><input type="checkbox" value="${n.id}" /><span>${escapeHtml(n.name)}${n.zone ? ` · ${escapeHtml(n.zone)}` : ""}</span></label>`).join("")
        : `<span class="muted" style="font-size:11.5px">No nodes yet — leave empty to allow future nodes.</span>`;
      nodeChecks.dataset.ready = "1";
    } else if (nodeChecks) {
      nodeChecks.innerHTML = nodes.length
        ? nodes.map((n) => `<label class="node-check"><input type="checkbox" value="${n.id}" /><span>${escapeHtml(n.name)}${n.zone ? ` · ${escapeHtml(n.zone)}` : ""}</span></label>`).join("")
        : `<span class="muted" style="font-size:11.5px">No nodes yet — leave empty to allow future nodes.</span>`;
    }

    const invites = state.invites || [];
    const invitesEl = $("#invites-list");
    if (!invites.length) {
      invitesEl.innerHTML = `<p class="muted" style="font-size:12px;margin:0">No invites yet. Create one above.</p>`;
    } else {
      invitesEl.innerHTML = invites
        .map((inv) => {
          const link = state.inviteLinks[inv.id] || "";
          let status = "valid";
          if (inv.used_by) status = "used";
          else if (!inv.valid) status = "expired";
          const badgeClass = status === "valid" ? "ok" : status === "used" ? "warn" : "bad";
          return `
            <div class="list-row">
              <div class="list-main">
                <div class="list-title">${escapeHtml(inv.email || "Anyone with the link")} <span class="badge ${badgeClass}">${status}</span></div>
                <div class="list-sub">Expires ${escapeHtml(new Date(inv.expires_at).toLocaleString())}${inv.used_at ? ` · used by ${escapeHtml(inv.used_by_name || "guest")} ${escapeHtml(relativeTime(inv.used_at))}` : ""}</div>
                <div class="list-sub">${escapeHtml(summarizePermissions(inv.permissions || {}))}</div>
                ${link ? `<code class="invite-link">${escapeHtml(link)}</code>` : (status === "valid" ? `<div class="list-sub">Link was shown when created; copy it from your history or create a new invite.</div>` : "")}
              </div>
              <div class="list-actions">
                ${link && status === "valid" ? `<button class="btn subtle small" type="button" data-copy-link="${escapeHtml(link)}">Copy link</button>` : ""}
                ${status === "valid" ? `<button class="btn danger small" type="button" data-revoke-invite="${inv.id}">Revoke</button>` : ""}
              </div>
            </div>`;
        })
        .join("");
    }

    const guests = (state.users || []).filter((u) => u.role === "guest");
    $("#guests-sub").textContent = guests.length ? `${guests.length} guest account${guests.length === 1 ? "" : "s"}` : "No guests yet";
    const guestsEl = $("#guests-list");
    if (!guests.length) {
      guestsEl.innerHTML = `<p class="muted" style="font-size:12px;margin:0">No guests have joined this mesh yet.</p>`;
    } else {
      guestsEl.innerHTML = guests
        .map((g) => {
          const active = g.status === "active";
          return `
            <div class="list-row">
              <div class="list-main">
                <div class="list-title">${escapeHtml(g.display_name)} <span class="muted" style="font-weight:400">· ${escapeHtml(g.email)}</span> <span class="badge ${active ? "ok" : "bad"}">${escapeHtml(g.status)}</span></div>
                <div class="list-sub">${g.instance_count || 0} instance${g.instance_count === 1 ? "" : "s"} · joined ${escapeHtml(relativeTime(g.created_at))}</div>
                <div class="list-sub">${escapeHtml(summarizePermissions(g.permissions || {}))}</div>
              </div>
              <div class="list-actions">
                <button class="btn subtle small" type="button" data-toggle-guest="${g.id}" data-status="${active ? "suspended" : "active"}">${active ? "Suspend" : "Activate"}</button>
                <button class="btn danger small" type="button" data-remove-guest="${g.id}">Remove</button>
              </div>
            </div>`;
        })
        .join("");
    }
  }

  async function submitInviteCreate(event) {
    event.preventDefault();
    const permissions = {
      allow_containers: $("#perm-containers").checked,
      allow_vms: $("#perm-vms").checked,
      allow_console: $("#perm-console").checked,
      allow_snapshots: $("#perm-snapshots").checked,
      max_instances: Number($("#perm-max-instances").value),
      max_cpus: Number($("#perm-max-cpus").value),
      max_memory_mb: Number($("#perm-max-memory").value),
      max_disk_gb: Number($("#perm-max-disk").value),
      max_cpus_total: Number($("#perm-total-cpus").value),
      max_memory_mb_total: Number($("#perm-total-memory").value),
      max_disk_gb_total: Number($("#perm-total-disk").value),
      max_ingress_mbps: Number($("#perm-max-ingress").value || 0),
      max_egress_mbps: Number($("#perm-max-egress").value || 0),
      allowed_node_ids: $$("#invite-node-checks input:checked").map((el) => Number(el.value)),
    };
    const payload = {
      email: $("#invite-email-create").value.trim() || null,
      expires_hours: Number($("#invite-expires").value || 72),
      permissions,
    };
    const btn = $("#invite-create-form button[type=submit]");
    btn.disabled = true;
    try {
      const data = await api("/api/invites", { method: "POST", body: JSON.stringify(payload) });
      const inv = data.invite;
      state.inviteLinks[inv.id] = `${window.location.origin}${inv.accept_url}`;
      showToast("Invite created — copy the link and send it to your guest.", "success", 6000);
      $("#invite-email-create").value = "";
      await loadGuestsData(true);
      await loadOverview({ quiet: true });
    } catch (err) {
      showToast(err.message, "error", 6500);
    } finally {
      btn.disabled = false;
    }
  }

  async function toggleGuest(userId, status) {
    try {
      await api(`/api/users/${userId}`, { method: "POST", body: JSON.stringify({ status }) });
      showToast(status === "active" ? "Guest activated." : "Guest suspended.", "success");
      await loadGuestsData(true);
    } catch (err) {
      showToast(err.message, "error", 6000);
    }
  }

  async function removeGuest(userId) {
    if (!window.confirm("Remove this guest account from the mesh?\n\nThey will lose access immediately.")) return;
    try {
      await api(`/api/users/${userId}`, { method: "DELETE" });
      showToast("Guest removed.", "success");
      await loadGuestsData(true);
      await loadOverview({ quiet: true });
    } catch (err) {
      showToast(err.message, "error", 6500);
    }
  }

  async function revokeInvite(inviteId) {
    if (!window.confirm("Revoke this invite? The link will stop working.")) return;
    try {
      await api(`/api/invites/${inviteId}`, { method: "DELETE" });
      delete state.inviteLinks[inviteId];
      showToast("Invite revoked.", "success");
      await loadGuestsData(true);
    } catch (err) {
      showToast(err.message, "error", 6000);
    }
  }

  // ---------- modal helpers ----------
  function openModal(id) {
    $(`#${id}`).classList.remove("hidden");
    document.body.style.overflow = "hidden";
  }
  function closeModal(id) {
    if (id === "console-modal") stopConsole();
    $(`#${id}`).classList.add("hidden");
    if (id === "detail-modal") state.detailName = null;
    if (!$$(".modal-backdrop").some((el) => !el.classList.contains("hidden"))) document.body.style.overflow = "";
  }

  // ---------- events ----------
  function bindEvents() {
    $("#setup-form").addEventListener("submit", handleSetup);
    $("#login-form").addEventListener("submit", handleLogin);
    $("#invite-form").addEventListener("submit", handleInviteAccept);
    $("#invite-back-btn").addEventListener("click", async () => {
      window.history.replaceState(null, "", "/");
      state.inviteToken = null;
      await bootstrap();
    });
    $("#logout-btn").addEventListener("click", handleLogout);
    $("#refresh-btn").addEventListener("click", () => loadOverview());
    $("#app-nav").addEventListener("click", (event) => {
      const tab = event.target.closest("[data-view]");
      if (tab) setView(tab.dataset.view);
    });

    for (const id of ["#new-instance-btn", "#new-instance-btn-2", "#empty-create-btn"]) $(id).addEventListener("click", openCreate);

    $$(".modal-close, [data-close]").forEach((btn) => btn.addEventListener("click", () => closeModal(btn.dataset.close)));
    $$(".modal-backdrop").forEach((backdrop) => backdrop.addEventListener("click", (event) => { if (event.target === backdrop) closeModal(backdrop.id); }));
    document.addEventListener("keydown", (event) => {
      if (event.key === "Escape") $$(".modal-backdrop").forEach((el) => { if (!el.classList.contains("hidden")) closeModal(el.id); });
    });

    $("#kind-segmented").addEventListener("click", (event) => {
      const btn = event.target.closest("[data-kind]");
      if (!btn || btn.disabled) return;
      const next = btn.dataset.kind;
      if (next === state.kind) return;
      state.kind = next;
      const disk = $("#create-disk");
      if (next === "vm" && Number(disk.value) < 8) disk.value = 10;
      if (next === "container" && Number(disk.value) === 10) disk.value = 8;
      renderCreateForm();
    });
    $("#image-grid").addEventListener("click", (event) => {
      const card = event.target.closest("[data-image]");
      if (!card) return;
      state.selectedImage = card.dataset.image;
      renderCreateForm();
    });
    $("#random-name-btn").addEventListener("click", () => { $("#create-name").value = randomName(); });
    $("#create-form").addEventListener("submit", submitCreate);

    $("#instances-grid").addEventListener("click", (event) => {
      const btn = event.target.closest("[data-action]");
      if (!btn) return;
      const { name, action } = btn.dataset;
      if (action === "details") openDetail(name);
      else if (action === "console") openConsole(name);
      else doAction(name, action);
    });
    $("#detail-actions").addEventListener("click", (event) => {
      const btn = event.target.closest("[data-detail-action]");
      if (!btn || !state.detailName) return;
      const action = btn.dataset.detailAction;
      if (action === "console") openConsole(state.detailName);
      else doAction(state.detailName, action);
    });
    $("#limits-form").addEventListener("submit", saveLimits);
    $("#snap-main-form")?.addEventListener("submit", (event) => event.preventDefault());
    $("#snapshots-list").addEventListener("click", (event) => {
      const btn = event.target.closest("[data-snap-action]");
      if (btn) snapshotAction(btn.dataset.snapAction, btn.dataset.snap);
    });
    $("#snap-create-btn").addEventListener("click", createSnapshot);
    $("#snap-name").addEventListener("keydown", (event) => { if (event.key === "Enter") { event.preventDefault(); createSnapshot(); } });
    $("#console-reconnect").addEventListener("click", () => {
      if (!state.consoleName) return;
      if (!state.term) setupTerminal();
      connectConsole(state.consoleName);
    });

    $("#node-form").addEventListener("submit", submitNodeForm);
    $("#nodes-grid").addEventListener("click", (event) => {
      const save = event.target.closest("[data-node-save]");
      if (save) { saveNodeBudget(save.dataset.nodeSave); return; }
      const remove = event.target.closest("[data-node-remove]");
      if (remove) removeNode(remove.dataset.nodeRemove);
    });

    $("#invite-create-form").addEventListener("submit", submitInviteCreate);
    $("#invites-list").addEventListener("click", async (event) => {
      const copy = event.target.closest("[data-copy-link]");
      if (copy) {
        try { await navigator.clipboard.writeText(copy.dataset.copyLink); showToast("Invite link copied.", "success"); }
        catch (err) { showToast("Could not copy the link — select it manually.", "error"); }
        return;
      }
      const revoke = event.target.closest("[data-revoke-invite]");
      if (revoke) revokeInvite(revoke.dataset.revokeInvite);
    });
    $("#guests-list").addEventListener("click", (event) => {
      const toggle = event.target.closest("[data-toggle-guest]");
      if (toggle) { toggleGuest(toggle.dataset.toggleGuest, toggle.dataset.status); return; }
      const remove = event.target.closest("[data-remove-guest]");
      if (remove) removeGuest(remove.dataset.removeGuest);
    });

    $("#job-area").addEventListener("click", (event) => {
      const btn = event.target.closest("[data-dismiss-job]");
      if (!btn) return;
      state.activeJobs.delete(btn.dataset.dismissJob);
      renderJobs();
    });
  }

  bindEvents();
  bootstrap();
})();
