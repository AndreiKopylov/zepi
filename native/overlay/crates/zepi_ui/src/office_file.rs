use std::fs::{File, Metadata, OpenOptions};
use std::io::Write;
use std::path::Path;

use anyhow::{Context as _, Result, bail, ensure};
use sha2::{Digest, Sha256};

pub(crate) type DiskStamp = (u64, u64);

fn metadata_stamp(metadata: &Metadata) -> Option<DiskStamp> {
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos() as u64;
    Some((modified, metadata.len()))
}

/// The poll uses modification time and size because worktree events can miss replacements.
pub(crate) fn disk_stamp(path: &Path) -> Option<DiskStamp> {
    metadata_stamp(&std::fs::metadata(path).ok()?)
}

pub(crate) fn check_stamp(path: &Path, stamp: DiskStamp) -> Result<()> {
    ensure!(
        disk_stamp(path) == Some(stamp),
        "The document changed while it was loading."
    );
    Ok(())
}

pub(crate) fn read_stamped(path: &Path) -> Result<(Vec<u8>, DiskStamp)> {
    use std::io::Read;
    let mut file = File::open(path)?;
    let stamp =
        metadata_stamp(&file.metadata()?).context("Cannot identify the document on disk.")?;
    check_stamp(path, stamp)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    ensure!(
        metadata_stamp(&file.metadata()?) == Some(stamp) && bytes.len() as u64 == stamp.1,
        "The document changed while it was being read."
    );
    check_stamp(path, stamp)?;
    Ok((bytes, stamp))
}

pub(crate) fn import_stamped<T>(
    path: &Path,
    import: impl FnOnce(&[u8]) -> Result<T>,
) -> Result<(T, DiskStamp)> {
    let (bytes, stamp) = read_stamped(path)?;
    let imported = import(&bytes);
    check_stamp(path, stamp)?;
    Ok((imported?, stamp))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkbookStamp {
    pub(crate) disk: DiskStamp,
    digest: [u8; 32],
}

impl WorkbookStamp {
    pub(crate) fn new(disk: DiskStamp, bytes: &[u8]) -> Self {
        Self {
            disk,
            digest: Sha256::digest(bytes).into(),
        }
    }
}

const SAVE_CONFLICT: &str =
    "The workbook changed or disappeared on disk. Use Save a Copy to keep your edits.";

pub(crate) fn save_workbook_atomic(
    abs: &Path,
    bytes: &[u8],
    expected: WorkbookStamp,
) -> Result<WorkbookStamp> {
    save_workbook_with(abs, bytes, expected, || Ok(()))
}

fn save_workbook_with(
    abs: &Path,
    bytes: &[u8],
    expected: WorkbookStamp,
    before_replace: impl FnOnce() -> Result<()>,
) -> Result<WorkbookStamp> {
    let tag = uuid::Uuid::new_v4().simple();
    let temp = abs.with_file_name(format!("~$zepi-{tag}.tmp"));
    #[cfg(windows)]
    let backup = abs.with_file_name(format!(
        "zepi-recovery-{tag}.{}",
        abs.extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("xlsx")
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    #[cfg(windows)]
    set_hidden(&temp, true);
    #[cfg(windows)]
    let mut preserve_temp = false;
    #[cfg(not(windows))]
    let preserve_temp = false;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        set_hidden(&temp, false);
        let disk = disk_stamp(&temp).context("Cannot identify the saved workbook.")?;
        let saved = WorkbookStamp::new(disk, bytes);
        ensure!(disk_stamp(abs) == Some(expected.disk), "{SAVE_CONFLICT}");
        before_replace()?;
        #[cfg(windows)]
        {
            if let Err(error) = replace_with_backup(abs, &temp, &backup) {
                // ReplaceFileW can move the original to the backup and then fail to install the replacement.
                if error.raw_os_error() == Some(1177) || backup.try_exists().unwrap_or(true) {
                    preserve_temp = true;
                    bail!(
                        "The workbook replacement did not finish. Check these recovery paths:\n{}\n{}\n{error}",
                        backup.display(),
                        temp.display()
                    );
                }
                return Err(save_error(error));
            }
            verify_and_remove_backup(&backup, expected).with_context(|| format!(
                "The workbook was replaced, but the previous version could not be verified. Both versions were kept. The previous file is at:\n{}",
                backup.display()
            ))?;
        }
        #[cfg(not(windows))]
        {
            // shortcut: the checked rename is best effort outside Windows, use an exchange API when supporting those builds.
            let (current, disk) = read_stamped(abs)?;
            ensure!(
                WorkbookStamp::new(disk, &current) == expected,
                "{SAVE_CONFLICT}"
            );
            std::fs::rename(&temp, abs).map_err(save_error)?;
        }
        Ok(saved)
    })();
    if result.is_err() && !preserve_temp {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn save_error(error: std::io::Error) -> anyhow::Error {
    if cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32)) {
        anyhow::anyhow!(
            "The file is in use by another process. Close it and retry, or use Save a Copy: {error}"
        )
    } else {
        error.into()
    }
}

#[cfg(windows)]
fn replace_with_backup(abs: &Path, temp: &Path, backup: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows::Win32::Storage::FileSystem::{REPLACE_FILE_FLAGS, ReplaceFileW};
    use windows::core::PCWSTR;

    let parent = std::fs::canonicalize(abs.parent().unwrap_or_else(|| Path::new(".")))?;
    let wide = |path: &Path| -> std::io::Result<Vec<u16>> {
        let name = path.file_name().ok_or(std::io::ErrorKind::InvalidInput)?;
        Ok(parent
            .join(name)
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect())
    };
    let (abs, temp, backup) = (wide(abs)?, wide(temp)?, wide(backup)?);
    unsafe {
        ReplaceFileW(
            PCWSTR(abs.as_ptr()),
            PCWSTR(temp.as_ptr()),
            PCWSTR(backup.as_ptr()),
            REPLACE_FILE_FLAGS(0),
            None,
            None,
        )
    }
    .map_err(|error| {
        let code = error.code().0 as u32;
        if code >> 16 == 0x8007 {
            std::io::Error::from_raw_os_error((code & 0xffff) as i32)
        } else {
            std::io::Error::other(error)
        }
    })
}

#[cfg(windows)]
fn verify_and_remove_backup(backup: &Path, expected: WorkbookStamp) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

    // A writer may still hold the displaced file open after ReplaceFileW.
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_DELETE).0)
        .open(backup)?;
    ensure!(
        metadata_stamp(&file.metadata()?) == Some(expected.disk),
        "The displaced workbook has a different stamp."
    );
    let mut digest = Sha256::new();
    let size = std::io::copy(&mut file, &mut digest)?;
    let actual_digest: [u8; 32] = digest.finalize().into();
    ensure!(
        size == expected.disk.1 && actual_digest == expected.digest,
        "The displaced workbook has different content."
    );
    if let Err(error) = std::fs::remove_file(backup) {
        log::warn!(
            "Could not remove workbook backup {}: {error}",
            backup.display()
        );
    }
    Ok(())
}

