use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result};
use quic_waypipe_core::config::create_private_dir_all;

pub const GUI_LOCK_FILENAME: &str = ".quic-waypipe-gui.lock";

/// Holds the exclusive process lock for `quic-waypipe-gui` until dropped.
///
/// The underlying lock file is intentionally left on disk on drop so concurrent
/// waiters always lock the same inode while the OS releases the lock automatically
/// upon process exit or crash.
#[derive(Debug)]
pub struct SingleInstanceGuard {
    _lock_file: File,
}

/// Result of attempting to acquire the `quic-waypipe-gui` single-instance lock.
#[derive(Debug)]
pub enum InstanceAcquireOutcome {
    Primary(SingleInstanceGuard),
    AlreadyRunning { existing_pid: Option<u32> },
}

fn read_existing_pid(lock_file: &mut File) -> Option<u32> {
    lock_file.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = String::new();
    lock_file.read_to_string(&mut buf).ok()?;
    buf.trim().parse::<u32>().ok()
}

/// Acquire the per-`config_dir` single-instance lock for `quic-waypipe-gui`.
pub fn acquire_single_instance(config_dir: &Path) -> Result<InstanceAcquireOutcome> {
    create_private_dir_all(config_dir)?;
    let lock_path = config_dir.join(GUI_LOCK_FILENAME);

    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut lock_file = opts
        .open(&lock_path)
        .with_context(|| format!("failed to open GUI instance lock {}", lock_path.display()))?;

    match lock_file.try_lock() {
        Ok(()) => {
            let _ = lock_file.set_len(0);
            let _ = lock_file.seek(SeekFrom::Start(0));
            let _ = writeln!(lock_file, "{}", std::process::id());
            let _ = lock_file.flush();
            Ok(InstanceAcquireOutcome::Primary(SingleInstanceGuard {
                _lock_file: lock_file,
            }))
        }
        Err(TryLockError::WouldBlock) => {
            let existing_pid = read_existing_pid(&mut lock_file);
            Ok(InstanceAcquireOutcome::AlreadyRunning { existing_pid })
        }
        Err(TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("failed to acquire GUI instance lock {}", lock_path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_single_instance_lock_lifecycle() {
        let dir = TempDirGuard::new("qwp-single-inst-life");
        let guard = match acquire_single_instance(dir.path()).unwrap() {
            InstanceAcquireOutcome::Primary(g) => g,
            other => panic!("expected Primary, got {other:?}"),
        };

        match acquire_single_instance(dir.path()).unwrap() {
            InstanceAcquireOutcome::AlreadyRunning { existing_pid } => {
                assert_eq!(existing_pid, Some(std::process::id()));
            }
            other => panic!("expected AlreadyRunning, got {other:?}"),
        }

        drop(guard);

        match acquire_single_instance(dir.path()).unwrap() {
            InstanceAcquireOutcome::Primary(_) => {}
            other => panic!("expected Primary after drop, got {other:?}"),
        }
    }

    #[test]
    fn test_single_instance_locks_are_scoped_per_config_dir() {
        let dir_a = TempDirGuard::new("qwp-single-inst-a");
        let dir_b = TempDirGuard::new("qwp-single-inst-b");

        let _guard_a = match acquire_single_instance(dir_a.path()).unwrap() {
            InstanceAcquireOutcome::Primary(g) => g,
            other => panic!("expected Primary for dir_a, got {other:?}"),
        };
        let _guard_b = match acquire_single_instance(dir_b.path()).unwrap() {
            InstanceAcquireOutcome::Primary(g) => g,
            other => panic!("expected Primary for dir_b, got {other:?}"),
        };
    }

    #[cfg(unix)]
    #[test]
    fn test_single_instance_lock_not_inherited_by_child_process() {
        let dir = TempDirGuard::new("qwp-single-inst-cloexec");
        let guard = match acquire_single_instance(dir.path()).unwrap() {
            InstanceAcquireOutcome::Primary(g) => g,
            other => panic!("expected Primary, got {other:?}"),
        };

        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep child");

        drop(guard);

        let reacquired = acquire_single_instance(dir.path()).unwrap();
        let _ = child.kill();
        let _ = child.wait();

        assert!(
            matches!(reacquired, InstanceAcquireOutcome::Primary(_)),
            "child process must not hold inherited GUI lock FD; got {reacquired:?}"
        );
    }
}
