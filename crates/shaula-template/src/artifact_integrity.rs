//! Reconstruct the executable material commitment from the pinned archive.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use shaula_core::error::{CoreError, CoreResult, ReasonCode};

/// Upper bound (256 MiB) for reading a retained source archive and for the
/// expanded size of its extraction.
const ARCHIVE_LIMIT_BYTES: u64 = 256 * 1024 * 1024;
/// Expanded archives up to 16 MiB are hashed purely in memory (zero tempdir I/O).
const IN_MEMORY_DIGEST_LIMIT: u64 = 16 * 1024 * 1024;
const MAX_CACHED_MATERIAL_DIGESTS: usize = 1024;

/// Content-addressed memo of `archive_sha256 -> expected_template_files_digest`.
/// Only populated *after* cryptographic `verify_digest(bytes, archive_digest)`
/// succeeds, so SHA-256 collision resistance guarantees the value is pure.
fn expected_digest_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn expected_material_digest(verified_bytes: &[u8], archive_digest: &str) -> CoreResult<String> {
    if let Ok(guard) = expected_digest_cache().lock() {
        if let Some(cached) = guard.get(archive_digest) {
            return Ok(cached.clone());
        }
    }
    let expected = match crate::artifact::template_files_digest_in_memory(
        verified_bytes,
        ARCHIVE_LIMIT_BYTES,
        IN_MEMORY_DIGEST_LIMIT,
    )? {
        Some(digest) => digest,
        None => {
            let scratch = tempfile::tempdir().map_err(|_| failure())?;
            crate::artifact::extract_tar_gz(verified_bytes, scratch.path(), ARCHIVE_LIMIT_BYTES)?;
            crate::workspace::template_files_digest(scratch.path())?
        }
    };
    if let Ok(mut guard) = expected_digest_cache().lock() {
        if guard.len() >= MAX_CACHED_MATERIAL_DIGESTS {
            guard.clear();
        }
        guard.insert(archive_digest.to_owned(), expected.clone());
    }
    Ok(expected)
}

fn failure() -> CoreError {
    CoreError::new(
        ReasonCode::TemplateInvalid,
        "artifact source archive unavailable or invalid",
    )
}

pub(crate) fn provenance_matches(
    original: &shaula_core::ports::PlanProvenance,
    archive: &str,
    material: &str,
) -> bool {
    if original.template_material_digest.is_empty() {
        // Legacy Create records stored the file-tree digest in artifact_digest.
        // The caller separately verifies the Generation's archive pin before using it.
        original.artifact_digest == material
    } else {
        original.artifact_digest == archive && original.template_material_digest == material
    }
}

/// Reads an already-retained archive (bounded) and verifies its digest.
fn verify_retained(path: &Path, digest: &str) -> CoreResult<()> {
    let stored = crate::artifact::read_bounded(
        std::fs::File::open(path).map_err(|_| failure())?,
        ARCHIVE_LIMIT_BYTES,
    )?;
    crate::artifact::verify_digest(&stored, digest).map(|_| ())
}

pub(crate) fn retain_archive(dir: &Path, bytes: &[u8], digest: &str) -> CoreResult<()> {
    let path = dir.with_extension("tar.gz");
    let parent = path.parent().ok_or_else(failure)?;
    std::fs::create_dir_all(parent).map_err(|_| failure())?;
    if path.exists() {
        return verify_retained(&path, digest);
    }
    let mut staging = tempfile::NamedTempFile::new_in(parent).map_err(|_| failure())?;
    staging.write_all(bytes).map_err(|_| failure())?;
    staging.as_file().sync_all().map_err(|_| failure())?;
    match staging.persist_noclobber(&path) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            verify_retained(&path, digest)
        }
        Err(_) => Err(failure()),
    }
}

pub(crate) fn material_digest(dir: &Path, archive_digest: &str) -> CoreResult<String> {
    let source = std::fs::File::open(dir.with_extension("tar.gz")).map_err(|_| failure())?;
    let bytes = crate::artifact::read_bounded(source, ARCHIVE_LIMIT_BYTES)?;
    crate::artifact::verify_digest(&bytes, archive_digest)?;
    let expected = expected_material_digest(&bytes, archive_digest)?;
    if crate::workspace::template_files_digest(dir)? != expected {
        return Err(failure());
    }
    Ok(expected)
}

/// Fast path when the caller already cryptographically verified `verified_bytes`
/// against `archive_digest`: checks the retained `.tar.gz` matches byte-for-byte
/// (avoiding a second SHA-256) and verifies the extracted tree matches `expected`.
pub(crate) fn material_digest_verified(
    dir: &Path,
    verified_bytes: &[u8],
    archive_digest: &str,
) -> CoreResult<String> {
    let source = std::fs::File::open(dir.with_extension("tar.gz")).map_err(|_| failure())?;
    let stored = crate::artifact::read_bounded(source, ARCHIVE_LIMIT_BYTES)?;
    if stored != verified_bytes {
        return Err(failure());
    }
    let expected = expected_material_digest(verified_bytes, archive_digest)?;
    if crate::workspace::template_files_digest(dir)? != expected {
        return Err(failure());
    }
    Ok(expected)
}

/// [`material_digest`] on the blocking pool (gunzip + untar + tree walk).
pub(crate) async fn material_digest_off_thread(
    dir: &Path,
    archive_digest: &str,
) -> CoreResult<String> {
    let dir = dir.to_path_buf();
    let archive_digest = archive_digest.to_string();
    crate::engine::off_thread(move || material_digest(&dir, &archive_digest)).await
}
