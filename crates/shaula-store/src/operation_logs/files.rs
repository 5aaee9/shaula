use super::{invalid, unavailable, OperationLogArchive};
use crate::entities::operation_logs::operation_log_chunks as log_chunks;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use sha2::{Digest, Sha256};
use shaula_core::error::CoreResult;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

fn saturating_sub_u64(target: &AtomicU64, amount: u64) {
    if amount == 0 {
        return;
    }
    let mut current = target.load(Ordering::Relaxed);
    while target
        .compare_exchange_weak(
            current,
            current.saturating_sub(amount),
            Ordering::Relaxed,
            Ordering::Relaxed,
        )
        .is_err()
    {
        current = target.load(Ordering::Relaxed);
    }
}

pub(super) async fn private_directory(path: &Path) -> CoreResult<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => return Err(invalid()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = tokio::fs::DirBuilder::new();
            builder.recursive(false);
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(path).await.map_err(|_| unavailable())?;
        }
        Err(_) => return Err(unavailable()),
    }
    Ok(())
}

impl OperationLogArchive {
    pub(super) async fn directory(&self, id: &str) -> CoreResult<PathBuf> {
        let parsed = uuid::Uuid::parse_str(id).map_err(|_| invalid())?;
        if parsed.to_string() != id {
            return Err(invalid());
        }
        let path = self.root.join(id);
        private_directory(&path).await?;
        Ok(path)
    }

    pub(super) async fn publish(&self, id: &str, sequence: u64, text: &str) -> CoreResult<String> {
        let parsed = uuid::Uuid::parse_str(id).map_err(|_| invalid())?;
        if parsed.to_string() != id {
            return Err(invalid());
        }
        let dir = self.root.join(id);
        let name = format!("{sequence:020}.log");
        let text = text.to_owned();
        let file_name = name.clone();
        tokio::task::spawn_blocking(move || publish_sync(&dir, &file_name, text.as_bytes()))
            .await
            .map_err(|_| unavailable())??;
        Ok(name)
    }

    pub(super) async fn chunk_rows(&self, id: &str) -> CoreResult<Vec<log_chunks::Model>> {
        log_chunks::Entity::find()
            .filter(log_chunks::Column::InvocationId.eq(id))
            .order_by_asc(log_chunks::Column::Sequence)
            .all(self.store.connection())
            .await
            .map_err(|_| unavailable())
    }

    pub(super) async fn chunk_rows_filtered(
        &self,
        id: &str,
        after: i64,
        phase: Option<&str>,
        stream: Option<&str>,
    ) -> CoreResult<Vec<log_chunks::Model>> {
        let mut query = log_chunks::Entity::find()
            .filter(log_chunks::Column::InvocationId.eq(id))
            .filter(log_chunks::Column::Sequence.gt(after));
        if let Some(phase) = phase {
            query = query.filter(log_chunks::Column::Phase.eq(phase));
        }
        if let Some(stream) = stream {
            query = query.filter(log_chunks::Column::Stream.eq(stream));
        }
        query
            .order_by_asc(log_chunks::Column::Sequence)
            .all(self.store.connection())
            .await
            .map_err(|_| unavailable())
    }

    pub(super) async fn chunk_text(&self, id: &str, row: &log_chunks::Model) -> CoreResult<String> {
        let sequence = row.sequence;
        let path = self
            .directory(id)
            .await?
            .join(format!("{sequence:020}.log"));
        let meta = tokio::fs::symlink_metadata(&path)
            .await
            .map_err(|_| unavailable())?;
        if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > 65536 {
            return Err(unavailable());
        }
        let bytes = tokio::fs::read(path).await.map_err(|_| unavailable())?;
        if hex::encode(Sha256::digest(&bytes)) != row.digest {
            return Err(unavailable());
        }
        String::from_utf8(bytes).map_err(|_| unavailable())
    }

    pub(super) async fn remove_chunk(&self, id: &str, row: &log_chunks::Model) -> CoreResult<()> {
        let sequence = row.sequence;
        let path = self
            .directory(id)
            .await?
            .join(format!("{sequence:020}.log"));
        match tokio::fs::symlink_metadata(&path).await {
            Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                tokio::fs::remove_file(path)
                    .await
                    .map_err(|_| unavailable())?;
                saturating_sub_u64(&self.disk_usage, meta.len());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(unavailable()),
        }
        log_chunks::Entity::delete_many()
            .filter(log_chunks::Column::InvocationId.eq(id))
            .filter(log_chunks::Column::Sequence.eq(sequence))
            .exec(self.store.connection())
            .await
            .map_err(|_| unavailable())?;
        Ok(())
    }

