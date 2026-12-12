#!/usr/bin/env node
// Generates the README media in docs/images/.
//
//   node render.mjs hero  <outdir>   # 225 SVG frames (15 s at 15 fps)
//   node render.mjs stills <outdir>  # one SVG per still
//
// Frames are rasterised with `rsvg-convert -w 1760` and encoded by ffmpeg; see
// docs/images/README.md for the exact pipeline. No dependencies beyond Node.
// The glyphs are text: any CJK+mono font pair works, the defaults are the ones
// the checked-in assets were made with.
import fs from "node:fs";
import path from "node:path";

const UI = "Microsoft YaHei", MONO = "Consolas";
const esc = (s) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
const T = (x, y, s, o = {}) =>
  `<text x="${x}" y="${y}" font-family="${o.family || UI}" font-size="${o.size || 12}" ` +
  `font-weight="${o.weight || "normal"}" fill="${o.fill || "#1F2329"}" ` +
  `text-anchor="${o.anchor || "start"}" opacity="${o.opacity ?? 1}">${esc(s)}</text>`;
const C = (x, y, r, fill, op = 1) => `<circle cx="${x}" cy="${y}" r="${r}" fill="${fill}" opacity="${op}"/>`;
const CK = (x, y, s, color = "#12B76A") =>
  `<path d="M${x} ${y + s * 0.5} l${s * 0.28} ${s * 0.3} l${s * 0.46} ${-s * 0.56}" fill="none" stroke="${color}" ` +
  `stroke-width="${s * 0.17}" stroke-linecap="round" stroke-linejoin="round"/>`;
const clamp = (x, a = 0, b = 1) => Math.max(a, Math.min(b, x));
const seg = (t, a, b) => clamp((t - a) / (b - a));
const easeOut = (x) => 1 - Math.pow(1 - x, 3);
const easeInOut = (x) => (x < 0.5 ? 4 * x * x * x : 1 - Math.pow(-2 * x + 2, 3) / 2);
const lerp = (a, b, k) => a + (b - a) * k;
const measure = (s) => {
  let w = 0;
  for (const ch of s) w += /[\u4e00-\u9fff，。（）：]/.test(ch) ? 12.5 : 6.9;
  return w;
};

const W = 880, H = 560;
const bg = (w, h) => `<defs>
  <linearGradient id="bg" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#F7F9FC"/><stop offset="1" stop-color="#E8EEF6"/></linearGradient>
  <filter id="soft" x="-40%" y="-40%" width="180%" height="180%"><feGaussianBlur stdDeviation="8"/></filter>
</defs><rect width="${w}" height="${h}" fill="url(#bg)"/><circle cx="${w * 0.82}" cy="${h * 0.08}" r="210" fill="#DCE7FF" opacity="0.5"/><circle cx="${w * 0.1}" cy="${h * 0.98}" r="200" fill="#E3F5EC" opacity="0.55"/>`;

// ---------------------------------------------------------------- hero
const FILE = "money.py";
const TEST_CMD = "python -m unittest -v";
const PROMPT = `修 ${FILE} 的 yuan() 补零，记得跑测试`;
const TOOLS = [`read ${FILE}`, `edit ${FILE}`, `shell ${TEST_CMD}`];
// the hunk the whole set shows; +A −D is counted from it, never typed
const DIFF = [
  ["4", " def yuan(cents: int) -> str:", "ctx"],
  ["5", '-    return f"¥{cents / 100}"', "del"],
  ["5", '+    sign = "-" if cents < 0 else ""', "add"],
  ["6", "+    cents = abs(cents)", "add"],
  ["7", '+    return f"{sign}¥{cents // 100}.{cents % 100:02d}"', "add"],
];
const ADDS = DIFF.filter((r) => r[2] === "add").length;
const DELS = DIFF.filter((r) => r[2] === "del").length;
const ANSWER = [
  "已修好，测试全过。",
  "浮点除法丢了尾零，改用整数除法和取模补零，3 个用例通过。",
];
const REASON = "先看 yuan() 的实现，再改，最后跑测试。";
const T_REASON = [2.9, 3.9];
const DUR = 15.0, FPS = 15;
const T_IN = [0, 0.6], T_TYPE = [0.7, 2.55], T_SEND = [2.6, 2.85], T_CARD = [2.85, 3.1];
const T_TOOL = [3.05, 3.6];
// the shell chip lands only once the permission is granted
const toolAt = (i) => (i === 2 ? T_OK[1] + 0.35 : T_TOOL[i]);
const T_PERM = [4.1, 4.45];     // permission card revealed
const T_CURSOR = [5.3, 6.85];   // pointer travel
const T_CLICK = 6.95;
const T_OK = [7.1, 7.35];       // allowed
const T_TEST = [7.3, 8.6];      // output lines
const T_ANS = [8.4, 11.2];      // answer streams
const T_DONE = 11.35;

