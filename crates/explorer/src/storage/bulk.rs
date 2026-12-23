//! Directory reading and file measurement backends for storage scanning.
//!
//! On macOS, [`read_dir_listing`] uses `getattrlistbulk(2)` through `dfdu-sys`
//! to read names, file types, link counts, inode identities, logical lengths,
//! and allocated disk sizes in one syscall per 64 KB directory chunk. On
//! filesystems that do not support `getattrlistbulk` (and on Linux/Windows),
//! it falls back transparently to `std::fs::read_dir` + `symlink_metadata`.

#[cfg(unix)]
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{Mutex, PoisonError};

use crate::Kind;
use crate::scan::entry_kind;

use super::SizePair;

/// One directory entry ready for ignore/hidden classification.
pub(super) struct DirEntryMeta {
    pub(super) file_name: OsString,
    pub(super) name: String,
    pub(super) kind: Kind,
    /// Pre-measured size and optional hardlink identity (`nlink > 1`).
    /// `None` for directories or when deferred to [`measure_file_portable`].
    pub(super) measured: Option<MeasuredFile>,
}

/// Measured file sizes and optional Unix hardlink identity.
#[derive(Clone, Copy, Debug)]
pub(super) struct MeasuredFile {
    pub(super) size: SizePair,
    #[cfg(unix)]
    pub(super) hardlink: Option<(u64, u64)>,
}

/// Parsed directory listing together with ignore-file presence flags.
pub(super) struct DirListing {
    pub(super) entries: Vec<DirEntryMeta>,
    pub(super) has_git_dir: bool,
    pub(super) has_gitignore: bool,
    pub(super) has_ignore: bool,
}

/// Tracks `(dev, ino)` pairs for files with `nlink > 1` so hardlinked inodes
/// are never double-counted in allocated disk bytes.
#[derive(Default)]
pub(super) struct SeenHardlinks {
    #[cfg(unix)]
    seen: Mutex<HashSet<(u64, u64)>>,
}

impl SeenHardlinks {
    /// Returns the deduplicated [`SizePair`]: for a hardlink whose `(dev, ino)`
    /// was already counted, `allocated` is zeroed while `logical` is preserved.
    #[cfg_attr(
        not(unix),
        expect(
            clippy::unused_self,
            reason = "hardlink deduplication tracks (dev, ino) state on Unix only"
        )
    )]
    pub(super) fn deduplicate(&self, measured: MeasuredFile) -> SizePair {
        #[cfg(unix)]
        if let Some(key) = measured.hardlink {
            let first = self
                .seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key);
            if !first {
                return SizePair {
                    logical: measured.size.logical,
                    allocated: 0,
                };
            }
        }
        measured.size
    }
}

/// Computes allocated disk bytes from `std::fs::Metadata`.
pub(super) fn allocated_bytes(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        meta.blocks().saturating_mul(512)
    }
    #[cfg(not(unix))]
    {
        const BLOCK: u64 = 4096;
        let len = meta.len();
        if len == 0 {
            0
        } else {
            len.div_ceil(BLOCK).saturating_mul(BLOCK)
        }
    }
}

/// Measures a single non-directory entry via `symlink_metadata`.
pub(super) fn measure_file_portable(path: &Path) -> MeasuredFile {
    fs::symlink_metadata(path).map_or(
        MeasuredFile {
            size: SizePair::default(),
            #[cfg(unix)]
            hardlink: None,
        },
        |meta| {
            #[cfg(unix)]
            let hardlink = {
                use std::os::unix::fs::MetadataExt as _;
                (meta.nlink() > 1).then_some((meta.dev(), meta.ino()))
            };
            MeasuredFile {
                size: SizePair {
                    logical: meta.len(),
                    allocated: allocated_bytes(&meta),
                },
                #[cfg(unix)]
                hardlink,
            }
        },
    )
}

