//! Atomic persistence of one durable replay event.
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

pub(super) fn sync_pending_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(path)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub(super) fn atomic_pending_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent"))?;
    fs::create_dir_all(parent)?;
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pending file symlink",
        ));
    }
    let tmp = parent.join(format!(".pending-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        // Rust rename replaces the destination atomically on the same filesystem.
        // Crucially, never unlink the old file before the rename.
        fs::rename(&tmp, path)?;
        sync_pending_dir(parent)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn atomic_replace_and_failed_replace_keep_data() {
        let root =
            std::env::temp_dir().join(format!("yummi-atomic-pending-{}", uuid::Uuid::new_v4()));
        let path = root.join("event.json");
        atomic_pending_write(&path, b"old").unwrap();
        atomic_pending_write(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(atomic_pending_write(&path.join("child"), b"bad").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"new");
        let _ = fs::remove_dir_all(root);
    }
}