function permCard(x, y, w, h, k, ok, fade) {
  // k: 0..1 grow; ok: allowed state; fade: swallow the whole card
  const p = [];
  p.push(`<clipPath id="pc"><rect x="${x}" y="${y}" width="${w}" height="${Math.max(0, h)}" rx="10"/></clipPath>`);
  p.push(`<g opacity="${fade}" clip-path="url(#pc)">`);
  p.push(`<rect x="${x}" y="${y}" width="${w}" height="${Math.max(h, 1)}" rx="10" fill="#fff" stroke="#F0D5B0"/>`);
  p.push(`<rect x="${x}" y="${y}" width="${w}" height="3" rx="1.5" fill="#F59E0B"/>`);
  if (!ok) {
    p.push(C(x + 20, y + 24, 4, "#F59E0B"));
    p.push(T(x + 31, y + 28, "权限请求", { size: 11, weight: "bold", fill: "#B54708" }));
    p.push(T(x + w - 14, y + 28, "Shell", { size: 9.5, family: MONO, fill: "#A9AEB8", anchor: "end" }));
    p.push(T(x + 14, y + 54, "执行 Shell 命令", { size: 11.5, weight: "bold" }));
    p.push(`<rect x="${x + 14}" y="${y + 62}" width="${w - 28}" height="24" rx="5" fill="#F7F8FA"/>`);
    p.push(T(x + 22, y + 78, TEST_CMD, { size: 10, family: MONO, fill: "#3C4149" }));
    // Feishu stacks card buttons as full-width rows — same as /autoaccept's card
    ["允许一次", "始终允许", "拒绝"].forEach((label, i) => {
      const by = y + 94 + i * 30;
      const primary = i === 0;
      p.push(`<rect x="${x + 14}" y="${by}" width="${w - 28}" height="26" rx="5" fill="${primary ? "#3159E8" : "#fff"}" stroke="${primary ? "#3159E8" : i === 2 ? "#F3C6C8" : "#D7DCE5"}"/>`);
      p.push(T(x + w / 2, by + 17, label, { size: 10.5, fill: primary ? "#fff" : i === 2 ? "#D2373C" : "#3C4149", anchor: "middle" }));
    });
  } else {
    p.push(C(x + 20, y + 24, 4.5, "#12B76A"));
    p.push(T(x + 31, y + 28, "已允许一次", { size: 11, fill: "#0E7A4B" }));
    p.push(T(x + 14, y + 46, TEST_CMD, { size: 9.5, family: MONO, fill: "#8A9099" }));
  }
  p.push(`</g>`);
  return p.join("");
}

