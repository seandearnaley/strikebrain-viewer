//! Pinned, checksum-verified model packs for `EmbeddingGemma` 2.
//!
//! Supports two model profiles:
//! - [`ModelProfile::CompactQ8`] (default for fresh setups): modular INT8 ONNX
//!   weights (~542 MB core Text + Vision, plus an optional ~340 MB lazy Audio
//!   encoder) with FLOAT32 activations.
//! - [`ModelProfile::FullBf16`] (optional / legacy upgrade path): full 1.52 GB
//!   BF16 safetensors weights run through `lattice-model-embeddinggemma2`.
//!
//! The signed executable supplies every URL, byte length and SHA-256 digest.
//! An atomic directory rename publishes a pack only after every asset passes
//! full verification.

mod shared;

use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::update::download;

/// Pinned `HuggingFace` revision for `google/embeddinggemma-2` (Full BF16).
pub(super) const BF16_REVISION: &str = "f9972ac22e696a105c482202646979e33e4b5a1e";
const BF16_BASE: &str = "https://huggingface.co/google/embeddinggemma-2/resolve";

/// Pinned `HuggingFace` revision for `onnx-community/embeddinggemma-2-ONNX` (Compact Q8).
pub(super) const ONNX_REVISION: &str = "daa72c51243991dfcaf9f9137d2c573d8f7790c0";
const ONNX_BASE: &str = "https://huggingface.co/onnx-community/embeddinggemma-2-ONNX/resolve";
const ONNX_DIR_NAME: &str = "compact-q8-daa72c51243991dfcaf9f9137d2c573d8f7790c0";

const BLOCK: usize = 64 * 1024;
const REPORT_BYTES: u64 = 1024 * 1024;

/// Selectable local `EmbeddingGemma` 2 runtime precision profile.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum ModelProfile {
    /// Quantized INT8 ONNX weights with FLOAT32 activations (default).
    #[default]
    CompactQ8,
    /// Full unquantized BF16 safetensors weights via Lattice.
    FullBf16,
}

impl ModelProfile {
    /// All selectable profiles in UI presentation order.
    pub(crate) const ALL: [Self; 2] = [Self::CompactQ8, Self::FullBf16];

