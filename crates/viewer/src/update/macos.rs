//! The last step of an update on macOS. The downloaded disk image is
//! attached read-only and hidden. Its one app must pass `codesign`'s strict
//! check of its whole signature against a requirement naming the running
//! app's Team ID and bundle identifier, and Gatekeeper's assessment, and its
//! own version must be the release's. Where the running bundle can be
//! replaced, that app is copied beside it, onto the same volume, and the
//! copy is checked the same way. **Restart to
//! Update** checks the copy's signature once more, swaps the two bundles
//! with two renames and relaunches. Where the bundle cannot be replaced,
//! the checked disk image opens in Finder instead. Blocking; the updater
//! runs the checks and the copy on GPUI's background executor, and the
//! swap as it relaunches.
//!
//! The tools are the system's, by their full paths. A path given to one is
//! always absolute: `codesign` reads an argument that starts with a digit
//! as a process ID.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::command::{CommandError, run_with_timeout};
use super::install::{Owner, bundle_of};

const HDIUTIL: &str = "/usr/bin/hdiutil";
const CODESIGN: &str = "/usr/bin/codesign";
const SPCTL: &str = "/usr/sbin/spctl";
const DITTO: &str = "/usr/bin/ditto";
const PLUTIL: &str = "/usr/bin/plutil";
const PS: &str = "/bin/ps";

const MOUNT_PREFIX: &str = "strikebrain-viewer-update-";
const STAGING: &str = ".Strikebrain Viewer.update";
const OFFER_PREFIX: &str = "offer-";
const ROOT_LOCK: &str = ".lock";
const OFFER_LEASE: &str = ".lease";
const OLD: &str = "old.app";

const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(60);
const DETACH_TIMEOUT: Duration = Duration::from_secs(15);
const COPY_TIMEOUT: Duration = Duration::from_secs(120);
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);

const TEAM_ID_LENGTH: usize = 10;
const FAILED_REQUIREMENT: i32 = 3;
const TRANSLOCATED: &str = "/AppTranslocation/";

#[derive(Debug)]
pub(crate) struct OfferLease(
    #[expect(dead_code, reason = "holds the OS flock until dropped")] File,
);

#[derive(Debug)]
pub(crate) enum Error {
    NotReleased,
    Run(&'static str, io::Error),
    Failed(&'static str, String),
    TimedOut(&'static str, Duration),
    Busy,
    NoApp,
    NotThisApp,
    Version {
        found: Option<String>,
        release: semver::Version,
    },
    Io(io::Error),
    Stranded {
        old: PathBuf,
        error: io::Error,
        restore: io::Error,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotReleased => f.write_str("this copy of the app is not the release's"),
            Self::Run(tool, error) => write!(f, "{} did not run: {error}", name(tool)),
            Self::Failed(tool, said) => write!(f, "{} failed: {said}", name(tool)),
            Self::TimedOut(tool, timeout) => {
                write!(f, "{} timed out after {}s", name(tool), timeout.as_secs())
            }
            Self::Busy => f.write_str("another update is already in progress"),
            Self::NoApp => f.write_str("the disk image does not hold one app"),
            Self::NotThisApp => f.write_str("the update is not signed as this app"),
            Self::Version {
                found: Some(found),
                release,
            } => write!(f, "the update's app is version {found}, not {release}"),
            Self::Version { found: None, .. } => f.write_str("the update's app gives no version"),
            Self::Io(error) => write!(f, "{error}"),
            Self::Stranded {
                old,
                error,
                restore,
            } => write!(
                f,
                "the update could not move into place ({error}), nor the old app back ({restore}); the old app is at {}",
                old.display()
            ),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    fn condemns_the_image(&self) -> bool {
        !matches!(
            self,
            Self::Busy | Self::TimedOut(..) | Self::Run(..) | Self::Io(_)
        )
    }
}

/// A tool's name, from its path.
fn name(tool: &str) -> &str {
    tool.rsplit('/').next().unwrap_or(tool)
}

/// Who signed an app, as `codesign` reports it: the Team ID of the
/// developer's certificate and the app's bundle identifier. Both hold only
/// the characters such names may, so they can be written into a
/// requirement as they are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Signer {
    team: String,
    id: String,
}

impl Signer {
    /// The code requirement an update must satisfy, as `codesign -R` takes
    /// it: literal source after `=`, in Apple's Code Signing Requirement
    /// Language. A certificate Apple issued (`anchor apple generic`), the
    /// same identifier, and a signing certificate whose subject's
    /// organizational unit, which holds the Team ID in Apple's developer
    /// certificates, is the same team.
    fn requirement(&self) -> String {
        format!(
            r#"=anchor apple generic and identifier "{}" and certificate leaf[subject.OU] = "{}""#,
            self.id, self.team
        )
    }
}

#[cfg(test)]
impl Signer {
    /// The release's signer, with a Team ID made up, for tests elsewhere in
    /// the updater.
    pub(crate) fn made_up() -> Self {
        Self {
            team: "ABCDE12345".to_owned(),
            id: "ai.brainstrike.viewer".to_owned(),
        }
    }
}

/// An update checked and ready to install.
#[derive(Debug)]
pub(crate) enum Prepared {
    /// Its app is staged at `staged`, to replace the bundle `installed`,
    /// which `signer` signed.
    Swap {
        installed: PathBuf,
        staged: PathBuf,
        signer: Signer,
        lease: OfferLease,
    },
    /// The disk image passed, to open in Finder.
    Open,
}

pub(crate) fn offer_key(version: &semver::Version, sha256: &[u8; 32]) -> String {
    format!("{OFFER_PREFIX}{version}-{}", hex::encode(&sha256[..8]))
}

/// Who owns the running app, which [`Owner::detect`] found in a bundle.
/// The release's signed bundle is [`Owner::MacBundle`] where it can be
/// replaced and [`Owner::MacUnreplaceable`] where it cannot. A bundle with
/// no Team ID, signed ad hoc, never installs over itself, and neither does
/// an executable outside a bundle: [`Owner::ReleasePage`]. Runs `codesign`
/// and writes beside the bundle to find out.
pub(crate) fn owner() -> Owner {
    match running() {
        Some(app) if signed_by(&app).is_some() => {
            if can_replace(&app) {
                Owner::MacBundle
            } else {
                Owner::MacUnreplaceable
            }
        }
        _ => Owner::ReleasePage,
    }
}

/// The running app's bundle, from its executable's path.
fn running() -> Option<PathBuf> {
    bundle_at(&std::env::current_exe().ok()?)
}

/// The bundle the executable `exe` runs in, by its canonical path: absolute,
/// with no link in it, so what is moved is the bundle itself.
fn bundle_at(exe: &Path) -> Option<PathBuf> {
    let exe = explorer::canonical(exe).ok()?;
    bundle_of(&exe).map(Path::to_path_buf)
}

pub(crate) fn prepare(
    image: &Path,
    version: &semver::Version,
    offer_id: &str,
    replace: bool,
) -> Result<Prepared, Error> {
    let prepared = prepare_for_running(image, version, offer_id, replace);
    if prepared.as_ref().is_err_and(Error::condemns_the_image) {
        let _removed = fs::remove_file(image);
    }
    prepared
}

fn prepare_for_running(
    image: &Path,
    version: &semver::Version,
    offer_id: &str,
    replace: bool,
) -> Result<Prepared, Error> {
    let installed = running().ok_or(Error::NotReleased)?;
    let signer = signed_by(&installed).ok_or(Error::NotReleased)?;
    if replace {
        let (staged, lease) = stage_offer(image, version, offer_id, &installed, &signer)?;
        Ok(Prepared::Swap {
            installed,
            staged,
            signer,
            lease,
        })
    } else {
        mounted(image, |app| {
            check(app, &signer).and_then(|()| check_version(app, version))
        })?;
        Ok(Prepared::Open)
    }
}

pub(crate) fn signed_by(app: &Path) -> Option<Signer> {
    let mut display = Command::new(CODESIGN);
    display.args(["--display", "--verbose=2"]).arg(app);
    let output = run(CODESIGN, &mut display, CHECK_TIMEOUT).ok()?;
    signer(&String::from_utf8_lossy(&output.stderr))
}

/// The signer `report`, what `codesign --display --verbose=2` wrote, names
/// in its `TeamIdentifier=` and `Identifier=` lines. None unless each key
/// is on exactly one line, the Team ID is ten capital letters and digits
/// (not `not set`), and the identifier holds only letters, digits, `.` and
/// `-`. The report's first line is the executable's path, which may hold
/// a newline and so seem to add lines: a key found twice, or a value with
/// any other character, is refused.
fn signer(report: &str) -> Option<Signer> {
    let field = |key: &str| {
        // Split on `\n` alone: `lines` would also drop a `\r` before it.
        let mut values = report.split('\n').filter_map(|line| line.strip_prefix(key));
        match (values.next(), values.next()) {
            (Some(value), None) => Some(value),
            _ => None,
        }
    };
    let team = field("TeamIdentifier=")?;
    let id = field("Identifier=")?;
    let team_id = team.len() == TEAM_ID_LENGTH
        && team
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit());
    let bundle_id = !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-');
    (team_id && bundle_id).then(|| Signer {
        team: team.to_owned(),
        id: id.to_owned(),
    })
}

/// Whether the bundle `installed` can be replaced: it is not translocated,
/// and a folder can be made beside it, as the staging folder will be. A
/// read-only volume, such as the disk image the app may be run from, or a
/// folder the person may not write, refuses that.
pub(crate) fn can_replace(installed: &Path) -> bool {
    !installed.to_string_lossy().contains(TRANSLOCATED) && installed.parent().is_some_and(writable)
}

/// Whether a folder can be made in `dir`. The folder made to find out is
/// removed.
fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!("{STAGING}.{}", std::process::id()));
    let made = fs::create_dir(&probe).is_ok();
    if made {
        let _removed = fs::remove_dir(&probe);
    }
    made
}

