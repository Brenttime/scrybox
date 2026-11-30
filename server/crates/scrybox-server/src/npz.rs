//! npz.js twin: a minimal .npz reader — a ZIP of .npy members, STORED or
//! DEFLATE (numpy writes `savez` / `savez_compressed` respectively). Ported
//! line-for-line from backend/src/utils/npz.js; the milo catalog is the only
//! consumer (milo-{game}.npz: embeddings f4 [n,dim], `card_ids` <U41 [n]).

use flate2::bufread::DeflateDecoder;
use std::cmp::min;
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;

#[derive(Debug)]
pub struct Npy {
    pub shape: Vec<usize>,
    pub descr: String,
    pub fortran: bool,
    pub data: NpyData,
}

#[derive(Debug)]
pub enum NpyData {
    F32(Vec<f32>),
    F64(Vec<f64>),
    I32(Vec<i32>),
    I64(Vec<i64>),
    I8(Vec<i8>),
    U8(Vec<u8>),
    U32(Vec<u32>),
    /// <U / |S fixed-width members decoded to owned strings.
    Str(Vec<String>),
}

pub struct Entry {
    name: String,
    method: u16,
    comp_size: usize,
    local_off: usize,
}

fn u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn u64le(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}

fn read_zip_entries(buf: &[u8]) -> Result<Vec<Entry>, String> {
    // EOCD: scan back over the max 64k comment.
    if buf.len() < 22 {
        return Err("not a zip: no EOCD".into());
    }
    let mut eocd: Option<usize> = None;
    let lo = buf.len().saturating_sub(65558);
    let mut i = buf.len() - 22;
    loop {
        if u32le(buf, i) == 0x0605_4b50 {
            eocd = Some(i);
            break;
        }
        if i <= lo {
            break;
        }
        i -= 1;
    }
    let eocd = eocd.ok_or("not a zip: no EOCD")?;
    let mut count = u16(buf, eocd + 10) as usize;
    let mut off = u32le(buf, eocd + 16) as usize;
    // Zip64 sentinels (a catalog past 4 GB or 65k members).
    if off == 0xffff_ffff || count == 0xffff {
        let mut z: Option<usize> = None;
        if eocd >= 20 {
            let mut j = eocd - 20;
            loop {
                if u32le(buf, j) == 0x0706_4b50 {
                    z = Some(j);
                    break;
                }
                if j == 0 {
                    break;
                }
                j -= 1;
            }
        }
        let z = z.ok_or("zip64 sentinel but no locator")?;
        let z64 = u64le(buf, z + 8) as usize;
        count = u64le(buf, z64 + 32) as usize;
        off = u64le(buf, z64 + 48) as usize;
    }
    let mut out = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        if u32le(buf, off) != 0x0201_4b50 {
            return Err("bad central header".into());
        }
        let method = u16(buf, off + 10);
        let comp_size = u32le(buf, off + 20) as usize;
        let name_len = u16(buf, off + 28) as usize;
        let extra_len = u16(buf, off + 30) as usize;
        let comment_len = u16(buf, off + 32) as usize;
        let local_off = u32le(buf, off + 42) as usize;
        let name = String::from_utf8_lossy(&buf[off + 46..off + 46 + name_len]).into_owned();
        out.push(Entry {
            name,
            method,
            comp_size,
            local_off,
        });
        off += 46 + name_len + extra_len + comment_len;
    }
    Ok(out)
}

/// Length-bounded Read over a seeked File: lets inflate stream straight from
/// the npz on disk instead of materialising the whole file first (the 56 MB
/// milo catalog npz used to sit in memory beside its decompressed members —
/// iter-42 memory queue item 1).
struct BoundedRead {
    f: fs::File,
    remaining: u64,
}

impl Read for BoundedRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        let take = min(self.remaining, buf.len() as u64) as usize;
        let got = self.f.read(&mut buf[..take])?;
        self.remaining -= got as u64;
        Ok(got)
    }
}