    /// Stable machine identifier stored in index metadata and saved state.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::CompactQ8 => "compact-q8",
            Self::FullBf16 => "full-bf16",
        }
    }

    /// Short user-facing profile label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CompactQ8 => "Compact (Q8)",
            Self::FullBf16 => "Full (BF16)",
        }
    }

    /// Pinned `HuggingFace` commit revision for this profile.
    #[must_use]
    pub const fn revision(self) -> &'static str {
        match self {
            Self::CompactQ8 => ONNX_REVISION,
            Self::FullBf16 => BF16_REVISION,
        }
    }

    /// Whether this profile supports the `EmbeddingGemma` 2 audio encoder.
    #[must_use]
    pub const fn supports_audio(self) -> bool {
        matches!(self, Self::CompactQ8)
    }

    /// Directory name inside the search store holding this profile's weights.
    pub(super) const fn dir_name(self) -> &'static str {
        match self {
            Self::CompactQ8 => ONNX_DIR_NAME,
            // Preserve the legacy directory name so existing BF16 installs stay live on upgrade.
            Self::FullBf16 => BF16_REVISION,
        }
    }

    /// Isolated SQLite index directory name for `(profile_id, revision, dim, schema_version)`.
    pub(super) fn index_namespace(self, width: usize) -> String {
        match self {
            // Preserve the legacy index namespace for existing BF16 indexes on upgrade.
            Self::FullBf16 => format!("{BF16_REVISION}-{width}-v2"),
            Self::CompactQ8 => format!("{}-{}-{width}-v2", self.id(), self.revision()),
        }
    }

    const fn base_url(self) -> &'static str {
        match self {
            Self::CompactQ8 => ONNX_BASE,
            Self::FullBf16 => BF16_BASE,
        }
    }

    const fn core_assets(self) -> &'static [Asset] {
        match self {
            Self::CompactQ8 => &ONNX_CORE_FILES,
            Self::FullBf16 => &BF16_FILES,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum InstallTarget {
    Core(ModelProfile),
    Audio,
}

#[derive(Clone, Copy)]
struct Asset {
    remote: &'static str,
    local: &'static str,
    size: u64,
    digest: &'static str,
}

const BF16_FILES: [Asset; 3] = [
    Asset {
        remote: "config.json",
        local: "config.json",
        size: 4455,
        digest: "b8f1e9931b57fbc054acdb445c41765d55b0074c58d145fa82839941ad1b5bb3",
    },
    Asset {
        remote: "tokenizer.json",
        local: "tokenizer.json",
        size: 32_170_510,
        digest: "4d777ef5bdc1aa36227abdfb77c3e49e7b9c892d16e1b6bda41c393504828be4",
    },
    Asset {
        remote: "model.safetensors",
        local: "model.safetensors",
        size: 1_488_915_288,
        digest: "197a32965d4b1105faf060417baa899e193fb73cd401f42ec9295234d5553d79",
    },
];

const ONNX_CORE_FILES: [Asset; 6] = [
    Asset {
        remote: "config.json",
        local: "config.json",
        size: 5031,
        digest: "8d011bfe08b5e345bbe0b81e5c6fd02c381920b345b986047bc2a33ce7b90d1d",
    },
    Asset {
        remote: "tokenizer.json",
        local: "tokenizer.json",
        size: 32_170_510,
        digest: "4d777ef5bdc1aa36227abdfb77c3e49e7b9c892d16e1b6bda41c393504828be4",
    },
    Asset {
        remote: "onnx/model_quantized.onnx",
        local: "onnx/model_quantized.onnx",
        size: 495_165,
        digest: "d06edd601f851c633a2519304cbeb8dc6170d7ceb61b436625c17fb9b6e74953",
    },
    Asset {
        remote: "onnx/model_quantized.onnx_data",
        local: "onnx/model_quantized.onnx_data",
        size: 313_724_928,
        digest: "278a7ff1248c3618e4bd11a607fc54f7bdc7778854230f3956d3f86bd9db4f3b",
    },
    Asset {
        remote: "onnx/vision_encoder_quantized.onnx",
        local: "onnx/vision_encoder_quantized.onnx",
        size: 162_495,
        digest: "bb0de2df53a2448a32dc7908a187c168c8afd514d4d6f674f7f46024875fa4e3",
    },
    Asset {
        remote: "onnx/vision_encoder_quantized.onnx_data",
        local: "onnx/vision_encoder_quantized.onnx_data",
        size: 195_228_672,
        digest: "3dabd69c0a36e9a8771ad82030dde74daa5a0e02b7047a5d3f3382b1137bab89",
    },
];

const ONNX_AUDIO_FILES: [Asset; 2] = [
    Asset {
        remote: "onnx/audio_encoder_quantized.onnx",
        local: "audio_encoder_quantized.onnx",
        size: 249_330,
        digest: "04a9a9094ba76fb169e4c69be45a4b621580188654d6be59eab860eadcd42d3c",
    },
    Asset {
        remote: "onnx/audio_encoder_quantized.onnx_data",
        local: "audio_encoder_quantized.onnx_data",
        size: 340_058_624,
        digest: "aa6361d898e1f1d6303f8dd2b5fabf4fd3629e15fd709e9cb06ac5cb9416a030",
    },
];

/// Total download size in bytes for the core pack of `profile`.
#[must_use]
pub(crate) fn total_for(profile: ModelProfile) -> u64 {
    profile.core_assets().iter().map(|file| file.size).sum()
}

/// Total download size in bytes for the optional Compact Q8 audio encoder module.
#[must_use]
pub(crate) fn audio_total() -> u64 {
    ONNX_AUDIO_FILES.iter().map(|file| file.size).sum()
}

/// Non-disruptively chooses the active model profile at startup.
///
/// - Respects an explicit user choice in `configured`.
/// - On upgrade without an explicit preference, keeps [`ModelProfile::FullBf16`]
///   active when a BF16 installation or partial download already exists and no
///   Compact Q8 files are present.
/// - Defaults fresh installations to [`ModelProfile::CompactQ8`].
#[must_use]
pub(crate) fn resolve_profile(
    store: Option<&Path>,
    configured: Option<ModelProfile>,
) -> ModelProfile {
    if let Some(profile) = configured {
        return profile;
    }
    let Some(base) = store else {
        return ModelProfile::CompactQ8;
    };
    let q8_present = status_for(base, ModelProfile::CompactQ8) != ModelStatus::Missing
        || partial_bytes_for(base, ModelProfile::CompactQ8).unwrap_or(0) > 0;
    if q8_present {
        return ModelProfile::CompactQ8;
    }
    let bf16_present = status_for(base, ModelProfile::FullBf16) != ModelStatus::Missing
        || partial_bytes_for(base, ModelProfile::FullBf16).unwrap_or(0) > 0;
    if bf16_present {
        ModelProfile::FullBf16
    } else {
        ModelProfile::CompactQ8
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Progress {
    Download(u64),
    Verify,
}

/// Integrity status of a pinned local model pack or optional encoder module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelStatus {
    /// The target directory does not exist.
    Missing,
    /// Every required asset exists as a file with its exact declared byte size.
    Installed,
    /// The target path exists, but one or more assets are missing or do not
    /// match their declared byte sizes.
    Damaged,
}

pub(super) fn model_dir(base: &Path, profile: ModelProfile) -> PathBuf {
    base.join(profile.dir_name())
}

pub(super) fn audio_dir(base: &Path) -> PathBuf {
    model_dir(base, ModelProfile::CompactQ8).join("audio")
}

pub(super) fn target_dir(base: &Path, target: InstallTarget) -> PathBuf {
    match target {
        InstallTarget::Core(profile) => model_dir(base, profile),
        InstallTarget::Audio => audio_dir(base),
    }
}

pub(crate) fn status_for(base: &Path, profile: ModelProfile) -> ModelStatus {
    let dir = model_dir(base, profile);
    check_dir_status(&dir, profile.core_assets())
}

pub(crate) fn audio_status(base: &Path) -> ModelStatus {
    let dir = audio_dir(base);
    check_dir_status(&dir, &ONNX_AUDIO_FILES)
}

fn check_dir_status(dir: &Path, assets: &[Asset]) -> ModelStatus {
    if !dir.exists() {
        return ModelStatus::Missing;
    }
    if dir.is_dir() && has_expected_assets(dir, assets) {
        ModelStatus::Installed
    } else {
        ModelStatus::Damaged
    }
}

fn has_expected_assets(dir: &Path, assets: &[Asset]) -> bool {
    assets.iter().all(|asset| {
        fs::metadata(dir.join(asset.local))
            .is_ok_and(|meta| meta.is_file() && meta.len() == asset.size)
    })
}

pub(crate) fn installed_for(base: &Path, profile: ModelProfile) -> bool {
    status_for(base, profile) == ModelStatus::Installed
}

pub(crate) fn audio_installed(base: &Path) -> bool {
    installed_for(base, ModelProfile::CompactQ8) && audio_status(base) == ModelStatus::Installed
}

pub(super) fn target_installed(base: &Path, target: InstallTarget) -> bool {
    match target {
        InstallTarget::Core(profile) => installed_for(base, profile),
        InstallTarget::Audio => audio_installed(base),
    }
}

#[cfg(test)]
pub(super) fn create_sparse_installed_for(base: &Path, profile: ModelProfile) {
    let dir = model_dir(base, profile);
    fs::create_dir_all(&dir).expect("create test model revision directory");
    for asset in profile.core_assets() {
        let path = dir.join(asset.local);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create test model asset parent");
        }
        let file = File::create(path).expect("create sparse test model asset");
        file.set_len(asset.size)
            .expect("size sparse test model asset");
    }
}

#[cfg(test)]
pub(super) fn create_sparse_installed(base: &Path) {
    create_sparse_installed_for(base, ModelProfile::CompactQ8);
}

#[cfg(test)]
pub(super) fn create_sparse_audio(base: &Path) {
    let dir = audio_dir(base);
    fs::create_dir_all(&dir).expect("create test audio module directory");
    for asset in ONNX_AUDIO_FILES {
        let file = File::create(dir.join(asset.local)).expect("create sparse test audio asset");
        file.set_len(asset.size)
            .expect("size sparse test audio asset");
    }
}

fn stage_for(base: &Path, target: InstallTarget) -> PathBuf {
    match target {
        InstallTarget::Core(profile) => base.join(format!("{}.partial", profile.dir_name())),
        InstallTarget::Audio => base.join(format!("{ONNX_DIR_NAME}.audio.partial")),
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn locked(base: &Path) -> Result<File> {
    fs::create_dir_all(base)?;
    let lock = File::create(base.join("install.lock"))?;
    lock.try_lock()
        .context("Another window is changing the search model")?;
    Ok(lock)
}

/// Bytes available for reuse when the person resumes an interrupted setup for `profile`.
pub(crate) fn partial_bytes_for(base: &Path, profile: ModelProfile) -> Result<u64> {
    partial_bytes_target(base, InstallTarget::Core(profile))
}

/// Bytes available for reuse when resuming an interrupted audio encoder download.
pub(crate) fn audio_partial_bytes(base: &Path) -> Result<u64> {
    partial_bytes_target(base, InstallTarget::Audio)
}

fn partial_bytes_target(base: &Path, target: InstallTarget) -> Result<u64> {
    let dir = stage_for(base, target);
    let assets = match target {
        InstallTarget::Core(profile) => profile.core_assets(),
        InstallTarget::Audio => &ONNX_AUDIO_FILES,
    };
    let mut bytes = 0;
    for asset in assets {
        let path = dir.join(asset.local);
        let appended = part_path(&path);
        let legacy = path.with_extension("part");
        let mut candidates = vec![path, appended];
        if matches!(target, InstallTarget::Core(ModelProfile::FullBf16))
            && !candidates.contains(&legacy)
        {
            candidates.push(legacy);
        }
        for file in candidates {
            match fs::metadata(&file) {
                Ok(m) => {
                    bytes += m.len();
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(bytes)
}

/// Renames pre-M4 BF16 partial files (`<stem>.part`) to the non-colliding
/// `<filename>.part` convention before resuming, and deletes stale duplicates so
/// they are never double-counted or published into the installed model directory.
fn migrate_legacy_bf16_partials(staging: &Path, assets: &[Asset]) -> Result<()> {
    for asset in assets {
        let dest = staging.join(asset.local);
        let partial = part_path(&dest);
        let legacy = dest.with_extension("part");
        if legacy == partial || !legacy.try_exists()? {
            continue;
        }
        if !dest.try_exists()? && !partial.try_exists()? {
            fs::rename(&legacy, &partial)?;
        } else {
            fs::remove_file(&legacy)?;
        }
    }
    Ok(())
}

pub(super) fn lease(base: &Path) -> Result<File> {
    fs::create_dir_all(base)?;
    let lock = File::create(base.join("use.lock"))?;
    lock.lock_shared()?;
    Ok(lock)
}

pub(crate) fn remove_model_for(base: &Path, profile: ModelProfile) -> Result<()> {
    let _lock = locked(base)?;
    let readers = File::create(base.join("use.lock"))?;
    readers
        .try_lock()
        .context("Close active content searches before removing the model")?;
    remove_path_atomically(
        &model_dir(base, profile),
        &base.join(format!("{}.removed", profile.dir_name())),
    )
}

pub(crate) fn remove_audio(base: &Path) -> Result<()> {
    let _lock = locked(base)?;
    let readers = File::create(base.join("use.lock"))?;
    readers
        .try_lock()
        .context("Close active content searches before removing the audio encoder")?;
    remove_path_atomically(
        &audio_dir(base),
        &base.join(format!("{ONNX_DIR_NAME}.audio.removed")),
    )
}

fn remove_path_atomically(dest: &Path, removed: &Path) -> Result<()> {
    if !dest.try_exists()? {
        return Ok(());
    }
    if removed.try_exists()? {
        if removed.is_dir() {
            fs::remove_dir_all(removed)?;
        } else {
            fs::remove_file(removed)?;
        }
    }
    if dest.is_dir() {
        fs::rename(dest, removed)?;
        fs::remove_dir_all(removed)?;
    } else {
        fs::remove_file(dest)?;
    }
    Ok(())
}

pub(crate) fn discard_for(base: &Path, profile: ModelProfile) -> Result<()> {
    let _lock = locked(base)?;
    let stage = stage_for(base, InstallTarget::Core(profile));
    if stage.exists() {
        fs::remove_dir_all(stage)?;
    }
    Ok(())
}

pub(crate) fn discard_audio(base: &Path) -> Result<()> {
    let _lock = locked(base)?;
    let stage = stage_for(base, InstallTarget::Audio);
    if stage.exists() {
        fs::remove_dir_all(stage)?;
    }
    Ok(())
}

pub(super) fn install_for(
    base: &Path,
    profile: ModelProfile,
    cancel: &AtomicBool,
    report: impl FnMut(Progress),
) -> Result<PathBuf> {
    shared::install(base, InstallTarget::Core(profile), cancel, report)
}

pub(super) fn install_audio(
    base: &Path,
    cancel: &AtomicBool,
    report: impl FnMut(Progress),
) -> Result<PathBuf> {
    shared::install(base, InstallTarget::Audio, cancel, report)
}

fn install_target_files(
    base: &Path,
    target: InstallTarget,
    cancel: &AtomicBool,
    mut report: impl FnMut(Progress),
) -> Result<PathBuf> {
    if target == InstallTarget::Audio {
        ensure!(
            installed_for(base, ModelProfile::CompactQ8),
            "Download the Compact (Q8) search model before installing the audio encoder"
        );
    }
    let dest = target_dir(base, target);
    if target_installed(base, target) {
        return Ok(dest);
    }
    let _lock = locked(base)?;
    if target_installed(base, target) {
        return Ok(dest);
    }

    let (base_url, revision, assets, total_bytes, damaged_name) = match target {
        InstallTarget::Core(profile) => (
            profile.base_url(),
            profile.revision(),
            profile.core_assets(),
            total_for(profile),
            format!("{}.damaged", profile.dir_name()),
        ),
        InstallTarget::Audio => (
            ONNX_BASE,
            ONNX_REVISION,
            ONNX_AUDIO_FILES.as_slice(),
            audio_total(),
            format!("{ONNX_DIR_NAME}.audio.damaged"),
        ),
    };

    let staging = stage_for(base, target);
    fs::create_dir_all(&staging)?;
    if target == InstallTarget::Core(ModelProfile::FullBf16) {
        migrate_legacy_bf16_partials(&staging, assets)?;
    }
    let remaining = total_bytes.saturating_sub(partial_bytes_target(base, target)?);
    let free = fs2::available_space(base)?;
    ensure!(
        free >= remaining,
        "Free another {} MB to download the model",
        remaining.saturating_sub(free).div_ceil(1_000_000)
    );

    let agent = download::agent();
    let mut done = 0;
    for asset in assets {
        let path = staging.join(asset.local);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        if path.try_exists()? {
            report(Progress::Verify);
            verify(&path, asset, cancel)?;
        } else {
            let url = format!("{base_url}/{revision}/{}", asset.remote);
            fetch(&agent, &url, asset, &path, cancel, |p| match p {
                Progress::Download(n) => report(Progress::Download(done + n)),
                Progress::Verify => report(p),
            })?;
        }
        done += asset.size;
    }

    publish_target(base, target, &staging, &dest, &base.join(damaged_name))?;
    Ok(dest)
}

/// Acquires exclusive `use.lock` before moving any installed audio module aside,
/// publishes `staging` to `dest`, and restores the preserved audio module if
/// publication fails.
fn publish_target(
    base: &Path,
    target: InstallTarget,
    staging: &Path,
    dest: &Path,
    damaged: &Path,
) -> Result<()> {
    let _readers_lock = if dest.try_exists()? {
        let readers = File::create(base.join("use.lock"))?;
        readers
            .try_lock()
            .context("Close active content searches before repairing the model")?;
        Some(readers)
    } else {
        None
    };

    // Preserve any existing optional audio module when repairing Compact (Q8) core files.
    let existing_audio = audio_dir(base);
    let preserved_audio = if target == InstallTarget::Core(ModelProfile::CompactQ8)
        && audio_status(base) == ModelStatus::Installed
    {
        let temp_audio = base.join(format!("{ONNX_DIR_NAME}.audio.keep"));
        if temp_audio.exists() {
            fs::remove_dir_all(&temp_audio)?;
        }
        fs::rename(&existing_audio, &temp_audio)
            .ok()
            .map(|()| temp_audio)
    } else {
        None
    };

    let publish = replace_destination(staging, dest, damaged);
    if let Some(temp_audio) = preserved_audio {
        if publish.is_ok() {
            if fs::rename(&temp_audio, &existing_audio).is_err() {
                drop(fs::remove_dir_all(&temp_audio));
            }
        } else {
            let restored = (dest.exists() || fs::create_dir_all(dest).is_ok())
                && fs::rename(&temp_audio, &existing_audio).is_ok();
            if !restored {
                drop(fs::remove_dir_all(&temp_audio));
            }
        }
    }
    publish
}

/// Publishes `staging` at `dest`, clearing any damaged prior installation first.
fn replace_destination(staging: &Path, dest: &Path, damaged: &Path) -> Result<()> {
    if dest.try_exists()? {
        remove_path_atomically(dest, damaged)?;
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(staging, dest)?;
    Ok(())
}

fn fetch(
    agent: &ureq::Agent,
    url: &str,
    asset: &Asset,
    dest: &Path,
    cancel: &AtomicBool,
    mut report: impl FnMut(Progress),
) -> Result<()> {
    let partial = part_path(dest);
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&partial)?;
    let mut size = file.metadata()?.len();
    ensure!(
        size <= asset.size,
        "Saved download exceeds the model size. Discard Download to restart."
    );
    let remaining = asset.size - size;
    let available = fs2::available_space(&partial)?;
    ensure!(
        available >= remaining,
        "Free another {} MB to resume",
        (remaining.saturating_sub(available)).div_ceil(1_000_000)
    );
    report(Progress::Download(size));
    if remaining > 0 {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        let mut request = download::get(agent, url)?.header("Accept-Encoding", "identity");
        if size > 0 {
            request = request.header("Range", format!("bytes={size}-"));
        }
        let mut response = request.call()?;
        if size > 0 {
            let content_range = format!("bytes {size}-{}/{}", asset.size - 1, asset.size);
            ensure!(
                response.status() == 206
                    && response
                        .headers()
                        .get("Content-Range")
                        .and_then(|x| x.to_str().ok())
                        == Some(content_range.as_str()),
                "Server could not resume the download. Discard Download to restart."
            );
        } else {
            ensure!(
                response.status() == 200,
                "Unexpected model response {}",
                response.status()
            );
        }
        let mut reader = response.body_mut().as_reader();
        let mut buffer = vec![0; BLOCK];
        let mut last = size;
        loop {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let next = size + read as u64;
            ensure!(
                next <= asset.size,
                "Model server sent more bytes than declared"
            );
            file.write_all(&buffer[..read])?;
            size = next;
            if size - last >= REPORT_BYTES || size == asset.size {
                report(Progress::Download(size));
                last = size;
            }
        }
        ensure!(size == asset.size, "Download interrupted at {size} bytes");
        file.sync_all()?;
    }
    drop(file);
    report(Progress::Verify);
    verify(&partial, asset, cancel)?;
    fs::rename(partial, dest)?;
    Ok(())
}

fn verify(path: &Path, asset: &Asset, cancel: &AtomicBool) -> Result<()> {
    let mut hash = Sha256::new();
    let mut input = File::open(path)?;
    let length = input.metadata()?.len();
    let mut buffer = vec![0; BLOCK];
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    drop(input);
    if length != asset.size || hex::encode(hash.finalize()) != asset.digest {
        fs::remove_file(path)?;
        bail!(
            "{} failed verification. Resume to download {} MB again.",
            asset.local,
            asset.size.div_ceil(1_000_000)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::test_server::{Reply, Server};

    const TEST: Asset = Asset {
        remote: "fixture.bin",
        local: "fixture.bin",
        size: 6,
        digest: "bef57ec7f53a6d40beb640a780a639c83bc29ac8a9816f1fc6c5c6dcd93c4721",
    };

    #[test]
    fn resumes_exact_range_and_verifies_the_entire_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join(TEST.local);
        fs::write(part_path(&dest), b"abc").unwrap();
        let server = Server::start();
        server.route("/model", Reply::partial(b"def", "bytes 3-5/6"));
        fetch(
            &download::agent(),
            &server.url("/model"),
            &TEST,
            &dest,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"abcdef");
        assert_eq!(server.stop()[0].header("range"), Some("bytes=3-"));
    }

    #[test]
    fn full_or_misaligned_response_never_appends_to_retained_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join(TEST.local);
        let part = part_path(&dest);
        fs::write(&part, b"abc").unwrap();
        for response in [Reply::ok(b"abcdef"), Reply::partial(b"def", "bytes 2-4/6")] {
            let server = Server::start();
            server.route("/model", response);
            fetch(
                &download::agent(),
                &server.url("/model"),
                &TEST,
                &dest,
                &AtomicBool::new(false),
                |_| {},
            )
            .unwrap_err();
            assert_eq!(fs::read(&part).unwrap(), b"abc");
            assert!(!dest.exists());
        }
    }

    #[test]
    fn a_completed_partial_is_verified_locally_and_a_bad_digest_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join(TEST.local);
        let part = part_path(&dest);
        let server = Server::start();
        fs::write(&part, b"abcdeg").unwrap();
        fetch(
            &download::agent(),
            &server.url("/model"),
            &TEST,
            &dest,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap_err();
        assert!(!part.exists());
        assert!(!dest.exists());
        fs::write(&part, b"abcdef").unwrap();
        fetch(
            &download::agent(),
            &server.url("/model"),
            &TEST,
            &dest,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert!(server.stop().is_empty());
    }

    #[test]
    fn retained_verified_assets_are_checked_again_before_activation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(TEST.local);
        for invalid in [b"abcdeg".as_slice(), b"abc"] {
            fs::write(&path, invalid).unwrap();
            verify(&path, &TEST, &AtomicBool::new(false)).unwrap_err();
            assert!(!path.exists());
        }
    }

    #[test]
    fn installed_requires_every_asset_with_its_declared_size() {
        for profile in ModelProfile::ALL {
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(status_for(dir.path(), profile), ModelStatus::Missing);
            assert!(!installed_for(dir.path(), profile));

            let rev = model_dir(dir.path(), profile);
            fs::create_dir(&rev).unwrap();
            assert_eq!(status_for(dir.path(), profile), ModelStatus::Damaged);

            create_sparse_installed_for(dir.path(), profile);
            assert_eq!(status_for(dir.path(), profile), ModelStatus::Installed);
            assert!(installed_for(dir.path(), profile));

            let first = &profile.core_assets()[0];
            let file_path = rev.join(first.local);
            File::options()
                .write(true)
                .open(&file_path)
                .unwrap()
                .set_len(first.size - 1)
                .unwrap();
            assert_eq!(status_for(dir.path(), profile), ModelStatus::Damaged);

            File::options()
                .write(true)
                .open(&file_path)
                .unwrap()
                .set_len(first.size + 1)
                .unwrap();
            assert_eq!(status_for(dir.path(), profile), ModelStatus::Damaged);

            fs::remove_file(&file_path).unwrap();
            assert_eq!(status_for(dir.path(), profile), ModelStatus::Damaged);

            fs::create_dir(&file_path).unwrap();
            assert_eq!(status_for(dir.path(), profile), ModelStatus::Damaged);

            remove_model_for(dir.path(), profile).unwrap();
            assert_eq!(status_for(dir.path(), profile), ModelStatus::Missing);
            assert!(!rev.exists());
        }
    }

    #[test]
    fn replace_destination_clears_a_damaged_revision_directory() {
        let dir = tempfile::tempdir().unwrap();
        let profile = ModelProfile::CompactQ8;
        let rev = model_dir(dir.path(), profile);
        fs::create_dir(&rev).unwrap();
        fs::write(rev.join("config.json"), b"truncated").unwrap();
        assert_eq!(status_for(dir.path(), profile), ModelStatus::Damaged);

        let staging = stage_for(dir.path(), InstallTarget::Core(profile));
        fs::create_dir_all(&staging).unwrap();
        for asset in profile.core_assets() {
            let p = staging.join(asset.local);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            let file = File::create(p).unwrap();
            file.set_len(asset.size).unwrap();
        }
        publish_target(
            dir.path(),
            InstallTarget::Core(profile),
            &staging,
            &rev,
            &dir.path().join(format!("{}.damaged", profile.dir_name())),
        )
        .unwrap();
        assert_eq!(status_for(dir.path(), profile), ModelStatus::Installed);
        assert!(!staging.exists());
    }

    #[test]
    fn migrates_legacy_bf16_partials_before_resuming_and_removes_stale_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let staging = stage_for(dir.path(), InstallTarget::Core(ModelProfile::FullBf16));
        fs::create_dir_all(&staging).unwrap();
        // Legacy partial for model.safetensors (`model.part`) should migrate cleanly.
        let legacy_model = staging.join("model.part");
        fs::write(&legacy_model, b"12345").unwrap();
        // Completed config.json plus a stale legacy `config.part`: stale file must be removed
        // and not double-counted or published.
        fs::write(staging.join("config.json"), b"ok").unwrap();
        fs::write(staging.join("config.part"), b"stale").unwrap();

        // Before migration, partial_bytes_for counts completed config.json (2) + legacy model.part (5) = 7.
        assert_eq!(
            partial_bytes_for(dir.path(), ModelProfile::FullBf16).unwrap(),
            7
        );

        migrate_legacy_bf16_partials(&staging, &BF16_FILES).unwrap();
        assert!(!legacy_model.exists());
        assert!(!staging.join("config.part").exists());
        assert_eq!(
            fs::read(part_path(&staging.join("model.safetensors"))).unwrap(),
            b"12345"
        );
        assert_eq!(
            partial_bytes_for(dir.path(), ModelProfile::FullBf16).unwrap(),
            7
        );
    }

    #[test]
    fn failed_compact_q8_repair_preserves_installed_audio_module() {
        let dir = tempfile::tempdir().unwrap();
        let profile = ModelProfile::CompactQ8;
        create_sparse_installed_for(dir.path(), profile);
        create_sparse_audio(dir.path());
        // Damage core config while leaving audio module intact.
        let rev = model_dir(dir.path(), profile);
        fs::remove_file(rev.join("config.json")).unwrap();
        assert_eq!(status_for(dir.path(), profile), ModelStatus::Damaged);
        assert_eq!(audio_status(dir.path()), ModelStatus::Installed);

        // Case 1: Active reader holds shared `use.lock` -> publish fails before moving audio.
        let staging = stage_for(dir.path(), InstallTarget::Core(profile));
        fs::create_dir_all(&staging).unwrap();
        let damaged = dir.path().join(format!("{}.damaged", profile.dir_name()));
        let reader_lock = File::create(dir.path().join("use.lock")).unwrap();
        reader_lock.try_lock_shared().unwrap();
        let err = publish_target(
            dir.path(),
            InstallTarget::Core(profile),
            &staging,
            &rev,
            &damaged,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("Close active content searches"),
            "unexpected error: {err:#}"
        );
        assert_eq!(audio_status(dir.path()), ModelStatus::Installed);
        drop(reader_lock);

        // Case 2: Exclusive lock succeeds, but publication fails because `staging` is missing ->
        // preserved audio module must still be restored to `audio_dir`.
        fs::remove_dir_all(&staging).unwrap();
        assert!(
            publish_target(
                dir.path(),
                InstallTarget::Core(profile),
                &staging,
                &rev,
                &damaged,
            )
            .is_err()
        );
        assert_eq!(audio_status(dir.path()), ModelStatus::Installed);
    }

    #[test]
    fn resolve_profile_defaults_to_compact_q8_and_preserves_existing_bf16() {
        let dir = tempfile::tempdir().unwrap();
        // Fresh store defaults to Compact (Q8).
        assert_eq!(
            resolve_profile(Some(dir.path()), None),
            ModelProfile::CompactQ8
        );
        // Existing BF16 installation stays active automatically without forced re-download.
        create_sparse_installed_for(dir.path(), ModelProfile::FullBf16);
        assert_eq!(
            resolve_profile(Some(dir.path()), None),
            ModelProfile::FullBf16
        );
        // Explicit preference overrides auto-detection.
        assert_eq!(
            resolve_profile(Some(dir.path()), Some(ModelProfile::CompactQ8)),
            ModelProfile::CompactQ8
        );
        // Once Compact Q8 is also installed, unset preference favors Compact Q8.
        create_sparse_installed_for(dir.path(), ModelProfile::CompactQ8);
        assert_eq!(
            resolve_profile(Some(dir.path()), None),
            ModelProfile::CompactQ8
        );
    }

    #[test]
    fn onnx_partial_paths_never_collide_between_onnx_and_onnx_data() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("onnx/model_quantized.onnx");
        let data = dir.path().join("onnx/model_quantized.onnx_data");
        assert_ne!(part_path(&model), part_path(&data));
    }

    #[test]
    fn optional_audio_module_status_is_independent_of_core_q8_pack() {
        let dir = tempfile::tempdir().unwrap();
        create_sparse_installed_for(dir.path(), ModelProfile::CompactQ8);
        assert!(installed_for(dir.path(), ModelProfile::CompactQ8));
        assert_eq!(audio_status(dir.path()), ModelStatus::Missing);
        assert!(!audio_installed(dir.path()));

        create_sparse_audio(dir.path());
        assert_eq!(audio_status(dir.path()), ModelStatus::Installed);
        assert!(audio_installed(dir.path()));

        remove_audio(dir.path()).unwrap();
        assert_eq!(audio_status(dir.path()), ModelStatus::Missing);
        assert!(installed_for(dir.path(), ModelProfile::CompactQ8));
    }
}
