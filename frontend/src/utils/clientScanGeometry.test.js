// Public geometry / pixel helpers of the in-browser scanner
// (shared/imgproc.mjs, shared/clientScan/imaging.mjs, outline.mjs). Synthetic
// inputs only: properties any correct implementation must keep, not tuned values.
import test from 'node:test';
import assert from 'node:assert/strict';
import {
  rgbaToGray, gaussianBlur5, canny, otsuLevel, otsuThreshold, dilate, erode, morphClose, connectedRegions,
  arcLength, convexHull, approxPolyDP, isContourConvex, minAreaRect,
  getPerspectiveTransform, warpPerspective,
} from '../../../shared/imgproc.mjs';
import {
  CARD_W, CARD_H, REC_H, SERVER_PAD, portraitQuad, padQuad, cardToFrame, sampleStrip,
  channelRange, autocontrast, artSignature, cosine,
} from '../../../shared/clientScan/imaging.mjs';
import { quadArea, pointInQuad } from '../../../shared/clientScan/outline.mjs';

const near = (a, b, eps, msg) => assert.ok(Math.abs(a - b) <= eps, `${msg ?? ''} ${a} ≈ ${b}`);
const nearPt = (p, q, eps = 1e-6) => { near(p.x, q.x, eps, 'x'); near(p.y, q.y, eps, 'y'); };
const apply = (m, x, y) => { const d = m[6] * x + m[7] * y + 1; return { x: (m[0] * x + m[1] * y + m[2]) / d, y: (m[3] * x + m[4] * y + m[5]) / d }; };
const rect = (x, y, w, h) => [{ x, y }, { x: x + w, y }, { x: x + w, y: y + h }, { x, y: y + h }];

test('rgbaToGray uses BT.601 luma; Otsu splits a bimodal image between its modes', () => {
  const rgba = new Uint8ClampedArray([255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 200, 200, 200, 255]);
  const g = rgbaToGray(rgba, 4, 1);
  near(g[0], 76, 1); near(g[1], 150, 1); near(g[2], 29, 1); assert.equal(g[3], 200);
  const bi = new Uint8Array([...Array(50).fill(20), ...Array(50).fill(220)]);
  const level = otsuLevel(bi);
  assert.ok(level >= 20 && level < 220, `level ${level}`);
  const t = otsuThreshold(bi, false);
  assert.equal(t[0], 0); assert.equal(t[99], 255);
  const inv = otsuThreshold(bi, true);
  assert.equal(inv[0], 255); assert.equal(inv[99], 0);
});

test('dilate grows, erode shrinks by the kernel radius; close fills a small gap', () => {
  const w = 9, h = 9, img = new Uint8Array(w * h);
  img[4 * w + 4] = 255;
  const d = dilate(img, w, h, 3, 3);
  let on = 0; for (const v of d) if (v) on++;
  assert.equal(on, 9);
  assert.equal(d[3 * w + 3], 255);
  assert.equal(erode(d, w, h, 3, 3)[4 * w + 4], 255);
  assert.equal(erode(img, w, h, 3, 3).some(Boolean), false);
  const bar = new Uint8Array(w * h);
  for (let x = 1; x < 8; x++) if (x !== 4) bar[4 * w + x] = 255;
  assert.equal(morphClose(bar, w, h, 3, 1)[4 * w + 4], 255, 'one-pixel gap closed');
});

test('connectedRegions reports foreground blobs (holes filled) and enclosed holes, skipping tiny ones', () => {
  const w = 20, h = 20, bin = new Uint8Array(w * h);
  for (let y = 4; y < 16; y++) for (let x = 4; x < 16; x++) bin[y * w + x] = 255;   // 12x12 square
  for (let y = 8; y < 12; y++) for (let x = 8; x < 12; x++) bin[y * w + x] = 0;     // 4x4 hole
  bin[0] = 255;                                                                      // speck
  const regions = connectedRegions(bin, w, h, 10);
  const areas = regions.map(r => r.area).sort((a, b) => a - b);
  assert.deepEqual(areas, [16, 144]);
  for (const r of regions) assert.ok(r.hull.length >= 4);
});

