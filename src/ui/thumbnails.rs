//! FreeDesktop thumbnail cache helpers (`~/.cache/thumbnails`).
//!
//! Shared by preview decode and drag-icon polish so MD5/URI path logic stays
//! in one place.

use gio::prelude::*;
use gtk::gdk_pixbuf::Pixbuf;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// Unique-name counter for temp files (N16 torn-write race).
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// FreeDesktop thumbnail path (`~/.cache/thumbnails/{large,normal}/md5(uri).png`).
///
/// A stale thumb (source edited since it was written) is as good as none: the
/// `Thumb::MTime` text chunk must match the source's mtime.
pub(crate) fn freedesktop_thumbnail(path: &Path) -> Option<PathBuf> {
    let digest = thumbnail_digest(path)?;
    let base = dirs::home_dir()?.join(".cache/thumbnails");
    // x-large first: it is strictly higher quality; probing large/normal
    // first made the x-large slot unreachable whenever both existed.
    for size in ["x-large", "large", "normal"] {
        let p = base.join(size).join(format!("{digest}.png"));
        if p.is_file() && thumb_is_current(&p, path) {
            return Some(p);
        }
    }
    None
}

/// Canonical FreeDesktop `file://` URI + MD5 digest used for cache names.
///
/// th-canon: canonicalize() resolves symlinks, producing different URIs (and
/// digests) from what nautilus and other FreeDesktop consumers use for the
/// same file. Resolve only the directory — the final component keeps its
/// symlink spelling, matching other thumbnail implementations.
pub(crate) fn thumbnail_digest(path: &Path) -> Option<String> {
    let uri = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => {
            let parent = parent.canonicalize().ok()?;
            file_uri(&parent.join(name))
        }
        _ => file_uri(&path.canonicalize().ok()?),
    };
    Some(md5_hex(uri.as_bytes()))
}

fn file_uri(canon: &Path) -> String {
    // gio percent-encodes per spec so spaces / '#' / non-ASCII digest the same
    // URI nautilus and other FreeDesktop caches use.
    gio::File::for_path(canon).uri().into()
}

/// Source mtime as the spec's `Thumb::MTime` value (seconds since epoch).
fn source_mtime_secs(path: &Path) -> Option<String> {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs().to_string())
}

/// Read the `Thumb::MTime` tEXt chunk from a thumbnail PNG.
///
/// gdk-pixbuf exposes no chunk API on load, so scan raw chunks by hand:
/// 8-byte signature, then length/type/body/CRC records.
fn stored_mtime(thumb: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(thumb).ok()?;
    let mut sig = [0u8; 8];
    f.read_exact(&mut sig).ok()?;
    if &sig != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut hdr = [0u8; 8];
    while f.read_exact(&mut hdr).is_ok() {
        let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as i64;
        let kind = &hdr[4..8];
        if kind == b"tEXt" && len > 0 && len <= 4096 {
            let mut body = vec![0u8; len as usize];
            f.read_exact(&mut body).ok()?;
            let mut parts = body.splitn(2, |&b| b == 0);
            if parts.next()? == b"Thumb::MTime" {
                return String::from_utf8(parts.next()?.to_vec()).ok();
            }
            f.seek(SeekFrom::Current(4)).ok()?; // skip CRC
        } else if kind == b"IEND" {
            break;
        } else {
            f.seek(SeekFrom::Current(len.checked_add(4)?)).ok()?; // skip body + CRC
        }
    }
    None
}

/// True when the thumbnail was taken from the current version of `source`.
/// Missing or unreadable MTime counts as stale so we regenerate.
fn thumb_is_current(thumb: &Path, source: &Path) -> bool {
    match (stored_mtime(thumb), source_mtime_secs(source)) {
        (Some(stored), Some(current)) => stored == current,
        _ => false,
    }
}

