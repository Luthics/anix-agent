//! Cross-platform process-tree lifecycle management and OS-level advisory file locks,
//! delegated to the shared `workbench_proto::os_proc` implementation.

pub use workbench_proto::ensure_dir_0700;
pub use workbench_proto::os_proc::{
    FileLock, ManagedChild, kill_pid_tree, open_append_0600, pid_is_alive as is_pid_alive,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn file_lock_is_mutually_exclusive_non_blocking() {
        let tmp = std::env::temp_dir().join(format!("anix-wf-lock-{}", Uuid::new_v4().simple()));
        ensure_dir_0700(&tmp).unwrap();
        let lock_path = tmp.join("step.lock");

        let guard = FileLock::try_lock_exclusive(&lock_path)
            .unwrap()
            .expect("first lock succeeds");
        assert!(FileLock::is_locked_by_other(&lock_path));
        assert!(
            FileLock::try_lock_exclusive(&lock_path).unwrap().is_none(),
            "second non-blocking lock must fail while held"
        );
        drop(guard);
        assert!(
            FileLock::try_lock_exclusive(&lock_path).unwrap().is_some(),
            "lock must be acquirable after drop"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}
