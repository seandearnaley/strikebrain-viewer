#[cfg(any(not(target_os = "macos"), test))]
use std::fs;
#[cfg(any(not(target_os = "macos"), test))]
use std::io;
use std::path::{Path, PathBuf};

#[cfg(any(not(target_os = "macos"), test))]
use super::map_io_error;
#[cfg(any(not(target_os = "macos"), test))]
use super::remove_path_no_follow;
use super::{FileOpError, TrashedEntry};

#[cfg(target_os = "macos")]
pub(crate) fn copy_path(src: &Path, dst: &Path) -> Result<(), FileOpError> {
    let fm = objc2_foundation::NSFileManager::new();
    let src_url = file_url(src);
    let dst_url = file_url(dst);
    fm.copyItemAtURL_toURL_error(&src_url, &dst_url)
        .map_err(|err| ns_error(src, &err))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn copy_path(src: &Path, dst: &Path) -> Result<(), FileOpError> {
    copy_recursive_no_follow(src, dst)
}

#[cfg(target_os = "macos")]
pub(crate) fn move_path(src: &Path, dst: &Path) -> Result<(), FileOpError> {
    let fm = objc2_foundation::NSFileManager::new();
    let src_url = file_url(src);
    let dst_url = file_url(dst);
    fm.moveItemAtURL_toURL_error(&src_url, &dst_url)
        .map_err(|err| ns_error(src, &err))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn move_path(src: &Path, dst: &Path) -> Result<(), FileOpError> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if is_cross_device(&err) => {
            copy_recursive_no_follow(src, dst)?;
            remove_path_no_follow(src)
        }
        Err(err) => Err(map_io_error(src, &err)),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn system_trash(path: &Path) -> Result<TrashedEntry, FileOpError> {
    const NS_FEATURE_UNSUPPORTED_ERROR: isize = 3328;
    const NS_FILE_NO_SUCH_FILE_ERROR: isize = 4;

    let fm = objc2_foundation::NSFileManager::new();
    let url = file_url(path);
    let mut resulting = None;
    match fm.trashItemAtURL_resultingItemURL_error(&url, Some(&mut resulting)) {
        Ok(()) => {
            let trashed = resulting
                .and_then(|res| res.path())
                .map(|ns| PathBuf::from(ns.to_string()));
            Ok(TrashedEntry {
                original: path.to_path_buf(),
                trashed,
                trashinfo: None,
            })
        }
        Err(err) => {
            let code = err.code();
            let message = err.localizedDescription().to_string();
            if code == NS_FILE_NO_SUCH_FILE_ERROR {
                Err(FileOpError::NotFound(path.to_path_buf()))
            } else if code == NS_FEATURE_UNSUPPORTED_ERROR {
                Err(FileOpError::TrashUnavailable {
                    paths: vec![path.to_path_buf()],
                    reason: message,
                })
            } else {
                Err(FileOpError::Io {
                    path: path.to_path_buf(),
                    message,
                })
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn system_trash(path: &Path) -> Result<TrashedEntry, FileOpError> {
    let trash_root = xdg_trash_dir().ok_or_else(|| FileOpError::TrashUnavailable {
        paths: vec![path.to_path_buf()],
        reason: "Could not locate XDG Trash directory".to_owned(),
    })?;
    freedesktop_trash_into(&trash_root, path)
}

#[cfg(windows)]
pub(crate) fn system_trash(path: &Path) -> Result<TrashedEntry, FileOpError> {
    windows_recycle_bin(path)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(crate) fn system_trash(path: &Path) -> Result<TrashedEntry, FileOpError> {
    Err(FileOpError::TrashUnavailable {
        paths: vec![path.to_path_buf()],
        reason: "Trash is not supported on this platform".to_owned(),
    })
}

#[cfg(target_os = "macos")]
pub(crate) fn write_os_clipboard_files(paths: &[PathBuf]) -> bool {
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{NSPasteboard, NSPasteboardWriting};
    use objc2_foundation::NSArray;

    if paths.is_empty() {
        return false;
    }
    let objects: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = paths
        .iter()
        .map(|path| ProtocolObject::from_retained(file_url(path)))
        .collect();
    let array = NSArray::from_retained_slice(&objects);
    let pasteboard = NSPasteboard::generalPasteboard();
    let _change = pasteboard.clearContents();
    pasteboard.writeObjects(&array)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn write_os_clipboard_files(_paths: &[PathBuf]) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn file_url(path: &Path) -> objc2::rc::Retained<objc2_foundation::NSURL> {
    let ns_path = objc2_foundation::NSString::from_str(&path.to_string_lossy());
    objc2_foundation::NSURL::fileURLWithPath(&ns_path)
}

#[cfg(target_os = "macos")]
fn ns_error(path: &Path, err: &objc2_foundation::NSError) -> FileOpError {
    const NS_FILE_NO_SUCH_FILE_ERROR: isize = 4;
    const NS_FILE_WRITE_FILE_EXISTS_ERROR: isize = 516;
    match err.code() {
        NS_FILE_NO_SUCH_FILE_ERROR => FileOpError::NotFound(path.to_path_buf()),
        NS_FILE_WRITE_FILE_EXISTS_ERROR => FileOpError::AlreadyExists(path.to_path_buf()),
        _ => FileOpError::Io {
            path: path.to_path_buf(),
            message: err.localizedDescription().to_string(),
        },
    }
}

#[cfg(any(not(target_os = "macos"), test))]
pub(super) fn copy_recursive_no_follow(src: &Path, dst: &Path) -> Result<(), FileOpError> {
    let mut root_created = false;
    let res = copy_recursive_inner(src, dst, &mut root_created);
    if res.is_err() && root_created {
        let _cleaned = remove_path_no_follow(dst);
    }
    res
}

#[cfg(any(not(target_os = "macos"), test))]
fn copy_recursive_inner(
    src: &Path,
    dst: &Path,
    root_created: &mut bool,
) -> Result<(), FileOpError> {
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf(), true)];
    while let Some((from, to, is_root)) = stack.pop() {
        let meta = fs::symlink_metadata(&from).map_err(|err| map_io_error(&from, &err))?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            copy_symlink(&from, &to)?;
            if is_root {
                *root_created = true;
            }
        } else if file_type.is_dir() {
            fs::create_dir(&to).map_err(|err| map_io_error(&to, &err))?;
            if is_root {
                *root_created = true;
            }
            let entries = fs::read_dir(&from).map_err(|err| map_io_error(&from, &err))?;
            for entry in entries {
                let entry = entry.map_err(|err| map_io_error(&from, &err))?;
                stack.push((entry.path(), to.join(entry.file_name()), false));
            }
        } else if file_type.is_file() {
            copy_regular_file(&from, &to, is_root.then_some(root_created))?;
        } else {
            return Err(FileOpError::Io {
                path: from,
                message: "Unsupported special file type".to_owned(),
            });
        }
    }
    Ok(())
}

#[cfg(any(not(target_os = "macos"), test))]
fn copy_regular_file(
    from: &Path,
    to: &Path,
    root_created: Option<&mut bool>,
) -> Result<(), FileOpError> {
    let mut src = fs::File::open(from).map_err(|err| map_io_error(from, &err))?;
    let src_perms = src
        .metadata()
        .map_err(|err| map_io_error(from, &err))?
        .permissions();
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut dst = options.open(to).map_err(|err| map_io_error(to, &err))?;
    if let Some(created) = root_created {
        *created = true;
    }
    io::copy(&mut src, &mut dst).map_err(|err| map_io_error(to, &err))?;
    dst.set_permissions(src_perms)
        .map_err(|err| map_io_error(to, &err))?;
    Ok(())
}

#[cfg(any(not(target_os = "macos"), test))]
fn copy_symlink(src: &Path, dst: &Path) -> Result<(), FileOpError> {
    let target = fs::read_link(src).map_err(|err| map_io_error(src, &err))?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, dst).map_err(|err| map_io_error(dst, &err))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt as _;
        let points_to_dir = fs::symlink_metadata(src).is_ok_and(|m| m.file_type().is_symlink_dir());
        if points_to_dir {
            std::os::windows::fs::symlink_dir(&target, dst).map_err(|err| map_io_error(dst, &err))
        } else {
            std::os::windows::fs::symlink_file(&target, dst).map_err(|err| map_io_error(dst, &err))
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn is_cross_device(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::EXDEV) {
        return true;
    }
    #[cfg(windows)]
    if err.raw_os_error() == Some(17) {
        return true;
    }
    false
}

#[cfg(target_os = "linux")]
fn xdg_trash_dir() -> Option<PathBuf> {
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(data_home).join("Trash"));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".local/share/Trash"))
}

#[cfg(any(target_os = "linux", test))]
const TRASH_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'%')
    .add(b'#')
    .add(b'?')
    .add(b'\n')
    .add(b'\r');

#[cfg(any(target_os = "linux", test))]
pub(super) fn freedesktop_trash_into(
    trash_root: &Path,
    src: &Path,
) -> Result<TrashedEntry, FileOpError> {
    use std::io::Write as _;

    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    fs::create_dir_all(&files_dir).map_err(|err| map_io_error(&files_dir, &err))?;
    fs::create_dir_all(&info_dir).map_err(|err| map_io_error(&info_dir, &err))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let src_meta = fs::symlink_metadata(src).map_err(|err| map_io_error(src, &err))?;
        let trash_meta = fs::metadata(&files_dir).map_err(|err| map_io_error(&files_dir, &err))?;
        if src_meta.dev() != trash_meta.dev() {
            return Err(FileOpError::TrashUnavailable {
                paths: vec![src.to_path_buf()],
                reason: "Item is on a different volume from Trash".to_owned(),
            });
        }
    }

    let base_name = src
        .file_name()
        .ok_or_else(|| FileOpError::InvalidName("Missing file name".to_owned()))?
        .to_string_lossy()
        .into_owned();
    #[cfg(unix)]
    let encoded_path = {
        use std::os::unix::ffi::OsStrExt as _;
        percent_encoding::percent_encode(src.as_os_str().as_bytes(), TRASH_ENCODE_SET).to_string()
    };
    #[cfg(not(unix))]
    let encoded_path =
        percent_encoding::utf8_percent_encode(&src.to_string_lossy(), TRASH_ENCODE_SET).to_string();
    let deletion_date = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let info_body = format!("[Trash Info]\nPath={encoded_path}\nDeletionDate={deletion_date}\n");

    let (chosen_name, info_path, mut info_file) =
        reserve_trashinfo(&info_dir, &files_dir, &base_name)?;
    if let Err(err) = info_file.write_all(info_body.as_bytes()) {
        let _removed = fs::remove_file(&info_path);
        return Err(map_io_error(&info_path, &err));
    }
    drop(info_file);

    let dest_file = files_dir.join(&chosen_name);
    if let Err(err) = fs::rename(src, &dest_file) {
        let _removed = fs::remove_file(&info_path);
        return Err(map_io_error(src, &err));
    }

    Ok(TrashedEntry {
        original: src.to_path_buf(),
        trashed: Some(dest_file),
        trashinfo: Some(info_path),
    })
}

