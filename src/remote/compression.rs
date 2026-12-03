//! zstd for object bodies on the peer wire and in cache exports.
//!
//! The local store never holds compressed objects: they are CoW-cloned into
//! target dirs as they are. Compression exists only in transit (a peer
//! response or push, `Content-Encoding: zstd`) and in an export dir
//! (`objects/<2>/<blake3>.zst`). Either way the object is identified and
//! verified by the blake3 of its *decompressed* bytes.
//!
//! Compression is skipped when it does not pay: objects under
//! [`MIN_COMPRESS_BYTES`], and objects whose first [`SAMPLE_BYTES`] do not
//! shrink by at least a tenth (already compressed data: archives, images).

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};

/// `Content-Encoding` / `Accept-Encoding` token and `/v1/info` capability.
pub const ENCODING: &str = "zstd";
/// File suffix of a compressed object in an export dir.
pub const SUFFIX: &str = ".zst";
/// zstd level for peer responses and pushes: fast enough to stay ahead of a
/// LAN link on one core.
pub const WIRE_LEVEL: i32 = 1;
/// zstd level for cache exports, which are written once and uploaded.
pub const EXPORT_LEVEL: i32 = 3;
/// Smaller objects travel as they are: the frame overhead and a round of
/// compressor setup cost more than they save.
pub const MIN_COMPRESS_BYTES: u64 = 4096;
/// Prefix compressed to decide whether an object is worth compressing.
const SAMPLE_BYTES: usize = 128 << 10;
/// Largest window a decoder accepts (16 MiB): bounds the memory a hostile or
/// corrupt frame can make a reader allocate. Levels up to 19 stay below it.
const WINDOW_LOG_MAX: u32 = 24;
/// Read/write buffer for streaming copies.
pub const BUF_BYTES: usize = 256 << 10;

/// True when `sample` (the start of an object) shrinks by at least 10% at
/// the fastest level.
fn sample_compresses(sample: &[u8]) -> bool {
    match zstd::stream::encode_all(sample, 1) {
        Ok(out) => (out.len() as f64) < sample.len() as f64 * 0.9,
        Err(_) => false,
    }
}

/// Decide for the file at its current position (rewound afterwards) whether
/// compressing `size` bytes is worth it.
pub fn worth_compressing(file: &mut File, size: u64) -> io::Result<bool> {
    if size < MIN_COMPRESS_BYTES {
        return Ok(false);
    }
    let mut sample = Vec::with_capacity(SAMPLE_BYTES.min(size as usize));
    Read::by_ref(file)
        .take(SAMPLE_BYTES as u64)
        .read_to_end(&mut sample)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(sample_compresses(&sample))
}

/// A streaming compressor over `reader`; the frame records `size` (the
/// decompressed length) so a reader can check it from the header alone.
pub fn encoder<R: Read>(
    reader: R,
    size: u64,
    level: i32,
) -> io::Result<zstd::stream::read::Encoder<'static, BufReader<R>>> {
    let mut enc = zstd::stream::read::Encoder::with_buffer(
        BufReader::with_capacity(BUF_BYTES, reader),
        level,
    )?;
    enc.include_contentsize(true)?;
    enc.set_pledged_src_size(Some(size))?;
    // blake3 of the decompressed bytes is the integrity check.
    enc.include_checksum(false)?;
    Ok(enc)
}

/// A streaming, single-frame decompressor with a bounded window.
pub fn decoder<R: Read>(
    reader: R,
) -> io::Result<zstd::stream::read::Decoder<'static, BufReader<R>>> {
    let mut dec =
        zstd::stream::read::Decoder::with_buffer(BufReader::with_capacity(BUF_BYTES, reader))?
            .single_frame();
    dec.window_log_max(WINDOW_LOG_MAX)?;
    Ok(dec)
}

/// Decompressed size recorded in the header of the zstd frame at `path`,
/// `None` when the file is not such a frame (or does not record it).
pub fn frame_content_size(path: &std::path::Path) -> Option<u64> {
    let mut head = [0u8; 18];
    let mut file = File::open(path).ok()?;
    let mut n = 0;
    while n < head.len() {
        match file.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return None,
        }
    }
    zstd::zstd_safe::get_frame_content_size(&head[..n])
        .ok()
        .flatten()
}

/// Compress `src` (`size` bytes) into the new file `dst`. Returns false (and
/// writes nothing) when compression does not pay: the caller stores the
/// object as it is.
pub fn compress_file(
    src: &std::path::Path,
    dst: &std::path::Path,
    size: u64,
    level: i32,
) -> io::Result<bool> {
    if size < MIN_COMPRESS_BYTES {
        return Ok(false);
    }
    let mut file = File::open(src)?;
    // Only run the fast level-1 sample pass for files larger than SAMPLE_BYTES;
    // smaller files compress in one single pass instead of compressing twice.
    if size > SAMPLE_BYTES as u64 && !worth_compressing(&mut file, size)? {
        return Ok(false);
    }
    let mut out = std::io::BufWriter::with_capacity(BUF_BYTES, File::create(dst)?);
    let mut enc = encoder(file, size, level)?;
    let written = std::io::copy(&mut enc, &mut out)?;
    out.flush()?;
    // The sample said yes (or file was small) but the whole object barely shrank.
    if written as f64 >= size as f64 * 0.95 {
        drop(out);
        let _ = std::fs::remove_file(dst);
        return Ok(false);
    }
    Ok(true)
}

