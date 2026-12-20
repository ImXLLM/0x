/* 0x · qr.js — Zero-dependency QR engine (Step 3 · directive 0X-EXEC-STEP-3-70PCT)
   Byte mode, versions 1-10, EC levels L/M, full 8-mask penalty search, SVG out.
   Tables and placement algorithms per ISO/IEC 18004; cross-checked against the
   MIT-licensed qrcodegen reference; PROVEN by decode round-trip, not trusted:
   scripts/qr_roundtrip.mjs + scripts/qr_decode_check.py must PASS on the SHIPPED
   (minified) file — dual decoder: OpenCV + pyzbar, byte-for-byte equality.

   THIS FILE IS THE READABLE SOURCE. The shipped `qr.js` is produced from it by
   `scripts/minify_qr.py` (deterministic, zero-npm). Decision 3A: no CDN, no
   build pipeline — the minifier is a local script, the output is committed. */
const QrPay = (() => {
  "use strict";
  /* ECC codewords per block / number of blocks, indexed [level][version-1] */
  const ECB = { L: [7, 10, 15, 20, 26, 18, 20, 24, 30, 18],
                M: [10, 16, 26, 18, 24, 16, 18, 22, 22, 26] };
  const NB  = { L: [1, 1, 1, 1, 1, 2, 2, 2, 2, 4],
                M: [1, 1, 1, 2, 2, 4, 4, 4, 5, 5] };
  const FMT = { L: 1, M: 0 }; /* format-info level field */
  /* Alignment pattern centers (version 1 has none) — v10 = [6,28,50], proven */
  const ALIGN = { 2: [6, 18], 3: [6, 22], 4: [6, 26], 5: [6, 30], 6: [6, 34],
                  7: [6, 22, 38], 8: [6, 24, 42], 9: [6, 26, 46], 10: [6, 28, 50] };

  /* GF(256), primitive polynomial 0x11D — the ISO field */
  const EXP = new Uint8Array(256), LOG = new Uint8Array(256);
  (() => { let x = 1;
    for (let i = 0; i < 255; i++) { EXP[i] = x; LOG[x] = i;
      x = (x << 1) ^ ((x & 0x80) ? 0x11D : 0); }
  })();
  const mul = (a, b) => (a === 0 || b === 0) ? 0 : EXP[(LOG[a] + LOG[b]) % 255];

  /* Reed-Solomon generator polynomial and block remainder (data codewords) */
  function rsDivisor(deg) {
    const r = new Uint8Array(deg); r[deg - 1] = 1;
    let root = 1;
    for (let i = 0; i < deg; i++) {
      for (let j = 0; j < deg; j++) { r[j] = mul(r[j], root);
        if (j + 1 < deg) r[j] ^= r[j + 1]; }
      root = mul(root, 2);
    }
    return r;
  }
  function rsRemainder(data, div) {
    const res = new Uint8Array(div.length);
    for (const b of data) {
      const f = b ^ res[0];
      res.copyWithin(0, 1); res[res.length - 1] = 0;
      for (let i = 0; i < res.length; i++) res[i] ^= mul(div[i], f);
    }
    return res;
  }

  /* Raw data-carrying modules per ISO — derived, not tabulated */
  const rawModules = (v) => {
    const n = v * 4 + 17;
    let r = n * n - 8 * 8 * 3 - 15 * 2 - 1 - (n - 16) * 2;
    if (v >= 2) { const a = Math.floor(v / 7) + 2;
      r -= (a - 1) * (a - 1) * 25 + (a - 2) * 2 * 20;
      if (v >= 7) r -= 36; }
    return r;
  };
  const totalCW = (v) => Math.floor(rawModules(v) / 8);
  const dataCW = (v, lv) => totalCW(v) - ECB[lv][v - 1] * NB[lv][v - 1];
  const headBits = (v) => (v <= 9 ? 12 : 20); /* mode 4 + char-count 8|16 */
  const countBits = (v) => (v <= 9 ? 8 : 16); /* char-count indicator alone */

  /* Smallest version / best level that fits — M preferred (scan robustness),
     L as the capacity escape hatch. Exact bit accounting, no silent truncation. */
  function choose(text) {
    const bytes = new TextEncoder().encode(text);
    for (const lv of ["M", "L"]) for (let v = 1; v <= 10; v++)
      if (8 * dataCW(v, lv) - headBits(v) >= 8 * bytes.length)
        return { lv, v, bytes };
    throw new Error("payload exceeds QR capacity (v10/L = 271 bytes)");
  }

  /* Bitstream → codewords: mode 0100, count, bytes, terminator, pads */
  function buildCodewords(bytes, v, lv) {
    const cap = dataCW(v, lv), capBits = cap * 8, bits = [];
    const push = (val, len) => {
      for (let i = len - 1; i >= 0; i--) bits.push((val >>> i) & 1); };
    push(4, 4); push(bytes.length, countBits(v));
    for (const b of bytes) push(b, 8);
    push(0, Math.min(4, capBits - bits.length));
    while (bits.length % 8 !== 0) bits.push(0);
    const cw = new Uint8Array(cap);
    for (let i = 0; i < bits.length; i += 8)
      for (let j = 0; j < 8; j++) cw[i >> 3] |= bits[i + j] << (7 - j);
    let pad = 0xEC;
    for (let i = bits.length / 8; i < cap; i++) { cw[i] = pad;
      pad = (pad === 0xEC) ? 0x11 : 0xEC; }
    /* split into blocks + RS remainder + interleaving (short blocks first) */
    const blocks = NB[lv][v - 1], eccLen = ECB[lv][v - 1], total = totalCW(v);
    const shortBlocks = blocks - total % blocks;
    const shortLen = Math.floor(total / blocks);
    const div = rsDivisor(eccLen), parts = [];
    for (let i = 0, k = 0; i < blocks; i++) {
      const datLen = shortLen - eccLen + (i < shortBlocks ? 0 : 1);
      const dat = cw.slice(k, k + datLen); k += datLen;
      const blk = new Uint8Array(shortLen + 1);
      blk.set(dat);
      blk.set(rsRemainder(dat, div), shortLen + 1 - eccLen);
      parts.push(blk);
    }
    const out = new Uint8Array(total);
    for (let i = 0, k = 0; i < parts[0].length; i++)
      for (let j = 0; j < blocks; j++)
        if (i !== shortLen - eccLen || j >= shortBlocks) out[k++] = parts[j][i];
    return out;
  }

  /* Matrix: function patterns, zigzag placement, mask search, format bits */
  function matrix(v, lv, data) {
    const n = v * 4 + 17;
    const mod = new Uint8Array(n * n), fn = new Uint8Array(n * n);
    const set = (x, y, d) => { fn[y * n + x] = 1; mod[y * n + x] = d ? 1 : 0; };
    const finder = (x, y) => {
      for (let dy = -4; dy <= 4; dy++) for (let dx = -4; dx <= 4; dx++) {
        const xx = x + dx, yy = y + dy;
        if (xx >= 0 && xx < n && yy >= 0 && yy < n) {
          const d = Math.max(Math.abs(dx), Math.abs(dy));
          set(xx, yy, d !== 2 && d !== 4);
        }
      }
    };
    const align = (x, y) => {
      for (let dy = -2; dy <= 2; dy++) for (let dx = -2; dx <= 2; dx++)
        set(x + dx, y + dy, Math.max(Math.abs(dx), Math.abs(dy)) !== 1);
    };
    const fmtBits = (msk) => {
      const d = FMT[lv] << 3 | msk;
      let rem = d;
      for (let i = 0; i < 10; i++) rem = (rem << 1) ^ ((rem >>> 9) * 0x537);
      return ((d << 10 | rem) ^ 0x5412) & 0x7FFF;
    };
    const drawFmt = (msk, put) => {
      const b = fmtBits(msk), g = (i) => (b >>> i) & 1;
      for (let i = 0; i <= 5; i++) put(8, i, g(i));
      put(8, 7, g(6)); put(8, 8, g(7)); put(7, 8, g(8));
      for (let i = 9; i < 15; i++) put(14 - i, 8, g(i));
      for (let i = 0; i < 8; i++) put(n - 1 - i, 8, g(i));
      for (let i = 8; i < 15; i++) put(8, n - 15 + i, g(i));
      put(8, n - 8, 1); /* the always-dark module */
    };
    for (let i = 0; i < n; i++) { set(6, i, i % 2 === 0); set(i, 6, i % 2 === 0); }
    finder(3, 3); finder(n - 4, 3); finder(3, n - 4);
    const P = ALIGN[v] || [];
    for (let i = 0; i < P.length; i++) for (let j = 0; j < P.length; j++)
      if (!(i === 0 && j === 0 || i === 0 && j === P.length - 1 ||
            i === P.length - 1 && j === 0)) align(P[i], P[j]);
    drawFmt(0, set); /* reserve — real bits written per mask candidate */
    if (v >= 7) {
      let rem = v;
      for (let i = 0; i < 12; i++) rem = (rem << 1) ^ ((rem >>> 11) * 0x1F25);
      const b = (v << 12 | rem) & 0x3FFFF;
      for (let i = 0; i < 18; i++) {
        const bit = (b >>> i) & 1, a = n - 11 + i % 3, c = Math.floor(i / 3);
        set(a, c, bit); set(c, a, bit);
      }
    }
    let i = 0;
    for (let right = n - 1; right >= 1; right -= 2) {
      if (right === 6) right = 5;
      for (let vert = 0; vert < n; vert++) for (let j = 0; j < 2; j++) {
        const x = right - j, up = ((right + 1) & 2) === 0;
        const y = up ? n - 1 - vert : vert;
        if (!fn[y * n + x] && i < data.length * 8) {
          mod[y * n + x] = (data[i >>> 3] >>> (7 - (i & 7))) & 1;
          i++;
        }
      }
    }
    /* full 8-mask search — the QR stays valid under ANY mask, the search
       optimizes camera readability; format bits always declare the winner */
    const maskFn = [
      (x, y) => (x + y) % 2 === 0,
      (x, y) => y % 2 === 0,
      (x, y) => x % 3 === 0,
      (x, y) => (x + y) % 3 === 0,
      (x, y) => (Math.floor(x / 3) + Math.floor(y / 2)) % 2 === 0,
      (x, y) => (x * y) % 2 + (x * y) % 3 === 0,
      (x, y) => ((x * y) % 2 + (x * y) % 3) % 2 === 0,
      (x, y) => ((x + y) % 2 + (x * y) % 3) % 2 === 0,
    ];
    const N1 = 3, N2 = 3, N3 = 40, N4 = 10;
    const addHist = (run, h) => {
      if (h[0] === 0) run += n;
      for (let k = 6; k > 0; k--) h[k] = h[k - 1];
      h[0] = run;
    };
    const countPat = (h) => {
      const x = h[1];
      const core = x > 0 && h[2] === x && h[3] === x * 3 && h[4] === x && h[5] === x;
      return (core && h[0] >= x * 4 && h[6] >= x ? 1 : 0) +
             (core && h[6] >= x * 4 && h[0] >= x ? 1 : 0);
    };
    const termCount = (color, run, h) => {
      if (color) { addHist(run, h); run = 0; }
      run += n; addHist(run, h);
      return countPat(h);
    };
    const penalty = (g) => {
      let result = 0;
      for (let axis = 0; axis < 2; axis++)
        for (let a = 0; a < n; a++) {
          let color = 0, run = 0;
          const h = [0, 0, 0, 0, 0, 0, 0];
          for (let b = 0; b < n; b++) {
            const v2 = axis === 0 ? g[a * n + b] : g[b * n + a];
            if (v2 === color) {
              run++;
              if (run === 5) result += N1; else if (run > 5) result++;
            } else {
              addHist(run, h);
              if (!color) result += countPat(h) * N3;
              color = v2; run = 1;
            }
          }
          result += termCount(color, run, h) * N3;
        }
      for (let y = 0; y < n - 1; y++) for (let x = 0; x < n - 1; x++) {
        const c = g[y * n + x];
        if (c === g[y * n + x + 1] && c === g[(y + 1) * n + x] &&
            c === g[(y + 1) * n + x + 1]) result += N2;
      }
      let dark = 0;
      for (let k = 0; k < g.length; k++) dark += g[k];
      const t = n * n;
      const k = Math.floor((Math.abs(dark * 20 - t * 10) + t - 1) / t) - 1;
      return result + k * N4;
    };
    let best = null, bestScore = Infinity;
    for (let m = 0; m < 8; m++) {
      const g = mod.slice(), f = maskFn[m];
      for (let y = 0; y < n; y++) for (let x = 0; x < n; x++)
        if (!fn[y * n + x] && f(x, y)) g[y * n + x] ^= 1;
      drawFmt(m, (x, y, d) => { g[y * n + x] = d ? 1 : 0; });
      const s = penalty(g);
      if (s < bestScore) { bestScore = s; best = g; }
    }
    return { size: n, modules: best };
  }

  function encode(text) {
    const { lv, v, bytes } = choose(text);
    return matrix(v, lv, buildCodewords(bytes, v, lv));
  }

  /* SVG string — white ground, black modules, crisp edges; quiet zone 4 */
  function svg(src, quiet = 4) {
    const m = (typeof src === "string") ? encode(src) : src;
    const n = m.size, z = n + quiet * 2;
    let d = "";
    for (let y = 0; y < n; y++) for (let x = 0; x < n; x++)
      if (m.modules[y * n + x]) d += "M" + (x + quiet) + "," + (y + quiet) + "h1v1h-1z";
    return '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ' + z + " " + z +
      '" shape-rendering="crispEdges" role="img" aria-label="Payment QR code">' +
      '<rect width="' + z + '" height="' + z + '" fill="#ffffff"/>' +
      '<path d="' + d + '" fill="#000000"/></svg>';
  }

  function render(el, text) { el.innerHTML = svg(text); }

  return { encode, svg, render };
})();
globalThis.QrPay = QrPay;
if (typeof module !== "undefined" && module.exports) module.exports = QrPay;
