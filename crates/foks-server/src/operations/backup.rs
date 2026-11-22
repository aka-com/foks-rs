use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crate::diagnostics::operational::{checked, Phase};
use crate::fatal::{CoreThread, FatalSignal};
use crate::{BackupSchedule, Error, Result, ServerMetrics};

pub(crate) struct BackupScheduler {
    stop: SyncSender<()>,
    cancelled: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct BackupSource {
    chunk_store: Option<Arc<dyn crate::chunks::ChunkStore>>,
    database_path: PathBuf,
    key_directory: PathBuf,
    manifest: Vec<u8>,
    database_config: foks_server_db::Config,
    clock: Arc<dyn foks_server_db::Clock>,
}

impl BackupScheduler {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        schedule: BackupSchedule,
        database_path: PathBuf,
        source_key_directory: PathBuf,
        manifest: Vec<u8>,
        database_config: foks_server_db::Config,
        chunk_store: Option<Arc<dyn crate::chunks::ChunkStore>>,
        clock: Arc<dyn foks_server_db::Clock>,
        metrics: Arc<ServerMetrics>,
        fatal: FatalSignal,
    ) -> Result<Self> {
        schedule.validate()?;
        std::fs::create_dir_all(&schedule.directory)?;
        let metadata = std::fs::symlink_metadata(&schedule.directory)?;
        if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
            return Err(Error::Key("backup root is not a regular directory"));
        }
        cleanup_staging(&schedule.directory)?;
        let (stop, receiver) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let thread_cancelled = Arc::clone(&cancelled);
        let source = BackupSource {
            chunk_store,
            database_path,
            key_directory: source_key_directory,
            manifest,
            database_config,
            clock,
        };
        let thread = thread::spawn(move || {
            let exit = fatal.exit_guard(CoreThread::Backup);
            let mut sequence = 0_u64;
            loop {
                match receiver.recv_timeout(schedule.interval) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        if thread_cancelled.load(Ordering::Acquire) {
                            break;
                        }
                        sequence = sequence.wrapping_add(1);
                        metrics.backup_attempted();
                        let started = Instant::now();
                        let result =
                            run_backup(&schedule, &source, sequence, thread_cancelled.as_ref());
                        match result {
                            Ok(now) => metrics.backup_succeeded(now / 1_000_000, started.elapsed()),
                            Err(_) => metrics.backup_failed(started.elapsed()),
                        }
                    }
                }
            }
            exit.end(true);
        });
        Ok(Self {
            stop,
            cancelled,
            thread: Some(thread),
        })
    }

    pub(crate) fn shutdown(mut self) -> Result<()> {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.stop.try_send(());
        if let Some(thread) = self.thread.take() {
            thread.join().map_err(|_| Error::Thread)?;
        }
        Ok(())
    }
}

impl Drop for BackupScheduler {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.stop.try_send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_backup(
    schedule: &BackupSchedule,
    source: &BackupSource,
    sequence: u64,
    cancelled: &AtomicBool,
) -> Result<u64> {
    let _storage_lease = checked(
        Phase::BackupLease,
        crate::storage_lease::StorageLease::with_store(
            &source.database_path,
            source.chunk_store.as_deref(),
            false,
        ),
    )?;
    let (now, database, host_key_files) = checked(
        Phase::BackupRead,
        (|| {
            let now = source.clock.now_micros()?;
            let database = foks_server_db::ReadDatabase::open(
                &source.database_path,
                source.database_config.clone(),
            )?;
            let host_key_files = crate::standalone::host_key_backup_files(&database)?;
            Ok((now, database, host_key_files))
        })(),
    )?;
    let name = format!("backup-{now:020}-{sequence:020}");
    let destination = schedule.directory.join(&name);
    let staging = schedule.directory.join(format!(".{name}.tmp"));
    let created = crate::standalone::create_backup(
        &staging,
        &source.key_directory,
        &source.manifest,
        &host_key_files,
        source.database_config.clone(),
        source.chunk_store.as_deref(),
        Some(cancelled),
        &_storage_lease,
        |backup_database| {
            database.online_backup_until(backup_database, || cancelled.load(Ordering::Acquire))?;
            Ok(())
        },
    );
    if let Err(error) = checked(Phase::BackupCreate, created) {
        if std::fs::symlink_metadata(&staging).is_ok_and(|metadata| metadata.file_type().is_dir()) {
            let _ = std::fs::remove_dir_all(&staging);
        }
        return Err(error);
    }
    checked(
        Phase::BackupPublish,
        (|| {
            std::fs::rename(&staging, &destination)?;
            std::fs::File::open(&schedule.directory)?.sync_all()?;
            Ok(())
        })(),
    )?;
    checked(
        Phase::BackupRetention,
        enforce_retention(
            &schedule.directory,
            schedule.retain,
            &source.database_config,
        ),
    )?;
    Ok(now)
}

fn cleanup_staging(root: &Path) -> Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_staging_backup_name(name) {
            continue;
        }
        let file_type = entry.file_type()?;
        if file_type.is_dir() && !file_type.is_symlink() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    std::fs::File::open(root)?.sync_all()?;
    Ok(())
}