test('polygon helpers: perimeter, hull, simplification, convexity, min-area rectangle', () => {
  const sq = rect(0, 0, 10, 10);
  assert.equal(arcLength(sq), 40);
  const hull = convexHull([...sq, { x: 5, y: 5 }, { x: 2, y: 7 }]);
  assert.equal(hull.length, 4);
  for (const p of sq) assert.ok(hull.some(q => q.x === p.x && q.y === p.y));
  const dense = [];
  for (let i = 0; i < 10; i++) dense.push({ x: i, y: 0 });
  for (let i = 0; i < 10; i++) dense.push({ x: 10, y: i });
  for (let i = 10; i > 0; i--) dense.push({ x: i, y: 10 });
  for (let i = 10; i > 0; i--) dense.push({ x: 0, y: i });
  assert.equal(approxPolyDP(dense, 1).length, 4);
  assert.equal(isContourConvex(sq), true);
  assert.equal(isContourConvex([{ x: 0, y: 0 }, { x: 10, y: 0 }, { x: 5, y: 2 }, { x: 10, y: 10 }, { x: 0, y: 10 }]), false);
  const c = Math.SQRT1_2;
  const diamond = [{ x: 0, y: 0 }, { x: 10 * c, y: 10 * c }, { x: 0, y: 20 * c }, { x: -10 * c, y: 10 * c }];
  const r = minAreaRect(diamond);
  near(r.size.width * r.size.height, 100, 1e-6, 'area');
  nearPt(r.center, { x: 0, y: 10 * c });
  assert.equal(r.points.length, 4);
});

test('getPerspectiveTransform maps the four source corners onto the destination', () => {
  const src = rect(0, 0, 100, 140);
  const dst = [{ x: 10, y: 20 }, { x: 120, y: 5 }, { x: 130, y: 160 }, { x: 0, y: 150 }];
  const m = getPerspectiveTransform(src, dst);
  assert.equal(m.length, 8);
  src.forEach((p, i) => nearPt(apply(m, p.x, p.y), dst[i], 1e-6));
});

test('warpPerspective: identity copies the image, a translation moves a marker', () => {
  const w = 4, h = 3, rgba = new Uint8ClampedArray(w * h * 4).map((_, i) => (i * 7) % 256);
  const out = warpPerspective(rgba, w, h, [1, 0, 0, 0, 1, 0, 0, 0], w, h);
  for (let y = 0; y < h; y++) for (let x = 0; x < w; x++) for (let c = 0; c < 3; c++) {
    near(out[(y * w + x) * 4 + c], rgba[(y * w + x) * 4 + c], 1);
  }
  const W = 8, H = 6, img = new Uint8ClampedArray(W * H * 4);
  img[(1 * W + 1) * 4] = 255;                           // red marker at (1,1)
  const moved = warpPerspective(img, W, H, getPerspectiveTransform(rect(0, 0, 4, 4), rect(3, 2, 4, 4)), W, H);
  assert.equal(moved[(3 * W + 4) * 4], 255, 'marker lands at (4,3)');
  assert.equal(moved[(1 * W + 1) * 4], 0, 'and is gone from (1,1)');
});

test('gaussianBlur5 keeps flat fields flat and smooths a step monotonically', () => {
  const w = 12, h = 5;
  assert.ok(gaussianBlur5(new Uint8Array(w * h).fill(90), w, h).every(v => v === 90));
  const step = new Uint8Array(w * h);
  for (let y = 0; y < h; y++) for (let x = 6; x < w; x++) step[y * w + x] = 200;
  const row = [...gaussianBlur5(step, w, h).slice(2 * w, 3 * w)];
  assert.equal(row[0], 0); assert.equal(row[w - 1], 200);
  for (let x = 1; x < w; x++) assert.ok(row[x] >= row[x - 1], `monotonic at ${x}`);
  assert.ok(row[5] > 0 && row[6] < 200, 'edge softened');
});

test('canny marks a strong step edge and nothing in flat regions', () => {
  const w = 20, h = 12, g = new Uint8Array(w * h);
  for (let y = 0; y < h; y++) for (let x = 10; x < w; x++) g[y * w + x] = 220;
  const e = canny(g, w, h, 50, 150);
  for (let y = 2; y < h - 2; y++) {
    assert.ok(e[y * w + 9] || e[y * w + 10], `edge on row ${y}`);
    for (const x of [0, 1, 2, 3, 4, 5, 15, 16, 17, 18, 19]) assert.equal(e[y * w + x], 0, `flat at ${x},${y}`);
  }
  assert.ok(canny(new Uint8Array(w * h).fill(128), w, h, 50, 150).every(v => v === 0), 'flat image has no edges');
});

test('portraitQuad orders [TL, TR, BR, BL] and turns a landscape card so its top is a short edge', () => {
  const q = portraitQuad([{ x: 50, y: 70 }, { x: 0, y: 0 }, { x: 0, y: 70 }, { x: 50, y: 0 }]);
  assert.deepEqual(q, rect(0, 0, 50, 70));
  const land = portraitQuad(rect(0, 0, 70, 50));
  const d = (a, b) => Math.hypot(a.x - b.x, a.y - b.y);
  assert.ok(d(land[0], land[1]) < d(land[1], land[2]), 'top edge is the short one');
  assert.equal(new Set(land.map(p => `${p.x},${p.y}`)).size, 4);
});