pub(crate) fn stage_offer(
    image: &Path,
    version: &semver::Version,
    offer_id: &str,
    installed: &Path,
    signer: &Signer,
) -> Result<(PathBuf, OfferLease), Error> {
    stage_offer_with(
        image,
        offer_id,
        installed,
        |app| check(app, signer).and_then(|()| check_version(app, version)),
        |src_image, into_dir| {
            mounted(src_image, |app| {
                check(app, signer)?;
                let staged = into_dir.join(app.file_name().ok_or(Error::NoApp)?);
                copy_bundle(app, &staged)?;
                check(&staged, signer)?;
                check_version(&staged, version)?;
                Ok(staged)
            })
        },
    )
}

fn stage_offer_with(
    image: &Path,
    offer_id: &str,
    installed: &Path,
    verify_cached: impl Fn(&Path) -> Result<(), Error>,
    populate: impl FnOnce(&Path, &Path) -> Result<PathBuf, Error>,
) -> Result<(PathBuf, OfferLease), Error> {
    let staging_root = installed.with_file_name(STAGING);
    let root_lock = lock_staging_root(&staging_root)?;
    cleanup_stale_offers(installed, &staging_root, Some(offer_id));

    let offer_dir = staging_root.join(offer_id);
    if let Some(reused) = try_reuse_offer(&offer_dir, &verify_cached) {
        return Ok(reused);
    }

    fs::create_dir_all(&offer_dir).map_err(Error::Io)?;
    let lease_file = open_lock_file(&offer_dir.join(OFFER_LEASE))?;
    let leased = lease_file.try_lock().is_ok();
    drop(root_lock);
    if !leased {
        acquire_lock(&lease_file, LOCK_TIMEOUT)?;
    }

    if !offer_dir.join(OLD).exists()
        && let Ok(existing) = the_app(&offer_dir)
        && verify_cached(&existing).is_ok()
    {
        lease_file.lock_shared().map_err(Error::Io)?;
        return Ok((existing, OfferLease(lease_file)));
    }

    clear_offer_bundles(&offer_dir, installed)?;
    match populate(image, &offer_dir) {
        Ok(staged) => {
            lease_file.lock_shared().map_err(Error::Io)?;
            Ok((staged, OfferLease(lease_file)))
        }
        Err(error) => {
            if !has_recoverable_old(&offer_dir, installed) {
                let _removed = fs::remove_dir_all(&offer_dir);
            }
            drop(lease_file);
            try_prune_empty_staging_root(&staging_root);
            Err(error)
        }
    }
}

fn try_reuse_offer(
    offer_dir: &Path,
    verify: &impl Fn(&Path) -> Result<(), Error>,
) -> Option<(PathBuf, OfferLease)> {
    let lease_path = offer_dir.join(OFFER_LEASE);
    if !lease_path.is_file() || offer_dir.join(OLD).exists() {
        return None;
    }
    let lease_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(lease_path)
        .ok()?;
    lease_file.try_lock_shared().ok()?;
    let existing = the_app(offer_dir).ok()?;
    verify(&existing).ok()?;
    Some((existing, OfferLease(lease_file)))
}

fn clear_offer_bundles(offer_dir: &Path, installed: &Path) -> Result<(), Error> {
    for entry in fs::read_dir(offer_dir).map_err(Error::Io)?.flatten() {
        let name = entry.file_name();
        if name == OsStr::new(OFFER_LEASE) {
            continue;
        }
        if name == OsStr::new(OLD) && !installed.exists() {
            continue;
        }
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            fs::remove_dir_all(&path).map_err(Error::Io)?;
        } else {
            fs::remove_file(&path).map_err(Error::Io)?;
        }
    }
    Ok(())
}

fn check_staged(
    installed: &Path,
    staged: &Path,
    signer: &Signer,
    version: &semver::Version,
    lease: &mut Option<OfferLease>,
) -> Result<(), Error> {
    if let Err(error) = satisfies(staged, signer).and_then(|()| check_version(staged, version)) {
        drop(lease.take());
        remove_offer_if_unheld(installed, staged);
        return Err(error);
    }
    Ok(())
}

fn copy_bundle(app: &Path, staged: &Path) -> Result<(), Error> {
    let mut ditto = Command::new(DITTO);
    ditto.arg(app).arg(staged);
    run(DITTO, &mut ditto, COPY_TIMEOUT).map(drop)
}

fn open_lock_file(path: &Path) -> Result<File, Error> {
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(Error::Io)
}

fn acquire_lock(file: &File, timeout: Duration) -> Result<(), Error> {
    let deadline = Instant::now() + timeout;
    let (_keep, wait_rx) = mpsc::channel::<()>();
    let mut step = Duration::from_millis(5);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(Error::Busy);
                };
                let _pause = wait_rx.recv_timeout(step.min(remaining));
                step = (step * 2).min(Duration::from_millis(50));
            }
            Err(TryLockError::Error(error)) => return Err(Error::Io(error)),
        }
    }
}

fn lock_staging_root(staging_root: &Path) -> Result<File, Error> {
    let lock_path = staging_root.join(ROOT_LOCK);
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        let opened = fs::create_dir_all(staging_root)
            .map_err(Error::Io)
            .and_then(|()| open_lock_file(&lock_path));
        let left = deadline.saturating_duration_since(Instant::now());
        match opened {
            Ok(lock) => {
                acquire_lock(&lock, left)?;
                if is_still_at(&lock, &lock_path) {
                    return Ok(lock);
                }
            }
            Err(error) if left.is_zero() => return Err(error),
            Err(_) => std::thread::yield_now(),
        }
    }
}