fn inflate_read(r: impl Read) -> std::io::Result<Vec<u8>> {
    // `flate2::read::DeflateDecoder` (not the bufread twin imported above —
    // it needs a BufRead, and `r` is a plain Read).
    let mut d = flate2::read::DeflateDecoder::new(r);
    let mut out = Vec::new();
    d.read_to_end(&mut out)?;
    Ok(out)
}

/// Central-directory entries needed to stream one member from disk.
struct CdEntry {
    name: String,
    compress: u16,
    header_offset: u64,
    csize: u64,
}

/// Read the End-Of-Central-Directory record from the file tail; returns the
/// absolute EOCD position and the member count.
fn read_eocd(file: &mut fs::File) -> Result<(u64, u64, u64), String> {
    let end = file.metadata().map_err(|e| e.to_string())?.len();
    let win = min(end, 66_000);
    let win_start = end - win;
    file.seek(SeekFrom::Start(win_start))
        .map_err(|e| e.to_string())?;
    let mut tail = Vec::with_capacity(win as usize);
    file.read_to_end(&mut tail).map_err(|e| e.to_string())?;
    let mut p = None;
    if tail.len() >= 22 {
        for i in (0..=tail.len() - 22).rev() {
            if &tail[i..i + 4] == b"PK\x05\x06" {
                p = Some(i);
                break;
            }
        }
    }
    let p = p.ok_or("npz EOCD")?;
    if &tail[p + 16..p + 20] == b"PK\x06\x07"
        || u32::from_le_bytes([tail[p + 16], tail[p + 17], tail[p + 18], tail[p + 19]])
            == 0xFFFF_FFFF
    {
        return Err("npz zip64 EOCD locator unsupported".into());
    }
    let count = u64::from(u16::from_le_bytes([tail[p + 10], tail[p + 11]]));
    let cd_off = u64::from(u32::from_le_bytes([
        tail[p + 16],
        tail[p + 17],
        tail[p + 18],
        tail[p + 19],
    ]));
    Ok((cd_off, win_start + p as u64, count))
}

fn read_cd(file: &mut fs::File) -> Result<Vec<CdEntry>, String> {
    let (cd_off, eocd_pos, count) = read_eocd(file)?;
    // The central directory sits exactly between cd_off and the EOCD.
    let cd_start = cd_off;
    file.seek(SeekFrom::Start(cd_start))
        .map_err(|e| e.to_string())?;
    let mut cd = Vec::with_capacity((eocd_pos - cd_start) as usize);
    file.take(eocd_pos - cd_start)
        .read_to_end(&mut cd)
        .map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    let mut i = 0usize;
    let rd16 = |b: &[u8], o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    let rd32 = |b: &[u8], o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    for _ in 0..count {
        if i + 46 > cd.len() || &cd[i..i + 4] != b"PK\x01\x02" {
            break;
        }
        let compress = rd16(&cd, i + 10);
        let csize = u64::from(rd32(&cd, i + 20));
        let name_len = rd16(&cd, i + 28) as usize;
        let extra_len = rd16(&cd, i + 30) as usize;
        let comment_len = rd16(&cd, i + 32) as usize;
        let ho = u64::from(rd32(&cd, i + 42));
        let name = String::from_utf8_lossy(&cd[i + 46..i + 46 + name_len]).to_string();
        entries.push(CdEntry {
            name,
            compress,
            header_offset: ho,
            csize,
        });
        i += 46 + name_len + extra_len + comment_len;
    }
    Ok(entries)
}

