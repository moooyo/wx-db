use std::collections::HashMap;
use std::fs;
use std::path::Path;

use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes128;
use base64::Engine;
use md5::{Digest, Md5};

use crate::error::CollectorError;

const V1_MAGIC: &[u8; 6] = b"\x07\x08V1\x08\x07";
const V2_MAGIC: &[u8; 6] = b"\x07\x08V2\x08\x07";
const V1_FIXED_KEY: &[u8; 16] = b"cfcd208495d565ef";
const HEADER_SIZE: usize = 15;

const IMAGE_MAGICS: &[(&[u8], ImageType)] = &[
    (b"wxgf", ImageType::Wxgf),
    (&[0x89, 0x50, 0x4E, 0x47], ImageType::Png),
    (&[0x47, 0x49, 0x46, 0x38], ImageType::Gif),
    (&[0x49, 0x49, 0x2A, 0x00], ImageType::Tif),
    (&[0x52, 0x49, 0x46, 0x46], ImageType::Webp),
    (&[0xFF, 0xD8, 0xFF], ImageType::Jpg),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatFormat {
    Xor,
    V1,
    V2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageType {
    Jpg,
    Png,
    Gif,
    Webp,
    Tif,
    Bmp,
    Wxgf,
    Unknown,
}

impl ImageType {
    pub fn ext(&self) -> &'static str {
        match self {
            Self::Jpg => "jpg",
            Self::Png => "png",
            Self::Gif => "gif",
            Self::Webp => "webp",
            Self::Tif => "tif",
            Self::Bmp => "bmp",
            Self::Wxgf => "wxgf",
            Self::Unknown => "bin",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DatDecryptOptions {
    pub v2_aes_key: Option<[u8; 16]>,
    pub xor_key: Option<u8>,
}

#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub data: Vec<u8>,
    pub format: DatFormat,
    pub image_type: ImageType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WxgfContent {
    EmbeddedImage { data: Vec<u8>, ext: &'static str },
    Hevc(Vec<u8>),
}

/// Derive the 16-byte ASCII V2 AES-128-ECB key: `MD5(format!("{uin}{wxid}")).hex()[..16]`.
pub fn derive_v2_aes_key(uin: &str, wxid: &str) -> [u8; 16] {
    let mut hasher = Md5::new();
    hasher.update(format!("{uin}{wxid}").as_bytes());
    let hex_str = hex::encode(hasher.finalize());
    let mut key = [0u8; 16];
    key.copy_from_slice(&hex_str.as_bytes()[..16]);
    key
}

/// Automatically read `last_uin=<base64>` from macOS WeChat's `app_data/radium/ilink/.../kvcomm/config.ini`.
pub fn read_uin_from_account_dir(account_dir: &Path) -> Result<String, CollectorError> {
    let suffix = account_dir
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|s| s.rsplit_once('_'))
        .map(|(_, tail)| tail.to_string())
        .filter(|tail| tail.len() == 4);

    let candidates = [
        account_dir.join("app_data/radium/ilink"),
        account_dir.join("../../app_data/radium/ilink"),
    ];

    for ilink in candidates {
        if !ilink.is_dir() {
            continue;
        }
        let mut entries: Vec<_> = fs::read_dir(&ilink)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .collect();

        if let Some(ref suf) = suffix {
            entries.sort_by_key(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with(suf) { 0 } else { 1 }
            });
        }

        for entry in entries {
            let cfg = entry.path().join("kvcomm/config.ini");
            if !cfg.is_file() {
                continue;
            }
            if let Ok(text) = fs::read_to_string(&cfg) {
                if let Some(uin) = parse_last_uin(&text) {
                    return Ok(uin);
                }
            }
        }
    }

    Err(CollectorError::MediaKeyMissing(
        "could not locate last_uin in ilink config.ini".into(),
    ))
}

fn parse_last_uin(content: &str) -> Option<String> {
    for line in content.lines() {
        if let Some(b64) = line.trim().strip_prefix("last_uin=") {
            let b64 = b64.trim();
            if b64.is_empty() {
                continue;
            }
            let decoded = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
            let uin = String::from_utf8(decoded).ok()?;
            if !uin.is_empty() && uin.chars().all(|c| c.is_ascii_digit()) {
                return Some(uin);
            }
        }
    }
    None
}

pub fn detect_dat_format(data: &[u8]) -> Option<DatFormat> {
    if data.len() < 6 {
        return None;
    }
    if &data[..6] == V1_MAGIC {
        Some(DatFormat::V1)
    } else if &data[..6] == V2_MAGIC {
        Some(DatFormat::V2)
    } else {
        None
    }
}

pub fn detect_image_type(data: &[u8]) -> ImageType {
    if data.len() >= 4 && &data[..4] == b"wxgf" {
        return ImageType::Wxgf;
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return ImageType::Webp;
    }
    for &(magic, kind) in IMAGE_MAGICS {
        if kind == ImageType::Webp {
            continue;
        }
        if data.len() >= magic.len() && &data[..magic.len()] == magic {
            return kind;
        }
    }
    if data.len() >= 2 && data[..2] == [0x42, 0x4D] {
        return ImageType::Bmp;
    }
    ImageType::Unknown
}

/// Decrypt a WeChat `.dat` image (XOR, V1, or V2).
pub fn decrypt_dat(data: &[u8], opts: &DatDecryptOptions) -> Result<DecodedImage, CollectorError> {
    if data.len() < 3 {
        return Err(CollectorError::InvalidMedia("dat payload too short".into()));
    }
    match detect_dat_format(data) {
        Some(DatFormat::V1) => decrypt_v1_v2(data, V1_FIXED_KEY, opts.xor_key, DatFormat::V1),
        Some(DatFormat::V2) => {
            let key = opts
                .v2_aes_key
                .as_ref()
                .ok_or_else(|| CollectorError::MediaKeyMissing("V2 AES key required".into()))?;
            decrypt_v1_v2(data, key, opts.xor_key, DatFormat::V2)
        }
        None => decrypt_xor(data),
        Some(DatFormat::Xor) => unreachable!(),
    }
}

fn decrypt_xor(data: &[u8]) -> Result<DecodedImage, CollectorError> {
    for &(magic, _) in IMAGE_MAGICS {
        if data.len() < magic.len() {
            continue;
        }
        let key = data[0] ^ magic[0];
        if magic.iter().enumerate().all(|(i, &m)| data[i] ^ key == m) {
            let decoded: Vec<u8> = data.iter().map(|b| b ^ key).collect();
            let image_type = detect_image_type(&decoded);
            return Ok(DecodedImage {
                data: decoded,
                format: DatFormat::Xor,
                image_type,
            });
        }
    }
    Err(CollectorError::MediaKeyMissing(
        "failed to detect XOR key from image magic".into(),
    ))
}

fn decrypt_v1_v2(
    data: &[u8],
    aes_key: &[u8; 16],
    xor_key: Option<u8>,
    format: DatFormat,
) -> Result<DecodedImage, CollectorError> {
    if data.len() < HEADER_SIZE {
        return Err(CollectorError::InvalidMedia("V1/V2 header truncated".into()));
    }
    let aes_size = u32::from_le_bytes(data[6..10].try_into().unwrap()) as usize;
    let xor_size = u32::from_le_bytes(data[10..14].try_into().unwrap()) as usize;
    let aligned_aes = (aes_size / 16 + 1) * 16;

    let payload = &data[HEADER_SIZE..];
    if aligned_aes > payload.len() {
        return Err(CollectorError::InvalidMedia(
            "aligned AES section exceeds payload length".into(),
        ));
    }

    let aes_plain = aes128_ecb_pkcs7_decrypt(&payload[..aligned_aes], aes_key)?;
    let aes_out = &aes_plain[..aes_plain.len().min(aes_size)];

    let raw_end = payload.len().saturating_sub(xor_size);
    let raw_mid = if aligned_aes < raw_end {
        &payload[aligned_aes..raw_end]
    } else {
        &[]
    };

    let xor_tail = &payload[raw_end..];
    let mut out = Vec::with_capacity(aes_out.len() + raw_mid.len() + xor_tail.len());
    out.extend_from_slice(aes_out);
    out.extend_from_slice(raw_mid);
    if !xor_tail.is_empty() {
        let k = xor_key.unwrap_or(0x37);
        out.extend(xor_tail.iter().map(|b| b ^ k));
    }

    let image_type = detect_image_type(&out);
    Ok(DecodedImage {
        data: out,
        format,
        image_type,
    })
}

fn aes128_ecb_pkcs7_decrypt(ct: &[u8], key: &[u8; 16]) -> Result<Vec<u8>, CollectorError> {
    if ct.is_empty() {
        return Ok(Vec::new());
    }
    if ct.len() % 16 != 0 {
        return Err(CollectorError::AesFailed(
            "ECB ciphertext not a multiple of 16 bytes".into(),
        ));
    }
    let cipher = Aes128::new(key.into());
    let mut buf = ct.to_vec();
    for block in buf.chunks_exact_mut(16) {
        cipher.decrypt_block(block.into());
    }
    let pad = *buf.last().unwrap() as usize;
    if pad == 0 || pad > 16 || !buf[buf.len() - pad..].iter().all(|&b| b as usize == pad) {
        return Err(CollectorError::AesFailed(
            "invalid PKCS7 padding in .dat header".into(),
        ));
    }
    buf.truncate(buf.len() - pad);
    Ok(buf)
}

/// Auto-detect the single-byte XOR key via majority voting on JPEG `FF D9` endings across `_t.dat` files.
pub fn detect_xor_key(attach_dir: &Path) -> Option<u8> {
    let mut votes: HashMap<u8, usize> = HashMap::new();
    collect_xor_votes(attach_dir, &mut votes, 0);
    votes
        .into_iter()
        .max_by_key(|&(_, count)| count)
        .map(|(k, _)| k)
}

fn collect_xor_votes(dir: &Path, votes: &mut HashMap<u8, usize>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            collect_xor_votes(&entry.path(), votes, depth + 1);
        } else if ft.is_file() && entry.file_name().to_string_lossy().ends_with("_t.dat") {
            let Ok(data) = fs::read(entry.path()) else {
                continue;
            };
            if data.len() < 2 {
                continue;
            }
            if data.len() >= HEADER_SIZE + 2 && detect_dat_format(&data).is_some() {
                let xor_size = u32::from_le_bytes(data[10..14].try_into().unwrap()) as usize;
                if xor_size < 2 {
                    continue;
                }
            }
            let pen = data[data.len() - 2];
            let last = data[data.len() - 1];
            let candidate = pen ^ 0xFF;
            if last ^ 0xD9 == candidate {
                *votes.entry(candidate).or_insert(0) += 1;
            }
        }
    }
}

/// Parse a `wxgf` container into either an embedded JPG/PNG or a raw HEVC bitstream.
pub fn parse_wxgf(data: &[u8]) -> Result<WxgfContent, CollectorError> {
    if data.len() < 4 || &data[..4] != b"wxgf" {
        return Err(CollectorError::InvalidMedia("not a wxgf container".into()));
    }
    let limit = data.len().min(4096);
    for i in 4..limit {
        if i + 3 <= data.len() && data[i..i + 3] == [0xFF, 0xD8, 0xFF] {
            return Ok(WxgfContent::EmbeddedImage {
                data: data[i..].to_vec(),
                ext: "jpg",
            });
        }
        if i + 4 <= data.len() && data[i..i + 4] == [0x89, 0x50, 0x4E, 0x47] {
            return Ok(WxgfContent::EmbeddedImage {
                data: data[i..].to_vec(),
                ext: "png",
            });
        }
    }
    for start_code in [&[0x00, 0x00, 0x00, 0x01][..], &[0x00, 0x00, 0x01][..]] {
        if let Some(pos) = data.windows(start_code.len()).position(|w| w == start_code) {
            return Ok(WxgfContent::Hevc(data[pos..].to_vec()));
        }
    }
    Err(CollectorError::InvalidMedia(
        "no embedded image or HEVC stream found in wxgf".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncrypt;

    #[test]
    fn xor_dat_decodes_jpeg() {
        let plain = [0xFF, 0xD8, 0xFF, 0xE0, 0x11, 0x22, 0xFF, 0xD9];
        let enc: Vec<u8> = plain.iter().map(|b| b ^ 0xA5).collect();
        let decoded = decrypt_dat(&enc, &DatDecryptOptions::default()).unwrap();
        assert_eq!(decoded.format, DatFormat::Xor);
        assert_eq!(decoded.image_type, ImageType::Jpg);
        assert_eq!(decoded.data, plain);
    }

    #[test]
    fn v2_dat_roundtrip_with_derived_key() {
        let key = derive_v2_aes_key("1234567890", "wxid_demo");
        let head = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]; // 8 bytes PNG header
        let mid = b"MIDDLE";
        let tail = [0xAA, 0xBB, 0xFF, 0xD9];
        let xor_k = 0x5C_u8;

        // PKCS7 pad head (8 bytes -> 16 bytes with pad=8)
        let mut aes_block = [8u8; 16];
        aes_block[..8].copy_from_slice(&head);
        Aes128::new((&key).into()).encrypt_block((&mut aes_block).into());

        let mut blob = Vec::new();
        blob.extend_from_slice(V2_MAGIC);
        blob.extend_from_slice(&(head.len() as u32).to_le_bytes());
        blob.extend_from_slice(&(tail.len() as u32).to_le_bytes());
        blob.push(0);
        blob.extend_from_slice(&aes_block);
        blob.extend_from_slice(mid);
        blob.extend(tail.iter().map(|b| b ^ xor_k));

        let decoded = decrypt_dat(
            &blob,
            &DatDecryptOptions {
                v2_aes_key: Some(key),
                xor_key: Some(xor_k),
            },
        )
        .unwrap();

        assert_eq!(decoded.format, DatFormat::V2);
        assert_eq!(decoded.image_type, ImageType::Png);
        let mut expected = Vec::new();
        expected.extend_from_slice(&head);
        expected.extend_from_slice(mid);
        expected.extend_from_slice(&tail);
        assert_eq!(decoded.data, expected);
    }

    #[test]
    fn wxgf_extracts_embedded_jpg_and_hevc() {
        let mut with_jpg = b"wxgf\x00\x00\x00\x00".to_vec();
        with_jpg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
        assert!(matches!(
            parse_wxgf(&with_jpg).unwrap(),
            WxgfContent::EmbeddedImage { ext: "jpg", .. }
        ));

        let mut with_hevc = b"wxgf\x01\x02".to_vec();
        with_hevc.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x40, 0x01]);
        assert!(matches!(
            parse_wxgf(&with_hevc).unwrap(),
            WxgfContent::Hevc(_)
        ));
    }
}