fn is_still_at(file: &File, path: &Path) -> bool {
    file.metadata().is_ok_and(|held| {
        fs::metadata(path).is_ok_and(|named| (held.dev(), held.ino()) == (named.dev(), named.ino()))
    })
}

fn has_recoverable_old(dir: &Path, installed: &Path) -> bool {
    dir.join(OLD).is_dir() && !installed.exists()
}

fn cleanup_stale_offers(installed: &Path, staging_root: &Path, keep: Option<&str>) {
    let Ok(entries) = fs::read_dir(staging_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let path = entry.path();
        if keep.is_some_and(|k| name == OsStr::new(k))
            || !name.to_str().is_some_and(|s| s.starts_with(OFFER_PREFIX))
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || has_recoverable_old(&path, installed)
        {
            continue;
        }
        let lease_path = path.join(OFFER_LEASE);
        let unlocked = match OpenOptions::new().read(true).write(true).open(&lease_path) {
            Ok(file) => file.try_lock().ok().map(|()| file),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(_) => continue,
        };
        if lease_path.exists() && unlocked.is_none() {
            continue;
        }
        let _removed = fs::remove_dir_all(&path);
        drop(unlocked);
    }
}

fn try_prune_empty_staging_root(staging_root: &Path) {
    if staging_root.file_name() != Some(OsStr::new(STAGING)) || !staging_root.is_dir() {
        return;
    }
    let lock_path = staging_root.join(ROOT_LOCK);
    let lock = match OpenOptions::new().read(true).write(true).open(&lock_path) {
        Ok(file) => match file.try_lock() {
            Ok(()) if is_still_at(&file, &lock_path) => Some(file),
            Ok(()) | Err(_) => return,
        },
        Err(_) => None,
    };
    let only_lock_or_empty = fs::read_dir(staging_root).is_ok_and(|entries| {
        entries
            .flatten()
            .all(|entry| entry.file_name() == OsStr::new(ROOT_LOCK))
    });
    if only_lock_or_empty {
        if lock.is_some() {
            let _removed = fs::remove_file(&lock_path);
        }
        drop(lock);
        let _removed = fs::remove_dir(staging_root);
    }
}

/// Attaches the disk image `image` at a mount point of its own, hands
/// `then` the one app in it, and detaches it, whatever `then` returned.
fn mounted<T>(image: &Path, then: impl FnOnce(&Path) -> Result<T, Error>) -> Result<T, Error> {
    for left in leftover_mounts(&std::env::temp_dir(), std::process::id(), may_be_this_app) {
        detach(&left);
    }
    mounted_with(image, attach, detach, then)
}

fn leftover_mounts(dir: &Path, own: u32, may_be_this_app: impl Fn(u32) -> bool) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_dir())
                && entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix(MOUNT_PREFIX))
                    .and_then(|rest| rest.split_once('-'))
                    .and_then(|(pid, _count)| pid.parse().ok())
                    .is_some_and(|pid| pid != own && !may_be_this_app(pid))
        })
        .map(|entry| entry.path())
        .collect()
}

fn may_be_this_app(pid: u32) -> bool {
    let mut ps = Command::new(PS);
    ps.args(["-o", "comm=", "-p"]).arg(pid.to_string());
    match run(PS, &mut ps, CHECK_TIMEOUT) {
        Ok(output) => String::from_utf8_lossy(&output.stdout)
            .trim()
            .ends_with("strikebrain-viewer"),
        Err(Error::Failed(..)) => false,
        Err(_) => true,
    }
}

/// [`mounted`], attaching with `attach` and detaching with `detach`, which
/// a test replaces. Once `attach` succeeds, `detach` always runs.
fn mounted_with<T>(
    image: &Path,
    attach: impl FnOnce(&Path, &Path) -> Result<(), Error>,
    detach: impl FnOnce(&Path),
    then: impl FnOnce(&Path) -> Result<T, Error>,
) -> Result<T, Error> {
    let mount = mount_point();
    if let Err(error) = attach(image, &mount) {
        if matches!(error, Error::TimedOut(..)) {
            detach(&mount);
        }
        let _removed = fs::remove_dir(&mount);
        return Err(error);
    }
    let result = the_app(&mount).and_then(|app| then(&app));
    detach(&mount);
    result
}

fn attach(image: &Path, mount: &Path) -> Result<(), Error> {
    let mut attach = Command::new(HDIUTIL);
    attach
        .args([
            "attach",
            "-readonly",
            "-nobrowse",
            "-noautoopen",
            "-mountpoint",
        ])
        .arg(mount)
        .arg(image);
    run(HDIUTIL, &mut attach, ATTACH_TIMEOUT).map(drop)
}

/// A mount point no other attach uses: in the temporary folder, which on
/// macOS is the person's own, named for this process and a count. hdiutil
/// makes it, and removes it on detach.
fn mount_point() -> PathBuf {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("{MOUNT_PREFIX}{}-{count}", std::process::id()))
}

/// Detaches the image mounted at `mount`, by force if something holds it
/// open, and removes the mount point if hdiutil left it. An image that
/// will not detach stays attached, hidden, until the computer restarts.
fn detach(mount: &Path) {
    let detach = |force: bool| {
        let mut detach = Command::new(HDIUTIL);
        detach.arg("detach").arg(mount);
        if force {
            detach.arg("-force");
        }
        run(HDIUTIL, &mut detach, DETACH_TIMEOUT)
    };
    if detach(false).is_err() {
        let _forced = detach(true);
    }
    // Only an empty folder goes: never anything on a volume still mounted.
    let _removed = fs::remove_dir(mount);
}

/// The one app at the top of the image mounted at `mount`: a folder, not a
/// link, named `*.app`.
fn the_app(mount: &Path) -> Result<PathBuf, Error> {
    let mut apps = fs::read_dir(mount)
        .map_err(Error::Io)?
        .flatten()
        .filter(|entry| {
            Path::new(&entry.file_name()).extension() == Some(OsStr::new("app"))
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
        })
        .map(|entry| entry.path());
    match (apps.next(), apps.next()) {
        (Some(app), None) => Ok(app),
        _ => Err(Error::NoApp),
    }
}

fn check(app: &Path, signer: &Signer) -> Result<(), Error> {
    satisfies(app, signer)?;
    let mut assess = Command::new(SPCTL);
    assess.args(["--assess", "--type", "execute"]).arg(app);
    run(SPCTL, &mut assess, CHECK_TIMEOUT).map(drop)
}

fn satisfies(app: &Path, signer: &Signer) -> Result<(), Error> {
    let mut verify = Command::new(CODESIGN);
    verify
        .args(["--verify", "--deep", "--strict", "--test-requirement"])
        .arg(signer.requirement())
        .arg(app);
    let output = run_with_timeout(&mut verify, CHECK_TIMEOUT).map_err(|error| match error {
        CommandError::Io(err) => Error::Run(CODESIGN, err),
        CommandError::TimedOut(timeout) => Error::TimedOut(CODESIGN, timeout),
    })?;
    match output.status.code() {
        Some(0) => Ok(()),
        Some(FAILED_REQUIREMENT) => Err(Error::NotThisApp),
        _ => Err(Error::Failed(CODESIGN, said(&output))),
    }
}

/// Checks that `app`'s own version, as its `Info.plist` gives it, is
/// `release`'s: a release re-uploaded with an older build inside, validly
/// signed, would otherwise downgrade the app. Runs `plutil`.
fn check_version(app: &Path, release: &semver::Version) -> Result<(), Error> {
    let found = version_of(app)?;
    if found
        .as_deref()
        .is_some_and(|found| same_version(found, release))
    {
        Ok(())
    } else {
        Err(Error::Version {
            found,
            release: release.clone(),
        })
    }
}

