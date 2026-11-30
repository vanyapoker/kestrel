//! Disk cache for thumbnails that are slow to render (SVG, PDF, video, large photos), stored in the
//! shared freedesktop.org location so other file managers can reuse them:
//! `$XDG_CACHE_HOME/thumbnails/large/<md5 of the file URI>.png`.

use eframe::egui::ColorImage;
use std::fs;
use std::io::{Cursor, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

/// "large" thumbnails are 256 px, which is `thumbs::THUMB_SIZE`.
const SIZE_DIR: &str = "large";
/// The shared folder is pruned at startup to stay below this many bytes.
const MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Written as the spec's `Software` key. Earlier Kestrel builds wrote none and didn't
/// apply Exif orientation, so thumbnails without this key are made again.
const SOFTWARE: &str = "Kestrel 2";

fn dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("thumbnails").join(SIZE_DIR))
}

fn uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut s = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        match b {
            // What g_filename_to_uri leaves alone, so names hash like other file managers'.
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'/'
            | b'!'
            | b'$'
            | b'&'
            | b'\''
            | b'('
            | b')'
            | b'*'
            | b'+'
            | b','
            | b';'
            | b'='
            | b':'
            | b'@' => s.push(b as char),
            _ => s.push_str(&format!("%{b:02X}")),
        }
    }
    s
}

fn mtime_secs(meta: &fs::Metadata) -> i64 {
    meta.mtime()
}

fn cache_file(uri: &str) -> Option<PathBuf> {
    Some(dir()?.join(format!("{}.png", md5_hex(uri.as_bytes()))))
}