/// Why a verified copy failed.
#[derive(Debug)]
pub enum CopyError {
    /// Reading the source failed (the network, a truncated frame, a
    /// corrupt stream, or the caller's progress check said stop).
    Read(io::Error),
    /// Writing the destination failed.
    Write(io::Error),
    /// The content is not the object it claims to be.
    Mismatch { got: u64, want: u64 },
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CopyError::Read(e) => write!(f, "read: {e}"),
            CopyError::Write(e) => write!(f, "write: {e}"),
            CopyError::Mismatch { got, want } => write!(
                f,
                "content does not match its hash/size ({got} bytes, want {want})"
            ),
        }
    }
}

impl std::error::Error for CopyError {}

/// Stream at most `max + 1` bytes of `reader` into `out`; returns their
/// blake3 and count. `progress` sees the bytes copied so far after each
/// chunk and may abort with an error.
pub fn copy_hashed(
    reader: &mut dyn Read,
    out: &mut dyn Write,
    max: u64,
    progress: &mut dyn FnMut(u64) -> io::Result<()>,
) -> Result<(blake3::Hash, u64), CopyError> {
    let mut hasher = blake3::Hasher::new();
    let mut reader = reader.take(max.saturating_add(1));
    let mut buf = vec![0u8; BUF_BYTES];
    let mut got = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(CopyError::Read)?;
        if n == 0 {
            break;
        }
        got += n as u64;
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(CopyError::Write)?;
        progress(got).map_err(CopyError::Read)?;
    }
    Ok((hasher.finalize(), got))
}

/// Stream `reader` into `out` and check that it is exactly the object
/// `hash` of `size` bytes. Reads at most `size + 1` bytes, so a frame that
/// decompresses to more (a bomb) stops early.
pub fn copy_verified(
    reader: &mut dyn Read,
    out: &mut dyn Write,
    hash: &str,
    size: u64,
    progress: &mut dyn FnMut(u64) -> io::Result<()>,
) -> Result<(), CopyError> {
    let (got_hash, got) = copy_hashed(reader, out, size, progress)?;
    if got != size || got_hash.to_hex().as_str() != hash {
        return Err(CopyError::Mismatch { got, want: size });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(n: usize) -> Vec<u8> {
        let line = b"fn main() { println!(\"hi\"); }\n";
        (0..n).map(|i| line[i % line.len()]).collect()
    }

    fn noise(n: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(n);
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        while out.len() < n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            out.extend_from_slice(&x.to_le_bytes());
        }
        out.truncate(n);
        out
    }

    #[test]
    fn compresses_text_and_skips_noise_and_tiny_files() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            ("text", text(1 << 20), true),
            ("noise", noise(1 << 20), false),
            ("tiny", text(100), false),
        ];
        for (name, bytes, want) in cases {
            let src = dir.path().join(name);
            let dst = dir.path().join(format!("{name}.zst"));
            std::fs::write(&src, &bytes).unwrap();
            let did = compress_file(&src, &dst, bytes.len() as u64, EXPORT_LEVEL).unwrap();
            assert_eq!(did, want, "{name}");
            assert_eq!(dst.exists(), want, "{name}");
            if want {
                assert_eq!(frame_content_size(&dst), Some(bytes.len() as u64));
                let mut out = Vec::new();
                let hash = blake3::hash(&bytes).to_hex();
                copy_verified(
                    &mut decoder(File::open(&dst).unwrap()).unwrap(),
                    &mut out,
                    hash.as_str(),
                    bytes.len() as u64,
                    &mut |_| Ok(()),
                )
                .unwrap();
                assert_eq!(out, bytes);
            }
        }
    }

    #[test]
    fn verified_copy_rejects_wrong_truncated_and_oversized_content() {
        let bytes = text(10_000);
        let hash = blake3::hash(&bytes).to_hex();
        let size = bytes.len() as u64;
        let check = |data: &[u8], want_size: u64| {
            copy_verified(
                &mut &data[..],
                &mut std::io::sink(),
                hash.as_str(),
                want_size,
                &mut |_| Ok(()),
            )
        };
        check(&bytes, size).unwrap();
        assert!(matches!(
            check(&bytes[..9_000], size),
            Err(CopyError::Mismatch { .. })
        ));
        let mut longer = bytes.clone();
        longer.extend_from_slice(&bytes);
        assert!(matches!(
            check(&longer, size),
            Err(CopyError::Mismatch { got, .. }) if got == size + 1
        ));
        let mut flipped = bytes.clone();
        flipped[42] ^= 1;
        assert!(matches!(
            check(&flipped, size),
            Err(CopyError::Mismatch { .. })
        ));
    }

    #[test]
    fn truncated_frame_is_a_read_error() {
        let bytes = text(1 << 20);
        let frame = zstd::stream::encode_all(&bytes[..], 3).unwrap();
        let hash = blake3::hash(&bytes).to_hex();
        let r = copy_verified(
            &mut decoder(&frame[..frame.len() / 2]).unwrap(),
            &mut std::io::sink(),
            hash.as_str(),
            bytes.len() as u64,
            &mut |_| Ok(()),
        );
        assert!(
            matches!(r, Err(CopyError::Read(_) | CopyError::Mismatch { .. })),
            "{r:?}"
        );
    }

    #[test]
    fn progress_can_abort_a_copy() {
        let bytes = text(1 << 20);
        let hash = blake3::hash(&bytes).to_hex();
        let r = copy_verified(
            &mut &bytes[..],
            &mut std::io::sink(),
            hash.as_str(),
            bytes.len() as u64,
            &mut |got| {
                if got > 300_000 {
                    Err(io::Error::other("too slow"))
                } else {
                    Ok(())
                }
            },
        );
        assert!(matches!(r, Err(CopyError::Read(_))));
    }
}
