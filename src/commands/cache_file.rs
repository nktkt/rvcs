use std::{fs, path::Path};

use serde::{Serialize, de::DeserializeOwned};

use crate::repo::atomic_write;

/// A cache miss or a failed write leaves the normal status scan available.
/// The versioned header identifies the cache, and the checksum covers both
/// the caller's optional index digest and its serialized records.
pub(super) fn read<T: DeserializeOwned>(path: &Path, header: &[u8], index: &[u8]) -> Option<T> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let (checksum, payload) = bytes
        .strip_prefix(header)?
        .split_at_checked(blake3::OUT_LEN)?;
    let records = payload.strip_prefix(index)?;
    if checksum != blake3::hash(payload).as_bytes() {
        return None;
    }
    let (value, tail) = postcard::take_from_bytes(records).ok()?;
    tail.is_empty().then_some(value)
}

pub(super) fn write(path: &Path, header: &[u8], index: &[u8], records: &impl Serialize) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.is_file()
    {
        return;
    }
    let payload_start = header.len() + blake3::OUT_LEN;
    let mut bytes = header.to_vec();
    bytes.resize(payload_start, 0);
    bytes.extend_from_slice(index);
    if let Ok(mut bytes) = postcard::to_extend(records, bytes) {
        let checksum = blake3::hash(&bytes[payload_start..]);
        bytes[header.len()..payload_start].copy_from_slice(checksum.as_bytes());
        let _ = atomic_write(path, &bytes);
    }
}
