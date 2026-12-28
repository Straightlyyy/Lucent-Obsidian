import { pinyin, romanize } from "./roman-libs.js";

const HAN = /\p{Script=Han}/u, KANA = /[\p{Script=Hiragana}\p{Script=Katakana}ー]/u, HANGUL = /\p{Script=Hangul}/u;
const ROWS = {
  "": "アイウエオ", k: "カキクケコ", s: "サシスセソ", t: "タチツテト", n: "ナニヌネノ", h: "ハヒフヘホ", m: "マミムメモ", r: "ラリルレロ",
  g: "ガギグゲゴ", z: "ザジズゼゾ", d: "ダヂヅデド", b: "バビブベボ", p: "パピプペポ",
};
const KATA = { シ: "shi", チ: "chi", ツ: "tsu", フ: "fu", ジ: "ji", ヂ: "ji", ヅ: "zu", ヤ: "ya", ユ: "yu", ヨ: "yo", ワ: "wa", ヰ: "i", ヱ: "e", ヲ: "wo", ヴ: "vu", ヵ: "ka", ヶ: "ka", ヮ: "wa" };
for (const [c, row] of Object.entries(ROWS)) [...row].forEach((k, n) => KATA[k] ??= c + "aiueo"[n]);
const SMALL = { ァ: "a", ィ: "i", ゥ: "u", ェ: "e", ォ: "o", ャ: "ya", ュ: "yu", ョ: "yo" };
const kata = s => s.replace(/[ぁ-ゖ]/g, c => String.fromCharCode(c.charCodeAt(0) + 96));

export function latin(kana) {
  const s = kata(kana);
  let out = "", twice = false;
  for (let i = 0; i < s.length; i++) {
    const c = s[i], small = SMALL[s[i + 1]];
    let r = KATA[c];
    if (c === "ッ") { twice = true; continue; }
    if (c === "ー") { out += /[aiueo]$/.exec(out)?.[0] ?? ""; continue; }
    if (c === "ン") { out += /[アイウエオヤユヨ]/.test(s[i + 1] ?? "") ? "n'" : "n"; twice = false; continue; }
    if (!r) { out += SMALL[c] ?? (/[\p{L}\p{N}]/u.test(c) ? c : ""); twice = false; continue; }
    if (small) {
      const y = small.length > 1, head = r.slice(0, -1);
      if (r.endsWith("i") && y) { r = /^(sh|ch|j)$/.test(head) ? head + small[1] : head + small; i++; }
      else if (/[テデ]/.test(c) && /[iy]/.test(small[0])) { r = head + small; i++; }
      else if (/[トド]/.test(c) && small === "u") { r = head + "u"; i++; }
      else if (/[フヴツ]/.test(c)) { r = head + small; i++; }
      else if (/[シチジ]/.test(c) && small === "e") { r = head + "e"; i++; }
      else if (c === "ウ" && small !== "u" && !y) { r = "w" + small; i++; }
      else if (c === "イ" && small === "e") { r = "ye"; i++; }
      else if (/[クグ]/.test(c) && !y) { r = head + "w" + small; i++; }
    }
    if (twice && /^[^aiueo]/.test(r)) out += r.startsWith("ch") ? "t" : r[0];
    twice = false;
    out += r;
  }
  return out;
}

let book = null, opening = null;
async function open() {
  const res = await fetch("ja.bin");
  if (!res.ok) throw new Error("ja.bin");
  const raw = new Uint8Array(await new Response(res.body.pipeThrough(new DecompressionStream("gzip"))).arrayBuffer());
  const head = new DataView(raw.buffer), N = head.getUint32(0, true), rows = head.getUint32(4, true);
  let at = 12;
  const plane = n => { const v = new Int16Array(n); for (let i = 0; i < n; i++) v[i] = raw[at + i] | raw[at + n + i] << 8; at += 2 * n; return v; };
  const ids = plane(rows), costs = plane(rows), links = plane(N * N);
  for (let i = N; i < links.length; i++) links[i] += links[i - N];
  const [words, reads, kinds] = new TextDecoder().decode(raw.subarray(at)).split("\0");
  book = { N, ids, costs, links, words: words.split("\n"), reads: reads.split("\n"), kinds };
}

function find(w) {
  let a = 0, b = book.words.length;
  while (a < b) { const m = (a + b) >> 1; if (book.words[m] < w) a = m + 1; else b = m; }
  return a;
}

