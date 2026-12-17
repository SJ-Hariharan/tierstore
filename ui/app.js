(() => {
  "use strict";
  const views = [
    "Overview",
    "Approvals",
    "Explorer",
    "Optimize",
    "Transfers",
    "Archives",
    "Policies",
    "Agents",
    "Activity",
  ];
  const $ = (s, root = document) => root.querySelector(s);
  const el = (tag, cls, value) => {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (value !== undefined && value !== null) n.textContent = String(value);
    return n;
  };
  const esc = (x) => x == null ? "—" : String(x);
  const duration = (secs) => {
    const s = Math.round(Number(secs));
    if (!Number.isFinite(s)) return "—";
    if (s < 60) return `${Math.max(s, 1)} s`;
    if (s < 3600) return `${Math.round(s / 60)} min`;
    if (s < 86400) return `${(s / 3600).toFixed(1)} h`;
    return `${(s / 86400).toFixed(1)} days`;
  };
  const bytes = (x) => {
    if (x == null || !Number.isFinite(Number(x))) return "—";
    const n = Number(x);
    if (Math.abs(n) < 1024) return `${n} B`;
    const u = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    let v = n, i = -1;
    do {
      v /= 1024;
      i++;
    } while (Math.abs(v) >= 1024 && i < u.length - 1);
    return `${v.toFixed(v >= 100 ? 0 : v >= 10 ? 1 : 2)} ${u[i]}`;
  };
  const stamp = (x) =>
    x == null || !Number.isFinite(Number(x))
      ? "—"
      : new Date(Number(x) * 1000).toLocaleString();
  const attr = (n, k, v) => {
    if (v != null) n.setAttribute(k, String(v));
    return n;
  };
  const button = (label, fn, cls = "") => {
    const b = el("button", `button ${cls}`, label);
    b.type = "button";
    b.addEventListener("click", fn);
    return b;
  };
  const field = (label, control) => {
    const l = el("label", "field");
    l.append(el("span", "field-label", label), control);
    return l;
  };
  const input = (name, value, type = "text") => {
    const i = el("input");
    i.name = name;
    i.type = type;
    if (value != null) i.value = value;
    return i;
  };
  const select = (name, values, val = "") => {
    const s = el("select");
    s.name = name;
    for (const [v, t] of values) {
      const o = el("option", "", t);
      o.value = v;
      if (v === val) o.selected = true;
      s.append(o);
    }
    return s;
  };
  const table = (heads, rows) => {
    const wrap = el("div", "table-wrap"),
      t = el("table"),
      thead = el("thead"),
      tr = el("tr");
    heads.forEach((h) => tr.append(el("th", "", h)));
    thead.append(tr);
    const body = el("tbody");
    rows.forEach((row) => {
      const r = el("tr");
      row.forEach((c, i) => {
        const td = el("td");
        if (c instanceof Node) td.append(c);
        else td.textContent = esc(c);
        if (i === 0) td.classList.add("primary-cell");
        r.append(td);
      });
      body.append(r);
    });
    t.append(thead, body);
    wrap.append(t);
    return wrap;
  };
  const pill = (text, kind = "") => el("span", `pill ${kind}`, text);
  let managedRoots = [];
  let renderGeneration = 0;
  let statusTimer = null;
  const pathCell = (path) => {
    const fullPath = String(path ?? "—");
    const root = managedRoots
      .map((item) => String(item?.path ?? item))
      .filter((item) => fullPath === item || fullPath.startsWith(item + "/"))
      .sort((a, b) => b.length - a.length)[0];
    const shownPath = root
      ? fullPath.slice(root.length).replace(/^\/+/, "") || "."
      : fullPath;
    const node = el("span", "mono path-cell", shownPath);
    node.title = fullPath;
    return node;
  };
  const currentRender = (generation) => generation === renderGeneration;
  const updateNav = () => {
    const active = route();
    $("#nav").querySelectorAll("a").forEach((a) => {
      a.classList.toggle("active", a.dataset.view === active);
    });
  };
  async function pollStatus() {
    const connection = $("#connection");
    const dot = document.querySelector(".live-dot");
    try {
      const status = await get("/api/status");
      managedRoots = status.managed?.roots || [];
      renderAlerts(status.alerts || []);
      connection.textContent = status.daemon?.pid != null
        ? `Live · pid ${status.daemon.pid}`
        : "Live";
      dot?.classList.remove("offline");
      try {
        const pending = await get("/api/proposals?state=pending");
        const badge = $("#approval-count");
        if (badge) {
          badge.textContent = Number(pending.pending) > 0 ? String(pending.pending) : "";
          badge.hidden = !(Number(pending.pending) > 0);
        }
      } catch {}
      try {
        const automation = await get("/api/automation");
        const toggle = $("#automation-toggle");
        if (toggle) {
          toggle.textContent = automation.paused ? "Resume automation" : "Pause automation";
          toggle.dataset.paused = automation.paused ? "true" : "false";
        }
      } catch {}
    } catch (error) {
      connection.textContent = error.message.includes("Token rejected")
        ? "Token rejected — reopen with `tier ui`"
        : "Offline — retrying";
      dot?.classList.add("offline");
    }
  }
  let token = sessionStorage.getItem("tierstore-token");
  if (location.hash.startsWith("#token=")) {
    token = decodeURIComponent(location.hash.slice(7));
    sessionStorage.setItem("tierstore-token", token);
    history.replaceState(null, "", location.pathname + location.search);
  }
  let current = "Overview",
    busy = false,
    plan = null,
    selected = new Set(),
    page = 0,
    fileFilters = { q: "", category: "", action: "" },
    archiveFilters = { q: "", project: "" },
    policyData = null,
    refreshTimer = null;
  const api = async (path, options = {}) => {
    const headers = new Headers(options.headers || {});
    headers.set("Accept", "application/json");
    if (token) headers.set("Authorization", `Bearer ${token}`);
    if (options.body && !(options.body instanceof FormData)) {
      headers.set("Content-Type", "application/json");
    }
    const response = await fetch(path, { ...options, headers });
    let data = null;
    try {
      data = await response.json();
    } catch {}
    if (response.status === 401) {
      showNotice("Token rejected — reopen with `tier ui`", "error");
      throw new Error("Token rejected — reopen with `tier ui`");
    }
    if (!response.ok) {
      const error = new Error([data?.error, data?.next_action].filter(Boolean).join(" · ") || `HTTP ${response.status}`);
      error.code = data?.code;
      error.next_action = data?.next_action;
      error.status = response.status;
      throw error;
    }
    return data;
  };
  const renderAlerts = (alerts) => {
    const box = $("#alerts-banner");
    if (!box) return;
    box.replaceChildren();
    for (const a of (alerts || [])) {
      const card = el("div", `alert-banner ${a.severity || "warning"}`);
      const head = el("div", "alert-head");
      head.append(pill(esc(a.severity || "alert"), a.severity === "critical" ? "danger" : "warn"), el("strong", "", esc(a.kind)));
      card.append(head, el("div", "alert-msg", esc(a.message)));
      if (a.next_action) card.append(el("div", "alert-next mono", `Next: ${a.next_action}`));
      box.append(card);
    }
  };
  const showNotice = (msg, type = "") => {
    const n = $("#notice");
    n.replaceChildren();
    if (msg) n.append(el("div", `notice ${type}`, msg));
  };
  const get = (p) => api(p),
    post = (p, b) =>
      api(p, {
        method: "POST",
        body: JSON.stringify(b === undefined ? {} : b),
      }),
    put = (p, b) => api(p, { method: "PUT", body: JSON.stringify(b) }),
    del = (p, b) => api(p, { method: "DELETE", body: JSON.stringify(b) });
  const query = (obj) => {
    const p = new URLSearchParams();
    Object.entries(obj).forEach(([k, v]) => {
      if (v !== "" && v != null) p.set(k, v);
    });
    return p.toString() ? `?${p}` : "";
  };
  const card = (title, value, sub, tip) => {
    const c = el("article", "metric");
    c.append(el("div", "metric-label", title));
    const v = el("div", "metric-value", value);
    if (tip != null) v.title = String(tip);
    c.append(v);
    if (sub) c.append(el("div", "metric-sub", sub));
    return c;
  };
  const section = (title, extra) => {
    const s = el("section", "panel");
    const h = el("div", "panel-head");
    h.append(el("h2", "", title));
    if (extra) h.append(extra);
    s.append(h);
    return s;
  };
  const chart = (data) => {
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("viewBox", "0 0 520 110");
    svg.setAttribute("role", "img");
    svg.setAttribute("aria-label", "Savings history");
    svg.classList.add("chart");
    if (!Array.isArray(data) || !data.length) {
      svg.append(el("text", "chart-empty", "No savings history"));
      return svg;
    }
    const max = Math.max(...data.map((x) => Number(x.reclaimed_bytes) || 0), 1),
      step = 500 / data.length,
      ns = "http://www.w3.org/2000/svg";
    data.slice(-30).forEach((d, i, a) => {
      const v = Number(d.reclaimed_bytes) || 0,
        w = Math.max(3, step - 5),
        h = Math.max(2, 75 * v / max),
        r = document.createElementNS(ns, "rect");
      r.setAttribute("x", String(10 + i * step));
      r.setAttribute("y", String(85 - h));
      r.setAttribute("width", String(w));
      r.setAttribute("height", String(h));
      r.setAttribute("rx", "2");
      r.setAttribute("class", "bar");
      r.setAttribute("title", `${d.day ?? "—"} · ${bytes(d.reclaimed_bytes)}`);
      svg.append(r);
      if (i === 0 || i === a.length - 1) {
        const t = document.createElementNS(ns, "text");
        t.setAttribute("x", String(10 + i * step));
        t.setAttribute("y", "105");
        t.setAttribute("class", "chart-label");
        t.textContent = esc(d.day);
        svg.append(t);
      }
    });
    return svg;
  };
  async function overview(generation) {
    const d = await get("/api/status"),
      m = d.managed || {},
      a = d.archive || {},
      c = d.cloud || {},
      tr = d.transfers || {};
    if (!currentRender(generation)) return;
    await setupChecklist(generation);
    if (!currentRender(generation)) return;
    const grid = el("div", "metric-grid");
    [
      ["Disk total", bytes(d.disk?.total), d.disk?.total],
      ["Disk free", bytes(d.disk?.free), d.disk?.free],
      ["Managed roots", m.roots?.length ?? "—"],
      [
        "Logical / allocated",
        `${bytes(m.logical_bytes)} / ${bytes(m.alloc_bytes)}`,
        `${m.logical_bytes ?? "—"} / ${m.alloc_bytes ?? "—"} bytes`,
      ],
      ["Verified archived", bytes(a.verified_bytes), a.verified_bytes],
      [
        "Evicted / quarantined",
        `${bytes(a.evicted_bytes)} / ${bytes(a.quarantined_bytes)}`,
        `${a.evicted_bytes ?? "—"} / ${a.quarantined_bytes ?? "—"} bytes`,
      ],
      [
        "Cloud",
        esc(c.backend),
        c.error ||
        (c.available == null ? "" : c.available ? "Available" : "Unavailable"),
      ],
      ["Cloud free", bytes(c.free), c.free],
      [
        "Transfers",
        `${esc(tr.active)} active`,
        `${esc(tr.queued)} queued · ${esc(tr.failed)} failed · ${
          esc(tr.paused)
        } paused`,
      ],
    ].forEach((x) => grid.append(card(x[0], x[1], x[3] || "", x[2])));
    const space = d.space || {}, quarantine = space.quarantine || {};
    const spacePanel = section("Space");
    const spaceGrid = el("div", "metric-grid");
    spaceGrid.append(
      card("Uploaded, still on disk (not freed)", bytes(space.uploaded_still_local_bytes)),
      card("In local quarantine (not freed yet)", bytes(quarantine.alloc_bytes), `${esc(quarantine.items)} items · ${bytes(quarantine.purgeable_now_bytes)} purgeable now · next ${stamp(quarantine.next_purgeable_at)}`),
      card("Reclaimed (deleted, estimate)", bytes(space.reclaimed_bytes)),
    );
    spacePanel.append(spaceGrid, el("p", "muted", esc(space.note)));
    const roots = section("Managed roots");
    roots.append(listPaths(m.roots?.map((r) => r.path) || []));
    const savings = section("Savings history");
    savings.append(chart(d.savings));
    const meta = el(
      "div",
      "meta-line",
      `Daemon ${esc(d.daemon?.pid)} · started ${
        stamp(d.daemon?.started_at)
      } · automation ${esc(d.daemon?.automation)}`,
    );
    $("#content").append(spacePanel, grid, roots, savings, meta);
  }
  async function setupChecklist(generation, check = false) {
    let setup;
    try { setup = await get("/api/setup" + (check ? "?check=1" : "")); }
    catch (e) { if (currentRender(generation)) showNotice(e.message, "error"); return; }
    if (!currentRender(generation)) return;
    const verified = setup.readiness === "ready_verified";
    const details = section("First-run setup", button(verified ? "Setup details" : "Check connection", async () => {
      if (verified) { body.hidden = !body.hidden; return; }
      await setupChecklist(generation, true);
    }));
    details.id = "setup-checklist";
    const body = el("div");
    body.hidden = !!setup.ready;
    if (!setup.ready) details.append(el("p", "setup-next", esc(setup.next_action)));
    else if (!verified) {
      const lk = setup.backend?.last_known?.connectivity;
      const last = lk && lk.age_s != null ? `last check ${lk.ok ? "reachable" : "FAILED"} ${Math.round(lk.age_s / 60)} min ago` : "never checked";
      details.append(el("p", "setup-next", `Configured; cloud reachability not re-checked in this view (${last}). Use “Check connection”.`));
    }
    details.append(body);
    body.append(table(["Check", "Status", "Details", "Command / action"], (setup.items || []).map(x => {
      const command = el("code", "mono", esc(x.action));
      command.title = "Select and copy this command; it is not run by tierstore.";
      return [x.label, x.ok === true ? pill("OK", "good") : x.ok === false ? pill("Problem", "warn") : pill("Optional", "quiet"), x.detail, command];
    })));
    $("#setup-checklist")?.remove();
    $("#content").prepend(details);
  }
  function listPaths(paths) {
    const ul = el("ul", "path-list");
    if (!paths.length) ul.append(el("li", "muted", "—"));
    paths.forEach((p) => {
      const li = el("li", "mono", p);
      ul.append(li);
    });
    return ul;
  }
  async function explorer(generation) {
    const c = await get("/api/categories");
    if (!currentRender(generation)) return;
    const p = section("Categories");
    p.append(
      table(
        ["Category", "Files", "Logical", "Allocated"],
        (c || []).map(
          (x) => [
            x.category,
            x.files,
            bytes(x.logical_bytes),
            bytes(x.alloc_bytes),
          ],
        ),
      ),
    );
    $("#content").append(p);
    const controls = el("form", "filters");
    controls.addEventListener("submit", (e) => {
      e.preventDefault();
      fileFilters = {
        q: controls.elements.q.value,
        category: controls.elements.category.value,
        action: controls.elements.action.value,
      };
      page = 0;
      render();
    });
    const q = input("q", fileFilters.q);
    q.placeholder = "Search paths";
    const cat = input("category", fileFilters.category);
    cat.placeholder = "Category";
    const act = select("action", [
      ["", "Any action"],
      ["keep", "keep"],
      ["archive", "archive"],
      ["evict", "evict"],
      ["clean", "clean"],
      ["review", "review"],
    ], fileFilters.action);
    controls.append(
      q,
      cat,
      act,
      button("Apply", () => controls.requestSubmit()),
    );
    const data = await get(
      "/api/files" + query({ ...fileFilters, limit: 50, offset: page * 50 }),
    );
    if (!currentRender(generation)) return;
    const f = section(`Files · ${esc(data.total)}`, controls);
    f.append(
      table(
        [
          "Path",
          "Size",
          "Allocated",
          "Category",
          "Action",
          "Reason",
          "Links",
          "Modified",
        ],
        (data.items || []).map(
          (x) => [
            pathCell(x.path),
            tipBytes(x.size),
            tipBytes(x.alloc_size),
            x.category,
            pill(esc(x.action)),
            x.reason,
            x.nlink,
            stamp(x.mtime),
          ],
        ),
      ),
    );
    const pager = el("div", "pager");
    pager.append(
      button("← Previous", () => {
        page = Math.max(0, page - 1);
        render();
      }),
      el("span", "muted", `Page ${page + 1}`),
      button("Next →", () => {
        if ((page + 1) * 50 < Number(data.total || 0)) {
          page++;
          render();
        }
      }),
    );
    f.append(pager);
    $("#content").append(f);
    const projects = await get("/api/projects");
    if (!currentRender(generation)) return;
    const proj = section("Projects");
    proj.append(
      table(
        ["Path", "Kind", "Size", "Activity", "Regenerable", "Git status"],
        (projects || []).map(
          (x) => [
            pathCell(x.path),
            x.kind,
            bytes(x.size),
            stamp(x.last_activity),
            bytes(x.regenerable_bytes),
            gitBadge(x.git),
          ],
        ),
      ),
    );
    $("#content").append(proj);
    const dups = await get("/api/duplicates");
    if (!currentRender(generation)) return;
    const dup = section("Duplicates");
    dup.append(
      table(
        ["Content ID", "Size", "Wasted", "Paths"],
        (dups || []).map(
          (x) => [
            el("span", "mono truncate", x.content_id),
            bytes(x.size),
            bytes(x.wasted_bytes),
            listPaths(x.paths || []),
          ],
        ),
      ),
    );
    $("#content").append(dup);
  }
  function tipBytes(x) {
    const n = el("span", "mono", bytes(x));
    if (x != null) n.title = `${x} bytes`;
    return n;
  }
  function gitBadge(g) {
    if (!g?.is_repo) return pill("not a repo", "quiet");
    const bits = [["dirty", g.dirty], ["untracked", g.untracked], [
      "unpushed",
      g.unpushed,
    ], ["stashes", g.stashes]].filter((x) => x[1] === true || Number(x[1]) > 0)
      .map(([k, v]) => `${k}${typeof v === "number" ? ` ${v}` : ""}`);
    const box = el("div", "badges");
    box.append(pill(esc(g.branch), "quiet"));
    (bits.length ? bits : ["clean"]).forEach((x) =>
      box.append(pill(x, x === "clean" ? "good" : "warn"))
    );
    return box;
  }
  async function optimize(generation) {
    const actions = el("div", "toolbar");
    actions.append(
      button("Run scan", async () => {
        try {
          showNotice("Scanning…");
          const x = await post("/api/scan");
          showNotice(
            `Scan complete · ${esc(x.files)} files · ${bytes(x.bytes)} · ${
              esc(x.duration_ms)
            } ms`,
          );
          await loadPlan();
        } catch (e) {
          showNotice(e.message, "error");
        }
      }),
      button("Build plan", loadPlan),
    );
    $("#content").append(actions);
    if (!plan) {
      try {
        plan = await get("/api/plan/latest");
      } catch (e) {
        if (!/no plan yet/i.test(e.message)) throw e;
      }
    }
    if (!currentRender(generation)) return;
    if (plan) renderPlan();
  }
  async function loadPlan() {
    try {
      plan = await post("/api/plan");
      selected = new Set(
        (plan.items || []).filter((x) => x.action !== "keep").map((x) => x.id),
      );
      $("#content").replaceChildren();
      renderPlan();
    } catch (e) {
      showNotice(e.message, "error");
    }
  }
  function renderPlan() {
    const s = plan.summary || {}, grid = el("div", "metric-grid compact");
    [
      ["Reclaimable", s.reclaimable_bytes],
      ["Archive", s.archive_bytes],
      ["Clean", s.clean_bytes],
      ["Deduplicated", s.dedup_bytes],
      ["Transfer", s.transfer_bytes],
      [
        "Est. transfer",
        s.est_transfer_seconds == null ? "—" : duration(s.est_transfer_seconds),
      ],
      ["Cloud required", s.cloud_required_bytes],
      ["Cloud free", s.cloud_free_bytes],
    ].forEach(([k, v]) =>
      grid.append(
        card(
          k,
          typeof v === "number" && k !== "Est. transfer" ? bytes(v) : esc(v),
          "",
          typeof v === "number" ? v : null,
        ),
      )
    );
    $("#content").append(grid);
    const risk = section("Plan risks");
    risk.append(listPaths(plan.risks || []));
    $("#content").append(risk);
    const groups = new Map();
    (plan.items || []).forEach((it) => {
      if (!groups.has(it.action)) groups.set(it.action, []);
      groups.get(it.action).push(it);
    });
    for (const [action, items] of groups) {
      const all = section(`${esc(action)} · ${items.length}`);
      all.append(
        table(
          ["Select", "Path", "Size", "Allocated", "Category", "Reason", "Risk"],
          items.map((it) => {
            const cb = el("input");
            cb.type = "checkbox";
            cb.checked = selected.has(it.id);
            cb.addEventListener(
              "change",
              () => cb.checked ? selected.add(it.id) : selected.delete(it.id),
            );
            return [
              cb,
              pathCell(it.path),
              tipBytes(it.size),
              tipBytes(it.alloc_size),
              it.category,
              it.reason,
              it.risk,
            ];
          }),
        ),
      );
      $("#content").append(all);
    }
    const excluded = section("Excluded items");
    excluded.append(
      table(
        ["Path", "Reason"],
        (plan.excluded || []).map(
          (x) => [pathCell(x.path), x.reason],
        ),
      ),
    );
    $("#content").append(excluded);
    const approval = section("Review and approve");
    const explain = el(
      "p",
      "muted",
      `${selected.size} selected of ${
        (plan.items || []).length
      } plan items. Review the exact operations below before queueing or cleaning.`,
    );
    approval.append(explain);
    const chosen = (plan.items || []).filter((it) => selected.has(it.id));
    approval.append(
      table(
        ["Action", "Path", "Reason"],
        chosen.map((x) => [x.action, pathCell(x.path), x.reason]),
      ),
    );
    const confirm = el("input");
    confirm.type = "checkbox";
    const label = field("I approve these exact selected operations", confirm);
    const run = button("Queue / clean selected", async () => {
      if (!confirm.checked) {
        showNotice("Confirm the listed operations before continuing.", "error");
        return;
      }
      const operations = (plan.items || [])
        .filter((item) => selected.has(item.id))
        .map((item) => `${item.action}: ${item.path}`)
        .join("\n");
      if (
        !operations || !window.confirm(
          `Execute these plan operations? This may archive, evict, or clean files.\n\n${operations}`,
        )
      ) return;
      try {
        const result = await post(
          `/api/plan/${encodeURIComponent(plan.id)}/execute`,
          { items: [...selected], exclude: [] },
        );
        const out = section("Execution result");
        out.append(
          el(
            "p",
            "",
            `Queued ${esc(result.queued)} · evicted ${esc(result.evicted ?? 0)} · cleaned ${esc(result.cleaned)}`,
          ),
          table(
            ["Skipped path", "Reason"],
            (result.skipped || []).map(
              (x) => [pathCell(x.path), x.reason],
            ),
          ),
        );
        $("#content").append(out);
        showNotice("Plan executed.", "success");
      } catch (e) {
        showNotice(e.message, "error");
      }
    });
    label.append(run);
    approval.append(label);
    $("#content").append(approval);
  }
  async function transfers(generation) {
    const data = await get("/api/transfers");
    if (!currentRender(generation)) return;
    const tools = el("div", "toolbar");
    tools.append(
      button("Pause all", async () => {
        await post("/api/transfers/pause_all");
        await render();
      }),
      button("Resume all", async () => {
        await post("/api/transfers/resume_all");
        await render();
      }),
    );
    const panel = section(`Transfers · ${(data || []).length}`, tools);
    panel.append(
      table(
        [
          "Path",
          "Kind",
          "Progress",
          "Throughput",
          "State",
          "Attempts",
          "Error",
          "Next retry",
          "Actions",
        ],
        (data || []).map((x) => {
          const progress = el("div", "progress-cell"), bar = el("progress");
          bar.max = Number(x.bytes_total) || 1;
          bar.value = Number(x.bytes_done) || 0;
          bar.title = `${x.bytes_done ?? "—"} / ${x.bytes_total ?? "—"} bytes`;
          progress.append(
            bar,
            el(
              "small",
              "mono",
              `${bytes(x.bytes_done)} / ${bytes(x.bytes_total)}`,
            ),
          );
          const acts = el("div", "row-actions");
          if (x.state === "paused") {
            acts.append(button("Resume", () => transferAction(x.id, "resume")));
          } else {acts.append(button("Pause", () =>
              transferAction(x.id, "pause")));}
          acts.append(
            button("Cancel", () => {
              if (window.confirm(`Cancel transfer for ${x.path}?`)) {
                transferAction(x.id, "cancel");
              }
            }, "danger"),
          );
          return [
            pathCell(x.path),
            x.kind,
            progress,
            `${bytes(x.throughput_bps)}/s`,
            pill(esc(x.state)),
            x.attempts,
            x.error,
            stamp(x.next_attempt_at),
            acts,
          ];
        }),
      ),
    );
    $("#content").append(panel);
  }
  async function transferAction(id, action) {
    try {
      await post(`/api/transfers/${encodeURIComponent(id)}/${action}`);
      await render();
    } catch (e) {
      showNotice(e.message, "error");
    }
  }
  async function archives(generation) {
    await reclaimPanel(generation);
    if (!currentRender(generation)) return;
    const controls = el("form", "filters");
    controls.addEventListener("submit", (e) => {
      e.preventDefault();
      archiveFilters = {
        q: controls.elements.q.value,
        project: controls.elements.project.value,
      };
      render();
    });
    const q = input("q", archiveFilters.q);
    q.placeholder = "Search archives";
    const p = input("project", archiveFilters.project);
    p.placeholder = "Project";
    controls.append(q, p, button("Apply", () => controls.requestSubmit()));
    const data = await get(
      "/api/archives" + query({ ...archiveFilters, limit: 100 }),
    );
    if (!currentRender(generation)) return;
    const panel = section(`Archives · ${(data || []).length}`, controls);
    panel.append(
      table(
        [
          "Path",
          "Project",
          "Version",
          "Size",
          "State",
          "Pinned",
          "Verified",
          "Created",
          "Actions",
        ],
        (data || []).map((x) => {
          const actions = el("div", "row-actions");
          actions.append(
            button("Restore", () => restoreArchive(x)),
            button(
              x.pinned ? "Unpin" : "Pin",
              () => archiveAction(x, x.pinned ? "unpin" : "pin"),
            ),
            button("Verify", () => archiveAction(x, "verify")),
          );
          return [
            pathCell(x.path),
            x.project,
            x.version,
            tipBytes(x.size),
            pill(esc(x.state)),
            x.pinned ? "Yes" : "No",
            stamp(x.verified_at),
            stamp(x.created_at),
            actions,
          ];
        }),
      ),
    );
    $("#content").append(panel);
  }
  async function reclaimPanel(generation) {
    const d = await get("/api/reclaim");
    if (!currentRender(generation)) return;
    const panel = section("Free quarantined space");
    const chosen = new Set();
    const total = el("p", "muted", "Selected estimated: 0 B");
    const update = () => { total.textContent = `Selected estimated: ${bytes((d.items || []).filter(x => chosen.has(x.id)).reduce((n,x) => n + Number(x.alloc_bytes || 0), 0))}`; };
    panel.append(el("p", "muted", `Local snapshots: ${esc(d.local_snapshots)}. APFS snapshots and clones can keep blocks allocated after files are purged.`), el("p", "notice error", esc(d.warning)));
    if (!(d.items || []).length) { panel.append(el("p", "muted", `Nothing is in local quarantine. Evicted files wait ${esc(d.grace_hours)} h here before they are purged automatically.`)); $("#content").append(panel); return; }
    panel.append(table(["Select", "Path", "Kind", "Allocated", "Purgeable"], (d.items || []).map(x => {
      const cb = el("input"); cb.type = "checkbox"; cb.checked = false;
      cb.addEventListener("change", () => { cb.checked ? chosen.add(x.id) : chosen.delete(x.id); update(); });
      return [cb, pathCell(x.path), x.kind, tipBytes(x.alloc_bytes), x.purgeable_now ? "Purgeable now" : stamp(x.purgeable_at)];
    })));
    const proceed = button("Free space now…", async () => {
      if (!chosen.size) { showNotice("Select quarantined items first.", "error"); return; }
      const selectedItems = (d.items || []).filter(x => chosen.has(x.id));
      const dlg = document.createElement("dialog");
      const box = el("div", "panel");
      box.append(el("h2", "", "Review purge"), el("p", "", "These exact items will be purged:"), table(["Path", "Kind", "Allocated"], selectedItems.map(x => [pathCell(x.path), x.kind, tipBytes(x.alloc_bytes)])), el("p", "notice error", esc(d.warning)));
      const confirm = el("input"); confirm.type = "checkbox";
      box.append(field("I confirm this purge", confirm));
      box.append(button("Cancel", () => dlg.close()), button("Purge selected", async () => {
        if (!confirm.checked) { showNotice("Confirm the purge to continue.", "error"); return; }
        try {
          const r = await post("/api/reclaim", { ids: [...chosen], confirm: true });
          dlg.close();
          await get("/api/status"); await render();
          showNotice(`Purged ${(r.purged || []).length} item(s) · estimated freed ${bytes(r.estimated_freed_bytes)} · disk available ${bytes(r.avail_before)} → ${bytes(r.avail_after)} (measured)${(r.kept || []).length ? ` · kept in quarantine: ${(r.kept || []).join("; ")}` : ""}`, (r.kept || []).length ? "error" : "success");
        } catch (e) { showNotice(e.message, "error"); }
      }, "danger"));
      dlg.append(box); document.body.append(dlg); dlg.addEventListener("close", () => dlg.remove(), { once: true }); dlg.showModal();
    });
    panel.append(total, proceed); $("#content").append(panel);
  }
  async function restoreArchive(x) {
    const dest = prompt(
      `Restore ${x.path}?\n` +
        "Leave blank to restore to the original path, or enter an alternate " +
        "destination inside a managed root.",
    );
    if (dest === null) return;
    try {
      const result = await post(
        `/api/archives/${encodeURIComponent(x.id)}/restore`,
        dest ? { dest } : {},
      );
      if (result.error) showNotice(result.error, "error");
      else {showNotice(
          `Restore ${esc(result.state)} · ${esc(result.path || x.path)}`,
          "success",
        );}
    } catch (e) {
      if (e.code === "conflict" || e.status === 409) {
        if (window.confirm(`${e.message}\n\nKeep both the existing file and restored archive?`)) {
          try {
            const result = await post(`/api/archives/${encodeURIComponent(x.id)}/restore`, { ...(dest ? { dest } : {}), keep_both: true });
            showNotice(`Restore ${esc(result.state)} · ${esc(result.path || x.path)}`, "success");
          } catch (retryError) { showNotice(retryError.message, "error"); }
        }
        return;
      }
      showNotice(e.message, "error");
    }
  }
  async function archiveAction(x, a) {
    try {
      const r = await post(`/api/archives/${encodeURIComponent(x.id)}/${a}`);
      if (r.error) showNotice(r.error, "error");
      else {
        showNotice(`${a}: ${esc(r.state)}`, "success");
        await render();
      }
    } catch (e) {
      showNotice(e.message, "error");
    }
  }
  async function policies(generation) {
    policyData = await get("/api/policy");
    if (!currentRender(generation)) return;
    const panel = section("Effective policy");
    const form = el("form", "policy-form");
    const GIB = 1073741824;
    // [config path, label, unit scale, kind]
    const fields = [
      ["budgets.min_free_bytes", "Keep free on disk (GiB)", GIB, "number"],
      ["budgets.hysteresis_bytes", "Free extra when relieving pressure (GiB)", GIB, "number"],
      ["budgets.cloud_budget_bytes", "Cloud budget (GiB, 0 = unlimited)", GIB, "number"],
      ["archive.inactive_days", "Idle days before archive candidate", 1, "number"],
      ["archive.min_size_bytes", "Minimum file size (MiB)", 1048576, "number"],
      ["archive.quarantine_hours", "Quarantine hours before purge", 1, "number"],
      ["transfers.concurrency", "Parallel transfers", 1, "number"],
      ["transfers.upload_kbps", "Upload limit (KiB/s, 0 = none)", 1, "number"],
      ["automation.enabled", "Automatic rules enabled", 1, "checkbox"],
      ["automation.pressure_eviction", "Evict when disk is low", 1, "checkbox"],
      ["mcp.allow_archive", "Agents may queue archival (copy only)", 1, "checkbox"],
    ];
    const getPath = (o, path) => path.split(".").reduce((v, k) => v?.[k], o);
    const fmt = (v, scale) => (v == null ? "" : String(+(Number(v) / scale).toFixed(2)));
    fields.forEach(([path, label, scale, kind]) => {
      const v = getPath(policyData, path);
      const i = input(path, kind === "checkbox" ? null : fmt(v, scale), kind);
      if (kind === "checkbox") i.checked = !!v;
      else i.step = "any";
      form.append(field(label, i));
    });
    form.addEventListener("submit", async (e) => {
      e.preventDefault();
      const body = {};
      for (const [path, , scale, kind] of fields) {
        const ctl = form.elements[path];
        const val = kind === "checkbox" ? ctl.checked : Math.round(Number(ctl.value) * scale);
        if (kind !== "checkbox" && (ctl.value === "" || !Number.isFinite(val))) continue;
        const [sec, key] = path.split(".");
        (body[sec] ||= {})[key] = val;
      }
      const risky = body.automation?.enabled && !policyData.automation?.enabled ||
        body.automation?.pressure_eviction && !policyData.automation?.pressure_eviction;
      if (risky && !window.confirm(
        "Enable automatic operations? Rules marked auto (and pressure eviction, if enabled) " +
          "will archive and evict files without asking. Evicted files exist only in the cloud.",
      )) return;
      try {
        await put("/api/policy", body);
        showNotice("Policy saved.", "success");
        await render();
      } catch (err) {
        showNotice(err.message, "error");
      }
    });
    form.append(button("Save policy", () => form.requestSubmit()));
    panel.append(form);
    const rules = section("Rules · read only");
    rules.append(
      table(
        ["Rule", "Applies to", "Action", "Auto", "Conditions"],
        (policyData.rules || []).map(
          (x) => [
            x.name,
            (x.categories || []).join(", ") || x.glob,
            x.action,
            x.auto ? "Yes" : "No",
            x.action === "clean"
              ? `project idle ≥ ${policyData.archive?.clean_inactive_days ?? "—"} d, safely regenerable`
              : `≥ ${bytes(x.min_size_bytes)}, idle ≥ ${x.inactive_days ?? "—"} d`,
          ],
        ),
      ),
    );
    const roots = section("Managed roots", button("Add root", addRoot));
    roots.append(
      table(
        ["Path", ""],
        (policyData.roots || []).map(
          (r) => [
            pathCell(r),
            button("Remove", () => removeRoot(r), "danger"),
          ],
        ),
      ),
    );
    const backend = await backendPanel(generation);
    if (!currentRender(generation)) return;
    $("#content").append(panel, backend, rules, roots);
  }
  async function backendPanel(generation) {
    const [r, s] = await Promise.all([get("/api/remotes"), get("/api/status")]);
    if (!currentRender(generation)) return el("div");
    const p = section("Cloud backend");
    p.append(el("p", "muted", `Current backend: ${esc(s.cloud?.backend)}`));
    if (!r.rclone) { p.append(el("p", "notice error", "rclone is not installed. Install rclone, configure a remote, then refresh this page.")); return p; }
    const choices = (r.remotes || []).map(name => [name, name]);
    if (!choices.length) p.append(el("p", "muted", "No remotes detected. Configure a remote with rclone, then refresh."));
    const remote = select("remote", choices);
    const folder = input("folder", "tierstore");
    p.append(field("Remote", remote), field("Folder", folder));
    p.append(button("Set backend", async () => {
      if (!remote.value) { showNotice("Choose a detected remote.", "error"); return; }
      const target = `${remote.value}:${folder.value}`;
      try { const out = await post("/api/backend", { remote: target }); showNotice(esc(out.message), "success"); await render(); }
      catch (e) {
        if (e.code === "backend_in_use" && window.confirm(`${e.message}\n\nReplace the configured backend? Existing archives stay on the old backend.`)) {
          try { const out = await post("/api/backend", { remote: target, replace_backend: true }); showNotice(esc(out.message), "success"); await render(); }
          catch (retry) { showNotice(retry.message, "error"); }
        } else showNotice(e.message, "error");
      }
    }));
    return p;
  }
  async function addRoot() {
    const path = prompt("Managed root path");
    if (!path) return;
    try {
      await post("/api/roots", { path });
      await render();
    } catch (e) {
      showNotice(e.message, "error");
    }
  }
  async function removeRoot(path) {
    if (!window.confirm(`Stop managing ${path}? Files stay where they are. Its archives stay in the cloud; re-add the folder to restore them.`)) return;
    try {
      await del("/api/roots", { path });
      await render();
    } catch (e) {
      showNotice(e.message, "error");
    }
  }
  async function agents(generation) {
    const d = await get("/api/agents"), p = section("MCP command");
    if (!currentRender(generation)) return;
    p.append(el("pre", "code-block", esc(d.mcp_command)));
    const snippets = section("Client snippets");
    const tabs = el("div", "snippet-grid");
    for (const [name, value] of Object.entries(d.snippets || {})) {
      const box = el("div", "snippet");
      box.append(
        el("h3", "", name),
        el("pre", "code-block", esc(value)),
        button("Copy", async () => {
          try {
            await navigator.clipboard.writeText(value);
            showNotice(`${name} snippet copied.`, "success");
          } catch {
            showNotice("Clipboard access unavailable.", "error");
          }
        }),
      );
      tabs.append(box);
    }
    p.append(tabs);
    $("#content").append(p);
    [["Leases", d.leases], ["Reservations", d.reservations], [
      "Recent agent requests",
      d.recent,
    ]].forEach(([name, items]) => {
      const s = section(name);
      s.append(genericRows(items));
      $("#content").append(s);
    });
    const tokens = await get("/api/agent_tokens");
    if (!currentRender(generation)) return;
    const tokenPanel = section("Agent tokens");
    tokenPanel.append(el("p", "muted", `Default scopes: ${(tokens.default_scopes || []).map(esc).join(", ") || "—"}`));
    tokenPanel.append(table(["ID", "Scopes", "Status", "Last seen"], (tokens.agents || []).map(x => [
      x.id, (x.scopes || []).map(esc).join(", ") || "—", x.revoked_at == null ? "Active" : "Revoked", stamp(x.last_seen_at),
    ])));
    $("#content").append(tokenPanel);
  }
  async function approvals(generation) {
    const data = await get("/api/proposals?state=all");
    if (!currentRender(generation)) return;
    const items = data.proposals || [];
    const pending = items.filter(x => x.state === "pending");
    // The API returns newest first.
    const decided = items.filter(x => x.state !== "pending").slice(0, 50);
    const list = section(`Pending approvals · ${pending.length}`);
    if (!pending.length) list.append(el("p", "muted", "No approvals pending."));
    pending.forEach(x => list.append(proposalCard(x)));
    const history = section("Recent decisions");
    if (!decided.length) history.append(el("p", "muted", "No decided proposals."));
    decided.forEach(x => history.append(proposalCard(x)));
    $("#content").append(list, history);
  }
  function proposalCard(p) {
    const article = el("article", "proposal-card");
    const head = el("div", "proposal-head");
    head.append(el("h3", "", `${esc(p.action)} · ${esc(p.agent)}`), pill(esc(p.state), p.state === "pending" ? "warn" : "quiet"));
    article.append(head);
    if (p.reason) article.append(el("p", "proposal-reason", `Agent's reason: ${esc(p.reason)}`));
    article.append(el("p", "muted", `${esc(p.files)} files · ${esc(p.eligible_files)} eligible · reclaimed ${bytes(p.bytes_reclaimed)} · uploaded ${bytes(p.bytes_uploaded)}`));
    if (p.risk != null) article.append(el("p", "proposal-risk", esc(p.risk)));
    const details = el("details", "proposal-items");
    details.append(el("summary", "", `Items${p.items_truncated ? " (truncated)" : ""}`));
    details.append(table(["Eligible", "Path", "Size", "Step", "Note"], (p.items || []).map(x => [
      x.eligible ? pill("Eligible", "good") : pill("Ineligible", "warn"), el("span", "mono proposal-path", esc(x.path)), bytes(x.size), esc(x.step), x.eligible ? "—" : esc(x.note),
    ])));
    article.append(details);
    if (p.state === "pending") {
      const actions = el("div", "row-actions");
      actions.append(button("Approve", async () => {
        const count = Number(p.files) || (p.items || []).length;
        if (!window.confirm(`Approve ${bytes(p.bytes_reclaimed)} reclaimed across ${count} file(s)?`)) return;
        try { await post(`/api/proposals/${encodeURIComponent(p.proposal_id)}/approve`); showNotice("Proposal approved.", "success"); await render(); pollStatus(); }
        catch (e) { showNotice(e.message, "error"); }
      }, "primary"), button("Reject", async () => {
        if (!window.confirm(`Reject this ${esc(p.action)} proposal from ${esc(p.agent)}?`)) return;
        try { await post(`/api/proposals/${encodeURIComponent(p.proposal_id)}/reject`); showNotice("Proposal rejected.", "success"); await render(); pollStatus(); }
        catch (e) { showNotice(e.message, "error"); }
      }, "danger"));
      article.append(actions);
    }
    return article;
  }
  function genericRows(items) {
    if (!Array.isArray(items) || !items.length) return el("p", "muted", "—");
    const keys = [...new Set(items.flatMap((x) => Object.keys(x || {})))];
    return table(
      keys,
      items.map((x) =>
        keys.map((k) => {
          const v = x[k];
          if (v && typeof v === "object") return JSON.stringify(v);
          return v;
        })
      ),
    );
  }
  async function activity(generation) {
    const [j, r] = await Promise.all([
      get("/api/journal?limit=100"),
      get("/api/recovery"),
    ]);
    if (!currentRender(generation)) return;
    const jp = section("Journal");
    jp.append(
      table(
        ["Time", "Actor", "Operation", "Path", "Detail"],
        (j || []).map(
          (x) => [
            stamp(x.ts),
            x.actor,
            x.op,
            pathCell(x.path),
            x.detail == null ? "—" : typeof x.detail === "string" ? x.detail : JSON.stringify(x.detail),
          ],
        ),
      ),
    );
    const rp = section("Recovery status");
    rp.append(
      el(
        "p",
        "meta-line",
        `Last run ${stamp(r.last_run)} · requeued uploads ${
          esc(r.recovered?.requeued_uploads ?? "—")
        }`,
      ),
    );
    [["Conflicts", r.conflicts], ["Failed", r.failed], [
      "Missing remote",
      r.missing_remote,
    ]].forEach(([label, items]) => {
      const div = el("div", "recovery-list");
      div.append(el("h3", "", label), genericRows(items));
      rp.append(div);
    });
    $("#content").append(jp, rp);
  }
  async function render() {
    const generation = ++renderGeneration;
    busy = true;
    showNotice("");
    current = route();
    $("#title").textContent = current;
    $("#section-label").textContent = "CONTROL PANEL";
    $("#content").replaceChildren();
    updateNav();
    try {
      await ({
        Overview: overview,
        Approvals: approvals,
        Explorer: explorer,
        Optimize: optimize,
        Transfers: transfers,
        Archives: archives,
        Policies: policies,
        Agents: agents,
        Activity: activity,
      }[current] || overview)(generation);
    } catch (e) {
      if (currentRender(generation)) showNotice(e.message, "error");
    } finally {
      if (currentRender(generation)) busy = false;
    }
  }
  function route() {
    const v = decodeURIComponent(location.hash.slice(1).split("?")[0]);
    return views.find((x) => x.toLowerCase() === v.toLowerCase()) || "Overview";
  }
  function nav() {
    const n = $("#nav");
    views.forEach((v) => {
      const a = el("a", "nav-link");
      a.href = `#${v.toLowerCase()}`;
      a.dataset.view = v;
      a.append(
        el("span", "nav-mark", String(views.indexOf(v) + 1).padStart(2, "0")),
        el("span", "", v),
      );
      if (v === "Approvals") { const badge = el("span", "nav-badge"); badge.id = "approval-count"; badge.hidden = true; a.append(badge); }
      n.append(a);
    });
  }
  function visibleRefresh() {
    clearInterval(refreshTimer);
    if (current === "Transfers" && !document.hidden) {
      refreshTimer = setInterval(() => {
        if (!busy) render();
      }, 2000);
    }
  }
  nav();
  window.addEventListener("hashchange", () => {
    updateNav();
    render();
    visibleRefresh();
  });
  document.addEventListener("visibilitychange", visibleRefresh);
  pollStatus();
  statusTimer = setInterval(pollStatus, 5000);
  $("#refresh").addEventListener("click", render);
  $("#automation-toggle").addEventListener("click", async () => {
    const paused = $("#automation-toggle").dataset.paused === "true";
    const verb = paused ? "Resume" : "Pause";
    if (!window.confirm(`${verb} automation?`)) return;
    try {
      if (paused) await post("/api/automation/resume");
      else await post("/api/automation/pause", { reason: "Paused from dashboard" });
      await pollStatus();
      showNotice(`Automation ${paused ? "resumed" : "paused"}.`, "success");
    } catch (e) { showNotice(e.message, "error"); }
  });
  render().then(visibleRefresh);
})();