/// Read one member's raw stored bytes streaming from the file (local header
/// at `header_offset` gives the data start; the central directory csize gives
/// the compressed length).
fn member_raw(file: &mut fs::File, e: &CdEntry) -> Result<Vec<u8>, String> {
    let mut lh = [0u8; 30];
    file.seek(SeekFrom::Start(e.header_offset))
        .map_err(|err| err.to_string())?;
    file.read_exact(&mut lh).map_err(|err| err.to_string())?;
    if &lh[0..4] != b"PK\x03\x04" {
        return Err(format!("zip local header {}", e.name));
    }
    let name_len = u64::from(u16::from_le_bytes([lh[26], lh[27]]));
    let extra_len = u64::from(u16::from_le_bytes([lh[28], lh[29]]));
    let data_off = e.header_offset + 30 + name_len + extra_len;
    file.seek(SeekFrom::Start(data_off))
        .map_err(|err| err.to_string())?;
    let br = BoundedRead {
        f: file.try_clone().map_err(|err| err.to_string())?,
        remaining: e.csize,
    };
    match e.compress {
        0 => {
            let mut r = br;
            let mut raw = Vec::new();
            r.read_to_end(&mut raw).map_err(|err| err.to_string())?;
            Ok(raw)
        }
        8 => inflate_read(br).map_err(|err| format!("zip inflate {}: {err}", e.name)),
        _ => Err(format!("zip method {}", e.compress)),
    }
}

/// Parse ONLY the wanted members, streaming each straight off disk: no
/// whole-file buffer, no members kept that nobody asked for. Used by the
/// scan catalog (embeddings + `card_ids`) — the npz is 56 MB compressed and
/// loading every member (incl. the ~7 MB `oracle_ids` array nobody reads) plus
/// the whole-file buffer was the iter-42 `VmHWM` hotspot. Same on-disk format
/// and per-member error strings as `load_npz`.
pub fn load_npz_members(
    file: &str,
    wanted: &[&str],
) -> Result<HashMap<String, Result<Npy, String>>, String> {
    let mut f = fs::File::open(file).map_err(|e| format!("read {file}: {e}"))?;
    let entries = read_cd(&mut f)?;
    let mut members: HashMap<String, Result<Npy, String>> = HashMap::new();
    for e in entries {
        let name = e.name.strip_suffix(".npy").unwrap_or(&e.name).to_string();
        if !wanted.contains(&name.as_str()) || members.contains_key(&name) {
            continue;
        }
        let raw = member_raw(&mut f, &e)?;
        if raw.is_empty() {
            members.insert(name, Err(format!("npz member '{}' is empty", e.name)));
            continue;
        }
        match parse_npy(&raw) {
            Ok(d) => {
                members.insert(name, Ok(d));
            }
            Err(err) => {
                members.insert(name, Err(err));
            }
        }
    }
    Ok(members)
}

fn entry_data(buf: &[u8], e: &Entry) -> Result<Vec<u8>, String> {
    // Local header repeats name/extra lengths — re-read, never reuse central.
    let lname_len = u16(buf, e.local_off + 26) as usize;
    let lextra_len = u16(buf, e.local_off + 28) as usize;
    let start = e.local_off + 30 + lname_len + lextra_len;
    let raw = buf
        .get(start..start + e.comp_size)
        .ok_or("entry extends past EOF")?;
    if e.method == 0 {
        return Ok(raw.to_vec());
    }
    let mut dec = DeflateDecoder::new(raw);
    let mut out = Vec::with_capacity(e.comp_size * 4);
    dec.read_to_end(&mut out)
        .map_err(|e| format!("inflate: {e}"))?;
    Ok(out)
}

/// Little-endian scalar readable from a fixed-width byte chunk (the numeric
/// `.npy` dtypes; integer/float types only expose `from_le_bytes`, not a
/// generic `From<[u8; N]>`, hence this seam).
trait FromLe<const N: usize>: Sized {
    fn from_le(bytes: &[u8; N]) -> Self;
}

impl FromLe<4> for f32 {
    fn from_le(bytes: &[u8; 4]) -> Self {
        Self::from_le_bytes(*bytes)
    }
}
impl FromLe<8> for f64 {
    fn from_le(bytes: &[u8; 8]) -> Self {
        Self::from_le_bytes(*bytes)
    }
}
impl FromLe<4> for i32 {
    fn from_le(bytes: &[u8; 4]) -> Self {
        Self::from_le_bytes(*bytes)
    }
}
impl FromLe<8> for i64 {
    fn from_le(bytes: &[u8; 8]) -> Self {
        Self::from_le_bytes(*bytes)
    }
}
impl FromLe<4> for u32 {
    fn from_le(bytes: &[u8; 4]) -> Self {
        Self::from_le_bytes(*bytes)
    }
}