fn version_of(app: &Path) -> Result<Option<String>, Error> {
    let mut extract = Command::new(PLUTIL);
    extract
        .args(["-extract", "CFBundleShortVersionString", "xml1", "-o", "-"])
        .arg(app.join("Contents/Info.plist"));
    let output = run(PLUTIL, &mut extract, CHECK_TIMEOUT)?;
    Ok(plist_string(&String::from_utf8_lossy(&output.stdout)).map(str::to_owned))
}

/// The string the property list `xml`, as `plutil -extract … xml1` wrote
/// it, holds: the text of its one `<string>` element, as written. None if
/// it holds another type, or more than one string. XML escapes are left as
/// they are: a version has none, and one that held any is not a version.
fn plist_string(xml: &str) -> Option<&str> {
    let (_, rest) = xml.split_once("<string>")?;
    let (value, rest) = rest.split_once("</string>")?;
    (!rest.contains("<string>")).then_some(value)
}

/// Whether `found`, a bundle's version, is `release`, to the letter: a
/// version with nothing around it, equal to the release's.
fn same_version(found: &str, release: &semver::Version) -> bool {
    semver::Version::parse(found).is_ok_and(|version| version == *release)
}

fn run(tool: &'static str, command: &mut Command, timeout: Duration) -> Result<Output, Error> {
    let output = run_with_timeout(command, timeout).map_err(|error| match error {
        CommandError::Io(err) => Error::Run(tool, err),
        CommandError::TimedOut(elapsed) => Error::TimedOut(tool, elapsed),
    })?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(Error::Failed(tool, said(&output)))
    }
}

