//! Pure-Rust WeChat 4.2.1 media decoders: `.dat` (plain XOR, V1, V2), `WXGF`,
//! and Channels encrypted video (`ISAAC64`).
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use aes::{
    cipher::{generic_array::GenericArray, BlockDecrypt, KeyInit},
    Aes128,
};
use anyhow::{bail, ensure, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use md5::{Digest as _, Md5};

const V1_MAGIC: &[u8; 6] = b"\x07\x08V1\x08\x07";
const V2_MAGIC: &[u8; 6] = b"\x07\x08V2\x08\x07";
const V1_AES_KEY: &[u8; 16] = b"cfcd208495d565ef"; // md5("0")[:16]
const V1_V2_HEADER_LEN: usize = 15;
const CHANNELS_ENCRYPT_LEN: usize = 128 * 1024;

/// Known image magic prefixes used for single-byte XOR detection.
const IMAGE_MAGICS: &[(&[u8], &str)] = &[
    (&[0xFF, 0xD8, 0xFF], "image/jpeg"),
    (&[0x89, 0x50, 0x4E, 0x47], "image/png"),
    (b"GIF8", "image/gif"),
    (b"RIFF", "image/webp"),
    (&[0x49, 0x49, 0x2A, 0x00], "image/tiff"),
    (&[0x4D, 0x4D, 0x00, 0x2A], "image/tiff"),
    (b"wxgf", "application/x-wxgf"),
];

/// Compute the per-account V2 AES-128-ECB key from `uin` and `wxid`.
pub fn derive_v2_aes_key(uin: &str, wxid: &str) -> [u8; 16] {
    let hex_digest = hex::encode(Md5::digest(format!("{uin}{wxid}").as_bytes()));
    let mut key = [0u8; 16];
    key.copy_from_slice(&hex_digest.as_bytes()[..16]);
    key
}

/// Attempt to load the V2 AES-128-ECB key from `WX_DB_WECHAT_V2_KEY` (16-byte ASCII or 32-char hex)
/// or derive it automatically from WeChat's `config.ini` (`last_uin`).
pub fn discover_v2_aes_key(wechat_account_dir: &Path, wxid: &str) -> Option<[u8; 16]> {
    if let Ok(env_val) = std::env::var("WX_DB_WECHAT_V2_KEY") {
        let s = env_val.trim();
        if s.len() == 16 {
            let mut key = [0u8; 16];
            key.copy_from_slice(s.as_bytes());
            return Some(key);
        }
        if s.len() == 32 {
            if let Ok(bytes) = hex::decode(s) {
                if bytes.len() == 16 {
                    let mut key = [0u8; 16];
                    key.copy_from_slice(&bytes);
                    return Some(key);
                }
            }
        }
    }
    // Walk up to `Documents/app_data/radium/ilink/<hash>/kvcomm/config.ini`.
    let docs_dir = wechat_account_dir.parent()?.parent()?;
    let ilink = docs_dir.join("app_data/radium/ilink");
    let entries = fs::read_dir(ilink).ok()?;
    for entry in entries.flatten() {
        let cfg = entry.path().join("kvcomm/config.ini");
        if let Ok(text) = fs::read_to_string(cfg) {
            for line in text.lines() {
                if let Some(b64) = line.trim().strip_prefix("last_uin=") {
                    if let Ok(decoded) = BASE64.decode(b64.trim()) {
                        if let Ok(uin) = String::from_utf8(decoded) {
                            let u = uin.trim();
                            if !u.is_empty() {
                                return Some(derive_v2_aes_key(u, wxid));
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// Majority-vote the 1-byte XOR tail key from `_t.dat` JPEG thumbnails (`FF D9` trailer).
pub fn detect_xor_tail_key(attach_root: &Path) -> Option<u8> {
    let mut votes: HashMap<u8, usize> = HashMap::new();
    let mut inspected = 0usize;
    collect_thumb_votes(attach_root, &mut votes, &mut inspected);
    votes
        .into_iter()
        .max_by_key(|&(_, count)| count)
        .map(|(k, _)| k)
}

fn collect_thumb_votes(dir: &Path, votes: &mut HashMap<u8, usize>, inspected: &mut usize) {
    if *inspected >= 64 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if *inspected >= 64 {
            return;
        }
        let p = entry.path();
        if p.is_dir() {
            collect_thumb_votes(&p, votes, inspected);
        } else if p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("_t.dat"))
        {
            if let Ok(mut f) = File::open(&p) {
                if f.seek(SeekFrom::End(-2)).is_ok() {
                    let mut tail = [0u8; 2];
                    if f.read_exact(&mut tail).is_ok() {
                        let k1 = tail[0] ^ 0xFF;
                        let k2 = tail[1] ^ 0xD9;
                        if k1 == k2 {
                            *votes.entry(k1).or_default() += 1;
                        }
                        *inspected += 1;
                    }
                }
            }
        }
    }
}

/// Decode a WeChat `.dat` (or extensionless `Rec/` image) file into standard image bytes + MIME.
pub fn decode_dat(
    raw: &[u8],
    v2_aes_key: Option<[u8; 16]>,
    xor_tail_key: Option<u8>,
) -> Result<(Vec<u8>, &'static str)> {
    ensure!(raw.len() >= 4, "media file too small ({} bytes)", raw.len());

    // Already plaintext standard image?
    if let Some(mime) = sniff_plain_magic(raw) {
        return maybe_unwrap_wxgf(raw.to_vec(), mime);
    }

    // V1 / V2 hybrid AES-128-ECB + raw middle + XOR tail.
    if raw.len() >= V1_V2_HEADER_LEN && (&raw[..6] == V1_MAGIC || &raw[..6] == V2_MAGIC) {
        let key = if &raw[..6] == V1_MAGIC {
            *V1_AES_KEY
        } else {
            v2_aes_key.ok_or_else(|| {
                anyhow::anyhow!("V2 .dat image encountered but V2 AES key is unavailable")
            })?
        };
        let aes_size = u32::from_le_bytes(raw[6..10].try_into().unwrap()) as usize;
        let xor_size = u32::from_le_bytes(raw[10..14].try_into().unwrap()) as usize;
        let body = &raw[V1_V2_HEADER_LEN..];
        // PKCS7 padding always appends 1..=16 bytes, so an exact 16-byte multiple
        // (such as WeChat's standard aes_size = 1024) occupies aes_size + 16 bytes.
        let aes_padded = if aes_size == 0 {
            0
        } else {
            aes_size + (16 - (aes_size % 16))
        };
        ensure!(
            aes_padded <= body.len() && xor_size <= body.len() - aes_padded,
            "invalid V1/V2 .dat sizes (aes={aes_size}, xor={xor_size}, body={})",
            body.len()
        );

        let mut out = Vec::with_capacity(body.len());
        if aes_padded > 0 {
            let cipher = Aes128::new(GenericArray::from_slice(&key));
            let mut dec_head = body[..aes_padded].to_vec();
            for blk in dec_head.as_chunks_mut::<16>().0 {
                cipher.decrypt_block(GenericArray::from_mut_slice(blk));
            }
            // Strip PKCS7 padding if present and valid.
            if let Some(&pad) = dec_head.last() {
                let p = pad as usize;
                if (1..=16).contains(&p)
                    && dec_head.len() >= p
                    && dec_head[dec_head.len() - p..].iter().all(|&b| b == pad)
                {
                    dec_head.truncate(dec_head.len() - p);
                }
            }
            out.extend_from_slice(&dec_head);
        }

        let mid_end = body.len() - xor_size;
        out.extend_from_slice(&body[aes_padded..mid_end]);

        if xor_size > 0 {
            let tail = &body[mid_end..];
            let k = match xor_tail_key {
                Some(k) => k,
                None if tail.len() >= 2
                    && (tail[tail.len() - 2] ^ 0xFF) == (tail[tail.len() - 1] ^ 0xD9) =>
                {
                    tail[tail.len() - 1] ^ 0xD9
                }
                None => {
                    bail!("V1/V2 .dat non-JPEG XOR tail cannot be decoded without xor_tail_key");
                }
            };
            for &b in tail {
                out.push(b ^ k);
            }
        }

        let mime = sniff_plain_magic(&out).unwrap_or("application/octet-stream");
        return maybe_unwrap_wxgf(out, mime);
    }

    // Legacy single-byte XOR `.dat`.
    for &(magic, mime) in IMAGE_MAGICS {
        if raw.len() >= magic.len() {
            let key = raw[0] ^ magic[0];
            if magic.iter().enumerate().all(|(i, &m)| (raw[i] ^ key) == m) {
                let decoded: Vec<u8> = raw.iter().map(|&b| b ^ key).collect();
                return maybe_unwrap_wxgf(decoded, mime);
            }
        }
    }

    bail!("unrecognized .dat image format");
}

fn sniff_plain_magic(data: &[u8]) -> Option<&'static str> {
    for &(magic, mime) in IMAGE_MAGICS {
        if data.starts_with(magic) {
            return Some(mime);
        }
    }
    None
}

fn maybe_unwrap_wxgf(bytes: Vec<u8>, mime: &'static str) -> Result<(Vec<u8>, &'static str)> {
    if mime != "application/x-wxgf" {
        return Ok((bytes, mime));
    }
    // Check first 16 KiB (wide enough to skip embedded Display P3 / ICC profiles) for JPG/PNG/HEVC.
    let scan_end = bytes.len().min(16_384);
    let header = &bytes[..scan_end];
    if let Some(pos) = find_jpeg_start(header) {
        return Ok((bytes[pos..].to_vec(), "image/jpeg"));
    }
    if let Some(pos) = find_subslice(header, &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Ok((bytes[pos..].to_vec(), "image/png"));
    }
    // Extract raw HEVC bitstream (skip leading ICC profile bytes and dual-plane `wxgf\x12`
    // monochrome alpha masks so the stored blob starts at the real color VPS/SPS).
    if let Some(pos) = crate::media::raw_hevc_nal_offset(&bytes)
        .or_else(|| find_subslice(header, &[0x00, 0x00, 0x00, 0x01]))
        .or_else(|| find_subslice(header, &[0x00, 0x00, 0x01]))
    {
        return Ok((bytes[pos..].to_vec(), "video/hevc"));
    }
    Ok((bytes, "application/x-wxgf"))
}

/// Match `FF D8 FF <marker>` where `<marker>` is a real JPEG segment marker (APP0..APP15, DQT,
/// COM, SOF0, SOF2) so random `FF D8 FF` bytes inside HEVC/ICC payloads are not mis-sliced as JPEG.
fn find_jpeg_start(haystack: &[u8]) -> Option<usize> {
    haystack.windows(4).position(|w| {
        w[0] == 0xFF
            && w[1] == 0xD8
            && w[2] == 0xFF
            && matches!(w[3], 0xE0..=0xEF | 0xDB | 0xFE | 0xC0 | 0xC2)
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Decode a WeChat Channels encrypted MP4 by XORing the first 128 KiB with `ISAAC64(seed)`.
pub fn decode_channels_video(raw: &[u8], seed: u64) -> Vec<u8> {
    let mut out = raw.to_vec();
    let enc_len = out.len().min(CHANNELS_ENCRYPT_LEN);
    let mut isaac = Isaac64::from_seed(seed);
    let mut i = 0usize;
    while i < enc_len {
        let key_word = isaac.next_u64().to_le_bytes();
        let take = (enc_len - i).min(8);
        for j in 0..take {
            out[i + j] ^= key_word[j];
        }
        i += take;
    }
    out
}

/// Minimal pure-Rust ISAAC-64 stream generator for WeChat Channels video decryption.
struct Isaac64 {
    randrsl: [u64; 256],
    randcnt: usize,
    mm: [u64; 256],
    aa: u64,
    bb: u64,
    cc: u64,
}

impl Isaac64 {
    fn from_seed(seed: u64) -> Self {
        let mut st = Self {
            randrsl: [0; 256],
            randcnt: 0,
            mm: [0; 256],
            aa: 0,
            bb: 0,
            cc: 0,
        };
        st.randrsl[0] = seed;
        st.init();
        st
    }

    fn init(&mut self) {
        let mut a = 0x9e37_79b9_7f4a_7c13u64;
        let mut b = a;
        let mut c = a;
        let mut d = a;
        let mut e = a;
        let mut f = a;
        let mut g = a;
        let mut h = a;

        macro_rules! mix {
            () => {
                a = a.wrapping_sub(e);
                f ^= h >> 9;
                h = h.wrapping_add(a);
                b = b.wrapping_sub(f);
                g ^= a << 9;
                a = a.wrapping_add(b);
                c = c.wrapping_sub(g);
                h ^= b >> 23;
                b = b.wrapping_add(c);
                d = d.wrapping_sub(h);
                a ^= c << 15;
                c = c.wrapping_add(d);
                e = e.wrapping_sub(a);
                b ^= d >> 14;
                d = d.wrapping_add(e);
                f = f.wrapping_sub(b);
                c ^= e << 20;
                e = e.wrapping_add(f);
                g = g.wrapping_sub(c);
                d ^= f >> 17;
                f = f.wrapping_add(g);
                h = h.wrapping_sub(d);
                e ^= g << 14;
                g = g.wrapping_add(h);
            };
        }

        for _ in 0..4 {
            mix!();
        }
        for i in (0..256).step_by(8) {
            a = a.wrapping_add(self.randrsl[i]);
            b = b.wrapping_add(self.randrsl[i + 1]);
            c = c.wrapping_add(self.randrsl[i + 2]);
            d = d.wrapping_add(self.randrsl[i + 3]);
            e = e.wrapping_add(self.randrsl[i + 4]);
            f = f.wrapping_add(self.randrsl[i + 5]);
            g = g.wrapping_add(self.randrsl[i + 6]);
            h = h.wrapping_add(self.randrsl[i + 7]);
            mix!();
            self.mm[i] = a;
            self.mm[i + 1] = b;
            self.mm[i + 2] = c;
            self.mm[i + 3] = d;
            self.mm[i + 4] = e;
            self.mm[i + 5] = f;
            self.mm[i + 6] = g;
            self.mm[i + 7] = h;
        }
        for i in (0..256).step_by(8) {
            a = a.wrapping_add(self.mm[i]);
            b = b.wrapping_add(self.mm[i + 1]);
            c = c.wrapping_add(self.mm[i + 2]);
            d = d.wrapping_add(self.mm[i + 3]);
            e = e.wrapping_add(self.mm[i + 4]);
            f = f.wrapping_add(self.mm[i + 5]);
            g = g.wrapping_add(self.mm[i + 6]);
            h = h.wrapping_add(self.mm[i + 7]);
            mix!();
            self.mm[i] = a;
            self.mm[i + 1] = b;
            self.mm[i + 2] = c;
            self.mm[i + 3] = d;
            self.mm[i + 4] = e;
            self.mm[i + 5] = f;
            self.mm[i + 6] = g;
            self.mm[i + 7] = h;
        }
        self.refill();
    }

    fn refill(&mut self) {
        self.cc = self.cc.wrapping_add(1);
        self.bb = self.bb.wrapping_add(self.cc);
        for i in 0..256 {
            let x = self.mm[i];
            self.aa = match i & 3 {
                0 => !(self.aa ^ (self.aa << 21)),
                1 => self.aa ^ (self.aa >> 5),
                2 => self.aa ^ (self.aa << 12),
                _ => self.aa ^ (self.aa >> 33),
            }
            .wrapping_add(self.mm[(i + 128) & 255]);
            let y = self.mm[((x >> 3) & 255) as usize]
                .wrapping_add(self.aa)
                .wrapping_add(self.bb);
            self.mm[i] = y;
            self.bb = self.mm[((y >> 11) & 255) as usize].wrapping_add(x);
            self.randrsl[i] = self.bb;
        }
        self.randcnt = 256;
    }

    fn next_u64(&mut self) -> u64 {
        if self.randcnt == 0 {
            self.refill();
        }
        self.randcnt -= 1;
        self.randrsl[255 - self.randcnt]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncrypt;

    #[test]
    fn decodes_plain_xor_v1_v2_wxgf_and_channels() -> Result<()> {
        // 1. Plain XOR JPEG.
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9];
        let xor_dat: Vec<u8> = jpeg.iter().map(|b| b ^ 0x5A).collect();
        let (dec, mime) = decode_dat(&xor_dat, None, None)?;
        assert_eq!(dec, jpeg);
        assert_eq!(mime, "image/jpeg");

        // 2. V2 AES-128-ECB + middle + XOR tail.
        let v2_key = derive_v2_aes_key("123456", "wxid_demo");
        let cipher = Aes128::new(GenericArray::from_slice(&v2_key));
        let mut head = [0u8; 16];
        head[..4].copy_from_slice(&[0x89, 0x50, 0x4E, 0x47]);
        head[4..16].fill(12); // PKCS7 padding of 12 bytes
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut head));

        let mut v2 = Vec::new();
        v2.extend_from_slice(V2_MAGIC);
        v2.extend_from_slice(&4u32.to_le_bytes()); // aes_size
        v2.extend_from_slice(&2u32.to_le_bytes()); // xor_size
        v2.push(0); // pad
        v2.extend_from_slice(&head);
        v2.extend_from_slice(b"MID");
        v2.extend_from_slice(&[0xAA ^ 0x33, 0xBB ^ 0x33]);

        let (dec_v2, mime_v2) = decode_dat(&v2, Some(v2_key), Some(0x33))?;
        assert_eq!(mime_v2, "image/png");
        assert_eq!(&dec_v2[..4], &[0x89, 0x50, 0x4E, 0x47]);
        assert_eq!(&dec_v2[4..7], b"MID");
        assert_eq!(&dec_v2[7..9], &[0xAA, 0xBB]);

        // 2b. V2 with aes_size an exact multiple of 16 (full 16-byte 0x10 PKCS7 block,
        // matching WeChat 4.2.1's standard aes_size = 1024 -> 1040 ciphertext bytes).
        let mut blk0 = [0u8; 16];
        blk0[..4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
        blk0[4..16].copy_from_slice(b"0123456789AB");
        let mut blk1 = [16u8; 16]; // full PKCS7 padding block
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut blk0));
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut blk1));

        let mut v2_exact = Vec::new();
        v2_exact.extend_from_slice(V2_MAGIC);
        v2_exact.extend_from_slice(&16u32.to_le_bytes()); // aes_size = 16 -> 32 padded bytes
        v2_exact.extend_from_slice(&2u32.to_le_bytes()); // xor_size = 2
        v2_exact.push(1);
        v2_exact.extend_from_slice(&blk0);
        v2_exact.extend_from_slice(&blk1);
        v2_exact.extend_from_slice(b"MID");
        v2_exact.extend_from_slice(&[0xFF ^ 0x1B, 0xD9 ^ 0x1B]);

        let (dec_exact, mime_exact) = decode_dat(&v2_exact, Some(v2_key), Some(0x1B))?;
        assert_eq!(mime_exact, "image/jpeg");
        assert_eq!(dec_exact.len(), 16 + 3 + 2);
        assert_eq!(&dec_exact[..4], &[0xFF, 0xD8, 0xFF, 0xE0]);
        assert_eq!(&dec_exact[4..16], b"0123456789AB");
        assert_eq!(&dec_exact[16..19], b"MID");
        assert_eq!(&dec_exact[19..21], &[0xFF, 0xD9]);

        // 3. WXGF with embedded JPEG.
        let mut wxgf = b"wxgf\x00\x01\x02\x03".to_vec();
        wxgf.extend_from_slice(&jpeg);
        let (dec_wx, mime_wx) = decode_dat(&wxgf, None, None)?;
        assert_eq!(mime_wx, "image/jpeg");
        assert_eq!(dec_wx, jpeg);

        // 4. Channels ISAAC64 symmetry.
        let mp4 = b"\x00\x00\x00\x18ftypmp42some-video-bytes".to_vec();
        let enc = decode_channels_video(&mp4, 987_654_321);
        assert_ne!(enc, mp4);
        assert_eq!(decode_channels_video(&enc, 987_654_321), mp4);

        // 5. V2 non-JPEG tail without xor_tail_key must fail rather than corrupting tail with k=0.
        let mut png_head = [0u8; 16];
        png_head[..8].copy_from_slice(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        png_head[8..16].fill(8);
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut png_head));
        let mut v2_png = Vec::new();
        v2_png.extend_from_slice(V2_MAGIC);
        v2_png.extend_from_slice(&8u32.to_le_bytes());
        v2_png.extend_from_slice(&4u32.to_le_bytes());
        v2_png.push(1);
        v2_png.extend_from_slice(&png_head);
        v2_png.extend_from_slice(&[0xAE ^ 0x42, 0x42 ^ 0x42, 0x60 ^ 0x42, 0x82 ^ 0x42]);
        assert!(
            decode_dat(&v2_png, Some(v2_key), None).is_err(),
            "non-JPEG V2 .dat with unknown xor_tail_key must not silently decode with k=0"
        );
        let (dec_png, mime_png) = decode_dat(&v2_png, Some(v2_key), Some(0x42))?;
        assert_eq!(mime_png, "image/png");
        assert_eq!(&dec_png[8..12], &[0xAE, 0x42, 0x60, 0x82]);

        // 6. WXGF with >4 KiB ICC profile containing spurious `00 00 00 01` and `FF D8 FF 2C`
        //    bytes must skip both and slice cleanly at the real HEVC VPS (`00 00 00 01 40 01`).
        let mut wxgf_icc = b"wxgf\x00\x01\x02\x03".to_vec();
        wxgf_icc.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x16, 0xCC, b'X', b'Y', b'Z', b' ']);
        wxgf_icc.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0x2C, 0x64, 0xA0]); // random non-JPEG marker
        wxgf_icc.resize(5000, 0xAA);
        let hevc_payload = [0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, 0xFF];
        wxgf_icc.extend_from_slice(&hevc_payload);
        let (dec_hevc, mime_hevc) = decode_dat(&wxgf_icc, None, None)?;
        assert_eq!(mime_hevc, "video/hevc");
        assert_eq!(dec_hevc, hevc_payload);

        // 7. Dual-plane `wxgf\x12`: skips monochrome alpha VPS (profile_idc = 4) and slices
        //    directly at the color Main VPS (profile_idc = 1).
        let mut wxgf_dual = b"wxgf\x12\x00\x02\x05".to_vec();
        wxgf_dual.resize(40, 0x00);
        wxgf_dual.extend_from_slice(&[
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x04, 0x08,
        ]);
        wxgf_dual.resize(217, 0x22);
        let color_plane = [
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0xAA,
        ];
        wxgf_dual.extend_from_slice(&color_plane);
        let (dec_dual, mime_dual) = decode_dat(&wxgf_dual, None, None)?;
        assert_eq!(mime_dual, "video/hevc");
        assert_eq!(dec_dual, color_plane);
        Ok(())
    }
}