function heroFrame(t) {
  const p = [];
  const win = easeOut(seg(t, ...T_IN));
  p.push(bg(W, H));
  p.push(C(34, 45, 3.6, "#3370FF", win));
  p.push(T(44, 49, "飞书 Feishu", { size: 10.5, weight: "bold", fill: "#6B7686", opacity: win }));
  p.push(C(462, 45, 3.6, "#3FB950", win));
  p.push(T(472, 49, "OpenCode TUI", { size: 10.5, weight: "bold", fill: "#6B7686", opacity: win }));
  p.push(T(W / 2, 551, "同一个会话 · 两个客户端实时同步", { size: 11, fill: "#8A93A3", anchor: "middle", opacity: win }));

  // ---------------- Feishu ----------------
  const fx = 32, fy = 50 + lerp(12, 0, win), fw = 404, fh = 484;
  const inputY = fh - 52 - 12;
  const contentBottom = inputY - 14;
  const bodyTop = 46;

  p.push(`<g opacity="${win}" transform="translate(${fx} ${fy})">`);
  p.push(`<rect x="1" y="7" width="${fw}" height="${fh}" rx="14" fill="#0B1B3A" opacity="0.08" filter="url(#soft)"/>`);
  p.push(`<rect width="${fw}" height="${fh}" rx="14" fill="#fff" stroke="#E5E9F0"/>`);
  p.push(C(26, 24, 13, "#2FC06A"), CK(21, 18, 11, "#fff"));
  p.push(T(48, 22, "opc", { size: 12.5, weight: "bold" }), T(76, 22, "修金额补零", { size: 10.5, fill: "#8A9099" }));
  p.push(C(fw - 48, 24, 2.2, "#CDD3DB"), C(fw - 36, 24, 2.2, "#CDD3DB"), C(fw - 24, 24, 2.2, "#CDD3DB"));
  p.push(`<line x1="0" y1="46" x2="${fw}" y2="46" stroke="#F0F2F5"/>`);
  p.push(T(fw / 2, 66, "今天", { size: 9.5, fill: "#C2C8D0", anchor: "middle" }));

  // layout: bubble / turn card / permission card, bottom-anchored
  const kReas = easeOut(seg(t, T_REASON[0], T_REASON[0] + 0.18));
  const reasH = 34 * kReas;
  const kChips = TOOLS.map((_, i) => easeOut(seg(t, toolAt(i), toolAt(i) + 0.22)));
  const kDone = easeOut(seg(t, T_DONE, T_DONE + 0.25));
  const kAns = seg(t, ...T_ANS);
  const totalChars = ANSWER.join("").length;
  const ansLines = [];
  {
    let idx = Math.floor(kAns * totalChars);
    for (const line of ANSWER) { if (idx <= 0) break; ansLines.push(line.slice(0, idx)); idx -= line.length; }
  }
  const ansH = ansLines.length ? ansLines.length * 14 + 6 : 0;
  const chipH = 26 * kChips.reduce((a, b) => a + b, 0);
  const cardH = 52 + reasH + chipH + ansH + 32 * kDone + 18;

  const permShown = seg(t, T_PERM[0], T_PERM[0] + 0.01) > 0;
  const permOk = t >= T_OK[0];
  const permH = permOk
    ? lerp(118, 32, easeOut(seg(t, ...T_OK)))
    : 188 * easeOut(seg(t, ...T_PERM));
  const permY = contentBottom - permH;
  const cardY = permY - (permShown ? 10 : 0) - cardH;
  const by = cardY - 44;

  p.push(`<clipPath id="body"><rect x="0" y="${bodyTop}" width="${fw}" height="${inputY - bodyTop}"/></clipPath>`);
  p.push(`<g clip-path="url(#body)">`);
  // bubble
  const sent = easeOut(seg(t, ...T_SEND));
  if (sent > 0) {
    p.push(`<g opacity="${sent}">`);
    p.push(`<rect x="${fw - 16 - 336}" y="${by}" width="336" height="36" rx="10" fill="#E4ECFF"/>`);
    p.push(T(fw - 16 - 336 + 13, by + 23, PROMPT, { size: 12.5, fill: "#22315C" }));
    p.push(`</g>`);
  }
  // turn card
  const cardIn = easeOut(seg(t, ...T_CARD));
  if (cardIn > 0) {
    p.push(`<g opacity="${cardIn}">`);
    p.push(`<rect x="${16 + 1}" y="${cardY + 5}" width="${fw - 32}" height="${cardH}" rx="11" fill="#0B1B3A" opacity="0.05" filter="url(#soft)"/>`);
    p.push(`<rect x="16" y="${cardY}" width="${fw - 32}" height="${cardH}" rx="11" fill="#fff" stroke="#E9EBF0"/>`);
    const cx = 16, cw = fw - 32;
    const pulse = 0.55 + 0.45 * Math.abs(Math.sin(t * 3.4));
    if (kDone < 1) {
      p.push(C(cx + 18, cardY + 18, 4.6, `rgba(245,158,11,${pulse})`));
      p.push(T(cx + 29, cardY + 22, t < 3.05 ? "思考中…" : "工具调用", { size: 11.5, fill: "#8A6D1F" }));
    } else {
      p.push(C(cx + 18, cardY + 18, 4.6, "#12B76A"));
      p.push(T(cx + 29, cardY + 22, "完成", { size: 11.5, fill: "#0E7A4B" }));
    }
    if (kReas > 0) {
      p.push(`<g opacity="${kReas}">`);
      p.push(T(cx + 12, cardY + 44, "推理过程", { size: 10, fill: "#8A9099" }));
      p.push(T(cx + 66, cardY + 44, "· 4s", { size: 9.5, family: MONO, fill: "#A9AEB8" }));
      const kr = seg(t, ...T_REASON);
      p.push(T(cx + 12, cardY + 60, REASON.slice(0, Math.floor(kr * REASON.length)), { size: 10, fill: "#5B6169" }));
      p.push(`</g>`);
    }
    TOOLS.forEach((label, i) => {
      // the shell chip lands only after the permission is granted
      const at = toolAt(i);
      const k = easeOut(seg(t, at, at + 0.22));
      if (k <= 0) return;
      const y = cardY + 38 + reasH + i * 24;
      const flash = 1 - seg(t, at + 0.24, at + 0.75);
      p.push(`<g opacity="${k}" transform="translate(${(1 - k) * 5} 0)">`);
      p.push(`<rect x="${cx + 10}" y="${y}" width="${cw - 20}" height="21" rx="6" fill="#F7F8FA"/>`);
      if (flash > 0) p.push(`<rect x="${cx + 10}" y="${y}" width="${cw - 20}" height="21" rx="6" fill="#CFE0FF" opacity="${flash * 0.85}"/>`);
      p.push(CK(cx + 17, y + 5, 10));
      p.push(T(cx + 36, y + 14.5, label, { size: 10.5, family: MONO, fill: "#3C4149" }));
      p.push(`</g>`);
    });
    ansLines.forEach((line, i) => p.push(T(cx + 10, cardY + 38 + reasH + chipH + 12 + i * 14, line, { size: 11, fill: "#3C4149" })));
    if (kDone > 0) {
      const y = cardY + 38 + reasH + chipH + ansH + 3;
      p.push(`<g opacity="${kDone}">`);
      p.push(`<line x1="${cx + 10}" y1="${y}" x2="${cx + cw - 10}" y2="${y}" stroke="#F0F2F5"/>`);
      p.push(T(cx + 10, y + 17, "1 个文件", { size: 11, fill: "#3C4149" }));
      p.push(T(cx + 60, y + 17, "+" + ADDS, { size: 11, fill: "#12B76A", weight: "bold" }));
      p.push(T(cx + 77, y + 17, "−" + DELS, { size: 11, fill: "#E5484D", weight: "bold" }));
      const pulse2 = 0.5 + 0.5 * Math.sin(Math.max(0, t - T_DONE - 0.4) * 2.6);
      p.push(`<rect x="${cx + cw - 108}" y="${y + 2}" width="98" height="19" rx="6" fill="${t > T_DONE + 1.5 ? "#EEF4FF" : "#fff"}" stroke="#D7DCE5"/>`);
      p.push(T(cx + cw - 59, y + 16, "查看完整变化", { size: 10, fill: "#3C4149", anchor: "middle" }));
      p.push(`</g>`);
    }
    // footer
    const fy2 = cardY + cardH - 7;
    p.push(`<line x1="${cx + 10}" y1="${fy2 - 11}" x2="${cx + cw - 10}" y2="${fy2 - 11}" stroke="#F2F4F7"/>`);
    p.push(`<path d="M${cx + 10} ${fy2 - 7} h6 l2 2 h6 v6.5 a1.5 1.5 0 0 1 -1.5 1.5 h-11 a1.5 1.5 0 0 1 -1.5 -1.5 z" fill="#C9A227" opacity="0.85"/>`);
    p.push(T(cx + 28, fy2, "demo · main", { size: 9.5, fill: "#7C8798" }));
    p.push(T(cx + 96, fy2, "opencode-go/deepseek-v4.1-flash", { size: 9.5, fill: "#7C8798" }));
    p.push(T(cx + cw - 10, fy2, "上下文 14k/1.0M (1%)", { size: 9.5, fill: "#7C8798", anchor: "end" }));
    p.push(`</g>`);
  }
  // permission card
  if (permShown) {
    p.push(permCard(16, permY, fw - 32, permH, 1, permOk, cardIn));
  }
  p.push(`</g>`);

  // input
  p.push(`<rect x="10" y="${inputY}" width="${fw - 20}" height="38" rx="9" fill="#F4F5F7"/>`);
  const typed = Math.floor(clamp(seg(t, ...T_TYPE)) * PROMPT.length + 0.0001);
  const ts = sent > 0 ? "" : PROMPT.slice(0, typed);
  if (ts) p.push(T(21, inputY + 24, ts, { size: 12.5 }));
  else if (sent === 0) p.push(T(21, inputY + 24, "Message opc", { size: 12.5, fill: "#A6ACB6" }));
  if (t >= 0.5 && t < T_SEND[0] && Math.floor(t * 6) % 2 === 0) {
    p.push(`<rect x="${21 + measure(ts)}" y="${inputY + 12}" width="1.5" height="15" fill="#3159E8"/>`);
  }

  // pointer + ripple over the 允许 button
  if (permShown && t >= T_CURSOR[0] && t < T_OK[0] + 0.3) {
    const bw = (fw - 32 - 28 - 16) / 3;
    const bx = 16 + 14 + bw / 2, byy = permY + 88 + 10;
    const k = easeInOut(seg(t, ...T_CURSOR));
    const px = lerp(fw * 0.62, bx + 2, k), py = lerp(contentBottom - 40, byy + 2, k);
    p.push(`<path d="M${px} ${py} l0 15 l3.6 -3.4 l2.6 6 l3.4 -1.5 l-2.6 -5.9 l4.8 0 z" fill="#1F2329" stroke="#fff" stroke-width="1.2"/>`);
    if (t >= T_CLICK) {
      const r = 4 + 18 * seg(t, T_CLICK, T_CLICK + 0.35);
      p.push(C(bx, byy, r, "none") + `<circle cx="${bx}" cy="${byy}" r="${r}" fill="none" stroke="#3159E8" stroke-width="2" opacity="${1 - seg(t, T_CLICK, T_CLICK + 0.35)}"/>`);
    }
  }
  p.push(`</g>`);

  // ---------------- TUI ----------------
  const tx = 460, ty = 50 + lerp(12, 0, win), tw = 388, th = 484;
  p.push(`<g opacity="${win}" transform="translate(${tx} ${ty})">`);
  p.push(`<rect x="1" y="7" width="${tw}" height="${th}" rx="12" fill="#0B1B3A" opacity="0.16" filter="url(#soft)"/>`);
  p.push(`<rect width="${tw}" height="${th}" rx="12" fill="#1A1C21"/>`);
  p.push(`<path d="M0 26 h${tw} v-14 a12 12 0 0 0 -12 -12 h-${tw - 24} a12 12 0 0 0 -12 12 z" fill="#23262D"/>`);
  p.push(C(14, 13, 3.2, "#FF5F57"), C(26, 13, 3.2, "#FEBC2E"), C(38, 13, 3.2, "#28C840"));
  p.push(T(tw / 2, 17, "opencode  ·  ~/demo", { size: 9.5, family: MONO, fill: "#8B909A", anchor: "middle" }));

  const X = 14;
  let y = 50;
  if (sent > 0) {
    p.push(`<rect x="8" y="${y - 14}" width="${tw - 16}" height="22" rx="4" fill="#2A2E36"/>`);
    p.push(T(X, y, "❯ " + PROMPT, { size: 10.5, family: MONO, fill: "#E6E8EC" }));
    y += 28;
  }
  if (t >= T_REASON[0]) {
    const kr = seg(t, ...T_REASON);
    p.push(T(X, y, "· thinking · " + REASON.slice(0, Math.floor(kr * REASON.length)), { size: 9.5, family: MONO, fill: "#6E7681" }));
    y += 16;
  }
  if (t >= T_TOOL[0]) {
    const shown = TOOLS.filter((_, i) => t >= toolAt(i)).length;
    p.push(T(X, y, `+ ${shown} commands · 1 edit · 1 read`, { size: 9.5, family: MONO, fill: "#6E7681" }));
    y += 20;
  }
  TOOLS.forEach((label, i) => {
    const at = toolAt(i);
    if (t < at) return;
    const flash = 1 - seg(t, at + 0.24, at + 0.75);
    if (flash > 0) p.push(`<rect x="8" y="${y - 13}" width="${tw - 16}" height="18" rx="4" fill="#2F6FEB" opacity="${flash * 0.35}"/>`);
    p.push(C(X + 4, y - 3.5, 3, "#3FB950"));
    p.push(T(X + 15, y, label, { size: 10, family: MONO, fill: "#C9D1D9" }));
    y += 15;
    if (i === 1) {
      DIFF.forEach(([n, row, kind]) => {
        const ink = kind === "add" ? "#7EE787" : kind === "del" ? "#F2777A" : "#8B949E";
        p.push(T(X + 15, y, `${n} ${row}`, { size: 9.5, family: MONO, fill: ink }));
        y += 13;
      });
    }
    if (i === 2) {
      const lines = ["Ran 3 tests in 0.004s", "OK"];
      lines.forEach((s, j) => {
        const at2 = T_TEST[0] + j * 0.25;
        if (t >= at2) p.push(T(X + 15, y + j * 13, s, { size: 9.5, family: MONO, fill: j ? "#7EE787" : "#6E7681" }));
      });
      y += 26;
    }
    y += 3;
  });
  if (kAns > 0) {
    let idx = Math.floor(kAns * totalChars);
    y += 6;
    for (const line of ANSWER) {
      if (idx <= 0) break;
      p.push(T(X, y, line.slice(0, idx), { size: 10, family: MONO, fill: "#E6E8EC" }));
      idx -= line.length;
      y += 15;
    }
    if (kAns >= 1) p.push(T(X, y + 2, "Build · DeepSeek V4.1 Flash 1017 · 19.5s · 143 tok/s", { size: 9, family: MONO, fill: "#6E7681" }));
  }
  const bx2 = 10, by2 = th - 46, bw2 = tw - 20;
  p.push(`<rect x="${bx2}" y="${by2}" width="${bw2}" height="34" rx="6" fill="#20232A" stroke="#333842"/>`);
  p.push(T(bx2 + 10, by2 + 21, ">", { size: 11, family: MONO, fill: "#7C8798" }));
  if (Math.floor(t * 2) % 2 === 0) p.push(`<rect x="${bx2 + 22}" y="${by2 + 10}" width="1.4" height="14" fill="#9AA4B2"/>`);
  p.push(T(bx2 + bw2 - 8, by2 + 21, "ctrl+p commands", { size: 8.5, family: MONO, fill: "#5A6270", anchor: "end" }));
  p.push(T(X, by2 - 8, "Build · DeepSeek V4.1 Flash 1017", { size: 8.5, family: MONO, fill: "#5A6270" }));
  p.push(`</g>`);

  return `<svg xmlns="http://www.w3.org/2000/svg" width="${W}" height="${H}" viewBox="0 0 ${W} ${H}">${p.join("")}</svg>`;
}

