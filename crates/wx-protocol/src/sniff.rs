//! Pure magic-byte sniffers for raster images, WXGF containers, and Annex-B HEVC NAL bitstreams.

fn is_bmp(bytes: &[u8]) -> bool {
    if bytes.len() < 18 || &bytes[0..2] != b"BM" || bytes[6..10] != [0, 0, 0, 0] {
        return false;
    }
    let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
    matches!(dib_size, 12 | 40 | 52 | 56 | 64 | 108 | 124)
}

/// Unified magic-byte sniffer for common raster image formats plus WeChat WXGF containers.
/// Avoids over-broad `RIFF` matches by verifying the `WEBP` sub-header at bytes `8..12`.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        Some("image/png")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(&[0x49, 0x49, 0x2A, 0x00])
        || bytes.starts_with(&[0x4D, 0x4D, 0x00, 0x2A])
    {
        Some("image/tiff")
    } else if is_bmp(bytes) {
        Some("image/bmp")
    } else if bytes.starts_with(b"wxgf") {
        Some("application/x-wxgf")
    } else {
        None
    }
}

/// True when `slice` starts with a dual-plane WXGF HEVC monochrome alpha VPS
/// (`00 00 00 01 40 01`, `general_profile_idc == 4` RExt).
fn is_hevc_alpha_vps(slice: &[u8]) -> bool {
    slice.len() >= 11
        && slice[..6] == [0x00, 0x00, 0x00, 0x01, 0x40, 0x01]
        && (slice[10] & 0x1F) == 4
}

/// Returns `true` if the leading bytes of a raw Annex-B HEVC file require reslicing via
/// [`raw_hevc_nal_offset`] (either a non-VPS/SPS prefix such as an ICC profile, or a leading
/// dual-plane WXGF monochrome alpha VPS).
pub fn raw_hevc_head_needs_reslice(head: &[u8]) -> bool {
    let starts_valid_nal = head.len() >= 5
        && head[..4] == [0x00, 0x00, 0x00, 0x01]
        && matches!(head[4], 0x40 | 0x42 | 0x44 | 0x46);
    !starts_valid_nal || is_hevc_alpha_vps(head)
}

/// Locate the start of the real color Annex-B HEVC bitstream (VPS `0x40` or SPS `0x42` NAL unit).
///
/// Handles two WeChat WXGF quirks:
/// 1. Legacy WXGF blobs carrying a leading ICC color profile with a spurious `00 00 00 01`
///    sequence before the real HEVC VPS/SPS header.
/// 2. Dual-plane `wxgf\x12` blobs where Plane 1 is a monochrome alpha mask (`general_profile_idc
///    == 4`, RExt) followed by Plane 2, the actual color image (`general_profile_idc` in `1..=3`).
pub fn raw_hevc_nal_offset(data: &[u8]) -> Option<usize> {
    let first = if data.len() >= 5
        && data[..4] == [0x00, 0x00, 0x00, 0x01]
        && matches!(data[4], 0x40 | 0x42 | 0x44 | 0x46)
    {
        0
    } else {
        let scan_end = data.len().min(16_384);
        let head = &data[..scan_end];
        head.windows(5)
            .position(|w| w == [0x00, 0x00, 0x00, 0x01, 0x40])
            .or_else(|| {
                head.windows(5)
                    .position(|w| w == [0x00, 0x00, 0x00, 0x01, 0x42])
            })?
    };

    if is_hevc_alpha_vps(&data[first..]) {
        let search_start = first + 6;
        let search_end = data.len().min(search_start + 65_536);
        let tail = &data[search_start..search_end];
        let mut cursor = 0usize;
        while cursor + 11 <= tail.len() {
            let Some(rel) = tail[cursor..]
                .windows(6)
                .position(|w| w == [0x00, 0x00, 0x00, 0x01, 0x40, 0x01])
            else {
                break;
            };
            let cand = cursor + rel;
            if cand + 11 <= tail.len() && matches!(tail[cand + 10] & 0x1F, 1..=3) {
                return Some(search_start + cand);
            }
            cursor = cand + 6;
        }
    }

    Some(first)
}