test('cardToFrame maps card space onto the quad; padQuad grows it by SERVER_PAD', () => {
  const quad = rect(100, 200, CARD_W / 2, CARD_H / 2);
  const m = cardToFrame(quad);
  nearPt(apply(m, 0, 0), quad[0]);
  nearPt(apply(m, CARD_W, CARD_H), quad[2]);
  nearPt(apply(m, CARD_W / 2, CARD_H / 2), { x: 100 + CARD_W / 4, y: 200 + CARD_H / 4 });
  const p = padQuad(quad);
  nearPt(p[0], { x: 100 - SERVER_PAD.l * CARD_W / 2, y: 200 - SERVER_PAD.t * CARD_H / 2 });
  nearPt(p[2], { x: 100 + (1 + SERVER_PAD.r) * CARD_W / 2, y: 200 + (1 + SERVER_PAD.b) * CARD_H / 2 });
  nearPt(padQuad(quad, { l: 0, r: 0, t: 0, b: 0 })[1], quad[1]);
});

test('sampleStrip returns an autocontrasted RGB strip of the requested height and card aspect', () => {
  const w = 50, h = 70, rgba = new Uint8ClampedArray(w * h * 4);
  for (let y = 0; y < h; y++) for (let x = 0; x < w; x++) {
    const i = (y * w + x) * 4, v = x < w / 2 ? 60 : 180;
    rgba[i] = rgba[i + 1] = rgba[i + 2] = v; rgba[i + 3] = 255;
  }
  const m = cardToFrame(rect(0, 0, w, h));
  const s = sampleStrip(rgba, w, h, m, 0, 1, 0, 0.1);
  assert.equal(s.h, REC_H);
  near(s.w, Math.round(CARD_W * REC_H / (0.1 * CARD_H)), 1);
  assert.equal(s.data.length, s.w * s.h * 3);
  near(s.range, 120, 2, 'pre-stretch range');
  assert.equal(s.data[0], 0, 'dark half stretched to 0');
  assert.equal(s.data[(s.w - 1) * 3], 255, 'light half stretched to 255');
});

test('channelRange / autocontrast stretch each channel independently; flat channels untouched', () => {
  const rgb = new Uint8Array([10, 50, 7, 110, 50, 9]);
  assert.equal(channelRange(rgb), 100);
  assert.deepEqual([...autocontrast(rgb)], [0, 50, 0, 255, 50, 255]);
});

test('artSignature tells different art apart and matches the same art; cosine handles degenerate inputs', () => {
  const w = 50, h = 70;
  // Two arts: brightness ramps running left-right vs top-bottom.
  const art = (f) => {
    const rgba = new Uint8ClampedArray(w * h * 4);
    for (let y = 0; y < h; y++) for (let x = 0; x < w; x++) {
      const i = (y * w + x) * 4, v = f(x, y);
      rgba[i] = rgba[i + 1] = rgba[i + 2] = v; rgba[i + 3] = 255;
    }
    return rgba;
  };
  const m = cardToFrame(rect(0, 0, w, h));
  const a = artSignature(art((x) => x * 4), w, h, m);
  const a2 = artSignature(art((x) => x * 4), w, h, m);
  const b = artSignature(art((x, y) => y * 3), w, h, m);
  near(a.reduce((s, v) => s + v, 0), 0, 1e-2, 'zero mean (brightness-invariant)');
  near(cosine(a, a2), 1, 1e-6, 'same art matches');
  assert.ok(cosine(a, b) < 0.5, `different art does not: ${cosine(a, b)}`);
  const brighter = artSignature(art((x) => x * 4 + 30), w, h, m);
  near(cosine(a, brighter), 1, 1e-6, 'uniform brightness shift does not change the match');
  near(cosine(a, a.map(v => -v)), -1, 1e-6);
  assert.equal(cosine(a, new Float32Array(a.length - 1)), -1, 'length mismatch');
  assert.equal(cosine(new Float32Array(a.length), a), -1, 'zero vector');
  assert.equal(cosine(null, a), -1);
});

test('quadArea and pointInQuad work for either winding', () => {
  const q = rect(0, 0, 10, 20);
  assert.equal(quadArea(q), 200);
  assert.equal(quadArea([...q].reverse()), 200);
  assert.equal(pointInQuad(q, 5, 5), true);
  assert.equal(pointInQuad([...q].reverse(), 5, 5), true);
  assert.equal(pointInQuad(q, 0, 10), true, 'on the edge counts as inside');
  assert.equal(pointInQuad(q, 11, 5), false);
  assert.equal(pointInQuad(q, -1, -1), false);
});
