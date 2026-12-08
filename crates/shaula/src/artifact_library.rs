//! Composition adapter for durable templates and their derived filesystem cache.

#[path = "artifact_library_import.rs"]
mod import;

use shaula_core::error::{CoreError, CoreResult, ReasonCode};
use shaula_core::registry::template_library::ArtifactCache;
use shaula_core::registry::{TemplateArtifactMetadata, TemplateSource, TemplateVariables};
use shaula_http::router::ArtifactPublisher;
use shaula_store::Store;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const MAX_ARCHIVE: u64 = 64 * 1024 * 1024;
const MAX_EXPANSION: u64 = 256 * 1024 * 1024;
const MAX_CACHED_VARIABLES: usize = 256;

pub(crate) struct DbArtifactPublisher {
    store: Store,
    root: PathBuf,
    /// Extraction/publication is serialized so two publishers cannot race the
    /// same filesystem cache; DB unique constraints independently fence writes.
    cache_lock: Arc<tokio::sync::Mutex<()>>,
    /// Content-addressed cache of discovered variables keyed by verified digest.
    /// Entries are only returned after re-verifying the DB archive's SHA-256.
    variables_cache: Arc<Mutex<HashMap<String, TemplateVariables>>>,
}

impl DbArtifactPublisher {
    pub(crate) fn new(store: Store, root: PathBuf) -> Self {
        Self {
            store,
            root,
            cache_lock: Arc::new(tokio::sync::Mutex::new(())),
            variables_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) async fn initialize(&self, defaults: &[PathBuf], now: i64) -> CoreResult<()> {
        self.import_legacy(now).await?;
        let mut verified = HashSet::new();
        for digest in self
            .store
            .artifact_archive_digests()
            .await
            .map_err(storage)?
        {
            if self.ensure_cached(&digest).await? {
                verified.insert(digest);
            }
        }
        for digest in self
            .store
            .template_referenced_artifacts()
            .await
            .map_err(storage)?
        {
            if verified.contains(&digest) {
                continue;
            }
            if !self.ensure_cached(&digest).await? {
                return Err(CoreError::new(ReasonCode::StorageUnavailable,
                    "referenced template archive is missing; restore its original digest-addressed archive"));
            }
            verified.insert(digest);
        }
        self.sync_defaults_with_verified(defaults, now, &verified)
            .await?;
        Ok(())
    }

    async fn save(
        &self,
        bytes: Vec<u8>,
        digest: String,
        now: i64,
        validate_variables: bool,
    ) -> CoreResult<u64> {
        let size =
            u64::try_from(bytes.len()).map_err(|_| invalid("artifact exceeds body limit"))?;
        if size > MAX_ARCHIVE {
            return Err(invalid("artifact exceeds body limit"));
        }
        // Validate in an isolated temporary directory. Rejected uploads never
        // leave a filesystem artifact that Profile admission could mistake for DB data.
        let (bytes, digest) = tokio::task::spawn_blocking(move || {
            validate_archive(&bytes, &digest, validate_variables)?;
            Ok::<_, CoreError>((bytes, digest))
        })
        .await
        .map_err(|_| storage("artifact validation task failed"))??;
        self.store
            .artifact_archive_put(&digest, &bytes, now)
            .await
            .map_err(storage)?;
        // A cache failure after the commit is retryable: the immutable archive
        // remains in SQLite and the same digest can be restored on retry/restart.
        self.ensure_cached(&digest).await?;
        Ok(size)
    }
}

/// Verifies the archive digest, then extracts it into a fresh temporary
/// directory. Digest and extraction failures pass through `wrap`; failing to
/// create the directory is always a storage error.
fn extract_verified(
    bytes: &[u8],
    digest: &str,
    wrap: fn(CoreError) -> CoreError,
) -> CoreResult<tempfile::TempDir> {
    shaula_template::artifact::verify_digest(bytes, digest).map_err(wrap)?;
    let temp = tempfile::tempdir().map_err(storage)?;
    shaula_template::artifact::extract_tar_gz(bytes, temp.path(), MAX_EXPANSION).map_err(wrap)?;
    Ok(temp)
}

fn validate_archive(bytes: &[u8], digest: &str, validate_variables: bool) -> CoreResult<()> {
    let temp = extract_verified(bytes, digest, |error| error)?;
    let manifest = std::fs::read_to_string(temp.path().join("profile.yaml"))
        .map_err(|_| invalid("artifact missing or unreadable profile.yaml"))?;
    let manifest = shaula_template::manifest::parse_manifest(&manifest)?;
    shaula_template::manifest::verify_artifact_shape(temp.path())?;
    shaula_template::manifest::verify_artifact_reconcile(temp.path(), &manifest)?;
    if validate_variables {
        // Legacy import and cache recovery retain original cleanup material.
        // Only a new upload/default source must adopt the current runner policy.
        manifest.validate_new_container_profile()?;
        shaula_template::variables::discover_variables(temp.path(), digest)?;
    }
    Ok(())
}

#[async_trait::async_trait]
impl ArtifactCache for DbArtifactPublisher {
    async fn ensure_cached(&self, digest: &str) -> CoreResult<bool> {
        let guard = self.cache_lock.clone().lock_owned().await;
        let Some(bytes) = self
            .store
            .artifact_archive_get(digest)
            .await
            .map_err(storage)?
        else {
            return Ok(false);
        };
        let root = self.root.clone();
        let digest = digest.to_owned();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            shaula_template::artifact_cache::ensure_cached(&root, &bytes, &digest)
        })
        .await
        .map_err(|_| storage("artifact cache task failed"))??;
        Ok(true)
    }
}

