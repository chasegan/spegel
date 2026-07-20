use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::Result;

/// Bytes sampled from each of the head, middle and tail for the cheap hash.
const SAMPLE: usize = 4096;

/// Cheap "sample" hash: BLAKE3 over the first, middle and last `SAMPLE` bytes
/// plus the length. Reads at most 12 KiB regardless of file size, so it runs
/// fast across every size-collision candidate and eliminates most non-duplicates
/// before we ever read a file in full.
///
/// The middle window matters for *uncompressed* formats: same-camera shots can
/// share a size and a near-identical header, so sampling only head+tail would
/// push many of them to a full read. Sampling the middle separates them cheaply.
pub fn partial_hash(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut hasher = blake3::Hasher::new();

    if len <= (SAMPLE as u64) * 3 {
        // Small enough that sampling would read most of it anyway — hash it all.
        let mut buf = Vec::with_capacity(len as usize);
        f.read_to_end(&mut buf)?;
        hasher.update(&buf);
    } else {
        let mut buf = [0u8; SAMPLE];

        f.read_exact(&mut buf)?; // head
        hasher.update(&buf);

        f.seek(SeekFrom::Start(len / 2))?; // middle
        f.read_exact(&mut buf)?;
        hasher.update(&buf);

        f.seek(SeekFrom::End(-(SAMPLE as i64)))?; // tail
        f.read_exact(&mut buf)?;
        hasher.update(&buf);
    }
    hasher.update(&len.to_le_bytes());
    Ok(hasher.finalize().to_hex().to_string())
}

/// Full-content BLAKE3 hash. Only computed for files that survived the size and
/// sample-hash stages, i.e. genuine duplicate candidates.
pub fn full_hash(path: &Path) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(File::open(path)?)?;
    Ok(hasher.finalize().to_hex().to_string())
}