function writeHero(dir) {
  fs.mkdirSync(dir, { recursive: true });
  // Refuse to mix a new render into an old one: the documented ffmpeg step
  // globs f%03d.png, so a stale tail would lengthen the GIF. Deleting files is
  // not an option — a hand-authored f001.svg in the same directory is not ours
  // to remove — so the caller gets a fresh directory instead (see README).
  const stale = fs.readdirSync(dir).filter((f) => /^f\d{3}\.svg$/.test(f));
  if (stale.length) {
    throw new Error(
      `${dir} already holds ${stale.length} frame files; render into an empty ` +
        `directory (mktemp -d).`,
    );
  }
  const n = Math.round(DUR * FPS);
  for (let i = 0; i < n; i++) fs.writeFileSync(path.join(dir, `f${String(i).padStart(3, "0")}.svg`), heroFrame(i / FPS));
  console.log(`hero: ${n} frames -> ${dir}`);
}

// ---------------------------------------------------------------- stills
const stillWin = (x, y, w, h, r = 14) =>
  `<rect x="${x + 1}" y="${y + 7}" width="${w}" height="${h}" rx="${r}" fill="#0B1B3A" opacity="0.08" filter="url(#soft)"/>` +
  `<rect x="${x}" y="${y}" width="${w}" height="${h}" rx="${r}" fill="#fff" stroke="#E5E9F0"/>`;
