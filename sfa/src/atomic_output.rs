use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A same-filesystem staging file that replaces its destination only
/// after all output bytes have been flushed and synchronized.
pub(crate) struct AtomicOutput
{
    destination: PathBuf,
    temporary: PathBuf,
    committed: bool,
}

impl AtomicOutput
{
    pub(crate) fn create(
        destination: &Path,
        temp_dir: Option<&Path>,
    ) -> io::Result<(Self, File)>
    {
        let destination = destination.to_path_buf();
        let destination_dir = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let staging_dir = temp_dir.unwrap_or(destination_dir);
        fs::create_dir_all(staging_dir)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let destination_device = fs::metadata(destination_dir)?.dev();
            let staging_device = fs::metadata(staging_dir)?.dev();
            if destination_device != staging_device {
                return Err(io::Error::new(
                    io::ErrorKind::CrossesDevices,
                    format!(
                        "temporary directory {} is not on the output filesystem; atomic replacement requires a same-filesystem --temp-dir",
                        staging_dir.display(),
                    ),
                ));
            }
        }

        let name = destination
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("output.sfasta");
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let pid = std::process::id();

        for _ in 0..1024 {
            let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let temporary = staging_dir
                .join(format!(".{name}.{pid}.{nonce}.{sequence}.sfasta-tmp"));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&temporary)
            {
                Ok(file) => {
                    return Ok((
                        Self {
                            destination,
                            temporary,
                            committed: false,
                        },
                        file,
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }

        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "unable to allocate a unique conversion staging file",
        ))
    }

    pub(crate) fn temporary_path(&self) -> &Path
    {
        &self.temporary
    }

    pub(crate) fn commit(mut self, file: File) -> io::Result<()>
    {
        file.sync_all()?;
        drop(file);

        fs::rename(&self.temporary, &self.destination).map_err(|error| {
            if error.kind() == io::ErrorKind::CrossesDevices {
                io::Error::new(
                    error.kind(),
                    format!(
                        "unable to atomically rename staging file {} to {}: the paths are on different filesystems; choose a --temp-dir on the output filesystem",
                        self.temporary.display(),
                        self.destination.display(),
                    ),
                )
            } else {
                error
            }
        })?;
        self.committed = true;

        #[cfg(unix)]
        {
            let destination_dir = self
                .destination
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            File::open(destination_dir)?.sync_all()?;
        }

        Ok(())
    }
}

impl Drop for AtomicOutput
{
    fn drop(&mut self)
    {
        if !self.committed {
            let _ = fs::remove_file(&self.temporary);
        }
    }
}

#[cfg(test)]
mod tests
{
    use super::*;
    use std::io::Write;

    fn test_dir(label: &str) -> PathBuf
    {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!("sfasta-{label}-{}-{sequence}", std::process::id()))
    }

    #[test]
    fn dropped_staging_file_preserves_existing_destination()
    {
        let dir = test_dir("atomic-drop");
        fs::create_dir_all(&dir).unwrap();
        let destination = dir.join("result.sfasta");
        fs::write(&destination, b"old").unwrap();

        let staging_path = {
            let (output, mut file) =
                AtomicOutput::create(&destination, None).unwrap();
            file.write_all(b"incomplete").unwrap();
            let staging_path = output.temporary_path().to_path_buf();
            assert_eq!(fs::read(&destination).unwrap(), b"old");
            drop(output);
            staging_path
        };

        assert!(!staging_path.exists());
        assert_eq!(fs::read(&destination).unwrap(), b"old");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn commit_atomically_replaces_destination()
    {
        let dir = test_dir("atomic-commit");
        fs::create_dir_all(&dir).unwrap();
        let destination = dir.join("result.sfasta");
        fs::write(&destination, b"old").unwrap();

        let (output, mut file) =
            AtomicOutput::create(&destination, None).unwrap();
        file.write_all(b"complete").unwrap();
        let staging_path = output.temporary_path().to_path_buf();
        output.commit(file).unwrap();

        assert!(!staging_path.exists());
        assert_eq!(fs::read(&destination).unwrap(), b"complete");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_commit_removes_staging_and_preserves_destination()
    {
        let dir = test_dir("atomic-failed-commit");
        let destination = dir.join("existing-directory");
        let staging_dir = dir.join("staging");
        fs::create_dir_all(&destination).unwrap();
        fs::create_dir_all(&staging_dir).unwrap();
        fs::write(destination.join("sentinel"), b"old").unwrap();

        let (output, mut file) =
            AtomicOutput::create(&destination, Some(&staging_dir)).unwrap();
        file.write_all(b"replacement").unwrap();
        let staging_path = output.temporary_path().to_path_buf();

        assert!(output.commit(file).is_err());
        assert!(!staging_path.exists());
        assert_eq!(fs::read(destination.join("sentinel")).unwrap(), b"old");
        fs::remove_dir_all(dir).unwrap();
    }
}
