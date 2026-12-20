/* 0x · app.js — guest storefront logic (Step 3 · directive 0X-EXEC-STEP-3-70PCT).
   Doctrine: zero hardcoded TTL — every countdown derives from the server's
   `expires_at`; clock skew is measured against the response `Date` header.
   2A: smart polling every 3 s on GET /api/orders/{id}, stopped on terminal
   states. 3A: QR via QrPay, EIP-681 payload. CSP-clean: no eval, no inline. */
"use strict";
(() => {
  const $ = (id) => document.getElementById(id);
  const TERMINAL = new Set(["SETTLED", "DISPATCHED", "EXPIRED"]);
  const STAGES = ["PENDING", "DETECTED", "CONFIRMING", "SETTLED", "DISPATCHED"];

  /* Canonical Base USDT — pinned in Step 2 (store_money::evm, proven against
     the Uniswap chain-8453 token list). NOT the USDC contract. */
  const USDT_CONTRACT = "0xfde4C96c8593536E31F229EA8f37b2ADa2699bb2";
  const CHAIN_ID = 8453;

  let order = null;        // last order snapshot from the server
  let session = null;      // capability token
  let skew = 0;            // server-clock minus client-clock (seconds)
  let pollTimer = null;
  let tickTimer = null;

  const now = () => Math.floor(Date.now() / 1000) + skew;

  function noteSkew(res) {
    const d = res.headers.get("date");
    if (d) {
      const s = Math.floor(Date.parse(d) / 1000);
      if (Number.isFinite(s)) skew = s - Math.floor(Date.now() / 1000);
    }
  }

  async function api(method, path, body) {
    const res = await fetch(path, {
      method,
      headers: body ? { "content-type": "application/json" } : {},
      body: body ? JSON.stringify(body) : undefined,
    });
    noteSkew(res);
    const json = await res.json().catch(() => null);
    return { status: res.status, json };
  }

  /* ── catalog ── */
  async function loadProducts() {
    const { status, json } = await api("GET", "/api/products");
    const host = $("products");
    host.textContent = "";
    if (status !== 200 || !Array.isArray(json) || json.length === 0) {
      const c = document.createElement("div");
      c.className = "card";
      c.textContent = status === 200
        ? "The catalog is empty — the founder has not registered products yet."
        : "Catalog unavailable (api " + status + ").";
      host.appendChild(c);
      return;
    }
    for (const p of json) {
      const c = document.createElement("article");
      c.className = "card";
      const t = document.createElement("div");
      t.className = "title"; t.textContent = p.title;
      const pr = document.createElement("div");
      pr.className = "price";
      pr.textContent = p.price_usdt_display + " ";
      const u = document.createElement("small"); u.textContent = "USDT";
      pr.appendChild(u);
      const k = document.createElement("div");
      k.className = "kit"; k.textContent = "instant delivery · presigned R2 · Base USDT";
      const b = document.createElement("button");
      b.className = "btn"; b.textContent = "Buy now";
      b.addEventListener("click", () => openCheckout(p));
      c.append(t, pr, k, b);
      host.appendChild(c);
    }
  }

  /* ── checkout flow ── */
  function openCheckout(p) {
    $("co-title").textContent = p.title;
    $("co-sub").textContent =
      p.price_usdt_display + " USDT — you will get a unique floating-cent amount to send.";
    $("email").value = "";
    $("co-err").hidden = true;
    $("view-checkout").hidden = false;
    $("view-pay").hidden = true;
    $("overlay").hidden = false;
    $("create").onclick = () => createOrder(p);
  }

  async function createOrder(p) {
    const email = $("email").value.trim();
    $("create").disabled = true;
    const { status, json } = await api("POST", "/api/orders",
      email ? { slug: p.slug, email } : { slug: p.slug });
    $("create").disabled = false;
    if (status !== 200 || !json) {
      $("co-err").textContent = json && json.detail
        ? json.detail
        : "order creation failed (api " + status + ")";
      $("co-err").hidden = false;
      return;
    }
    session = json.session_token;
    sessionStorage.setItem("0x:last-order", JSON.stringify({
      id: json.order_id, session,
    }));
    enterPayView(json);
    startPolling();
  }

  function enterPayView(o) {
    order = o;
    $("view-checkout").hidden = true;
    $("view-pay").hidden = false;
    $("amt").textContent = o.expected_amount_usdt;
    $("micro").textContent = o.expected_amount.toLocaleString("en-US") + " micro-USDT (1e-6) — this exact value IS your order's on-chain identity";
    $("addr").textContent = o.deposit_address;
    $("dl-box").hidden = true;
    setHint("waiting for your transfer…", "busy");
    drawQr("eip");
    renderStage(o.status);
    tick();
  }

  function eip681() {
    return "ethereum:" + USDT_CONTRACT + "@" + CHAIN_ID +
      "/transfer?address=" + order.deposit_address +
      "&uint256=" + order.expected_amount;
  }

  function drawQr(mode) {
    $("qr-eip").classList.toggle("on", mode === "eip");
    $("qr-raw").classList.toggle("on", mode !== "eip");
    try {
      QrPay.render($("qr"), mode === "eip" ? eip681() : order.deposit_address);
    } catch (e) {
      $("qr").textContent = "QR unavailable: " + e.message;
    }
  }

  function setHint(text, cls) {
    const h = $("hint");
    h.textContent = text;
    h.className = "state" + (cls ? " " + cls : "");
  }

  function renderStage(status) {
    const idx = STAGES.indexOf(status);
    const bars = $("ladder").children, labels = $("ladder-labels").children;
    for (let i = 0; i < 5; i++) {
      bars[i].className = idx > i ? "done" : (idx === i ? "now" : "");
      labels[i].className = idx > i ? "done" : (idx === i ? "now" : "");
    }
    if (status === "SETTLED" || status === "DISPATCHED") {
      setHint(status === "SETTLED"
        ? "Payment settled on-chain — delivery unlocked."
        : "Delivered. Your download is live.", "good");
    } else if (status === "EXPIRED") {
      setHint("Payment window expired. Create a new order to retry.", "bad");
    } else if (status === "DETECTED") {
      setHint("Transfer seen on-chain — waiting for confirmations…", "busy");
    } else if (status === "CONFIRMING") {
      setHint("Confirmations in progress…", "busy");
    }
  }

  /* ── countdown — server truth only (expires_at), skew-corrected ── */
  function tick() {
    if (!order) return;
    const total = Math.max(1, order.expires_at - order.created_at);
    const remaining = Math.max(0, order.expires_at - now());
    const m = Math.floor(remaining / 60), s = remaining % 60;
    const clock = $("clock");
    clock.textContent = String(m).padStart(2, "0") + ":" + String(s).padStart(2, "0");
    clock.classList.toggle("low", remaining <= 60);
    $("fill").style.width = (remaining / total * 100).toFixed(2) + "%";
  }

  /* ── 3 s smart polling — stops on terminal states (decision 2A) ── */
  async function pollOnce() {
    const { status, json } = await api("GET",
      "/api/orders/" + encodeURIComponent(order.order_id) +
      "?session=" + encodeURIComponent(session));
    if (status !== 200 || !json) return;
    order = json;
    renderStage(json.status);
    if (json.status === "SETTLED" || json.status === "DISPATCHED") {
      $("dl-box").hidden = false;
      $("dl").href = json.download_url || "#";
      stopPolling();
    } else if (json.status === "EXPIRED") {
      stopPolling();
    }
  }

  function startPolling() {
    stopPolling();
    pollOnce();
    pollTimer = setInterval(pollOnce, 3000);
    tickTimer = setInterval(tick, 1000);
  }
  function stopPolling() {
    if (pollTimer) { clearInterval(pollTimer); pollTimer = null; }
    if (tickTimer) { clearInterval(tickTimer); tickTimer = null; }
  }

  /* ── wire-up ── */
  $("close").addEventListener("click", () => {
    $("overlay").hidden = true;
    if (order && TERMINAL.has(order.status)) sessionStorage.removeItem("0x:last-order");
  });
  $("copy").addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(order.deposit_address);
      $("copy").textContent = "copied ✓";
      setTimeout(() => { $("copy").textContent = "copy"; }, 1600);
    } catch (_) { /* clipboard unavailable */ }
  });
  $("qr-eip").addEventListener("click", () => drawQr("eip"));
  $("qr-raw").addEventListener("click", () => drawQr("raw"));
  $("mint").addEventListener("click", () => { if (order) pollOnce(); });

  /* resume an unfinished order from this tab */
  const saved = sessionStorage.getItem("0x:last-order");
  if (saved) {
    try {
      const { id, session: s } = JSON.parse(saved);
      session = s;
      api("GET", "/api/orders/" + encodeURIComponent(id) + "?session=" + encodeURIComponent(s))
        .then(({ status, json }) => {
          if (status === 200 && json && !TERMINAL.has(json.status)) {
            enterPayView(json);
            startPolling();
          } else {
            sessionStorage.removeItem("0x:last-order");
          }
        });
    } catch (_) { sessionStorage.removeItem("0x:last-order"); }
  }

  loadProducts();
})();