/// What a tool that failed said: the last line it wrote to standard error,
/// or else to standard output, which follows any warning; else its exit
/// status.
fn said(output: &Output) -> String {
    [&output.stderr, &output.stdout]
        .into_iter()
        .find_map(|bytes| {
            String::from_utf8_lossy(bytes)
                .lines()
                .map(str::trim)
                .rfind(|line| !line.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| output.status.to_string())
}

pub(crate) fn install(
    installed: &Path,
    staged: &Path,
    signer: &Signer,
    version: &semver::Version,
    mut lease: Option<OfferLease>,
) -> Result<(), Error> {
    let installing = check_staged(installed, staged, signer, version, &mut lease)
        .and_then(|()| swap(installed, staged, lease));
    installing.or_else(|error| {
        if has_reached(installed, version) {
            Ok(())
        } else {
            Err(error)
        }
    })
}

fn swap(installed: &Path, staged: &Path, lease: Option<OfferLease>) -> Result<(), Error> {
    swap_with(installed, staged, lease, |from, to| fs::rename(from, to))
}

fn swap_with(
    installed: &Path,
    staged: &Path,
    lease: Option<OfferLease>,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> Result<(), Error> {
    let staging_root = staging_root_of(staged);
    let root_lock = match staging_root {
        Some(root) => Some((root, lock_staging_root(root)?)),
        None => None,
    };

    if !installed.exists() || !staged.exists() {
        drop(lease);
        drop(root_lock);
        return Err(Error::Io(io::Error::from(io::ErrorKind::NotFound)));
    }
    if parsed_version(staged).is_some_and(|offered| has_reached(installed, &offered)) {
        finish_swap(installed, staged, lease, root_lock);
        return Ok(());
    }

    let old = staged.with_file_name(OLD);
    if let Err(error) = rename(installed, &old) {
        drop(lease);
        drop(root_lock);
        remove_offer_if_unheld(installed, staged);
        return Err(Error::Io(error));
    }
    if let Err(error) = rename(staged, installed) {
        return match rename(&old, installed) {
            Ok(()) => {
                drop(lease);
                drop(root_lock);
                remove_offer_if_unheld(installed, staged);
                Err(Error::Io(error))
            }
            Err(restore) => {
                drop(root_lock);
                Err(Error::Stranded {
                    old,
                    error,
                    restore,
                })
            }
        };
    }

    finish_swap(installed, staged, lease, root_lock);
    Ok(())
}

fn parsed_version(app: &Path) -> Option<semver::Version> {
    let found = version_of(app).ok().flatten()?;
    semver::Version::parse(&found).ok()
}

fn has_reached(app: &Path, version: &semver::Version) -> bool {
    parsed_version(app).is_some_and(|found| found >= *version)
}

fn finish_swap(
    installed: &Path,
    staged: &Path,
    lease: Option<OfferLease>,
    root_lock: Option<(&Path, File)>,
) {
    drop(lease);
    remove_offer_dir_only(installed, staged);
    if let Some((root, lock)) = root_lock {
        cleanup_stale_offers(installed, root, None);
        drop(lock);
        try_prune_empty_staging_root(root);
    }
}

fn staging_root_of(staged: &Path) -> Option<&Path> {
    let parent = staged.parent()?;
    let grandparent = parent.parent()?;
    let is_offer = parent
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.starts_with(OFFER_PREFIX));
    (is_offer && grandparent.file_name() == Some(OsStr::new(STAGING))).then_some(grandparent)
}

fn remove_offer_if_unheld(installed: &Path, staged: &Path) {
    let root = staging_root_of(staged);
    let lock = root.and_then(|root| lock_staging_root(root).ok());
    remove_offer_dir_only(installed, staged);
    drop(lock);
    if let Some(root) = root {
        try_prune_empty_staging_root(root);
    }
}

fn remove_offer_dir_only(installed: &Path, staged: &Path) {
    let Some(parent) = staged.parent() else {
        return;
    };
    if staging_root_of(staged).is_none() || has_recoverable_old(parent, installed) {
        return;
    }
    let lease_path = parent.join(OFFER_LEASE);
    let held = match OpenOptions::new().read(true).write(true).open(&lease_path) {
        Ok(file) => match file.try_lock() {
            Ok(()) => Some(file),
            Err(_) => return,
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return,
    };
    let _removed = fs::remove_dir_all(parent);
    drop(held);
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::ffi::OsString;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    use super::*;

    /// `codesign --display --verbose=2` on the release's app, with the
    /// Team ID made up.
    const RELEASED: &str = "\
Executable=/Applications/Strikebrain Viewer.app/Contents/MacOS/strikebrain-viewer
Identifier=ai.brainstrike.viewer
Format=app bundle with Mach-O thin (arm64)
CodeDirectory v=20500 size=52897 flags=0x10000(runtime) hashes=1646+3 location=embedded
Signature size=8994
Authority=Developer ID Application: Example Developer (ABCDE12345)
Authority=Developer ID Certification Authority
Authority=Apple Root CA
Timestamp=Nov 25, 2026 at 11:18:17 PM
Notarization Ticket=stapled
Info.plist entries=16
TeamIdentifier=ABCDE12345
Runtime Version=26.5.0
Sealed Resources version=2 rules=13 files=2
Internal requirements count=1 size=184
Total signatures=1
Chosen signature=1
";

    /// The same for the app `just bundle` signs ad hoc.
    const AD_HOC: &str = "\
Executable=/Users/me/strikebrain-viewer/target/release/bundle/osx/Strikebrain Viewer.app/Contents/MacOS/strikebrain-viewer
Identifier=ai.brainstrike.viewer
Format=app bundle with Mach-O thin (arm64)
CodeDirectory v=20500 size=53110 flags=0x10002(adhoc,runtime) hashes=1653+3 location=embedded
Signature=adhoc
Info.plist entries=16
TeamIdentifier=not set
Runtime Version=27.2.0
Sealed Resources version=2 rules=13 files=2
Internal requirements count=0 size=12
Total signatures=1
Chosen signature=1
";

    /// The same for an app Apple signed, which has a platform identifier
    /// and no Team ID.
    const APPLE: &str = "\
Executable=/System/Applications/Calculator.app/Contents/MacOS/Calculator
Identifier=com.apple.calculator
Format=app bundle with Mach-O universal (arm64e arm64e.x1)
CodeDirectory v=20400 size=3629 flags=0x0(none) hashes=103+7 location=embedded
Platform identifier=26
Signature size=4202
Authority=macOS Software Signing
Authority=Apple Code Signing Certification Authority
Authority=Apple Root CA
Signed Time=Aug 8, 2026 at 11:50:01 PM
Info.plist entries=35
TeamIdentifier=not set
Sealed Resources version=2 rules=2 files=0
Internal requirements count=1 size=68
Total signatures=1
Chosen signature=1
";

    /// `report` without its line that starts with `key`.
    fn without(report: &str, key: &str) -> String {
        report
            .lines()
            .filter(|line| !line.starts_with(key))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A folder laid out as an app bundle, its executable holding `text`.
    fn bundle(app: &Path, text: &str) {
        let macos = app.join("Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        fs::write(macos.join("strikebrain-viewer"), text).unwrap();
    }

    /// What the bundle `app`'s executable holds.
    fn executable(app: &Path) -> String {
        fs::read_to_string(app.join("Contents/MacOS/strikebrain-viewer")).unwrap()
    }

    /// The names in `dir`, sorted.
    fn listing(dir: &Path) -> Vec<OsString> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    /// The release's signer, as the recorded report names it.
    fn ours() -> Signer {
        Signer::made_up()
    }

    /// An installed app holding "old" in `apps` and a staged one holding
    /// "new" beside it, as `stage_offer` leaves them.
    fn installed_and_staged(apps: &Path) -> (PathBuf, PathBuf) {
        let installed = apps.join("Strikebrain Viewer.app");
        bundle(&installed, "old");
        let staged = apps
            .join(STAGING)
            .join(offer_key(&semver::Version::new(9, 9, 9), &[0; 32]))
            .join("Strikebrain Viewer.app");
        bundle(&staged, "new");
        (installed, staged)
    }

    #[test]
    fn a_signer_is_read_from_codesigns_report() {
        assert_eq!(
            signer(RELEASED),
            Some(Signer {
                team: "ABCDE12345".to_owned(),
                id: "ai.brainstrike.viewer".to_owned(),
            })
        );
    }

    #[test]
    fn an_app_without_a_team_id_has_no_signer() {
        assert_eq!(signer(AD_HOC), None);
        assert_eq!(signer(APPLE), None);
        assert_eq!(signer(""), None);
        assert_eq!(signer(&without(RELEASED, "Identifier=")), None);
        assert_eq!(signer(&without(RELEASED, "TeamIdentifier=")), None);
        assert_eq!(signer("Identifier=\nTeamIdentifier=ABCDE12345\n"), None);
    }

    #[test]
    fn a_report_with_lines_injected_through_the_executables_path_has_no_signer() {
        // An app signed by another team, whose executable's name carries a
        // newline and this app's keys, which come first in the report.
        let injected = RELEASED
            .replace(
                "Identifier=ai.brainstrike.viewer",
                "Identifier=com.example.other",
            )
            .replace("TeamIdentifier=ABCDE12345", "TeamIdentifier=OTHER12345")
            .replacen(
                "/MacOS/strikebrain-viewer\n",
                "/MacOS/x\nIdentifier=ai.brainstrike.viewer\nTeamIdentifier=ABCDE12345\n",
                1,
            );
        assert!(injected.starts_with("Executable="), "{injected}");
        assert_eq!(signer(&injected), None);
    }

    #[test]
    fn a_signer_must_be_a_team_id_and_a_bundle_identifier() {
        let report = |team: &str, id: &str| format!("Identifier={id}\nTeamIdentifier={team}\n");
        assert_eq!(
            signer(&report("ABCDE12345", "ai.brainstrike.viewer")),
            Some(ours())
        );
        for (team, id) in [
            ("abcde12345", "ai.brainstrike.viewer"),
            ("ABCDE1234", "ai.brainstrike.viewer"),
            ("ABCDE123456", "ai.brainstrike.viewer"),
            ("ABCDE-1234", "ai.brainstrike.viewer"),
            ("not set", "ai.brainstrike.viewer"),
            ("ABCDE12345", "ai.\"brainstrike\""),
            ("ABCDE12345", "ai.brainstrike.viewer\r"),
            ("ABCDE12345", "ai brainstrike"),
            ("ABCDE12345", "ai\\brainstrike"),
        ] {
            assert_eq!(signer(&report(team, id)), None, "{team:?} {id:?}");
        }
    }

    #[test]
    fn the_requirement_names_apples_anchor_the_identifier_and_the_team() {
        assert_eq!(
            ours().requirement(),
            r#"=anchor apple generic and identifier "ai.brainstrike.viewer" and certificate leaf[subject.OU] = "ABCDE12345""#
        );
    }

    #[test]
    fn an_app_not_signed_as_this_one_does_not_satisfy_its_requirement() {
        // Every Mac has Calculator, signed by Apple: valid, but not ours.
        let calculator = Path::new("/System/Applications/Calculator.app");
        let result = satisfies(calculator, &ours());
        assert!(matches!(result, Err(Error::NotThisApp)), "{result:?}");
        let tmp = tempfile::tempdir().unwrap();
        let unsigned = tmp.path().join("Unsigned.app");
        bundle(&unsigned, "unsigned");
        let result = satisfies(&unsigned, &ours());
        assert!(
            matches!(result, Err(Error::Failed(CODESIGN, _))),
            "{result:?}"
        );
    }

    #[test]
    fn a_staged_app_that_fails_its_second_check_is_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let (installed, staged) = installed_and_staged(tmp.path());
        let mut lease = None;
        let result = check_staged(
            &installed,
            &staged,
            &ours(),
            &semver::Version::new(9, 9, 9),
            &mut lease,
        );
        assert!(
            matches!(result, Err(Error::Failed(CODESIGN, _))),
            "{result:?}"
        );
        assert_eq!(listing(tmp.path()), ["Strikebrain Viewer.app"]);
        assert_eq!(executable(&installed), "old");
    }

    #[test]
    fn an_offer_another_copy_installed_only_needs_the_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let (installed, staged) = installed_and_staged(tmp.path());
        let offered = semver::Version::new(9, 9, 9);
        fs::remove_dir_all(&staged).unwrap();
        for (found, only_restarts) in [("9.9.8", false), ("9.9.9", true), ("10.0.0", true)] {
            bundle_of_version(&installed, found);
            let result = install(&installed, &staged, &ours(), &offered, None);
            assert_eq!(result.is_ok(), only_restarts, "{found}: {result:?}");
        }
    }

    #[test]
    #[ignore = "set STRIKEBRAIN_SIGNED_APP to a released macOS bundle"]
    fn a_validly_signed_staged_app_must_match_the_offered_version() {
        let source = PathBuf::from(std::env::var_os("STRIKEBRAIN_SIGNED_APP").unwrap());
        let signer = signed_by(&source).expect("a Developer ID signed bundle");
        let version: semver::Version = version_of(&source).unwrap().unwrap().parse().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("Strikebrain Viewer.app");
        bundle(&installed, "old");
        let staging = tmp.path().join(STAGING).join("offer-test");
        fs::create_dir_all(&staging).unwrap();
        let staged = staging.join("Strikebrain Viewer.app");
        copy_bundle(&source, &staged).unwrap();
        let mut lease = None;
        check_staged(&installed, &staged, &signer, &version, &mut lease).unwrap();
        let mut other = version.clone();
        other.patch += 1;
        let result = check_staged(&installed, &staged, &signer, &other, &mut lease);
        assert!(matches!(result, Err(Error::Version { release, .. }) if release == other));
        assert!(staged.is_dir());
    }

    #[test]
    fn the_running_bundle_is_found_by_its_canonical_path() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        bundle(&real.join("Strikebrain Viewer.app"), "app");
        symlink(&real, tmp.path().join("link")).unwrap();
        let exe = tmp
            .path()
            .join("link/Strikebrain Viewer.app/Contents/MacOS/strikebrain-viewer");
        let canonical = explorer::canonical(tmp.path()).unwrap();
        assert_eq!(
            bundle_at(&exe),
            Some(canonical.join("real/Strikebrain Viewer.app"))
        );
        assert_eq!(bundle_at(&tmp.path().join("missing")), None);
    }

    #[test]
    fn the_image_is_detached_whatever_its_check_finds() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("update.dmg");
        let attached = RefCell::new(Vec::<PathBuf>::new());
        let detached = RefCell::new(Vec::<PathBuf>::new());
        let attach = |with_app: bool| {
            let attached = &attached;
            move |_image: &Path, mount: &Path| {
                fs::create_dir(mount).unwrap();
                if with_app {
                    bundle(&mount.join("Strikebrain Viewer.app"), "new");
                }
                attached.borrow_mut().push(mount.to_owned());
                Ok(())
            }
        };
        let detach = |mount: &Path| {
            detached.borrow_mut().push(mount.to_owned());
            fs::remove_dir_all(mount).unwrap();
        };
        // The check fails.
        let result: Result<(), Error> =
            mounted_with(&image, attach(true), detach, |_| Err(Error::NotThisApp));
        assert!(matches!(result, Err(Error::NotThisApp)), "{result:?}");
        // The image holds no app.
        let result: Result<(), Error> = mounted_with(&image, attach(false), detach, |_| Ok(()));
        assert!(matches!(result, Err(Error::NoApp)), "{result:?}");
        // The check passes.
        let result = mounted_with(&image, attach(true), detach, |app| Ok(app.to_owned()));
        assert!(result.unwrap().ends_with("Strikebrain Viewer.app"));
        assert_eq!(*detached.borrow(), *attached.borrow());
        assert_eq!(detached.borrow().len(), 3);

        // An image that will not attach is neither checked nor detached.
        let checked = Cell::new(false);
        let result: Result<(), Error> = mounted_with(
            &image,
            |_, _| Err(Error::NoApp),
            detach,
            |_| {
                checked.set(true);
                Ok(())
            },
        );
        assert!(matches!(result, Err(Error::NoApp)), "{result:?}");
        assert!(!checked.get());
        assert_eq!(detached.borrow().len(), 3);

        let result: Result<(), Error> = mounted_with(
            &image,
            |_, mount| {
                fs::create_dir(mount).unwrap();
                Err(Error::TimedOut(HDIUTIL, ATTACH_TIMEOUT))
            },
            detach,
            |_| panic!("an attach that timed out is not checked"),
        );
        assert!(matches!(result, Err(Error::TimedOut(..))), "{result:?}");
        assert_eq!(detached.borrow().len(), 4);
    }

    #[test]
    fn a_folder_that_is_not_signed_has_no_signer() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("Unsigned.app");
        bundle(&app, "unsigned");
        assert_eq!(signed_by(&app), None);
        assert_eq!(signed_by(&tmp.path().join("Missing.app")), None);
    }

    #[test]
    fn the_test_runner_is_not_a_released_bundle() {
        // Tests run from a bare executable, as a development build does:
        // the release page updates it.
        assert_eq!(owner(), Owner::ReleasePage);
    }

    #[test]
    fn swap_puts_the_new_bundle_in_place_and_removes_the_old_and_the_staging_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (installed, staged) = installed_and_staged(tmp.path());
        swap(&installed, &staged, None).unwrap();
        assert_eq!(executable(&installed), "new");
        assert_eq!(listing(tmp.path()), ["Strikebrain Viewer.app"]);
    }

    #[test]
    fn when_the_new_bundle_cannot_move_in_the_old_one_is_put_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (installed, staged) = installed_and_staged(tmp.path());
        let refused = |from: &Path, to: &Path| {
            if from == staged {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                fs::rename(from, to)
            }
        };
        let result = swap_with(&installed, &staged, None, refused);
        assert!(matches!(result, Err(Error::Io(_))), "{result:?}");
        assert_eq!(executable(&installed), "old");
        // The staged copy goes with its folder.
        assert_eq!(listing(tmp.path()), ["Strikebrain Viewer.app"]);
    }

    #[test]
    fn when_the_old_bundle_cannot_move_aside_nothing_moves() {
        let tmp = tempfile::tempdir().unwrap();
        let (installed, staged) = installed_and_staged(tmp.path());
        let refused = |from: &Path, to: &Path| {
            if from == installed {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                fs::rename(from, to)
            }
        };
        let result = swap_with(&installed, &staged, None, refused);
        assert!(matches!(result, Err(Error::Io(_))), "{result:?}");
        assert_eq!(executable(&installed), "old");
        assert_eq!(listing(tmp.path()), ["Strikebrain Viewer.app"]);
    }

    #[test]
    fn when_the_old_bundle_cannot_move_back_it_is_kept_in_the_staging_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (installed, staged) = installed_and_staged(tmp.path());
        let old = staged.with_file_name("old.app");
        let refused = |from: &Path, to: &Path| {
            if from == staged || from == old {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                fs::rename(from, to)
            }
        };
        let result = swap_with(&installed, &staged, None, refused);
        let Err(Error::Stranded { old: kept, .. }) = &result else {
            panic!("{result:?}");
        };
        assert_eq!(kept, &old);
        assert!(!installed.exists());
        assert_eq!(executable(&old), "old");
        assert_eq!(executable(&staged), "new");
        // The message says where the old app is.
        let message = result.unwrap_err().to_string();
        assert!(message.contains(&old.display().to_string()), "{message}");
    }

    #[test]
    fn a_folder_that_is_not_the_staging_folder_is_never_removed() {
        // A path that is not in the staging folder never has its folder
        // removed, whatever a caller passes.
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("apps/Strikebrain Viewer.app");
        bundle(&installed, "old");
        let elsewhere = tmp.path().join("elsewhere/Strikebrain Viewer.app");
        bundle(&elsewhere, "new");
        fs::write(tmp.path().join("elsewhere/keep"), "keep").unwrap();
        swap(&installed, &elsewhere, None).unwrap();
        assert_eq!(executable(&installed), "new");
        assert_eq!(listing(&tmp.path().join("elsewhere")), ["keep", "old.app"]);
    }

    #[test]
    fn a_bundle_in_a_folder_that_can_be_written_can_be_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("Strikebrain Viewer.app");
        bundle(&installed, "old");
        assert!(can_replace(&installed));
        // The check leaves nothing behind.
        assert_eq!(listing(tmp.path()), ["Strikebrain Viewer.app"]);
    }

    #[test]
    fn a_bundle_under_a_read_only_folder_cannot_be_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("Applications");
        let installed = apps.join("Strikebrain Viewer.app");
        bundle(&installed, "old");
        fs::set_permissions(&apps, fs::Permissions::from_mode(0o555)).unwrap();
        let replaceable = can_replace(&installed);
        // Writable again, so the temporary folder can go.
        fs::set_permissions(&apps, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!replaceable);
        assert_eq!(listing(&apps), ["Strikebrain Viewer.app"]);
    }

    #[test]
    fn a_translocated_bundle_cannot_be_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp
            .path()
            .join("AppTranslocation/0A1B2C3D/d/Strikebrain Viewer.app");
        bundle(&installed, "old");
        assert!(!can_replace(&installed));
    }

    #[test]
    fn the_one_app_in_an_image_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let mount = tmp.path();
        symlink("/Applications", mount.join("Applications")).unwrap();
        // A link named as an app is not one.
        symlink("/Applications", mount.join("Link.app")).unwrap();
        fs::write(mount.join("Readme.app"), "a file").unwrap();
        assert!(matches!(the_app(mount), Err(Error::NoApp)));
        bundle(&mount.join("Strikebrain Viewer.app"), "new");
        assert_eq!(
            the_app(mount).unwrap(),
            mount.join("Strikebrain Viewer.app")
        );
        bundle(&mount.join("Other.app"), "other");
        assert!(matches!(the_app(mount), Err(Error::NoApp)));
    }

    #[test]
    fn an_image_with_no_released_app_to_check_against_is_removed() {
        // Tests run outside a bundle, as a development build does.
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("update.dmg");
        for replace in [true, false] {
            fs::write(&image, "a disk image").unwrap();
            let result = prepare(
                &image,
                &semver::Version::new(9, 9, 9),
                "offer-test",
                replace,
            );
            assert!(matches!(result, Err(Error::NotReleased)), "{result:?}");
            assert_eq!(listing(tmp.path()), Vec::<OsString>::new());
        }
    }

    #[test]
    fn only_an_error_about_the_image_itself_removes_it() {
        let io = || io::Error::from(io::ErrorKind::StorageFull);
        for passing in [
            Error::Busy,
            Error::TimedOut(SPCTL, CHECK_TIMEOUT),
            Error::Run(HDIUTIL, io()),
            Error::Io(io()),
        ] {
            assert!(!passing.condemns_the_image(), "{passing}");
        }
        for final_word in [
            Error::NotReleased,
            Error::NotThisApp,
            Error::NoApp,
            Error::Failed(CODESIGN, "a sealed resource is missing".to_owned()),
            Error::Version {
                found: None,
                release: semver::Version::new(9, 9, 9),
            },
        ] {
            assert!(final_word.condemns_the_image(), "{final_word}");
        }
    }

    #[test]
    fn mounts_left_by_a_process_that_is_gone_are_found() {
        let tmp = tempfile::tempdir().unwrap();
        for name in [
            "strikebrain-viewer-update-10-0",
            "strikebrain-viewer-update-10-1",
            "strikebrain-viewer-update-20-0",
            "strikebrain-viewer-update-30-0",
            "strikebrain-viewer-update-x-0",
            "something-else-10-0",
        ] {
            fs::create_dir(tmp.path().join(name)).unwrap();
        }
        fs::write(tmp.path().join("strikebrain-viewer-update-10-2"), "").unwrap();
        let mut left = leftover_mounts(tmp.path(), 20, |pid| pid == 30);
        left.sort();
        assert_eq!(
            left,
            [
                tmp.path().join("strikebrain-viewer-update-10-0"),
                tmp.path().join("strikebrain-viewer-update-10-1"),
            ]
        );
    }

    #[test]
    fn a_process_that_is_gone_or_another_program_is_not_this_app() {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        assert!(!may_be_this_app(child.id()));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!may_be_this_app(child.id()));
    }

    #[test]
    fn a_tool_that_failed_is_reported_by_the_last_line_it_wrote() {
        let output = Output {
            status: ExitStatus::from_raw(1 << 8),
            stdout: b"/dev/disk5\tGUID_partition_scheme\n".to_vec(),
            stderr:
                b"hdiutil: WARNING: deprecated.\nhdiutil: attach failed - image not recognized\n\n"
                    .to_vec(),
        };
        let last = said(&output);
        assert_eq!(last, "hdiutil: attach failed - image not recognized");
        assert_eq!(
            Error::Failed(HDIUTIL, last).to_string(),
            "hdiutil failed: hdiutil: attach failed - image not recognized"
        );
        let to_stdout = Output {
            stderr: Vec::new(),
            ..output.clone()
        };
        assert_eq!(said(&to_stdout), "/dev/disk5\tGUID_partition_scheme");
        let silent = Output {
            stdout: Vec::new(),
            stderr: Vec::new(),
            ..output
        };
        assert_eq!(said(&silent), "exit status: 1");
    }

    /// A bundle at `app` whose `Info.plist` gives `version` as its version,
    /// as the bundle's template writes it.
    fn bundle_of_version(app: &Path, version: &str) {
        bundle(app, "app");
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleIdentifier</key>
	<string>ai.brainstrike.viewer</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
</dict>
</plist>
"#
        );
        fs::write(app.join("Contents/Info.plist"), plist).unwrap();
    }

    #[test]
    fn only_the_releases_own_version_is_the_release() {
        let release = semver::Version::new(0, 1, 3);
        assert!(same_version("0.1.3", &release));
        for other in [
            "0.1.2",
            "0.1.4",
            "1.0.0",
            "0.1.3-rc.1",
            "v0.1.3",
            "0.1.3 ",
            "0.1",
            "",
        ] {
            assert!(!same_version(other, &release), "{other:?}");
        }
    }

    #[test]
    fn a_string_is_read_from_what_plutil_extracts() {
        let extracted = |value: &str| {
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n{value}\n</plist>\n"
            )
        };
        assert_eq!(
            plist_string(&extracted("<string>0.1.3</string>")),
            Some("0.1.3")
        );
        assert_eq!(plist_string(&extracted("<string></string>")), Some(""));
        for other in [
            "<integer>3</integer>",
            "<array><string>0.1.3</string><string>0.1.4</string></array>",
            "<string>0.1.3",
            "",
        ] {
            assert_eq!(plist_string(&extracted(other)), None, "{other:?}");
        }
    }

    #[test]
    fn an_apps_version_is_read_from_its_info_plist() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("Strikebrain Viewer.app");
        bundle_of_version(&app, "9.9.9");
        assert_eq!(version_of(&app).unwrap().as_deref(), Some("9.9.9"));
        check_version(&app, &semver::Version::new(9, 9, 9)).unwrap();
        // A release whose app is an older build: a downgrade.
        let older = check_version(&app, &semver::Version::new(10, 0, 0));
        let Err(error @ Error::Version { .. }) = &older else {
            panic!("{older:?}");
        };
        assert_eq!(
            error.to_string(),
            "the update's app is version 9.9.9, not 10.0.0"
        );
        // A version that is not a string.
        let odd = tmp.path().join("Odd.app");
        bundle_of_version(&odd, "9.9.9");
        let plist = odd.join("Contents/Info.plist");
        let text = fs::read_to_string(&plist).unwrap();
        let text = text.replace("<string>9.9.9</string>", "<integer>9</integer>");
        fs::write(&plist, text).unwrap();
        let not_a_string = check_version(&odd, &semver::Version::new(9, 9, 9));
        let Err(error @ Error::Version { found: None, .. }) = &not_a_string else {
            panic!("{not_a_string:?}");
        };
        assert_eq!(error.to_string(), "the update's app gives no version");
        // No Info.plist: plutil says why.
        let bare = tmp.path().join("Bare.app");
        bundle(&bare, "bare");
        let missing = check_version(&bare, &semver::Version::new(9, 9, 9));
        assert!(
            matches!(missing, Err(Error::Failed(PLUTIL, _))),
            "{missing:?}"
        );
    }

    #[test]
    fn a_file_that_is_not_a_disk_image_stages_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("not.dmg");
        fs::write(&image, "not a disk image").unwrap();
        let apps = tmp.path().join("Applications");
        let installed = apps.join("Strikebrain Viewer.app");
        bundle(&installed, "old");
        let signer = Signer {
            team: "ABCDE12345".to_owned(),
            id: "ai.brainstrike.viewer".to_owned(),
        };
        let result = stage_offer(
            &image,
            &semver::Version::new(9, 9, 9),
            "offer-9.9.9-0000000000000000",
            &installed,
            &signer,
        );
        assert!(matches!(result, Err(Error::Failed(..))), "{result:?}");
        assert_eq!(listing(&apps), ["Strikebrain Viewer.app"]);
    }

    #[test]
    fn concurrent_offers_do_not_clobber_each_other_and_stale_ones_clean_on_next_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("Strikebrain Viewer.app");
        bundle(&installed, "v1");
        let image = tmp.path().join("dummy.dmg");
        let v2 = semver::Version::new(2, 0, 0);
        let v3 = semver::Version::new(3, 0, 0);
        let key_a = offer_key(&v2, &[0xaa; 32]);
        let key_b = offer_key(&v3, &[0xbb; 32]);

        let (staged_a, lease_a) = stage_offer_with(
            &image,
            &key_a,
            &installed,
            |_| Ok(()),
            |_, dir| {
                let path = dir.join("Strikebrain Viewer.app");
                bundle(&path, "v2");
                Ok(path)
            },
        )
        .unwrap();

        let (staged_b, lease_b) = stage_offer_with(
            &image,
            &key_b,
            &installed,
            |_| Ok(()),
            |_, dir| {
                let path = dir.join("Strikebrain Viewer.app");
                bundle(&path, "v3");
                Ok(path)
            },
        )
        .unwrap();

        assert_eq!(executable(&staged_a), "v2");
        assert_eq!(executable(&staged_b), "v3");

        let fail_second = |from: &Path, to: &Path| {
            if from == staged_b {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                fs::rename(from, to)
            }
        };
        let err = swap_with(&installed, &staged_b, Some(lease_b), fail_second);
        assert!(matches!(err, Err(Error::Io(_))), "{err:?}");
        assert_eq!(executable(&installed), "v1");
        assert!(!staged_b.exists());
        assert_eq!(executable(&staged_a), "v2");

        drop(lease_a);
        let v4 = semver::Version::new(4, 0, 0);
        let key_c = offer_key(&v4, &[0xcc; 32]);
        let (staged_c, lease_c) = stage_offer_with(
            &image,
            &key_c,
            &installed,
            |_| Ok(()),
            |_, dir| {
                let path = dir.join("Strikebrain Viewer.app");
                bundle(&path, "v4");
                Ok(path)
            },
        )
        .unwrap();
        assert!(!staged_a.exists());
        swap(&installed, &staged_c, Some(lease_c)).unwrap();
        assert_eq!(executable(&installed), "v4");
        assert_eq!(listing(tmp.path()), ["Strikebrain Viewer.app"]);
    }

    fn an_offer_of(version: &str, installed: &Path) -> (PathBuf, OfferLease) {
        let release: semver::Version = version.parse().unwrap();
        stage_offer_with(
            Path::new("unused.dmg"),
            &offer_key(&release, &[0x77; 32]),
            installed,
            |_| Ok(()),
            |_, dir| {
                let app = dir.join("Strikebrain Viewer.app");
                bundle_of_version(&app, version);
                Ok(app)
            },
        )
        .unwrap()
    }

    #[test]
    fn an_offer_never_replaces_an_app_updated_to_it_or_past_it_meanwhile() {
        for (now_installed, left) in [("2.0.0", "2.0.0"), ("3.0.0", "3.0.0"), ("1.5.0", "2.0.0")] {
            let apps = tempfile::tempdir().unwrap();
            let installed = apps.path().join("Strikebrain Viewer.app");
            bundle_of_version(&installed, "1.0.0");
            let (staged, lease) = an_offer_of("2.0.0", &installed);
            bundle_of_version(&installed, now_installed);
            swap(&installed, &staged, Some(lease)).unwrap();
            assert_eq!(
                version_of(&installed).unwrap().as_deref(),
                Some(left),
                "installed meanwhile: {now_installed}"
            );
            assert_eq!(listing(apps.path()), ["Strikebrain Viewer.app"]);
        }
    }

    #[test]
    fn copies_that_stage_at_once_never_take_each_others_folders() {
        const COPIES: u8 = 6;
        const ROUNDS: u8 = 60;
        let apps = tempfile::tempdir().unwrap();
        let installed = apps.path().join("Strikebrain Viewer.app");
        bundle(&installed, "installed");
        let failures: Vec<String> = std::thread::scope(|scope| {
            let copies: Vec<_> = (0..COPIES)
                .map(|copy| {
                    let installed = &installed;
                    scope.spawn(move || {
                        (0..ROUNDS)
                            .filter_map(|round| {
                                let release = semver::Version::new(2, copy.into(), round.into());
                                let staged = stage_offer_with(
                                    Path::new("unused.dmg"),
                                    &offer_key(&release, &[copy; 32]),
                                    installed,
                                    |_| Ok(()),
                                    |_, dir| {
                                        let app = dir.join("Strikebrain Viewer.app");
                                        fs::create_dir(&app).map_err(Error::Io)?;
                                        Ok(app)
                                    },
                                );
                                staged.err().map(|error| format!("{release}: {error}"))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            copies
                .into_iter()
                .flat_map(|copy| copy.join().unwrap())
                .collect()
        });
        assert_eq!(failures, Vec::<String>::new());
    }

    #[test]
    fn subsequent_launch_never_discards_stranded_recoverable_old_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("Strikebrain Viewer.app");
        bundle(&installed, "old");
        let image = tmp.path().join("dummy.dmg");
        let v2 = semver::Version::new(2, 0, 0);
        let key = offer_key(&v2, &[0x11; 32]);

        let (staged, lease) = stage_offer_with(
            &image,
            &key,
            &installed,
            |_| Ok(()),
            |_, dir| {
                let path = dir.join("Strikebrain Viewer.app");
                bundle(&path, "new");
                Ok(path)
            },
        )
        .unwrap();

        let old = staged.with_file_name(OLD);
        let stranded = swap_with(&installed, &staged, Some(lease), |from, to| {
            if from == staged || from == old {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                fs::rename(from, to)
            }
        });
        assert!(
            matches!(stranded, Err(Error::Stranded { .. })),
            "{stranded:?}"
        );
        assert!(!installed.exists());
        assert_eq!(executable(&old), "old");

        let staging_root = installed.with_file_name(STAGING);
        cleanup_stale_offers(&installed, &staging_root, None);
        assert_eq!(executable(&old), "old");
    }

    #[test]
    fn valid_staged_offer_is_reused_across_launches_without_repopulating() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("Strikebrain Viewer.app");
        bundle(&installed, "v1");
        let image = tmp.path().join("dummy.dmg");
        let v2 = semver::Version::new(2, 0, 0);
        let key = offer_key(&v2, &[0x42; 32]);
        let populated = Cell::new(0_u32);

        let (first, lease1) = stage_offer_with(
            &image,
            &key,
            &installed,
            |_| Ok(()),
            |_, dir| {
                populated.set(populated.get() + 1);
                let path = dir.join("Strikebrain Viewer.app");
                bundle(&path, "v2");
                Ok(path)
            },
        )
        .unwrap();
        assert_eq!(populated.get(), 1);
        drop(lease1);

        let (second, lease2) = stage_offer_with(
            &image,
            &key,
            &installed,
            |_| Ok(()),
            |_, _| panic!("should reuse existing verified offer"),
        )
        .unwrap();
        assert_eq!(first, second);
        assert_eq!(populated.get(), 1);
        drop(lease2);
    }
}
