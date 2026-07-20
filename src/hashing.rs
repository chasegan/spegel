use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::Result;

/// Bytes sampled from the head and tail for the cheap discriminating hash.
const SAMPLE: usize = 4096;

/// Cheap "sample" hash: BLAKE3 over the first and last `SAMPLE` bytes plus the
/// length. Reads at most 8 KiB regardless of file size, so it's fast enough to
/// run across every size-collision candidate and eliminates most non-duplicates
/// before we ever read a file in full.
pub fn partial_hash(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut hasher = blake3::Hasher::new();

    if len <= (SAMPLE as u64) * 2 {
        let mut buf = Vec::with_capacity(len as usize);
        f.read_to_end(&mut buf)?;
        hasher.update(&buf);
    } else {
        let mut head = [0u8; SAMPLE];
        f.read_exact(&mut head)?;
        hasher.update(&head);

        let mut tail = [0u8; SAMPLE];
        f.seek(SeekFrom::End(-(SAMPLE as i64)))?;
        f.read_exact(&mut tail)?;
        hasher.update(&tail);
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