#[cfg(windows)]
fn set_hidden(path: &std::path::Path, hidden: bool) {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, SetFileAttributesW,
    };
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    unsafe {
        let _ = SetFileAttributesW(
            windows::core::PCWSTR::from_raw(wide.as_ptr()),
            if hidden {
                FILE_ATTRIBUTE_HIDDEN
            } else {
                FILE_ATTRIBUTE_NORMAL
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zepi-office-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn office_import_does_not_label_old_bytes_with_a_new_stamp() {
        let dir = temp_dir();
        let path = dir.join("document.docx");
        let replacement = dir.join("replacement.docx");
        std::fs::write(&path, b"A").unwrap();
        std::fs::write(&replacement, b"version B").unwrap();
        let stale = import_stamped(&path, |bytes| {
            assert_eq!(bytes, b"A");
            std::fs::rename(&replacement, &path)?;
            Ok(bytes.to_vec())
        });
        assert!(stale.is_err());
        let (shown, stamp) = import_stamped(&path, |bytes| Ok(bytes.to_vec())).unwrap();
        assert_eq!(shown, b"version B");
        assert_eq!(disk_stamp(&path), Some(stamp));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn workbook_save_removes_the_verified_backup() {
        let dir = temp_dir();
        let path = dir.join("book.xlsx");
        std::fs::write(&path, b"old").unwrap();
        let expected = WorkbookStamp::new(disk_stamp(&path).unwrap(), b"old");
        let saved = save_workbook_atomic(&path, b"local edits", expected).unwrap();
        assert_eq!(disk_stamp(&path), Some(saved.disk));
        assert_eq!(std::fs::read(&path).unwrap(), b"local edits");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn workbook_preserves_external_write_in_the_final_replace_window() {
        let dir = temp_dir();
        let path = dir.join("книга.xlsx");
        std::fs::write(&path, b"old").unwrap();
        let before = disk_stamp(&path).unwrap();
        let expected = WorkbookStamp::new(before, b"old");
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let result = save_workbook_with(&path, b"local edits", expected, || {
            std::fs::write(&path, b"new")?;
            File::options()
                .write(true)
                .open(&path)?
                .set_modified(modified)?;
            assert_eq!(disk_stamp(&path), Some(before));
            Ok(())
        });
        let backup = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("zepi-recovery-")
            })
            .unwrap();
        assert!(format!("{:#}", result.err().unwrap()).contains(&backup.display().to_string()));
        assert_eq!(std::fs::read(&path).unwrap(), b"local edits");
        assert_eq!(std::fs::read(&backup).unwrap(), b"new");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