/// Decode up to `n` little-endian elements of width `N` from `body`, stopping
/// at the last complete chunk (mirrors the old `chunks_exact(N).take(n)`).
/// The element width is a const generic, so the slice→array conversion never
/// fails and no `expect` is needed inside a `Result`-returning path.
fn decode_le_chunks<T, const N: usize>(body: &[u8], n: usize) -> Vec<T>
where
    T: FromLe<N>,
{
    let mut v = Vec::with_capacity(n);
    let mut i = 0usize;
    while i + N <= body.len() && v.len() < n {
        let mut a = [0u8; N];
        a.copy_from_slice(&body[i..i + N]);
        v.push(T::from_le(&a));
        i += N;
    }
    v
}

/// Decode `n` fixed-width UTF-32LE strings (`<U{width}`), cutting each at the
/// first NUL codepoint; codepoints past the end of `body` end the string.
fn decode_utf32_fixed(body: &[u8], width: usize, n: usize) -> Vec<String> {
    let mut arr = Vec::with_capacity(n);
    for i in 0..n {
        let mut s = String::new();
        for j in 0..width {
            let o = (i * width + j) * 4;
            let Some(c) = body.get(o..o + 4) else { break };
            let cp = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            if cp == 0 {
                break;
            }
            s.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
        }
        arr.push(s);
    }
    arr
}

/// Decode `n` fixed-width byte strings (`|S{width}`), cutting each at the
/// first NUL; rows past the end of `body` decode as empty.
fn decode_bytes_fixed(body: &[u8], width: usize, n: usize) -> Vec<String> {
    let mut arr = Vec::with_capacity(n);
    for i in 0..n {
        // A truncated body keeps whatever bytes of the row exist (rows past the end decode empty).
        let o = (i * width).min(body.len());
        let s = &body[o..(o + width).min(body.len())];
        let end = s.iter().position(|c| *c == 0).unwrap_or(s.len());
        arr.push(String::from_utf8_lossy(&s[..end]).into_owned());
    }
    arr
}

/// Read the magic + v1/v2 header block; returns `(descr, fortran_order,
/// shape, start-of-data)`. Truncated headers are an error, never a slice panic.
fn parse_npy_header(b: &[u8]) -> Result<(String, bool, Vec<usize>, usize), String> {
    if b.len() < 10 || &b[0..6] != b"\x93NUMPY" {
        return Err("not npy".into());
    }
    let major = b[6];
    if major != 1 && b.len() < 12 {
        return Err("truncated npy header".into());
    }
    let (hlen, hstart) = if major == 1 {
        (u16(b, 8) as usize, 10usize)
    } else {
        (u32le(b, 8) as usize, 12usize)
    };
    if hstart + hlen > b.len() {
        return Err("truncated npy header".into());
    }
    let header = String::from_utf8_lossy(&b[hstart..hstart + hlen]).into_owned();
    let descr = regex_capture(&header, r"'descr':\s*'([^']+)'").ok_or("no descr")?;
    let fortran =
        regex_capture(&header, r"'fortran_order':\s*(True|False)").is_some_and(|s| s == "True");
    let shape_str = regex_capture(&header, r"'shape':\s*\(([^)]*)\)").unwrap_or_default();
    let shape: Vec<usize> = split_digits(&shape_str);
    Ok((descr, fortran, shape, hstart + hlen))
}