    /// Single blocking walk that reaps stale orphan files, removes stale empty
    /// invocation directories, and computes total retained + live-orphan bytes
    /// without `stat()`ing registered chunks (whose sizes are already in SQLite).
    pub(super) async fn reap_orphans_and_measure_disk(&self) -> CoreResult<u64> {
        // Callers hold the writer lock, so this snapshot cannot miss a publish.
        let rows = log_chunks::Entity::find()
            .select_only()
            .columns([
                log_chunks::Column::InvocationId,
                log_chunks::Column::FileName,
                log_chunks::Column::Bytes,
            ])
            .into_tuple::<(String, String, i64)>()
            .all(self.store.connection())
            .await
            .map_err(|_| unavailable())?;
        let mut registered: HashMap<String, HashMap<String, u64>> = HashMap::new();
        for (id, name, bytes) in rows {
            let size = u64::try_from(bytes).map_err(|_| unavailable())?;
            registered.entry(id).or_default().insert(name, size);
        }
        let root = self.root.clone();
        let (removed, observed, outcome) = tokio::task::spawn_blocking(move || {
            let mut removed = 0u64;
            let mut observed = 0u64;
            let outcome = reap_and_measure_files(&root, &registered, &mut removed, &mut observed);
            (removed, observed, outcome)
        })
        .await
        .map_err(|_| unavailable())?;
        saturating_sub_u64(&self.disk_usage, removed);
        outcome?;
        Ok(observed)
    }
}

fn publish_sync(dir: &Path, name: &str, bytes: &[u8]) -> CoreResult<()> {
    use std::io::Write as _;
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => return Err(invalid()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(dir).map_err(|_| unavailable())?;
        }
        Err(_) => return Err(unavailable()),
    }
    let final_path = dir.join(name);
    if std::fs::symlink_metadata(&final_path).is_ok() {
        return Err(invalid());
    }
    let temporary = dir.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(|_| unavailable())?;
    file.write_all(bytes).map_err(|_| unavailable())?;
    file.sync_all().map_err(|_| unavailable())?;
    drop(file);
    std::fs::rename(temporary, &final_path).map_err(|_| unavailable())?;
    #[cfg(unix)]
    {
        std::fs::File::open(dir)
            .map_err(|_| unavailable())?
            .sync_all()
            .map_err(|_| unavailable())?;
    }
    Ok(())
}

// `removed` accumulates even on a later error so the caller can still
// release reservations for files that are already gone.
fn reap_and_measure_files(
    root: &Path,
    registered: &HashMap<String, HashMap<String, u64>>,
    removed: &mut u64,
    observed: &mut u64,
) -> CoreResult<()> {
    let empty = HashMap::new();
    for dir in std::fs::read_dir(root).map_err(|_| unavailable())? {
        let dir = dir.map_err(|_| unavailable())?;
        if !dir.file_type().map_err(|_| unavailable())?.is_dir() {
            return Err(unavailable());
        }
        let id = dir.file_name().to_string_lossy().into_owned();
        uuid::Uuid::parse_str(&id).map_err(|_| unavailable())?;
        let names = registered.get(&id).unwrap_or(&empty);
        let mut remaining_files = 0usize;
        for file in std::fs::read_dir(dir.path()).map_err(|_| unavailable())? {
            let file = file.map_err(|_| unavailable())?;
            if !file.file_type().map_err(|_| unavailable())?.is_file() {
                return Err(unavailable());
            }
            if let Some(&bytes) = names.get(file.file_name().to_string_lossy().as_ref()) {
                *observed = observed.saturating_add(bytes);
                remaining_files += 1;
                continue;
            }
            let meta = file.metadata().map_err(|_| unavailable())?;
            let age = meta
                .modified()
                .map_err(|_| unavailable())?
                .elapsed()
                .unwrap_or_default();
            if age.as_secs() >= 300 {
                std::fs::remove_file(file.path()).map_err(|_| unavailable())?;
                *removed = removed.saturating_add(meta.len());
            } else {
                *observed = observed.saturating_add(meta.len());
                remaining_files += 1;
            }
        }
        if remaining_files == 0 && names.is_empty() {
            if let Ok(meta) = dir.metadata() {
                let age = meta
                    .modified()
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .unwrap_or_default();
                if age.as_secs() >= 300 {
                    let _ = std::fs::remove_dir(dir.path());
                }
            }
        }
    }
    Ok(())
}
