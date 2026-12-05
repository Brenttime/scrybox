// Frame decoding for scripts/client-scan-replay.mjs.
//
// With sharp (any format): the full frame as RGBA plus a Lanczos 384x384 RGB
// copy for the corner model, as the original replay did. Without sharp (it is
// only a transitive frontend dependency whose native build may be missing), a
// small built-in PNG decoder plus the pipeline's own resizeLanczos3 keep PNG
// frames replayable, which is what the committed npm-test fixture uses.
import fs from 'node:fs';
import zlib from 'node:zlib';
import { resizeLanczos3 } from '../../shared/clientScan/imaging.mjs';

const PNG_SIG = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

/**
 * Decode a non-interlaced 8-bit PNG (gray, gray+alpha, RGB, RGBA) to RGBA.
 * A replay fallback, not a general decoder: no palette, 16-bit or interlaced
 * images, and chunk CRCs are not checked (a missing IEND or short data is).
 */
export function decodePng(buf) {
  if (buf.length < 8 || !buf.subarray(0, 8).equals(PNG_SIG)) throw new Error('not a PNG');
  let off = 8, w = 0, h = 0, depth = 0, type = 0, interlace = 0;
  const idat = [];
  let ended = false;
  while (off + 8 <= buf.length) {
    const len = buf.readUInt32BE(off), kind = buf.toString('latin1', off + 4, off + 8);
    const body = buf.subarray(off + 8, off + 8 + len);
    if (off + 12 + len > buf.length) throw new Error('truncated PNG');   // body + CRC present (CRC not checked)
    if (kind === 'IHDR') { w = body.readUInt32BE(0); h = body.readUInt32BE(4); depth = body[8]; type = body[9]; interlace = body[12]; }
    else if (kind === 'IDAT') idat.push(body);
    else if (kind === 'IEND') { ended = true; break; }
    off += 12 + len;
  }
  if (!ended) throw new Error('truncated PNG (no IEND)');
  const chans = { 0: 1, 2: 3, 4: 2, 6: 4 }[type];
  if (!w || !h || depth !== 8 || !chans || interlace) throw new Error(`unsupported PNG (type ${type}, depth ${depth}, interlace ${interlace})`);
  const raw = zlib.inflateSync(Buffer.concat(idat));
  const stride = w * chans;
  if (raw.length < h * (stride + 1)) throw new Error('truncated PNG data');
  const px = new Uint8Array(h * stride);
  for (let y = 0; y < h; y++) {
    const ft = raw[y * (stride + 1)], src = y * (stride + 1) + 1, dst = y * stride;
    for (let x = 0; x < stride; x++) {
      const a = x >= chans ? px[dst + x - chans] : 0, b = y ? px[dst - stride + x] : 0, c = y && x >= chans ? px[dst - stride + x - chans] : 0;
      let p = raw[src + x];
      if (ft === 1) p += a; else if (ft === 2) p += b; else if (ft === 3) p += (a + b) >> 1;
      else if (ft === 4) { const q = a + b - c, pa = Math.abs(q - a), pb = Math.abs(q - b), pc = Math.abs(q - c); p += pa <= pb && pa <= pc ? a : pb <= pc ? b : c; }
      else if (ft !== 0) throw new Error(`bad PNG filter ${ft}`);
      px[dst + x] = p & 255;
    }
  }
  const rgba = new Uint8ClampedArray(w * h * 4);
  for (let i = 0; i < w * h; i++) {
    const s = i * chans, d = i * 4;
    if (chans <= 2) { rgba[d] = rgba[d + 1] = rgba[d + 2] = px[s]; rgba[d + 3] = chans === 2 ? px[s + 1] : 255; }
    else { rgba[d] = px[s]; rgba[d + 1] = px[s + 1]; rgba[d + 2] = px[s + 2]; rgba[d + 3] = chans === 4 ? px[s + 3] : 255; }
  }
  return { data: rgba, width: w, height: h };
}

/** -> { frame: {data RGBA, width, height}, small: RGB size*size, decoder } */
export async function decodeFrame(file, size, sharp) {
  if (sharp) {
    // Read with fs first: a filesystem error keeps its code/syscall (exit 2),
    // while sharp's own errors on a damaged image stay skippable.
    const img = sharp(fs.readFileSync(file)).rotate();
    const full = await img.clone().ensureAlpha().raw().toBuffer({ resolveWithObject: true });
    const small = await img.clone().resize(size, size, { fit: 'fill' }).removeAlpha().raw().toBuffer();
    return {
      frame: { data: new Uint8ClampedArray(full.data.buffer, full.data.byteOffset, full.data.length), width: full.info.width, height: full.info.height },
      small: new Uint8Array(small.buffer, small.byteOffset, small.length), decoder: 'sharp',
    };
  }
  if (!/\.png$/i.test(file)) throw Object.assign(new Error('JPEG frames need sharp (pass --modules <node_modules with a working sharp>)'), { code: 'NO_DECODER' });
  const frame = decodePng(fs.readFileSync(file));
  const rgb = resizeLanczos3(frame.data, frame.width, frame.height, 4, size, size);
  return { frame, small: Uint8Array.from(rgb), decoder: 'png' };
}