/// Reads all entries in `dir_path`, using `getattrlistbulk(2)` on macOS when
/// supported and falling back to [`read_dir_portable`] elsewhere.
pub(super) fn read_dir_listing(
    dir_path: &Path,
    cancel: &AtomicBool,
    #[cfg(target_os = "macos")] bulk_buf: &mut Vec<u8>,
) -> io::Result<DirListing> {
    #[cfg(target_os = "macos")]
    {
        match read_dir_bulk(dir_path, cancel, bulk_buf) {
            Ok(listing) => Ok(listing),
            Err(BulkError::Unsupported) => read_dir_portable(dir_path, cancel),
            Err(BulkError::Io(err)) => Err(err),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        read_dir_portable(dir_path, cancel)
    }
}

/// Portable directory listing using `std::fs::read_dir`.
pub(super) fn read_dir_portable(dir_path: &Path, cancel: &AtomicBool) -> io::Result<DirListing> {
    let read_dir = fs::read_dir(dir_path)?;
    let mut entries = Vec::new();
    let mut has_git_dir = false;
    let mut has_gitignore = false;
    let mut has_ignore = false;

    for (ix, entry) in read_dir.enumerate() {
        if ix.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let Some(kind) = entry.file_type().ok().and_then(entry_kind) else {
            continue;
        };
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy().into_owned();
        track_ignore_marker(
            kind,
            &name,
            &mut has_git_dir,
            &mut has_gitignore,
            &mut has_ignore,
        );
        entries.push(DirEntryMeta {
            file_name,
            name,
            kind,
            measured: None,
        });
    }

    Ok(DirListing {
        entries,
        has_git_dir,
        has_gitignore,
        has_ignore,
    })
}

fn track_ignore_marker(
    kind: Kind,
    name: &str,
    has_git_dir: &mut bool,
    has_gitignore: &mut bool,
    has_ignore: &mut bool,
) {
    if kind == Kind::Dir && name == ".git" {
        *has_git_dir = true;
    } else if kind != Kind::Dir {
        if name == ".gitignore" {
            *has_gitignore = true;
        } else if name == ".ignore" {
            *has_ignore = true;
        }
    }
}

#[cfg(target_os = "macos")]
enum BulkError {
    Unsupported,
    Io(io::Error),
}

#[cfg(target_os = "macos")]
fn read_dir_bulk(
    dir_path: &Path,
    cancel: &AtomicBool,
    bulk_buf: &mut Vec<u8>,
) -> Result<DirListing, BulkError> {
    use std::ffi::OsStr;
    use std::os::fd::AsFd as _;
    use std::os::unix::ffi::OsStrExt as _;

    use rustix::fs::{Mode, OFlags, open};
    use rustix::io::Errno;

    const BULK_BUF_SIZE: usize = 64 * 1024;
    if bulk_buf.len() < BULK_BUF_SIZE {
        bulk_buf.resize(BULK_BUF_SIZE, 0);
    }

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let fd = open(dir_path, flags, Mode::empty())
        .map_err(|errno| BulkError::Io(io::Error::from_raw_os_error(errno.raw_os_error())))?;

    let mut entries = Vec::new();
    let mut has_git_dir = false;
    let mut has_gitignore = false;
    let mut has_ignore = false;

    while !cancel.load(Ordering::Relaxed) {
        let count = match dfdu_sys::read_bulk(fd.as_fd(), bulk_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) => {
                if entries.is_empty()
                    && matches!(
                        Errno::from_io_error(&err),
                        Some(Errno::NOTSUP | Errno::OPNOTSUPP | Errno::INVAL | Errno::NOSYS)
                    )
                {
                    return Err(BulkError::Unsupported);
                }
                return Err(BulkError::Io(err));
            }
        };
        let mut offset = 0;
        for ix in 0..count {
            if ix.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
                break;
            }
            let (entry, next) =
                dfdu_sys::parse_bulk_record(bulk_buf, offset).map_err(BulkError::Io)?;
            offset = next;
            if entry.obj_type == Some(dfdu_sys::VDIR)
                && entry.flags.is_some_and(|f| f & dfdu_sys::SF_FIRMLINK != 0)
            {
                continue;
            }
            let name_os = OsStr::from_bytes(entry.name);
            let Some((kind, measured)) = classify_bulk_entry(fd.as_fd(), name_os, entry) else {
                continue;
            };
            let file_name = name_os.to_os_string();
            let name = name_os.to_string_lossy().into_owned();
            track_ignore_marker(
                kind,
                &name,
                &mut has_git_dir,
                &mut has_gitignore,
                &mut has_ignore,
            );
            entries.push(DirEntryMeta {
                file_name,
                name,
                kind,
                measured,
            });
        }
    }

    Ok(DirListing {
        entries,
        has_git_dir,
        has_gitignore,
        has_ignore,
    })
}

#[cfg(target_os = "macos")]
fn classify_bulk_entry(
    dir_fd: std::os::fd::BorrowedFd<'_>,
    name_os: &std::ffi::OsStr,
    entry: dfdu_sys::BulkEntry<'_>,
) -> Option<(Kind, Option<MeasuredFile>)> {
    if entry.error == 0 {
        match entry.obj_type {
            Some(dfdu_sys::VDIR) => return Some((Kind::Dir, None)),
            Some(dfdu_sys::VREG) => {
                if let (Some(sz), Some(alloc)) = (entry.size, entry.alloc)
                    && let (Ok(logical), Ok(allocated)) = (u64::try_from(sz), u64::try_from(alloc))
                {
                    let hardlink = (entry.nlink.unwrap_or(1) > 1)
                        .then(|| {
                            entry
                                .dev
                                .zip(entry.ino)
                                .map(|(dev, ino)| (u64::from(dev.cast_unsigned()), ino))
                        })
                        .flatten();
                    return Some((
                        Kind::File,
                        Some(MeasuredFile {
                            size: SizePair { logical, allocated },
                            hardlink,
                        }),
                    ));
                }
                return stat_entry_at(dir_fd, name_os);
            }
            Some(dfdu_sys::VLNK) | None => return stat_entry_at(dir_fd, name_os),
            Some(_) => return None,
        }
    }
    stat_entry_at(dir_fd, name_os)
}

#[cfg(target_os = "macos")]
fn stat_entry_at(
    dir_fd: std::os::fd::BorrowedFd<'_>,
    name_os: &std::ffi::OsStr,
) -> Option<(Kind, Option<MeasuredFile>)> {
    use rustix::fs::{AtFlags, FileType, statat};

    let st = statat(dir_fd, name_os, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    match FileType::from_raw_mode(st.st_mode) {
        FileType::Directory => Some((Kind::Dir, None)),
        FileType::RegularFile => Some((Kind::File, Some(measured_from_stat(&st)))),
        FileType::Symlink => Some((Kind::Symlink, Some(measured_from_stat(&st)))),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn measured_from_stat(st: &rustix::fs::Stat) -> MeasuredFile {
    let logical = u64::try_from(st.st_size).unwrap_or(0);
    let allocated = u64::try_from(st.st_blocks).unwrap_or(0).saturating_mul(512);
    let hardlink = (st.st_nlink > 1).then_some((u64::from(st.st_dev.cast_unsigned()), st.st_ino));
    MeasuredFile {
        size: SizePair { logical, allocated },
        hardlink,
    }
}