/// Map a parsed `descr` onto its `NpyData`; `n` is the product of the shape.
fn parse_npy_data(descr: &str, body: &[u8], n: usize) -> Result<NpyData, String> {
    // Exact per-member error strings are load-bearing (JS npz twin parity):
    // they must NOT include the parse error's own message, hence the named
    // binding that is deliberately dropped.
    if let Some(width) = descr.strip_prefix("<U") {
        let w: usize = width.parse().map_err(|_parse_err| "bad <U width")?;
        return Ok(NpyData::Str(decode_utf32_fixed(body, w, n)));
    }
    if let Some(width) = descr.strip_prefix("|S") {
        let w: usize = width.parse().map_err(|_parse_err| "bad |S width")?;
        return Ok(NpyData::Str(decode_bytes_fixed(body, w, n)));
    }
    if descr == "|O" {
        return Err("pickled object array (needs allow_pickle)".into());
    }
    let values = match descr {
        "<f4" => NpyData::F32(decode_le_chunks::<f32, 4>(body, n)),
        "<f8" => NpyData::F64(decode_le_chunks::<f64, 8>(body, n)),
        "<i4" => NpyData::I32(decode_le_chunks::<i32, 4>(body, n)),
        "<i8" => NpyData::I64(decode_le_chunks::<i64, 8>(body, n)),
        "|i1" => NpyData::I8(body.iter().take(n).map(|b| *b as i8).collect()),
        "|u1" => NpyData::U8(body.iter().take(n).copied().collect()),
        "<u4" => NpyData::U32(decode_le_chunks::<u32, 4>(body, n)),
        other => return Err(format!("unsupported dtype {other}")),
    };
    Ok(values)
}

fn parse_npy(b: &[u8]) -> Result<Npy, String> {
    let (descr, fortran, shape, data_start) = parse_npy_header(b)?;
    let body = &b[data_start..];
    let n: usize = shape.iter().product();
    let payload = parse_npy_data(&descr, body, n)?;
    Ok(Npy {
        shape,
        descr,
        fortran,
        data: payload,
    })
}

fn regex_capture(hay: &str, pat: &str) -> Option<String> {
    let re = regex::Regex::new(pat).ok()?;
    re.captures(hay)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

fn split_digits(s: &str) -> Vec<usize> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|t| !t.is_empty())
        .filter_map(|t| t.parse().ok())
        .collect()
}

