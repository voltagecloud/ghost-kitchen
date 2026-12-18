// One color per person (voltage/paseo-public-workspaces.md, Decision 9,
// "Colors"). Buzz mentions, the agents panel and the thread view import
// this module, so one person has one color everywhere. An agent takes its
// NIP-OA owner's color. A name always shows next to the color: two people can
// share one.

/**
 * Index, hue, and one shade per theme. Every shade has at least 4.5:1
 * contrast against both primary and elevated card surfaces: `#ffffff` and
 * `#f4f4f5` for light, `#18181b` and `#27272a` for dark.
 */
export const PALETTE = Object.freeze([
  { hue: 0, light: "#d51e1e", dark: "#e96868" },
  { hue: 25, light: "#ab5518", dark: "#e07325" },
  { hue: 45, light: "#866913", dark: "#c99e1c" },
  { hue: 90, light: "#467a11", dark: "#73c91c" },
  { hue: 140, light: "#127e36", dark: "#1cc956" },
  { hue: 170, light: "#117b69", dark: "#1cc9ac" },
  { hue: 195, light: "#157696", dark: "#1c9ec9" },
  { hue: 215, light: "#1e69d3", dark: "#5592e7" },
  { hue: 245, light: "#4b3ee0", dark: "#8c84ee" },
  { hue: 275, light: "#932cdd", dark: "#b872ea" },
  { hue: 300, light: "#bd1bbd", dark: "#e650e6" },
  { hue: 330, light: "#cd1d75", dark: "#e95fa4" },
]);

const K = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

/** SHA-256 of `bytes`. The client has no Node crypto, so the panels share this one. */
export function sha256(bytes) {
  const length = bytes.length;
  const blocks = Math.ceil((length + 9) / 64);
  const data = new Uint8Array(blocks * 64);
  data.set(bytes);
  data[length] = 0x80;
  const view = new DataView(data.buffer);
  view.setUint32(data.length - 8, Math.floor(length / 0x20000000));
  view.setUint32(data.length - 4, (length * 8) >>> 0);
  const h = new Uint32Array([0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19]);
  const w = new Uint32Array(64);
  const rotr = (x, n) => (x >>> n) | (x << (32 - n));
  for (let block = 0; block < blocks; block++) {
    for (let i = 0; i < 16; i++) w[i] = view.getUint32(block * 64 + i * 4);
    for (let i = 16; i < 64; i++) {
      const s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >>> 3);
      const s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >>> 10);
      w[i] = (w[i - 16] + s0 + w[i - 7] + s1) >>> 0;
    }
    let [a, b, c, d, e, f, g, hh] = h;
    for (let i = 0; i < 64; i++) {
      const t1 = (hh + (rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25)) + ((e & f) ^ (~e & g)) + K[i] + w[i]) >>> 0;
      const t2 = ((rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22)) + ((a & b) ^ (a & c) ^ (b & c))) >>> 0;
      hh = g; g = f; f = e; e = (d + t1) >>> 0; d = c; c = b; b = a; a = (t1 + t2) >>> 0;
    }
    h[0] += a; h[1] += b; h[2] += c; h[3] += d; h[4] += e; h[5] += f; h[6] += g; h[7] += hh;
  }
  const out = new Uint8Array(32);
  const outView = new DataView(out.buffer);
  for (let i = 0; i < 8; i++) outView.setUint32(i * 4, h[i]);
  return out;
}

const HEX64 = /^[0-9a-f]{64}$/i;

/**
 * The palette index of a person: the first byte of SHA-256 over their
 * 32-byte public key, modulo 12. Null for anything but a 64-character hex key.
 */
export function colorIndex(pubkey) {
  if (typeof pubkey !== "string" || !HEX64.test(pubkey)) return null;
  const key = new Uint8Array(32);
  for (let i = 0; i < 32; i++) key[i] = Number.parseInt(pubkey.slice(i * 2, i * 2 + 2), 16);
  return sha256(key)[0] % PALETTE.length;
}

/** Whether a theme is dark, from its foreground: light text means a dark background. */
export function isDarkTheme(colors) {
  const raw = (colors?.foreground ?? "").trim();
  const long = /^#([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})/i.exec(raw);
  const short = !long ? /^#([0-9a-f])([0-9a-f])([0-9a-f])$/i.exec(raw) : null;
  const parts = long ? long.slice(1) : short ? short.slice(1).map((c) => c + c) : null;
  if (!parts) return false;
  const [r, g, b] = parts
    .map((part) => Number.parseInt(part, 16) / 255)
    .map((c) => (c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b > 0.25;
}

/** The person's shade for this theme, or `fallback` for a key that is not a public key. */
export function personColor(pubkey, colors, fallback = colors?.foreground) {
  const index = colorIndex(pubkey);
  if (index === null) return fallback;
  return isDarkTheme(colors) ? PALETTE[index].dark : PALETTE[index].light;
}