const stillHeader = (x, y, w, name = "修金额补零") =>
  C(x + 26, y + 24, 13, "#2FC06A") +
  `<path d="M${x + 21} ${y + 24} l3.4 3.4 l5.4 -6.4" fill="none" stroke="#fff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>` +
  T(x + 48, y + 22, "opc", { size: 12.5, weight: "bold" }) +
  T(x + 76, y + 22, name, { size: 10.5, fill: "#8A9099" }) +
  C(x + w - 48, y + 24, 2.2, "#CDD3DB") + C(x + w - 36, y + 24, 2.2, "#CDD3DB") + C(x + w - 24, y + 24, 2.2, "#CDD3DB") +
  `<line x1="${x}" y1="${y + 46}" x2="${x + w}" y2="${y + 46}" stroke="#F0F2F5"/>`;
const footerLine = (x, y, w, ctx = "12k") =>
  `<line x1="${x + 12}" y1="${y - 14}" x2="${x + w - 12}" y2="${y - 14}" stroke="#F2F4F7"/>` +
  `<path d="M${x + 12} ${y - 8} h7 l2.4 2.4 h7 v7.2 a1.6 1.6 0 0 1 -1.6 1.6 h-13 a1.6 1.6 0 0 1 -1.6 -1.6 z" fill="#C9A227" opacity="0.85"/>` +
  T(x + 34, y, "demo · main", { size: 9.5, fill: "#7C8798" }) +
  T(x + 108, y, "opencode-go/deepseek-v4.1-flash", { size: 9.5, fill: "#7C8798" }) +
  T(x + w - 12, y, `上下文 ${ctx}/1.0M (1%)`, { size: 9.5, fill: "#7C8798", anchor: "end" });