function tokens(text, cuts) {
  const { N, ids, costs, links, words, reads, kinds } = book, n = text.length;
  const ends = Array.from({ length: n + 1 }, () => []);
  ends[0].push({ id: 0, cost: 0, from: 0, back: null });
  const wall = i => { for (let j = i + 1; j < n; j++) if (cuts.has(j)) return j; return n; };
  const add = (from, to, id, cost, read, known) => {
    let best = Infinity, back = null;
    for (const p of ends[from]) { const c = p.cost + links[p.id * N + id]; if (c < best) { best = c; back = p; } }
    if (back) ends[to].push({ id, cost: best + cost, from, to, read, back, kind: known ? kinds[id] : "w" });
  };
  for (let i = 0; i < n; i++) {
    if (!ends[i].length) continue;
    const stop = wall(i);
    for (let j = i + 1; j <= stop && j - i <= 16; j++) {
      const w = text.slice(i, j);
      let k = find(w);
      if (!words[k]?.startsWith(w)) break;
      for (; words[k] === w; k++) add(i, j, ids[k], costs[k], reads[k] || w, true);
    }
    const c = text[i];
    if (/[\p{Script=Katakana}ー]/u.test(c)) {
      let j = i + 1; while (j < stop && /[\p{Script=Katakana}ー]/u.test(text[j])) j++;
      add(i, j, 1285, 9461, text.slice(i, j));
    } else if (/[\p{L}\p{N}]/u.test(c) && !HAN.test(c) && !KANA.test(c)) {
      let j = i + 1; while (j < stop && /[\p{L}\p{N}'’]/u.test(text[j]) && !HAN.test(text[j]) && !KANA.test(text[j])) j++;
      add(i, j, 1285, 13398, text.slice(i, j));
    } else add(i, i + 1, 1285, KANA.test(c) ? 13069 : HAN.test(c) ? 17000 : 8000, c);
  }
  let best = null, low = Infinity;
  for (const p of ends[n]) { const c = p.cost + links[p.id * N]; if (c < low) { low = c; best = p; } }
  const out = [];
  for (; best?.back; best = best.back) out.unshift(best);
  return out;
}

function japanese(text, spans) {
  const all = tokens(text, new Set(spans.flat()));
  return spans.map(([a, b]) => {
    const groups = [];
    let glued = false;
    for (const t of all) {
      if (t.from < a || t.to > b) continue;
      const w = text.slice(t.from, t.to), kind = t.kind;
      if (/^[^\p{L}\p{N}ー]+$/u.test(w)) { glued = false; continue; }
      const joins = glued || kind === "a" || (kind === "w" && /^[ぁ-ゖ]$/.test(w)) || (kind === "v" && /^[てでちじと]/.test(w));
      if (joins && groups.length) groups[groups.length - 1] += t.read; else groups.push(t.read);
      glued = kind === "h" || /[っッ]$/.test(t.read);
    }
    return groups.map(latin).filter(Boolean).join(" ");
  });
}

function chinese(text, spans) {
  const chars = [...text], each = pinyin(text, { type: "array", nonZh: "spaced" }), at = [];
  let i = 0;
  if (each.length !== chars.length) return spans.map(([a, b]) => pinyin(text.slice(a, b), { nonZh: "removed" }));
  chars.forEach((c, n) => { at.push([i, HAN.test(c) ? each[n] : ""]); i += c.length; });
  return spans.map(([a, b]) => at.filter(p => p[0] >= a && p[0] < b).map(p => p[1]).filter(Boolean).join(" "));
}

export const ready = tongue => tongue !== "ja" ? Promise.resolve() : opening ??= open().catch(e => { opening = null; throw e; });
export function read(text, spans, tongue) {
  const foreign = spans.map(([a, b]) => text.slice(a, b)), han = foreign.some(w => HAN.test(w)), kana = foreign.some(w => KANA.test(w));
  const own = kana || (han && tongue === "ja") ? (book ? japanese(text, spans) : []) : han ? chinese(text, spans) : [];
  return foreign.map((w, n) => HANGUL.test(w) ? romanize(w.replace(/[^\p{Script=Hangul}]/gu, "")) : HAN.test(w) || KANA.test(w) ? own[n] || "" : "");
}