#[async_trait::async_trait]
impl ArtifactPublisher for DbArtifactPublisher {
    async fn publish(&self, bytes: &[u8], digest: &str) -> CoreResult<u64> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(storage)?;
        let now = i64::try_from(now.as_millis()).map_err(storage)?;
        self.save(bytes.to_vec(), digest.to_owned(), now, true)
            .await
    }

    async fn sources(&self) -> CoreResult<Vec<TemplateSource>> {
        self.store.template_sources().await.map_err(storage)
    }

    async fn metadata(&self, digest: &str) -> CoreResult<Option<TemplateArtifactMetadata>> {
        self.store.artifact_metadata(digest).await.map_err(storage)
    }

    async fn variables(&self, digest: &str) -> CoreResult<Option<TemplateVariables>> {
        let Some(bytes) = self
            .store
            .artifact_archive_get(digest)
            .await
            .map_err(storage)?
        else {
            return Ok(None);
        };
        let digest_owned = digest.to_owned();
        let cache = Arc::clone(&self.variables_cache);
        tokio::task::spawn_blocking(move || {
            // Always verify DB archive bytes cryptographically so corruption fails closed.
            shaula_template::artifact::verify_digest(&bytes, &digest_owned).map_err(storage)?;
            if let Ok(guard) = cache.lock() {
                if let Some(cached) = guard.get(&digest_owned) {
                    return Ok(Some(cached.clone()));
                }
            }
            let temp = tempfile::tempdir().map_err(storage)?;
            shaula_template::artifact::extract_tar_gz(&bytes, temp.path(), MAX_EXPANSION)
                .map_err(storage)?;
            let discovered =
                shaula_template::variables::discover_variables(temp.path(), &digest_owned)?;
            if let Ok(mut guard) = cache.lock() {
                if guard.len() >= MAX_CACHED_VARIABLES {
                    guard.clear();
                }
                guard.insert(digest_owned, discovered.clone());
            }
            Ok(Some(discovered))
        })
        .await
        .map_err(|_| storage("variable discovery task failed"))?
    }
}

fn storage(error: impl std::fmt::Display) -> CoreError {
    CoreError::new(
        ReasonCode::StorageUnavailable,
        format!("template storage unavailable: {error}"),
    )
}

fn invalid(message: &str) -> CoreError {
    CoreError::new(ReasonCode::TemplateInvalid, message)
}

#[cfg(test)]
#[path = "artifact_library_tests.rs"]
mod tests;