function stillQuestion() {
  const w = 760, h = 640, wx = 40, wy = 32, ww = 680, wh = 566;
  const p = [bg(w, h), stillWin(wx, wy, ww, wh), stillHeader(wx, wy, ww)];
  p.push(T(wx + ww / 2, wy + 66, "今天", { size: 9.5, fill: "#C2C8D0", anchor: "middle" }));
  const cx = wx + 20, cy = wy + 84, cw = ww - 40, ch = 404;
  p.push(`<rect x="${cx + 1}" y="${cy + 5}" width="${cw}" height="${ch}" rx="11" fill="#0B1B3A" opacity="0.05" filter="url(#soft)"/>`);
  p.push(`<rect x="${cx}" y="${cy}" width="${cw}" height="${ch}" rx="11" fill="#fff" stroke="#E9EBF0"/>`);
  p.push(C(cx + 20, cy + 22, 5, "#F59E0B"), T(cx + 32, cy + 27, "需要你确认", { size: 12, fill: "#8A6D1F" }));
  p.push(T(cx + 18, cy + 58, "1. 补哪些用例？", { size: 13.5, weight: "bold" }));
  p.push(T(cx + 18, cy + 82, "docstring 和测试一起补，先确认要覆盖哪几个边界。", { size: 11.5, fill: "#4A5058" }));
  p.push(T(cx + 18, cy + 99, "可以多选，也可以自己写一条。", { size: 11.5, fill: "#4A5058" }));
  [["0（整数零）", false], ["5（整数分）", true], ["负数", true], ["100（整元）", false]].forEach(([label, on], i) => {
    const y = cy + 120 + i * 38;
    p.push(`<rect x="${cx + 18}" y="${y}" width="${cw - 36}" height="32" rx="8" fill="${on ? "#EEF4FF" : "#FFF"}" stroke="${on ? "#B9CDFF" : "#E6E9EF"}"/>`);
    p.push(`<rect x="${cx + 28}" y="${y + 10}" width="12" height="12" rx="3" fill="${on ? "#3159E8" : "#FFF"}" stroke="${on ? "#3159E8" : "#C6CCD6"}"/>`);
    if (on) p.push(`<path d="M${cx + 30.5} ${y + 15.5} l2.4 2.4 l4 -4.6" fill="none" stroke="#fff" stroke-width="1.8" stroke-linecap="round"/>`);
    p.push(T(cx + 48, y + 21, label, { size: 12, fill: on ? "#22315C" : "#3C4149" }));
  });
  const answer = "再加一个 1205（两位小数）";
  const iy = cy + 120 + 4 * 38 + 6;
  p.push(`<rect x="${cx + 18}" y="${iy}" width="${cw - 36}" height="36" rx="8" fill="#F7F8FA" stroke="#B9CDFF"/>`);
  p.push(T(cx + 30, iy + 23, answer, { size: 11.5, fill: "#1F2329" }));
  p.push(T(cx + cw - 30, iy + 23, `${answer.length}/500`, { size: 10, fill: "#C2C8D0", anchor: "end" }));
  const byy = iy + 44, bw = (cw - 46) / 2;
  p.push(`<rect x="${cx + 18}" y="${byy}" width="${bw}" height="32" rx="7" fill="#FFF" stroke="#D7DCE5"/>`);
  p.push(T(cx + 18 + bw / 2, byy + 21, "自定义", { size: 11.5, fill: "#3C4149", anchor: "middle" }));
  p.push(`<rect x="${cx + 28 + bw}" y="${byy}" width="${bw}" height="32" rx="7" fill="#FFF" stroke="#F3C6C8"/>`);
  p.push(T(cx + 28 + bw + bw / 2, byy + 21, "无法回答", { size: 11.5, fill: "#D2373C", anchor: "middle" }));
  p.push(footerLine(cx, cy + ch - 16, cw));
  p.push(`<rect x="${wx + 10}" y="${wy + wh - 50}" width="${ww - 20}" height="38" rx="9" fill="#F4F5F7"/>`);
  p.push(T(wx + 21, wy + wh - 26, "Message opc", { size: 12.5, fill: "#A6ACB6" }));
  return `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">${p.join("")}</svg>`;
}