fn enforce_retention(
    root: &Path,
    retain: usize,
    database_config: &foks_server_db::Config,
) -> Result<()> {
    enforce_retention_with(root, retain, database_config, |path| {
        std::fs::remove_dir_all(path)
    })
}

/// [`enforce_retention`] with the directory removal supplied, so tests can
/// interrupt an eviction partway.
fn enforce_retention_with(
    root: &Path,
    retain: usize,
    database_config: &foks_server_db::Config,
    remove_dir_all: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<()> {
    let mut backups = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_completed_backup_name(name) {
            continue;
        }
        let file_type = entry.file_type()?;
        if !file_type.is_dir() || file_type.is_symlink() {
            return Err(Error::Key("completed backup is not a regular directory"));
        }
        let path = entry.path();
        crate::standalone::validate_completed_backup(
            &crate::BackupArtifacts {
                database: path.join("foks-server.sqlite"),
                key_directory: path.join("keys"),
                key_manifest: path.join("key-manifest.txt"),
            },
            database_config.clone(),
        )?;
        backups.push((name.to_owned(), path));
    }
    backups.sort_by(|left, right| left.0.cmp(&right.0));
    let remove = backups.len().saturating_sub(retain);
    for (name, path) in backups.into_iter().take(remove) {
        // Give the backup its staging name before deleting its contents. An
        // interrupted deletion then leaves a staging directory, which
        // cleanup_staging removes, instead of a partial completed backup that
        // fails validation and stops every later retention pass.
        let evicting = root.join(format!(".{name}.tmp"));
        if std::fs::symlink_metadata(&evicting).is_ok_and(|metadata| metadata.file_type().is_dir())
        {
            remove_dir_all(&evicting)?;
        }
        std::fs::rename(&path, &evicting)?;
        std::fs::File::open(root)?.sync_all()?;
        remove_dir_all(&evicting)?;
    }
    std::fs::File::open(root)?.sync_all()?;
    Ok(())
}

fn is_completed_backup_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("backup-") else {
        return false;
    };
    let bytes = rest.as_bytes();
    bytes.len() == 41
        && bytes[20] == b'-'
        && bytes[..20].iter().all(u8::is_ascii_digit)
        && bytes[21..].iter().all(u8::is_ascii_digit)
}

fn is_staging_backup_name(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|name| name.strip_suffix(".tmp"))
        .is_some_and(is_completed_backup_name)
}

#[cfg(test)]
mod compatibility_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_names_are_exact_and_foreign_directories_are_never_deleted() {
        assert!(is_completed_backup_name(
            "backup-00000000000000000001-00000000000000000002"
        ));
        for name in [
            "backup-user-data",
            "backup-00000000000000000001-00000000000000000002-extra",
            "backup-0000000000000000001-00000000000000000002",
            "backup-0000000000000000000x-00000000000000000002",
        ] {
            assert!(!is_completed_backup_name(name), "{name}");
        }
        assert!(is_staging_backup_name(
            ".backup-00000000000000000001-00000000000000000002.tmp"
        ));

        let root = tempfile::tempdir().unwrap();
        let foreign = root.path().join("backup-user-data");
        std::fs::create_dir(&foreign).unwrap();
        enforce_retention(root.path(), 1, &foks_server_db::Config::default()).unwrap();
        assert!(foreign.is_dir());

        let incomplete = root
            .path()
            .join("backup-00000000000000000001-00000000000000000002");
        std::fs::create_dir(&incomplete).unwrap();
        assert!(enforce_retention(root.path(), 1, &foks_server_db::Config::default()).is_err());
        assert!(incomplete.is_dir());
        assert!(foreign.is_dir());
    }

    #[test]
    fn storage_lease_failure_is_reported_with_its_phase_and_reason() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("foks-server.sqlite");
        drop(foks_server_db::Database::open(&database, foks_server_db::Config::default()).unwrap());
        // An offline command holds the exclusive storage lease.
        let held = crate::storage_lease::StorageLease::exclusive(&database).unwrap();
        let schedule = BackupSchedule {
            directory: root.path().join("backups"),
            interval: std::time::Duration::from_secs(60),
            retain: 1,
        };
        let source = BackupSource {
            chunk_store: None,
            database_path: database.clone(),
            key_directory: root.path().join("keys"),
            manifest: Vec::new(),
            database_config: foks_server_db::Config::default(),
            clock: Arc::new(foks_server_db::SystemClock),
        };
        crate::diagnostics::operational::take_reported();
        assert!(run_backup(&schedule, &source, 1, &AtomicBool::new(false)).is_err());
        assert_eq!(
            crate::diagnostics::operational::take_reported(),
            [("backup_lease", "busy")]
        );
        drop(held);
    }
}