/// A thumbnail saved earlier for this file, if it is still current.
pub fn load(path: &Path) -> Option<ColorImage> {
    const MAX_CACHE_FILE: u64 = 4 * 1024 * 1024;
    let uri = uri(path);
    let cache_path = cache_file(&uri)?;
    if fs::metadata(&cache_path).ok()?.len() > MAX_CACHE_FILE {
        return None;
    }
    let bytes = fs::read(&cache_path).ok()?;
    let mtime = mtime_secs(&fs::metadata(path).ok()?);
    let mut decoder = png::Decoder::new(Cursor::new(&bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let text = &reader.info().uncompressed_latin1_text;
    let field = |key: &str| {
        text.iter()
            .find(|t| t.keyword == key)
            .map(|t| t.text.as_str())
    };
    if field("Thumb::URI")? != uri
        || field("Thumb::MTime")?.parse::<i64>().ok()? != mtime
        || field("Software").is_none_or(|s| s.starts_with("Kestrel") && s != SOFTWARE)
    {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..info.buffer_size()];
    let size = [info.width as usize, info.height as usize];
    match info.color_type {
        png::ColorType::Rgba => Some(ColorImage::from_rgba_unmultiplied(size, data)),
        png::ColorType::Rgb => Some(ColorImage::from_rgb(size, data)),
        png::ColorType::Grayscale => {
            let mut rgba = Vec::with_capacity(data.len() * 4);
            for &g in data {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
            Some(ColorImage::from_rgba_unmultiplied(size, &rgba))
        }
        png::ColorType::GrayscaleAlpha => {
            let mut rgba = Vec::with_capacity(data.len() * 2);
            for &[g, a] in data.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[g, g, g, a]);
            }
            Some(ColorImage::from_rgba_unmultiplied(size, &rgba))
        }
        png::ColorType::Indexed => None,
    }
}

/// Saves a thumbnail; failures are ignored since the cache is only an optimization.
#[cfg(test)]
pub fn store(path: &Path, image: &ColorImage) {
    let Ok(meta) = fs::metadata(path) else { return };
    store_with_mtime(path, mtime_secs(&meta), image);
}

/// Saves a thumbnail tagged with a pre-captured `mtime` so concurrent edits don't poison the cache.
pub fn store_with_mtime(path: &Path, mtime: i64, image: &ColorImage) {
    let _ = try_store(path, mtime, image);
}

fn try_store(path: &Path, mtime: i64, image: &ColorImage) -> Option<()> {
    let uri = uri(path);
    let target = cache_file(&uri)?;
    let dir = target.parent()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .ok()?;

    let mut pixels = Vec::with_capacity(image.pixels.len() * 4);
    for p in &image.pixels {
        pixels.extend_from_slice(&p.to_srgba_unmultiplied());
    }
    let mut png_bytes = Vec::new();
    let mut encoder =
        png::Encoder::new(&mut png_bytes, image.width() as u32, image.height() as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.add_text_chunk("Thumb::URI".into(), uri).ok()?;
    encoder
        .add_text_chunk("Thumb::MTime".into(), mtime.to_string())
        .ok()?;
    encoder
        .add_text_chunk("Software".into(), SOFTWARE.into())
        .ok()?;
    encoder
        .write_header()
        .ok()?
        .write_image_data(&pixels)
        .ok()?;

    // Write beside the target, then rename, so readers never see a partial file.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .ok()?;
    let write_res = file.write_all(&png_bytes);
    drop(file);
    if write_res.is_err() || fs::rename(&tmp, &target).is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    Some(())
}

/// Deletes the oldest thumbnails until the folder fits in `MAX_BYTES`.
pub fn prune() {
    let Some(dir) = dir() else { return };
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut files: Vec<_> = rd
        .flatten()
        .filter_map(|e| {
            if e.file_name().to_string_lossy().starts_with(".tmp-") {
                return None;
            }
            let m = e.metadata().ok()?;
            m.is_file()
                .then(|| (m.modified().unwrap_or(UNIX_EPOCH), m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= MAX_BYTES {
        return;
    }
    files.sort();
    for (_, len, path) in files {
        if total <= MAX_BYTES {
            break;
        }
        if fs::remove_file(path).is_ok() {
            total -= len;
        }
    }
}

fn md5_hex(data: &[u8]) -> String {
    md5(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// MD5, which the thumbnail spec mandates for naming cache files (not for security).
fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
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
    let mut state: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (slot, &w) in m.iter_mut().zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_le_bytes(w);
        }
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let rotated = a
                .wrapping_add(f)
                .wrapping_add(K[i])
                .wrapping_add(m[g])
                .rotate_left(S[i]);
            (a, d, c) = (d, c, b);
            b = b.wrapping_add(rotated);
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d]) {
            *s = s.wrapping_add(v);
        }
    }
    let mut out = [0u8; 16];
    for (o, s) in out.chunks_mut(4).zip(state) {
        o.copy_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_known_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        let long =
            "12345678901234567890123456789012345678901234567890123456789012345678901234567890";
        assert_eq!(md5_hex(long.as_bytes()), "57edf4a22be3c955ac49da2e2107b67a");
    }

    #[test]
    fn uris_are_percent_encoded() {
        assert_eq!(uri(Path::new("/a b/ü.pdf")), "file:///a%20b/%C3%BC.pdf");
        assert_eq!(
            uri(Path::new("/d/report (2)'s!.pdf")),
            "file:///d/report%20(2)'s!.pdf"
        );
    }
}

#[cfg(test)]
mod roundtrip {
    use super::*;

    #[test]
    #[ignore = "needs XDG_CACHE_HOME pointing at a scratch directory"]
    fn store_then_load() {
        let file = std::env::temp_dir().join(format!("kestrel-rt-{}.svg", std::process::id()));
        fs::write(&file, "x").unwrap();
        let img = ColorImage::from_rgba_unmultiplied([2, 1], &[255, 0, 0, 255, 0, 255, 0, 128]);
        assert!(load(&file).is_none());
        store(&file, &img);
        let back = load(&file).expect("cached");
        assert_eq!(back.size, [2, 1]);
        assert_eq!(back.pixels[0], img.pixels[0]);
        fs::write(&file, "changed").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        fs::File::open(&file).unwrap().set_modified(later).unwrap();
        assert!(load(&file).is_none(), "stale after mtime change");
        let _ = fs::remove_file(&file);
    }
}