function stillPermission() {
  const w = 760, h = 350, wx = 40, wy = 30, ww = 680, wh = 292;
  const p = [bg(w, h), stillWin(wx, wy, ww, wh), stillHeader(wx, wy, ww)];
  const cx = wx + 20, cw = ww - 40, cy = wy + 70;
  p.push(`<rect x="${cx + 1}" y="${cy + 5}" width="${cw}" height="150" rx="10" fill="#0B1B3A" opacity="0.06" filter="url(#soft)"/>`);
  p.push(`<rect x="${cx}" y="${cy}" width="${cw}" height="208" rx="10" fill="#fff" stroke="#F0D5B0"/>`);
  p.push(`<rect x="${cx}" y="${cy}" width="${cw}" height="3" rx="1.5" fill="#F59E0B"/>`);
  p.push(C(cx + 20, cy + 26, 4.5, "#F59E0B"));
  p.push(T(cx + 32, cy + 30, "权限请求", { size: 12, weight: "bold", fill: "#B54708" }));
  p.push(T(cx + cw - 16, cy + 30, "Shell", { size: 10, family: MONO, fill: "#A9AEB8", anchor: "end" }));
  p.push(T(cx + 16, cy + 58, "执行 Shell 命令", { size: 12.5, weight: "bold" }));
  p.push(`<rect x="${cx + 16}" y="${cy + 68}" width="${cw - 32}" height="26" rx="5" fill="#F7F8FA"/>`);
  p.push(T(cx + 26, cy + 86, "python -m unittest -v", { size: 10.5, family: MONO, fill: "#3C4149" }));
  ["允许一次", "始终允许", "拒绝"].forEach((label, i) => {
    const by = cy + 102 + i * 34;
    const primary = i === 0;
    p.push(`<rect x="${cx + 16}" y="${by}" width="${cw - 32}" height="30" rx="6" fill="${primary ? "#3159E8" : "#fff"}" stroke="${primary ? "#3159E8" : i === 2 ? "#F3C6C8" : "#D7DCE5"}"/>`);
    p.push(T(cx + cw / 2, by + 20, label, { size: 11, fill: primary ? "#fff" : i === 2 ? "#D2373C" : "#3C4149", anchor: "middle" }));
  });
  return `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">${p.join("")}</svg>`;
}

function stillSessions() {
  const w = 760, h = 480, wx = 40, wy = 30, ww = 680, wh = 420;
  const p = [bg(w, h), stillWin(wx, wy, ww, wh), stillHeader(wx, wy, ww)];
  const sessions = [
    ["修金额补零", "demo · 刚刚", true],
    ["加 parse_yuan", "demo · 2 小时前", false],
    ["跑一遍测试", "demo · 昨天", false],
    ["读 docs/user-guide.md", "cola · 昨天", false],
  ];
  sessions.forEach(([title, sub, active], i) => {
    const y = wy + 116 + i * 62;
    p.push(`<rect x="${wx + 16}" y="${y}" width="${ww - 32}" height="52" rx="9" fill="${active ? "#EEF4FF" : "#fff"}" stroke="${active ? "#B9CDFF" : "#E9EBF0"}"/>`);
    p.push(C(wx + 36, y + 26, 6, active ? "#3159E8" : "#C6CCD6"));
    p.push(T(wx + 52, y + 22, title, { size: 12.5, weight: "bold", fill: active ? "#22315C" : "#1F2329" }));
    p.push(T(wx + 52, y + 39, sub, { size: 10.5, fill: "#8A9099" }));
    p.push(`<rect x="${wx + ww - 100}" y="${y + 13}" width="72" height="26" rx="6" fill="${active ? "#3159E8" : "#fff"}" stroke="${active ? "#3159E8" : "#D7DCE5"}"/>`);
    p.push(T(wx + ww - 64, y + 30, active ? "当前" : "接管", { size: 10.5, fill: active ? "#fff" : "#3C4149", anchor: "middle" }));
  });
  return `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">${p.join("")}</svg>`;
}

function stillDiff() {
  const w = 880, h = 340, wx = 20, wy = 20, ww = 840, wh = 300;
  const p = [bg(w, h)];
  p.push(`<rect x="${wx + 1}" y="${wy + 7}" width="${ww}" height="${wh}" rx="12" fill="#0B1B3A" opacity="0.08" filter="url(#soft)"/>`);
  p.push(`<rect x="${wx}" y="${wy}" width="${ww}" height="${wh}" rx="12" fill="#fff" stroke="#E1E5EC"/>`);
  p.push(`<rect x="${wx}" y="${wy}" width="${ww}" height="38" rx="12" fill="#F3F5F8"/>`);
  p.push(`<rect x="${wx}" y="${wy + 24}" width="${ww}" height="14" fill="#F3F5F8"/>`);
  p.push(C(wx + 16, wy + 19, 4, "#FF5F57"), C(wx + 30, wy + 19, 4, "#FEBC2E"), C(wx + 44, wy + 19, 4, "#28C840"));
  p.push(`<rect x="${wx + 66}" y="${wy + 9}" width="${ww - 100}" height="20" rx="5" fill="#fff" stroke="#E4E8EF"/>`);
  p.push(T(wx + 78, wy + 23, "diff.html — 分支 review", { size: 10, family: MONO, fill: "#8A93A3" }));
  p.push(T(wx + 28, wy + 74, "改动 review", { size: 16, weight: "bold" }));
  p.push(T(wx + 28, wy + 96, "demo · main", { size: 11, fill: "#7C8798" }));
  p.push(T(wx + 118, wy + 96, "1 个文件", { size: 11, fill: "#3C4149" }));
  p.push(T(wx + 178, wy + 96, "+" + ADDS, { size: 11, fill: "#12B76A", weight: "bold" }));
  p.push(T(wx + 198, wy + 96, "−" + DELS, { size: 11, fill: "#E5484D", weight: "bold" }));
  p.push(T(wx + 28, wy + 130, "money.py", { size: 12, family: MONO, fill: "#3159E8" }));

  DIFF.forEach(([n, s, kind], i) => {
    const y = wy + 148 + i * 22;
    p.push(`<rect x="${wx + 20}" y="${y}" width="${ww - 40}" height="22" fill="${kind === "add" ? "#E9F8EF" : kind === "del" ? "#FDECEC" : "#fff"}"/>`);
    p.push(T(wx + 24, y + 15, n, { size: 10.5, family: MONO, fill: "#B3BAC4" }));
    p.push(T(wx + 44, y + 15, s, { size: 11, family: MONO, fill: kind === "add" ? "#0E7A4B" : kind === "del" ? "#B4232A" : "#3C4149" }));
  });
  return `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">${p.join("")}</svg>`;
}