/// `loadNpz` twin: every member parsed on a best-effort basis; a member that
/// fails carries its error message instead of poisoning the whole archive.
/// Callers pattern-match `NpyData` and treat members as present-or-error.
pub fn load_npz(file: &str) -> Result<HashMap<String, Result<Npy, String>>, String> {
    let buf = fs::read(file).map_err(|e| format!("read {file}: {e}"))?;
    let entries = read_zip_entries(&buf)?;
    let mut out = HashMap::new();
    for e in entries {
        let key = e.name.strip_suffix(".npy").unwrap_or(&e.name).to_string();
        let parsed = entry_data(&buf, &e).and_then(|raw| parse_npy(&raw));
        out.insert(key, parsed);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn crc32(input: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in input {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = 0u32.wrapping_sub(crc & 1);
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    /// Minimal zip (npz) writer: STORED (method 0, what np.savez emits) or
    /// DEFLATE (method 8, what the shipped milo catalog uses).
    fn zip_build(entries: &[(&str, &[u8], u16)]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for (name, raw_bytes, method) in entries {
            let off = out.len() as u32;
            let comp = if *method == 8 {
                let mut e =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(raw_bytes).unwrap();
                e.finish().unwrap()
            } else {
                raw_bytes.to_vec()
            };
            out.extend_from_slice(&[0x50, 0x4B, 0x03, 0x04]);
            out.extend_from_slice(&[20, 0, 0, 0]);
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0u8; 4]); // time/date
            out.extend_from_slice(&crc32(raw_bytes).to_le_bytes());
            out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&(raw_bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&comp);
            central.extend_from_slice(&[0x50, 0x4B, 0x01, 0x02]);
            central.extend_from_slice(&[20, 0, 20, 0, 0, 0]);
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&[0u8; 4]);
            central.extend_from_slice(&crc32(raw_bytes).to_le_bytes());
            central.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            central.extend_from_slice(&(raw_bytes.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0u8; 12]);
            central.extend_from_slice(&off.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&[0x50, 0x4B, 0x05, 0x06]);
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn npy(descr: &str, shape: &str, payload: &[u8]) -> Vec<u8> {
        let mut h = format!("{{'descr': '{descr}', 'fortran_order': False, 'shape': {shape}, }}");
        while (10 + 2 + h.len() + 1) % 64 != 0 {
            h.push(' ');
        }
        h.push('\n');
        let mut b = vec![0x93, b'N', b'U', b'M', b'P', b'Y', 1, 0];
        b.extend_from_slice(&(h.len() as u16).to_le_bytes());
        b.extend_from_slice(h.as_bytes());
        b.extend_from_slice(payload);
        b
    }

    fn memchr_all(hay: &[u8], needle: &[u8]) -> Vec<usize> {
        let mut out = Vec::new();
        if needle.is_empty() || hay.len() < needle.len() {
            return out;
        }
        for i in 0..=hay.len() - needle.len() {
            if &hay[i..i + needle.len()] == needle {
                out.push(i);
            }
        }
        out
    }

    fn tmp_npz(tag: &str, bytes: &[u8]) -> String {
        let p = std::env::temp_dir().join(format!(
            "scrybox-npz-{tag}-{}-{:?}.npz",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::write(&p, bytes).unwrap();
        p.to_string_lossy().to_string()
    }

    #[test]
    fn load_npz_members_streams_wanted_only_and_matches_load_npz() {
        // STORED embeddings, DEFLATE ids (like milo-mtg.npz), plus a
        // deliberately-corrupt third member nobody asked for: load_npz fails
        // the whole file only when the corrupt member is REQUESTED — with
        // wanted-only parsing it never even gets decoded.
        let emb = npy(
            "<f4",
            "(2, 2)",
            &[
                1.5f32.to_le_bytes(),
                (-2.25f32).to_le_bytes(),
                0.0f32.to_le_bytes(),
                7.0f32.to_le_bytes(),
            ]
            .concat(),
        );
        // <U4 x2: "ab\0\0" and "c\0\0\0" in UTF-32LE, wrapped as a real .npy.
        let mut ids_raw = Vec::new();
        for ch in ["ab\0", "c\0"] {
            for c in ch.encode_utf16().chain(std::iter::once(0)) {
                ids_raw.extend_from_slice(&u32::from(c).to_le_bytes());
            }
        }
        let ids = npy("<U4", "(2,)", &ids_raw);
        let file = tmp_npz(
            "ok",
            &zip_build(&[
                ("embeddings.npy", &emb, 0),
                ("card_ids.npy", &ids, 8),
                ("broken.npy", b"not-npy-bytes-at-all", 0),
            ]),
        );
        let got = load_npz_members(&file, &["embeddings", "card_ids"]).unwrap();
        assert!(!got.contains_key("broken"));
        match &got["embeddings"] {
            Ok(Npy {
                data: NpyData::F32(v),
                shape,
                ..
            }) => {
                assert_eq!(v, &vec![1.5, -2.25, 0.0, 7.0]);
                assert_eq!(shape, &vec![2, 2]);
            }
            other => panic!("bad embeddings: {other:?}"),
        }
        match &got["card_ids"] {
            Ok(Npy {
                data: NpyData::Str(v),
                ..
            }) => assert_eq!(v, &vec!["ab".to_string(), "c".to_string()]),
            other => panic!("bad ids: {other:?}"),
        }
        // load_npz (the whole-map twin) agrees on the requested members.
        let all = load_npz(&file).unwrap();
        assert!(matches!(all.get("broken"), Some(Err(_))));
        fs::remove_file(&file).ok();
    }

    #[test]
    fn load_npz_members_error_semantics() {
        let emb = npy("<f4", "(1,)", &1.0f32.to_le_bytes());
        // Missing member => simply absent (caller's ok_or string fires).
        let file = tmp_npz("missing", &zip_build(&[("embeddings.npy", &emb, 0)]));
        let got = load_npz_members(&file, &["embeddings", "card_ids"]).unwrap();
        assert!(got.contains_key("embeddings"));
        assert!(!got.contains_key("card_ids"));
        fs::remove_file(&file).ok();
        // Empty member => per-member Err with the load_npz string.
        let file = tmp_npz("empty", &zip_build(&[("card_ids.npy", &[], 0)]));
        let got = load_npz_members(&file, &["card_ids"]).unwrap();
        assert!(
            matches!(&got["card_ids"], Err(e) if e == "npz member 'card_ids.npy' is empty"),
            "{:?}",
            got["card_ids"]
        );
        fs::remove_file(&file).ok();
        // A corrupt member among wanted ones surfaces as an inflate error for
        // THAT member only: store bytes that are not a valid deflate stream
        // (0x07 => BFINAL=1, BTYPE=11 = invalid block type) and patch both
        // method fields to 8 afterwards (zip_build itself always compresses).
        let mut bytes = zip_build(&[
            ("embeddings.npy", &emb, 0),
            ("card_ids.npy", &[0x07u8; 8], 0),
        ]);
        for idx in memchr_all(&bytes, b"card_ids.npy") {
            // name sits directly after the 30-byte local header / 46-byte central record
            let (hdr, moff) = if idx >= 30 && bytes[idx - 30..idx - 26] == *b"PK\x03\x04" {
                (idx - 30, 8)
            } else if idx >= 46 && bytes[idx - 46..idx - 42] == *b"PK\x01\x02" {
                (idx - 46, 10)
            } else {
                continue;
            };
            bytes[hdr + moff..hdr + moff + 2].copy_from_slice(&8u16.to_le_bytes());
        }
        let file = tmp_npz("corrupt", &bytes);
        let got = load_npz_members(&file, &["embeddings", "card_ids"]);
        match got {
            Err(e) => assert!(e.starts_with("zip inflate card_ids.npy"), "{e}"),
            Ok(m) => panic!("expected inflate error, got {:?}", m.get("card_ids")),
        }
        fs::remove_file(&file).ok();
    }

    #[test]
    fn parse_npy_truncated_body_never_panics() {
        // Numeric: shape says 4 f4 elements, body carries 3 complete ones =>
        // decode stops at the last full chunk (old code sliced out of bounds).
        let full = npy(
            "<f4",
            "(4,)",
            &[
                1.0f32.to_le_bytes(),
                2.0f32.to_le_bytes(),
                3.0f32.to_le_bytes(),
            ]
            .concat(),
        );
        match parse_npy(&full) {
            Ok(Npy {
                data: NpyData::F32(v),
                shape,
                ..
            }) => {
                assert_eq!(v, vec![1.0, 2.0, 3.0]);
                assert_eq!(shape, vec![4]);
            }
            other => panic!("bad truncated f4: {other:?}"),
        }
        // A mid-element truncation drops the partial element.
        let mut partial = full.clone();
        partial.truncate(full.len() - 2);
        drop(full);
        match parse_npy(&partial) {
            Ok(Npy {
                data: NpyData::F32(v),
                ..
            }) => assert_eq!(v, vec![1.0, 2.0]),
            other => panic!("bad partial f4: {other:?}"),
        }
        // <U2 x3 UTF-32LE rows, body holds row 0 fully, row 1 half, row 2 absent.
        let mut raw = Vec::new();
        for ch in ['a', 'b', 'c'] {
            raw.extend_from_slice(&u32::from(ch).to_le_bytes());
        }
        let u = npy("<U2", "(3,)", &raw);
        match parse_npy(&u) {
            Ok(Npy {
                data: NpyData::Str(v),
                ..
            }) => assert_eq!(v, vec!["ab".to_string(), "c".to_string(), String::new()]),
            other => panic!("bad truncated <U: {other:?}"),
        }
        // |S3 x3 ascii rows, same truncation: last row decodes empty.
        let s = npy("|S3", "(3,)", b"ab");
        match parse_npy(&s) {
            Ok(Npy {
                data: NpyData::Str(v),
                ..
            }) => assert_eq!(v, vec!["ab".to_string(), String::new(), String::new()]),
            other => panic!("bad truncated |S: {other:?}"),
        }
    }

    #[test]
    fn parse_npy_truncated_v2_header_returns_error() {
        fn npy_v2(descr: &str, shape: &str, payload: &[u8], hlen_override: Option<u32>) -> Vec<u8> {
            let mut h =
                format!("{{'descr': '{descr}', 'fortran_order': False, 'shape': {shape}, }}");
            while (12 + 4 + h.len() + 1) % 64 != 0 {
                h.push(' ');
            }
            h.push('\n');
            let mut b = vec![0x93, b'N', b'U', b'M', b'P', b'Y', 2, 0];
            b.extend_from_slice(&hlen_override.unwrap_or(h.len() as u32).to_le_bytes());
            b.extend_from_slice(h.as_bytes());
            b.extend_from_slice(payload);
            b
        }
        let good = npy_v2("<f4", "(1,)", &1.0f32.to_le_bytes(), None);
        assert!(parse_npy(&good).is_ok(), "v2 fixture must parse");
        // Header-length field itself cut off (< 12-byte v2 preamble).
        let mut short_preamble = good;
        short_preamble.truncate(10);
        assert_eq!(
            parse_npy(&short_preamble).unwrap_err(),
            "truncated npy header"
        );
        // Declared header length runs past end of file.
        let over = npy_v2("<f4", "(1,)", &1.0f32.to_le_bytes(), Some(100_000));
        assert_eq!(parse_npy(&over).unwrap_err(), "truncated npy header");
        // Header bytes present but body missing entirely: header parses,
        // decoders yield zero rows rather than panicking.
        let no_body = npy_v2("<f4", "(4,)", &[], None);
        match parse_npy(&no_body) {
            Ok(Npy {
                data: NpyData::F32(v),
                ..
            }) => assert_eq!(v, Vec::<f32>::new()),
            other => panic!("bad bodyless v2: {other:?}"),
        }
        // v1 preamble cut mid-length-field is still the not-npy/truncation guard.
        let mut v1_short = npy("<f4", "(1,)", &1.0f32.to_le_bytes());
        v1_short.truncate(6);
        assert_eq!(parse_npy(&v1_short).unwrap_err(), "not npy");
    }

    #[test]
    fn parse_npy_bad_fixed_width_descr_errors() {
        assert_eq!(
            parse_npy(&npy("<Uxx", "(1,)", &[])).unwrap_err(),
            "bad <U width"
        );
        assert_eq!(
            parse_npy(&npy("|Sxx", "(1,)", &[])).unwrap_err(),
            "bad |S width"
        );
    }

    #[test]
    fn split_digits_shapes() {
        assert_eq!(split_digits("109711, 128, "), vec![109_711usize, 128]);
        assert_eq!(split_digits("(4,)"), vec![4]);
        assert_eq!(split_digits(""), Vec::<usize>::new());
    }

    #[test]
    fn regex_header_fields() {
        let h = "{'descr': '<f4', 'fortran_order': False, 'shape': (3, 2), }";
        assert_eq!(regex_capture(h, r"'descr':\s*'([^']+)'").unwrap(), "<f4");
        assert_eq!(
            regex_capture(h, r"'fortran_order':\s*(True|False)").unwrap(),
            "False"
        );
        assert_eq!(regex_capture(h, r"'shape':\s*\(([^)]*)\)").unwrap(), "3, 2");
    }

    #[test]
    fn parse_npy_f4_and_u_strings() {
        // Hand-build a v1 header npy: <f4, shape (2,), 4 bytes.
        let mut b: Vec<u8> = vec![0x93, b'N', b'U', b'M', b'P', b'Y', 1, 0];
        let header = "{'descr': '<f4', 'fortran_order': False, 'shape': (2,), }          ";
        b.extend_from_slice(&(header.len() as u16).to_le_bytes());
        b.extend_from_slice(header.as_bytes());
        b.extend_from_slice(&1.5f32.to_le_bytes());
        b.extend_from_slice(&(-2.25f32).to_le_bytes());
        let npy = parse_npy(&b).unwrap();
        assert_eq!(npy.shape, vec![2]);
        match npy.data {
            NpyData::F32(v) => assert_eq!(v, vec![1.5, -2.25]),
            _ => panic!("wrong dtype"),
        }
    }
}
