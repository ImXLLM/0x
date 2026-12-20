/* 0x · admin.js — Founder Flight Deck logic (Step 3 · directive 0X-EXEC-STEP-3-70PCT).
   Decision 4A: the key lives in sessionStorage, travels only in the X-0X-Key
   header, dies with the tab. Decision 5A: products are registered by R2 object
   key — this deck never gains write powers over the bucket. All amounts are
   integer micro-USDT converted for display with exact decimal math. */
"use strict";
(() => {
  const $ = (id) => document.getElementById(id);
  const KEY_STORE = "0x:admin";
  let key = sessionStorage.getItem(KEY_STORE) || "";
  let deckTimer = null;

  /* exact micro-USDT → decimal string (integer math, mirrors format_micro) */
  function fmtMicro(m) {
    const sign = m < 0 ? "-" : "";
    const a = Math.abs(Math.trunc(m));
    const whole = Math.trunc(a / 1_000_000);
    let frac = String(a % 1_000_000).padStart(6, "0").replace(/0+$/, "");
    return sign + whole + (frac ? "." + frac : "");
  }

  function short(id) { return id.slice(0, 8) + "…"; }
  function when(unix) {
    return new Date(unix * 1000).toLocaleString("en-GB", { hour12: false });
  }

  async function api(method, path, body) {
    const res = await fetch(path, {
      method,
      headers: Object.assign(
        { "x-0x-key": key },
        body ? { "content-type": "application/json" } : {}),
      body: body ? JSON.stringify(body) : undefined,
    });
    const json = await res.json().catch(() => null);
    return { status: res.status, json };
  }

  /* ── key gate ── */
  async function tryUnlock(stored) {
    const { status } = await api("GET", "/api/admin/stats");
    if (status === 200) {
      $("gate").hidden = true;
      $("deck").hidden = false;
      $("session-note").textContent = "session unlocked · tab-scoped";
      refreshAll();
      if (!deckTimer) deckTimer = setInterval(refreshAll, 5000);
      return true;
    }
    if (stored) sessionStorage.removeItem(KEY_STORE);
    $("gate-err").textContent = status === 401
      ? "key rejected (HTTP 401) — wrong or missing credential"
      : "api unreachable (HTTP " + status + ")";
    $("gate-err").hidden = false;
    return false;
  }

  $("unlock").addEventListener("click", async () => {
    key = $("key").value.trim();
    $("gate-err").hidden = true;
    if (key.length < 16) {
      $("gate-err").textContent = "the admin key is at least 16 characters";
      $("gate-err").hidden = false;
      return;
    }
    if (await tryUnlock(false)) sessionStorage.setItem(KEY_STORE, key);
    $("key").value = "";
  });
  $("key").addEventListener("keydown", (e) => {
    if (e.key === "Enter") $("unlock").click();
  });

  /* ── telemetry ── */
  function renderStats(s) {
    $("k-rev").textContent = s.settled_volume_usdt + " USDT";
    $("k-rev-s").textContent = s.settled_volume_micro.toLocaleString("en-US") + " micro-USDT received";
    $("k-settled").textContent = String(s.settled_orders);
    $("k-active").textContent = String(s.pending_orders + s.in_flight_orders);
    $("k-active-s").textContent = s.pending_orders + " pending · " + s.in_flight_orders + " in-flight";
    $("k-products").textContent = String(s.active_products);
    const sc = s.scanner;
    const h = $("s-health");
    h.textContent = sc.health;
    h.className = "health " + sc.health.toLowerCase();
    $("s-cursor").textContent = sc.cursor === null ? "—" : sc.cursor.toLocaleString("en-US");
    $("s-tip").textContent = sc.tip_block === null ? "—" : sc.tip_block.toLocaleString("en-US");
    $("s-lag").textContent = sc.lag_blocks === null ? "—" : String(sc.lag_blocks);
    $("s-age").textContent = sc.age_secs === null
      ? "no heartbeat yet"
      : "heartbeat " + sc.age_secs + " s ago (stale after 60 s)";
  }

  /* ── products ── */
  function renderProducts(rows) {
    const host = $("p-list");
    host.textContent = "";
    const t = document.createElement("table");
    const thead = document.createElement("thead");
    thead.innerHTML = "<tr><th>title</th><th>slug</th><th>price</th><th>r2 key</th></tr>";
    const tbody = document.createElement("tbody");
    for (const p of rows) {
      const tr = document.createElement("tr");
      const c1 = document.createElement("td"); c1.textContent = p.title;
      const c2 = document.createElement("td"); c2.textContent = p.slug;
      const c3 = document.createElement("td"); c3.textContent = p.price_usdt_display + " USDT";
      const c4 = document.createElement("td"); c4.className = "mono"; c4.textContent = p.r2_key;
      tr.append(c1, c2, c3, c4);
      tbody.appendChild(tr);
    }
    t.append(thead, tbody);
    host.appendChild(t);
  }

  $("p-create").addEventListener("click", async () => {
    $("p-err").hidden = true;
    const body = {
      title: $("p-title").value.trim(),
      slug: $("p-slug").value.trim(),
      price_usdt: $("p-price").value.trim(),
      r2_key: $("p-key").value.trim(),
    };
    const { status, json } = await api("POST", "/api/admin/products", body);
    if (status !== 200) {
      $("p-err").textContent = json && json.detail
        ? json.detail
        : "creation failed (HTTP " + status + ")";
      $("p-err").hidden = false;
      return;
    }
    $("p-title").value = $("p-slug").value = $("p-price").value = $("p-key").value = "";
    refreshAll();
  });

  /* ── order stream ── */
  function renderOrders(rows) {
    const tbody = $("order-rows");
    tbody.textContent = "";
    if (!rows.length) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 6; td.className = "dim"; td.textContent = "no orders yet";
      tr.appendChild(td); tbody.appendChild(tr);
      return;
    }
    for (const o of rows) {
      const tr = document.createElement("tr");
      const id = document.createElement("td");
      id.className = "mono"; id.textContent = short(o.id); id.title = o.id;
      const st = document.createElement("td");
      const pill = document.createElement("span");
      pill.className = "pill " + o.status; pill.textContent = o.status;
      st.appendChild(pill);
      const exp = document.createElement("td");
      exp.className = "mono"; exp.textContent = fmtMicro(o.expected_amount);
      const paid = document.createElement("td");
      paid.className = "mono";
      paid.textContent = o.paid_amount === null ? "—" : fmtMicro(o.paid_amount);
      const tx = document.createElement("td");
      if (o.tx_hash) {
        const a = document.createElement("a");
        a.href = "https://basescan.org/tx/" + o.tx_hash;
        a.target = "_blank"; a.rel = "noopener";
        a.textContent = o.tx_hash.slice(0, 10) + "…"; a.title = o.tx_hash;
        tx.appendChild(a);
      } else { tx.className = "dim"; tx.textContent = "—"; }
      const at = document.createElement("td");
      at.className = "mono"; at.textContent = when(o.created_at);
      tr.append(id, st, exp, paid, tx, at);
      tbody.appendChild(tr);
    }
  }

  /* ── treasury (read-only, zero hot-key) ── */
  function renderTreasury(t) {
    $("t-balance").textContent = t.balance_usdt + " USDT";
    $("t-micro").textContent = t.balance_raw_micro.toLocaleString("en-US") + " micro-USDT on-chain";
    $("t-addr").textContent = t.deposit_address;
    $("t-link").href = "https://basescan.org/address/" + t.deposit_address;
    $("t-when").textContent = "queried " + when(t.queried_at) + " · chain " + t.chain_id;
  }

  function treasuryDown(res) {
    $("t-balance").textContent = "—";
    $("t-micro").textContent = res.status === 503
      ? "chain endpoints not configured for the api process"
      : "balanceOf unreachable (HTTP " + res.status + ")";
  }

  async function refreshAll() {
    const [stats, orders, products, treasury] = await Promise.all([
      api("GET", "/api/admin/stats"),
      api("GET", "/api/admin/orders"),
      api("GET", "/api/admin/products"),
      api("GET", "/api/admin/treasury"),
    ]);
    if (stats.status === 401 || orders.status === 401) {
      // key revoked mid-session — relock
      sessionStorage.removeItem(KEY_STORE);
      $("deck").hidden = true;
      $("gate").hidden = false;
      $("session-note").textContent = "locked";
      if (deckTimer) { clearInterval(deckTimer); deckTimer = null; }
      return;
    }
    if (stats.status === 200) renderStats(stats.json);
    if (orders.status === 200) renderOrders(orders.json);
    if (products.status === 200) renderProducts(products.json);
    if (treasury.status === 200) renderTreasury(treasury.json);
    else treasuryDown(treasury);
  }

  if (key) tryUnlock(true);
})();