function stillCat() {
  const w = 760, h = 628, wx = 40, wy = 32, ww = 680, wh = 564;
  const p = [bg(w, h), stillWin(wx, wy, ww, wh), stillHeader(wx, wy, ww, "demo · money.py")];
  const cx = wx + 20, cy = wy + 64, cw = ww - 40, ch = 446;
  p.push(`<rect x="${cx}" y="${cy}" width="${cw}" height="${ch}" rx="11" fill="#fff" stroke="#E9EBF0"/>`);
  p.push(T(cx + 18, cy + 28, "money.py", { size: 13, weight: "bold" }));
  p.push(T(cx + 18, cy + 50, "文件: money.py", { size: 10.5, family: MONO, fill: "#7C8798" }));
  p.push(T(cx + 18, cy + 66, "大小: 261 B · 类型: 文本 (.py)", { size: 10.5, family: MONO, fill: "#7C8798" }));
  p.push(`<rect x="${cx + 14}" y="${cy + 80}" width="${cw - 28}" height="220" rx="8" fill="#FAFBFC" stroke="#EEF1F5"/>`);
  // Same file the diff hunk describes: line 5 is where the old return sat and
  // the three added lines begin.
  const code = [
    '"""Formatting amounts for receipts."""', "", "",
    "def yuan(cents: int) -> str:",
    '    sign = "-" if cents < 0 else ""',
    "    cents = abs(cents)",
    '    return f"{sign}¥{cents // 100}.{cents % 100:02d}"',
  ];
  code.forEach((line, i) => {
    const y = cy + 104 + i * 21;
    p.push(T(cx + 30, y, String(i + 1).padStart(2, " "), { size: 10, family: MONO, fill: "#C2C8D0" }));
    p.push(T(cx + 56, y, line, { size: 11, family: MONO, fill: "#3C4149" }));
  });
  // pager
  p.push(`<rect x="${cx + 14}" y="${cy + 308}" width="${cw - 28}" height="28" rx="7" fill="#FAFBFC" stroke="#EEF1F5"/>`);
  p.push(T(cx + 26, cy + 327, "‹", { size: 12, fill: "#8A9099" }));
  p.push(T(cx + cw / 2, cy + 327, "第 1 / 1 页 · " + code.length + " 行", { size: 10, family: MONO, fill: "#8A9099", anchor: "middle" }));
  p.push(T(cx + cw - 32, cy + 327, "›", { size: 12, fill: "#8A9099", anchor: "end" }));
  const by = cy + 372;
  [["渲染预览", true], ["重新读取", false], ["所在目录", false], ["发为文件", false]].forEach(([label, on], i) => {
    const x = cx + 18 + i * 104;
    p.push(`<rect x="${x}" y="${by}" width="96" height="30" rx="7" fill="${on ? "#EEF4FF" : "#fff"}" stroke="${on ? "#B9CDFF" : "#D7DCE5"}"/>`);
    p.push(T(x + 48, by + 20, label, { size: 11, fill: on ? "#22315C" : "#3C4149", anchor: "middle" }));
  });
  p.push(`<rect x="${wx + 10}" y="${wy + wh - 50}" width="${ww - 20}" height="38" rx="9" fill="#F4F5F7"/>`);
  p.push(T(wx + 21, wy + wh - 26, "Message opc", { size: 12.5, fill: "#A6ACB6" }));
  return `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">${p.join("")}</svg>`;
}

function writeStills(dir) {
  fs.mkdirSync(dir, { recursive: true });
  const files = {
    "question-card.svg": stillQuestion(),
    "permission-card.svg": stillPermission(),
    "sessions.svg": stillSessions(),
    "turn-diff.svg": stillDiff(),
    "file-viewer.svg": stillCat(),
  };
  for (const [name, svg] of Object.entries(files)) fs.writeFileSync(path.join(dir, name), svg);
  console.log(`stills: ${Object.keys(files).length} -> ${dir}`);
}

const mode = process.argv[2] || "hero";
const out = process.argv[3] || (mode === "hero" ? "frames" : "stills");
if (mode === "hero") writeHero(out);
else if (mode === "stills") writeStills(out);
else {
  console.error("usage: node render.mjs hero|stills <outdir>");
  process.exit(2);
}