/// Write a FreeDesktop-style thumbnail for `source` from already-decoded pixels.
///
/// Best-effort: never fails the preview path. Uses the `large` (256) slot when
/// the image is big enough, else `normal` (128). Includes Thumb::URI / MTime
/// text chunks when gdk-pixbuf accepts them.
pub(crate) fn store_freedesktop_thumbnail(
    source: &Path,
    width: i32,
    height: i32,
    rowstride: i32,
    has_alpha: bool,
    pixels: &[u8],
) -> bool {
    if width <= 0 || height <= 0 || pixels.is_empty() {
        return false;
    }
    // Same key computation as thumbnail_digest (symlink-spelled final
    // component) so store and read slots always agree. Resolve the parent
    // once and derive BOTH digest and Thumb::URI from it: `file_uri(source)`
    // on the unresolved path disagrees with the digest key whenever any
    // parent component is a symlink, so the stored URI chunk would never
    // match what readers (nautilus, our own probe) expect.
    let resolved: PathBuf = match (source.parent(), source.file_name()) {
        (Some(parent), Some(name)) => match parent.canonicalize() {
            Ok(p) => p.join(name),
            Err(_) => return false,
        },
        _ => match source.canonicalize() {
            Ok(p) => p,
            Err(_) => return false,
        },
    };
    let uri = file_uri(&resolved);
    let digest = md5_hex(uri.as_bytes());
    // MTime check stats the resolved file — canonical path is correct there.
    let Ok(canon) = source.canonicalize() else {
        return false;
    };
    let Some(home) = dirs::home_dir() else {
        return false;
    };

    // Prefer x-large (512) for crisp instant preview cache hits; fall back to
    // large (256) and normal (128) per the FreeDesktop thumbnail spec.
    let (subdir, max_edge) = if width.max(height) >= 384 {
        ("x-large", 512)
    } else if width.max(height) >= 192 {
        ("large", 256)
    } else {
        ("normal", 128)
    };
    let dir = home.join(".cache/thumbnails").join(subdir);
    if fs::create_dir_all(&dir).is_err() {
        return false;
    }
    // FreeDesktop privacy mode (audit P3): thumbnails can expose scaled
    // document/image content — keep our cache dirs user-private. Best
    // effort: a foreign-owned dir keeps its modes rather than failing open.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    let dest = dir.join(format!("{digest}.png"));
    // Keep a matching entry; overwrite one that is stale or missing MTime.
    if dest.is_file() && thumb_is_current(&dest, &canon) {
        return true;
    }

    // th-bytes guard: reject rowstride/size combinations that would make
    // Pixbuf::from_bytes read past the end of the pixel buffer. All math in
    // i64: `width * n_channels` overflows i32 for corrupt dimensions
    // (e.g. width 600M × 4 → 2.4G), panicking debug builds. Minimum valid
    // bytes = (h-1)*stride + w*ch.
    let n_channels: i64 = if has_alpha { 4 } else { 3 };
    let w = width as i64;
    let h = height as i64;
    let stride = rowstride as i64;
    let row_bytes = w.saturating_mul(n_channels);
    let min_bytes = (h - 1).saturating_mul(stride).saturating_add(row_bytes);
    if stride < row_bytes || (pixels.len() as i64) < min_bytes {
        return false;
    }
    let bytes = glib::Bytes::from_owned(pixels.to_vec());
    let pixbuf = Pixbuf::from_bytes(
        &bytes,
        gtk::gdk_pixbuf::Colorspace::Rgb,
        has_alpha,
        8,
        width,
        height,
        rowstride,
    );

    let scaled = {
        let w = pixbuf.width();
        let h = pixbuf.height();
        if w > max_edge || h > max_edge {
            let scale = (max_edge as f64) / (w.max(h) as f64);
            let nw = ((w as f64) * scale).round().max(1.0) as i32;
            let nh = ((h as f64) * scale).round().max(1.0) as i32;
            pixbuf
                .scale_simple(nw, nh, gtk::gdk_pixbuf::InterpType::Bilinear)
                .unwrap_or(pixbuf)
        } else {
            pixbuf
        }
    };

    let mtime = source_mtime_secs(&canon).unwrap_or_else(|| "0".into());

    // Atomic-ish write via unique temp (pid + counter) then rename — a fixed
    // name lets two concurrent writers truncate each other's temp file and
    // rename a torn PNG into place.
    let tmp = dir.join(format!(
        ".{digest}.hark-tmp-{}-{}.png",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let options = [
        ("tEXt::Thumb::URI", uri.as_str()),
        ("tEXt::Thumb::MTime", mtime.as_str()),
    ];
    let ok = scaled
        .savev(&tmp, "png", &options)
        .or_else(|_| scaled.savev(&tmp, "png", &[]))
        .is_ok();
    if !ok {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if fs::rename(&tmp, &dest).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    true
}

fn md5_hex(message: &[u8]) -> String {
    // Lookup table instead of `format!("{b:02x}")` per byte (16 tiny allocs
    // per digest; digests compute per image probe while scrolling previews).
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let d = md5_bytes(message);
    let mut s = String::with_capacity(32);
    for b in d {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Compact MD5 for FreeDesktop thumbnail names.
fn md5_bytes(message: &[u8]) -> [u8; 16] {
    fn f(x: u32, y: u32, z: u32) -> u32 {
        (x & y) | (!x & z)
    }
    fn g(x: u32, y: u32, z: u32) -> u32 {
        (x & z) | (y & !z)
    }
    fn h(x: u32, y: u32, z: u32) -> u32 {
        x ^ y ^ z
    }
    fn i(x: u32, y: u32, z: u32) -> u32 {
        y ^ (x | !z)
    }

    let mut msg = message.to_vec();
    let bit_len = (message.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let s: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (j, item) in m.iter_mut().enumerate() {
            let o = j * 4;
            *item = u32::from_le_bytes([chunk[o], chunk[o + 1], chunk[o + 2], chunk[o + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for j in 0..64 {
            let (fval, gval) = if j < 16 {
                (f(b, c, d), j)
            } else if j < 32 {
                (g(b, c, d), (5 * j + 1) % 16)
            } else if j < 48 {
                (h(b, c, d), (3 * j + 5) % 16)
            } else {
                (i(b, c, d), (7 * j) % 16)
            };
            let tmp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(fval)
                    .wrapping_add(k[j])
                    .wrapping_add(m[gval])
                    .rotate_left(s[j]),
            );
            a = tmp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::{md5_hex, store_freedesktop_thumbnail};

    #[test]
    fn rejects_short_pixel_buffer() {
        // 2×2 RGBA needs ≥ rowstride*(h-1) + w*4 bytes; give it fewer.
        let src = std::env::temp_dir().join("hark-th-bytes-guard-test.png");
        std::fs::write(&src, b"x").unwrap();
        assert!(!store_freedesktop_thumbnail(
            &src, 2, 2, 8, true, &[0u8; 12]
        ));
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn corrupt_dimensions_reject_without_overflow_panic() {
        // width 600M × 4 channels overflows i32 (2.4G): the old
        // `width * n_channels` guard panicked debug builds instead of
        // returning false. i64 math must reject cleanly.
        let src = std::env::temp_dir().join("hark-th-overflow-guard-test.png");
        std::fs::write(&src, b"x").unwrap();
        assert!(!store_freedesktop_thumbnail(
            &src,
            600_000_000,
            2,
            i32::MAX,
            true,
            &[0u8; 16]
        ));
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn md5_matches_rfc1321_vectors() {
        // Hand-rolled MD5 has no crate cross-check: a wrong implementation
        // stays self-consistent (store/read agree) while silently breaking
        // interop with nautilus caches. Pin against RFC 1321 A.5.
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            md5_hex(b"abcdefghijklmnopqrstuvwxyz"),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
    }
}