#[cfg(any(target_os = "linux", test))]
fn reserve_trashinfo(
    info_dir: &Path,
    files_dir: &Path,
    base_name: &str,
) -> Result<(String, PathBuf, fs::File), FileOpError> {
    for suffix in 0_u32..10_000 {
        let name = if suffix == 0 {
            base_name.to_owned()
        } else {
            format!("{base_name}.{suffix}")
        };
        if super::path_exists_no_follow(&files_dir.join(&name)) {
            continue;
        }
        let info_path = info_dir.join(format!("{name}.trashinfo"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&info_path)
        {
            Ok(file) => {
                if super::path_exists_no_follow(&files_dir.join(&name)) {
                    drop(file);
                    let _removed = fs::remove_file(&info_path);
                    continue;
                }
                return Ok((name, info_path, file));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(map_io_error(&info_path, &err)),
        }
    }
    Err(FileOpError::Io {
        path: info_dir.to_path_buf(),
        message: "Could not allocate a unique Trash entry".to_owned(),
    })
}

#[cfg(windows)]
fn windows_recycle_bin(path: &Path) -> Result<TrashedEntry, FileOpError> {
    use std::os::windows::fs::MetadataExt as _;
    use std::os::windows::process::CommandExt as _;
    use std::process::Command;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const PATH_VAR: &str = "STRIKEBRAIN_VIEWER_TRASH_PATH";
    const SCRIPT: &str = "\
Add-Type -AssemblyName Microsoft.VisualBasic; \
$p = $env:STRIKEBRAIN_VIEWER_TRASH_PATH; \
$item = Get-Item -LiteralPath $p -Force -ErrorAction Stop; \
if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { \
  [Console]::Error.WriteLine('Recycle Bin cannot safely restore links or junctions'); \
  exit 1 \
} elseif ($item.PSIsContainer) { \
  [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory($p, 'OnlyErrorDialogs', 'SendToRecycleBin') \
} else { \
  [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile($p, 'OnlyErrorDialogs', 'SendToRecycleBin') \
}";

    let meta = fs::symlink_metadata(path).map_err(|err| map_io_error(path, &err))?;
    if meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        return Err(FileOpError::TrashUnavailable {
            paths: vec![path.to_path_buf()],
            reason: "Recycle Bin cannot safely restore links or junctions".to_owned(),
        });
    }

    let program = std::env::var_os("SystemRoot").map_or_else(
        || PathBuf::from("powershell"),
        |root| {
            PathBuf::from(root)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        },
    );
    let output = Command::new(&program)
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env(PATH_VAR, path)
        .env_remove("PSModulePath")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| map_io_error(path, &err))?;

    if output.status.success() {
        Ok(TrashedEntry {
            original: path.to_path_buf(),
            trashed: None,
            trashinfo: None,
        })
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let reason = if stderr.is_empty() {
            "Recycle Bin rejected the item".to_owned()
        } else {
            stderr
        };
        Err(FileOpError::TrashUnavailable {
            paths: vec![path.to_path_buf()],
            reason,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_ops::{TrashBackend, path_exists_no_follow, undo_entry};

    #[test]
    fn freedesktop_trash_writes_spec_trashinfo_and_restores_on_undo() {
        let dir = tempfile::tempdir().unwrap();
        let trash_root = dir.path().join("Trash");
        let file_a = dir.path().join("hello world.txt");
        let file_b = dir.path().join("second");
        fs::create_dir_all(&file_b).unwrap();
        let dup_name = file_b.join("hello world.txt");
        fs::write(&file_a, "first").unwrap();
        fs::write(&dup_name, "second").unwrap();

        let first = freedesktop_trash_into(&trash_root, &file_a).unwrap();
        let info_path = first.trashinfo.clone().unwrap();
        let info = fs::read_to_string(&info_path).unwrap();
        assert!(info.starts_with("[Trash Info]\nPath="));
        assert!(info.contains("hello%20world.txt"));
        assert!(info.contains("\nDeletionDate="));
        assert!(!path_exists_no_follow(&file_a));

        let second = freedesktop_trash_into(&trash_root, &dup_name).unwrap();
        assert_ne!(first.trashed, second.trashed);

        undo_entry(
            crate::file_ops::UndoEntry::Trashed { items: vec![first] },
            &TrashBackend::Unavailable,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&file_a).unwrap(), "first");
        assert!(!path_exists_no_follow(&info_path));
    }

    #[test]
    fn pure_rust_recursive_copy_handles_nested_dirs_and_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("tree");
        fs::create_dir_all(src.join("a/b")).unwrap();
        fs::write(src.join("root.txt"), "root").unwrap();
        fs::write(src.join("a/b/leaf.txt"), "leaf").unwrap();

        let dst = dir.path().join("copy");
        copy_recursive_no_follow(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(dst.join("root.txt")).unwrap(), "root");
        assert_eq!(
            fs::read_to_string(dst.join("a/b/leaf.txt")).unwrap(),
            "leaf"
        );
    }

    #[cfg(unix)]
    #[test]
    fn copy_recursive_cleans_up_partial_destination_on_special_file_failure() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src_dir");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("ok.txt"), "ok").unwrap();
        let fifo = src.join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());

        let dst = dir.path().join("dst_dir");
        assert!(copy_recursive_no_follow(&src, &dst).is_err());
        assert!(!path_exists_no_follow(&dst));
    }

    #[cfg(unix)]
    #[test]
    fn copy_regular_file_preserves_private_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("secret.txt");
        fs::write(&src, "top-secret").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o600)).unwrap();

        let dst = dir.path().join("secret_copy.txt");
        copy_recursive_no_follow(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "top-secret");
        assert_eq!(
            fs::symlink_metadata(&dst).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
