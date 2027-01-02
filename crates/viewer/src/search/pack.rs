//! Pinned, checksum-verified GGUF model packs and search settings for
//! `EmbeddingGemma` 2 running on the bundled `llama.cpp` server.
//!
//! Supports three precision profiles, all sharing the same 4-modality pipeline
//! (text, code, images, audio, and video):
//! - [`ModelProfile::CompactQ4`]: Unsloth dynamic 4-bit GGUF (~176 MB text)
//!   paired with the shared Q8 multimodal projector (~555 MB).
//! - [`ModelProfile::BalancedQ8`] (default): official `ggml-org` 8-bit GGUF
//!   (~310 MB text) paired with the shared Q8 multimodal projector (~555 MB).
//! - [`ModelProfile::FullBf16`]: official `ggml-org` BF16 GGUF (~558 MB text)
//!   paired with the BF16 multimodal projector (~982 MB).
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

/// Pinned `HuggingFace` commit for `ggml-org/embeddinggemma-2-GGUF` (Q8 & BF16).
pub(super) const GGML_REVISION: &str = "6ea3e3a309d12a4779cfda98b8c19800d2d5da71";
const GGML_BASE: &str = "https://huggingface.co/ggml-org/embeddinggemma-2-GGUF/resolve";

/// Pinned `HuggingFace` commit for `unsloth/embeddinggemma-2-GGUF` (`UD-Q4_K_XL`).
pub(super) const UNSLOTH_REVISION: &str = "031f0d4b35536f69ab3509d4893c923264fcf253";
const UNSLOTH_BASE: &str = "https://huggingface.co/unsloth/embeddinggemma-2-GGUF/resolve";

const BLOCK: usize = 64 * 1024;
const REPORT_BYTES: u64 = 1024 * 1024;

/// Selectable local `EmbeddingGemma` 2 precision and size profile.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum ModelProfile {
    /// Dynamic 4-bit GGUF (~176 MB text + optional 555 MB Q8 media projector).
    CompactQ4,
    /// 8-bit GGUF (~310 MB text + optional 555 MB Q8 media projector; default).
    #[default]
    BalancedQ8,
    /// Full unquantized BF16 GGUF (~558 MB text + optional 982 MB BF16 media projector).
    FullBf16,
}

impl ModelProfile {
    /// All selectable profiles in UI presentation order.
    pub(crate) const ALL: [Self; 3] = [Self::CompactQ4, Self::BalancedQ8, Self::FullBf16];

    /// Stable machine identifier stored in index metadata and saved state.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::CompactQ4 => "compact-q4",
            Self::BalancedQ8 => "balanced-q8",
            Self::FullBf16 => "full-bf16",
        }
    }

    /// Short user-facing profile label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CompactQ4 => "Compact (Q4)",
            Self::BalancedQ8 => "Balanced (Q8)",
            Self::FullBf16 => "Full (BF16)",
        }
    }

    /// Pinned `HuggingFace` commit revision for this profile's text backbone.
    #[must_use]
    pub const fn revision(self) -> &'static str {
        match self {
            Self::CompactQ4 => UNSLOTH_REVISION,
            Self::BalancedQ8 | Self::FullBf16 => GGML_REVISION,
        }
    }

    /// Matching multimodal projector (`mmproj`) pack paired with this profile.
    /// `CompactQ4` and `BalancedQ8` share the Q8 projector so switching between
    /// them never re-downloads 555 MB of media weights.
    #[must_use]
    pub(crate) const fn media_pack(self) -> MediaPack {
        match self {
            Self::CompactQ4 | Self::BalancedQ8 => MediaPack::Q8,
            Self::FullBf16 => MediaPack::Bf16,
        }
    }

    /// Directory name inside the search store holding this profile's text weights.
    pub(super) const fn dir_name(self) -> &'static str {
        match self {
            Self::CompactQ4 => "gguf-q4-031f0d4b",
            Self::BalancedQ8 => "gguf-q8-6ea3e3a3",
            Self::FullBf16 => "gguf-bf16-6ea3e3a3",
        }
    }

    /// Isolated SQLite index directory name for `(profile_id, revision, dim, schema)`.
    ///
    /// GPU and CPU execution share one namespace (verified >0.9999 cosine parity).
    /// Image detail changes are tracked per row in `files.vision_tokens` so text,
    /// audio, and video embeddings survive intact when switching image detail.
    pub(super) fn index_namespace(self, width: usize) -> String {
        let rev_short: String = self.revision().chars().take(8).collect();
        format!("gguf-{}-{rev_short}-{width}-v4", self.id())
    }

    const fn base_url(self) -> &'static str {
        match self {
            Self::CompactQ4 => UNSLOTH_BASE,
            Self::BalancedQ8 | Self::FullBf16 => GGML_BASE,
        }
    }

    const fn core_asset(self) -> &'static Asset {
        match self {
            Self::CompactQ4 => &Q4_TEXT_FILE,
            Self::BalancedQ8 => &Q8_TEXT_FILE,
            Self::FullBf16 => &BF16_TEXT_FILE,
        }
    }

    const fn core_assets(self) -> &'static [Asset] {
        std::slice::from_ref(self.core_asset())
    }
}

/// Hardware execution target for local `llama-server` embedding inference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ComputeMode {
    /// Use GPU acceleration (Metal on macOS, Vulkan on Windows/Linux),
    /// automatically falling back to CPU when no compatible GPU is available.
    #[default]
    Auto,
    /// Force CPU execution, leaving the GPU idle.
    Cpu,
}

impl ComputeMode {
    /// All selectable compute modes in UI presentation order.
    pub(crate) const ALL: [Self; 2] = [Self::Auto, Self::Cpu];

    /// Short user-facing label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (GPU)",
            Self::Cpu => "CPU",
        }
    }
}

/// Vision soft-token budget for still images.
///
/// Video keyframes always use Google's `140`-token default (or `70` in `Fast`
/// mode), keeping video indexing fast regardless of the photo detail choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VisionDetail {
    /// 70 soft tokens per image, the fastest.
    Fast,
    /// 140 soft tokens per image (default; 0.989 cosine vs. 280).
    #[default]
    Balanced,
    /// 280 soft tokens per image (maximum detail for screenshots and documents).
    Detailed,
}

impl VisionDetail {
    /// All selectable vision budgets in UI presentation order.
    pub(crate) const ALL: [Self; 3] = [Self::Fast, Self::Balanced, Self::Detailed];

    /// Short user-facing label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fast => "Fast",
            Self::Balanced => "Balanced",
            Self::Detailed => "Detailed",
        }
    }

    /// Maximum soft tokens allocated to a still image.
    #[must_use]
    pub const fn max_tokens(self) -> usize {
        match self {
            Self::Fast => 70,
            Self::Balanced => 140,
            Self::Detailed => 280,
        }
    }

    /// Maximum soft tokens allocated to each extracted video keyframe.
    #[must_use]
    pub const fn video_max_tokens(self) -> usize {
        match self {
            Self::Fast => 70,
            Self::Balanced | Self::Detailed => 140,
        }
    }
}

/// Bundled multimodal projector (`mmproj`) precision tier unlocking Images,
/// Audio, and Video embeddings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum MediaPack {
    Q8,
    Bf16,
}

impl MediaPack {
    const fn dir_name(self) -> &'static str {
        match self {
            Self::Q8 => "gguf-mmproj-q8-6ea3e3a3",
            Self::Bf16 => "gguf-mmproj-bf16-6ea3e3a3",
        }
    }

    const fn asset(self) -> &'static Asset {
        match self {
            Self::Q8 => &Q8_MMPROJ_FILE,
            Self::Bf16 => &BF16_MMPROJ_FILE,
        }
    }

    const fn assets(self) -> &'static [Asset] {
        std::slice::from_ref(self.asset())
    }
}

/// Whether multimodal media indexing (images, audio, and video) is enabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MediaIndexing {
    /// Index text, images, audio, and video (default).
    #[default]
    Enabled,
    /// Index text and code only; skip multimodal media vectors.
    Disabled,
}

impl MediaIndexing {
    /// Returns whether multimodal media indexing is enabled.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }

    /// Converts a UI switch boolean into [`MediaIndexing`].
    #[must_use]
    pub const fn from_bool(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IndexingResources {
    Low,
    #[default]
    Balanced,
    Max,
}

impl IndexingResources {
    pub(crate) const ALL: [Self; 3] = [Self::Low, Self::Balanced, Self::Max];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Balanced => "balanced",
            Self::Max => "max",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Balanced => "Balanced",
            Self::Max => "Max",
        }
    }
}

/// Complete user-configurable local search engine settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SearchSettings {
    /// Active precision profile (`CompactQ4`, `BalancedQ8`, or `FullBf16`).
    pub profile: ModelProfile,
    /// Hardware acceleration preference (`Auto` GPU or `Cpu`).
    pub compute: ComputeMode,
    pub resources: IndexingResources,
    /// Whether multimodal media indexing (images, audio, video) is enabled.
    pub media_enabled: bool,
    /// Vision soft-token budget for still images.
    pub vision_detail: VisionDetail,
}

impl Default for SearchSettings {
    fn default() -> Self {
        Self {
            profile: ModelProfile::BalancedQ8,
            compute: ComputeMode::Auto,
            resources: IndexingResources::Balanced,
            media_enabled: true,
            vision_detail: VisionDetail::Balanced,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum InstallTarget {
    Core(ModelProfile),
    Media(MediaPack),
}

#[derive(Clone, Copy)]
struct Asset {
    remote: &'static str,
    local: &'static str,
    size: u64,
    digest: &'static str,
}

const Q4_TEXT_FILE: Asset = Asset {
    remote: "embeddinggemma-2-UD-Q4_K_XL.gguf",
    local: "embeddinggemma-2-UD-Q4_K_XL.gguf",
    size: 175_673_856,
    digest: "ea905fd08e8061db77a0031cbb5096d459d7cfd2bdd0ad2ba66e483f16719493",
};

const Q8_TEXT_FILE: Asset = Asset {
    remote: "embeddinggemma-2-Q8_0.gguf",
    local: "embeddinggemma-2-Q8_0.gguf",
    size: 309_855_456,
    digest: "2188ac1deca4b77dffefd603c2776a9d76d9d74ec01841392982ebb840b09135",
};

const BF16_TEXT_FILE: Asset = Asset {
    remote: "embeddinggemma-2-BF16.gguf",
    local: "embeddinggemma-2-BF16.gguf",
    size: 557_950_176,
    digest: "68bae29d62fb8c7d23e98d21fd4662753ddd636e6b62b8a70dfe059a9844f216",
};

const Q8_MMPROJ_FILE: Asset = Asset {
    remote: "mmproj-embeddinggemma-2-Q8_0.gguf",
    local: "mmproj-embeddinggemma-2-Q8_0.gguf",
    size: 554_821_056,
    digest: "0531309472a6bc6f4b146c3736eee7795ec9db1903c25490d3c937490cef6dd8",
};

const BF16_MMPROJ_FILE: Asset = Asset {
    remote: "mmproj-embeddinggemma-2-BF16.gguf",
    local: "mmproj-embeddinggemma-2-BF16.gguf",
    size: 982_074_816,
    digest: "cc8d7eb30a9984c5128d6b1ccdec7510bfce213dc92a840be0d20e2a62b26bcd",
};

/// Download size in bytes for the text backbone of `profile`.
#[must_use]
pub(crate) const fn core_total_for(profile: ModelProfile) -> u64 {
    profile.core_asset().size
}

/// Download size in bytes for the multimodal projector paired with `profile`.
#[must_use]
pub(crate) const fn media_total_for(profile: ModelProfile) -> u64 {
    profile.media_pack().asset().size
}

/// Combined download size for `profile`, optionally including the media projector.
#[must_use]
pub(crate) const fn total_for(profile: ModelProfile, include_media: bool) -> u64 {
    if include_media {
        core_total_for(profile) + media_total_for(profile)
    } else {
        core_total_for(profile)
    }
}

/// Chooses the active model profile at startup.
///
/// Respects an explicit saved choice in `configured`; otherwise prefers an
/// already-installed GGUF profile (`BalancedQ8`, then `CompactQ4`, then
/// `FullBf16`), defaulting fresh installs to [`ModelProfile::BalancedQ8`].
#[must_use]
pub(crate) fn resolve_profile(
    store: Option<&Path>,
    configured: Option<ModelProfile>,
) -> ModelProfile {
    if let Some(profile) = configured {
        return profile;
    }
    let Some(base) = store else {
        return ModelProfile::BalancedQ8;
    };
    for candidate in [
        ModelProfile::BalancedQ8,
        ModelProfile::CompactQ4,
        ModelProfile::FullBf16,
    ] {
        if status_for(base, candidate) != ModelStatus::Missing
            || partial_bytes_for(base, candidate).unwrap_or(0) > 0
        {
            return candidate;
        }
    }
    ModelProfile::BalancedQ8
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Progress {
    Download(u64),
    Verify,
}

/// Integrity status of a pinned local model pack or media projector module.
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

pub(super) fn model_file(base: &Path, profile: ModelProfile) -> PathBuf {
    model_dir(base, profile).join(profile.core_asset().local)
}

pub(super) fn media_dir(base: &Path, pack: MediaPack) -> PathBuf {
    base.join(pack.dir_name())
}

pub(super) fn media_file(base: &Path, profile: ModelProfile) -> PathBuf {
    let pack = profile.media_pack();
    media_dir(base, pack).join(pack.asset().local)
}

pub(super) fn target_dir(base: &Path, target: InstallTarget) -> PathBuf {
    match target {
        InstallTarget::Core(profile) => model_dir(base, profile),
        InstallTarget::Media(pack) => media_dir(base, pack),
    }
}

pub(crate) fn status_for(base: &Path, profile: ModelProfile) -> ModelStatus {
    let dir = model_dir(base, profile);
    check_dir_status(&dir, profile.core_assets())
}

pub(crate) fn media_status_for(base: &Path, profile: ModelProfile) -> ModelStatus {
    let pack = profile.media_pack();
    check_dir_status(&media_dir(base, pack), pack.assets())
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

pub(crate) fn media_installed_for(base: &Path, profile: ModelProfile) -> bool {
    installed_for(base, profile) && media_status_for(base, profile) == ModelStatus::Installed
}

pub(super) fn target_installed(base: &Path, target: InstallTarget) -> bool {
    match target {
        InstallTarget::Core(profile) => installed_for(base, profile),
        InstallTarget::Media(pack) => {
            check_dir_status(&media_dir(base, pack), pack.assets()) == ModelStatus::Installed
        }
    }
}

#[cfg(test)]
pub(super) fn create_sparse_installed_for(base: &Path, profile: ModelProfile) {
    let dir = model_dir(base, profile);
    fs::create_dir_all(&dir).expect("create test model directory");
    for asset in profile.core_assets() {
        let path = dir.join(asset.local);
        let file = File::create(path).expect("create sparse test model asset");
        file.set_len(asset.size)
            .expect("size sparse test model asset");
    }
}

#[cfg(test)]
pub(super) fn create_sparse_installed(base: &Path) {
    create_sparse_installed_for(base, ModelProfile::BalancedQ8);
}

#[cfg(test)]
pub(super) fn create_sparse_media_for(base: &Path, profile: ModelProfile) {
    let pack = profile.media_pack();
    let dir = media_dir(base, pack);
    fs::create_dir_all(&dir).expect("create test media projector directory");
    for asset in pack.assets() {
        let file = File::create(dir.join(asset.local)).expect("create sparse test media asset");
        file.set_len(asset.size)
            .expect("size sparse test media asset");
    }
}

fn stage_for(base: &Path, target: InstallTarget) -> PathBuf {
    match target {
        InstallTarget::Core(profile) => base.join(format!("{}.partial", profile.dir_name())),
        InstallTarget::Media(pack) => base.join(format!("{}.partial", pack.dir_name())),
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn open_lock(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn locked(base: &Path) -> Result<File> {
    fs::create_dir_all(base)?;
    let lock = open_lock(&base.join("install.lock"))?;
    lock.try_lock()
        .context("Another window is changing the search model")?;
    Ok(lock)
}

/// Bytes available for reuse when resuming an interrupted core download.
pub(crate) fn partial_bytes_for(base: &Path, profile: ModelProfile) -> Result<u64> {
    partial_bytes_target(base, InstallTarget::Core(profile))
}

/// Bytes available for reuse when resuming an interrupted media encoder download.
pub(crate) fn media_partial_bytes_for(base: &Path, profile: ModelProfile) -> Result<u64> {
    partial_bytes_target(base, InstallTarget::Media(profile.media_pack()))
}

fn partial_bytes_target(base: &Path, target: InstallTarget) -> Result<u64> {
    let dir = stage_for(base, target);
    let assets = match target {
        InstallTarget::Core(profile) => profile.core_assets(),
        InstallTarget::Media(pack) => pack.assets(),
    };
    let mut bytes = 0;
    for asset in assets {
        let path = dir.join(asset.local);
        let appended = part_path(&path);
        for file in [path, appended] {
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

pub(super) fn lease(base: &Path) -> Result<File> {
    fs::create_dir_all(base)?;
    let lock = open_lock(&base.join("use.lock"))?;
    lock.lock_shared()?;
    Ok(lock)
}

pub(crate) fn remove_model_for(base: &Path, profile: ModelProfile) -> Result<()> {
    let _lock = locked(base)?;
    let readers = open_lock(&base.join("use.lock"))?;
    readers
        .try_lock()
        .context("Close active content searches before removing the model")?;
    remove_path_atomically(
        &model_dir(base, profile),
        &base.join(format!("{}.removed", profile.dir_name())),
    )
}

pub(crate) fn remove_media_for(base: &Path, profile: ModelProfile) -> Result<()> {
    let _lock = locked(base)?;
    let readers = open_lock(&base.join("use.lock"))?;
    readers
        .try_lock()
        .context("Close active content searches before removing the media encoder")?;
    let pack = profile.media_pack();
    remove_path_atomically(
        &media_dir(base, pack),
        &base.join(format!("{}.removed", pack.dir_name())),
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

pub(crate) fn discard_media_for(base: &Path, profile: ModelProfile) -> Result<()> {
    let _lock = locked(base)?;
    let stage = stage_for(base, InstallTarget::Media(profile.media_pack()));
    if stage.exists() {
        fs::remove_dir_all(stage)?;
    }
    Ok(())
}

/// Downloads and verifies the core text model for `profile`, and when
/// `include_media` is set, also installs its paired `mmproj` media projector
/// with combined byte progress.
pub(super) fn install_for(
    base: &Path,
    profile: ModelProfile,
    include_media: bool,
    cancel: &AtomicBool,
    mut report: impl FnMut(Progress),
) -> Result<PathBuf> {
    let core_bytes = core_total_for(profile);
    let core_dir = shared::install(base, InstallTarget::Core(profile), cancel, &mut report)?;
    if include_media {
        shared::install(
            base,
            InstallTarget::Media(profile.media_pack()),
            cancel,
            |p| match p {
                Progress::Download(n) => report(Progress::Download(core_bytes + n)),
                Progress::Verify => report(Progress::Verify),
            },
        )?;
    }
    Ok(core_dir)
}

/// Verifies installed core model assets by SHA-256 without deleting on mismatch.
pub(crate) fn verify_model_for(
    base: &Path,
    profile: ModelProfile,
    cancel: &AtomicBool,
) -> Result<bool> {
    verify_installed_assets(&model_dir(base, profile), profile.core_assets(), cancel)
}

pub(crate) fn verify_media_for(
    base: &Path,
    profile: ModelProfile,
    cancel: &AtomicBool,
) -> Result<bool> {
    let pack = profile.media_pack();
    verify_installed_assets(&media_dir(base, pack), pack.assets(), cancel)
}

fn verify_installed_assets(dir: &Path, assets: &[Asset], cancel: &AtomicBool) -> Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    for asset in assets {
        let path = dir.join(asset.local);
        if !path.is_file() {
            return Ok(false);
        }
        if !matches_digest(&path, asset, cancel)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn repair_for(
    base: &Path,
    profile: ModelProfile,
    include_media: bool,
    cancel: &AtomicBool,
    mut report: impl FnMut(Progress),
) -> Result<PathBuf> {
    let core_bytes = core_total_for(profile);
    let core_dir = shared::install_with_force(
        base,
        InstallTarget::Core(profile),
        true,
        cancel,
        &mut report,
    )?;
    if include_media {
        shared::install_with_force(
            base,
            InstallTarget::Media(profile.media_pack()),
            true,
            cancel,
            |p| match p {
                Progress::Download(n) => report(Progress::Download(core_bytes + n)),
                Progress::Verify => report(Progress::Verify),
            },
        )?;
    }
    Ok(core_dir)
}

pub(super) fn repair_media(
    base: &Path,
    profile: ModelProfile,
    cancel: &AtomicBool,
    report: impl FnMut(Progress),
) -> Result<PathBuf> {
    shared::install_with_force(
        base,
        InstallTarget::Media(profile.media_pack()),
        true,
        cancel,
        report,
    )
}

/// Downloads and verifies only the multimodal media projector paired with `profile`.
pub(super) fn install_media(
    base: &Path,
    profile: ModelProfile,
    cancel: &AtomicBool,
    report: impl FnMut(Progress),
) -> Result<PathBuf> {
    shared::install(
        base,
        InstallTarget::Media(profile.media_pack()),
        cancel,
        report,
    )
}

fn install_target_files(
    base: &Path,
    target: InstallTarget,
    force: bool,
    cancel: &AtomicBool,
    mut report: impl FnMut(Progress),
) -> Result<PathBuf> {
    let dest = target_dir(base, target);
    if !force && target_installed(base, target) {
        return Ok(dest);
    }
    let _lock = locked(base)?;
    if !force && target_installed(base, target) {
        return Ok(dest);
    }

    let (base_url, revision, assets, total_bytes, damaged_name) = match target {
        InstallTarget::Core(profile) => (
            profile.base_url(),
            profile.revision(),
            profile.core_assets(),
            core_total_for(profile),
            format!("{}.damaged", profile.dir_name()),
        ),
        InstallTarget::Media(pack) => (
            GGML_BASE,
            GGML_REVISION,
            pack.assets(),
            pack.asset().size,
            format!("{}.damaged", pack.dir_name()),
        ),
    };

    let staging = stage_for(base, target);
    let url_for = |asset: &Asset| format!("{base_url}/{revision}/{}", asset.remote);
    install_assets_into(
        base,
        &staging,
        &dest,
        &base.join(damaged_name),
        assets,
        total_bytes.saturating_sub(partial_bytes_target(base, target)?),
        url_for,
        cancel,
        &mut report,
    )?;
    Ok(dest)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal staging helper shared by production install/repair and small-fixture tests"
)]
fn install_assets_into(
    base: &Path,
    staging: &Path,
    dest: &Path,
    damaged: &Path,
    assets: &[Asset],
    remaining_bytes: u64,
    url_for: impl Fn(&Asset) -> String,
    cancel: &AtomicBool,
    report: &mut impl FnMut(Progress),
) -> Result<()> {
    fs::create_dir_all(staging)?;
    let free = fs4::available_space(base)?;
    ensure!(
        free >= remaining_bytes,
        "Free another {} to download the model",
        explorer::format_size(remaining_bytes.saturating_sub(free))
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
            let url = url_for(asset);
            fetch(&agent, &url, asset, &path, cancel, |p| match p {
                Progress::Download(n) => report(Progress::Download(done + n)),
                Progress::Verify => report(p),
            })?;
        }
        done += asset.size;
    }

    publish_target(base, staging, dest, damaged)
}

fn publish_target(base: &Path, staging: &Path, dest: &Path, damaged: &Path) -> Result<()> {
    let _readers_lock = if dest.try_exists()? {
        super::actor::unload_store(base, None);
        let readers = open_lock(&base.join("use.lock"))?;
        readers
            .try_lock()
            .context("Stop searching and indexing before repairing the model")?;
        Some(readers)
    } else {
        None
    };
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
    let available = fs4::available_space(&partial)?;
    ensure!(
        available >= remaining,
        "Free another {} to resume",
        explorer::format_size(remaining.saturating_sub(available))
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

fn matches_digest(path: &Path, asset: &Asset, cancel: &AtomicBool) -> Result<bool> {
    let mut hash = Sha256::new();
    let mut input = File::open(path)?;
    let length = input.metadata()?.len();
    if length != asset.size {
        return Ok(false);
    }
    let mut buffer = vec![0; BLOCK];
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(hex::encode(hash.finalize()) == asset.digest)
}

fn verify(path: &Path, asset: &Asset, cancel: &AtomicBool) -> Result<()> {
    if !matches_digest(path, asset, cancel)? {
        fs::remove_file(path)?;
        bail!(
            "{} failed verification. Resume to download {} again.",
            asset.local,
            explorer::format_size(asset.size)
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
        assert!(!part_path(&dest).exists());
    }

    #[test]
    fn deletes_corrupt_partial_on_verification_failure() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join(TEST.local);
        let server = Server::start();
        server.route("/model", Reply::ok(b"xxxxxx"));
        let err = fetch(
            &download::agent(),
            &server.url("/model"),
            &TEST,
            &dest,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("failed verification"));
        assert!(!dest.exists());
        assert!(!part_path(&dest).exists());
    }

    #[test]
    fn q4_and_q8_share_q8_media_projector_and_bf16_has_its_own() {
        let dir = tempfile::tempdir().unwrap();
        create_sparse_installed_for(dir.path(), ModelProfile::BalancedQ8);
        create_sparse_installed_for(dir.path(), ModelProfile::CompactQ4);
        create_sparse_installed_for(dir.path(), ModelProfile::FullBf16);
        assert!(!media_installed_for(dir.path(), ModelProfile::BalancedQ8));
        assert!(!media_installed_for(dir.path(), ModelProfile::CompactQ4));

        create_sparse_media_for(dir.path(), ModelProfile::BalancedQ8);
        assert!(media_installed_for(dir.path(), ModelProfile::BalancedQ8));
        assert!(media_installed_for(dir.path(), ModelProfile::CompactQ4));
        assert!(!media_installed_for(dir.path(), ModelProfile::FullBf16));

        remove_media_for(dir.path(), ModelProfile::CompactQ4).unwrap();
        assert!(!media_installed_for(dir.path(), ModelProfile::BalancedQ8));
        assert!(installed_for(dir.path(), ModelProfile::BalancedQ8));
        assert!(installed_for(dir.path(), ModelProfile::CompactQ4));
    }

    #[test]
    fn detects_damaged_install_and_resolves_installed_profile() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_profile(Some(dir.path()), None),
            ModelProfile::BalancedQ8
        );
        create_sparse_installed_for(dir.path(), ModelProfile::CompactQ4);
        assert_eq!(
            resolve_profile(Some(dir.path()), None),
            ModelProfile::CompactQ4
        );
        assert_eq!(
            resolve_profile(Some(dir.path()), Some(ModelProfile::FullBf16)),
            ModelProfile::FullBf16
        );
        fs::write(
            model_file(dir.path(), ModelProfile::CompactQ4),
            b"truncated",
        )
        .unwrap();
        assert_eq!(
            status_for(dir.path(), ModelProfile::CompactQ4),
            ModelStatus::Damaged
        );
    }

    #[test]
    fn profiles_have_distinct_index_namespaces() {
        let namespaces: Vec<String> = ModelProfile::ALL
            .into_iter()
            .map(|p| p.index_namespace(256))
            .collect();
        assert_ne!(namespaces[0], namespaces[1]);
        assert_ne!(namespaces[1], namespaces[2]);
        assert_ne!(namespaces[0], namespaces[2]);
    }

    #[test]
    fn same_size_mutation_is_detected_and_repaired_while_cancelled_repair_preserves_pack() {
        let base = tempfile::tempdir().unwrap();
        let dest = base.path().join("fixture-pack");
        let staging = base.path().join("fixture-pack.partial");
        let damaged = base.path().join("fixture-pack.damaged");
        fs::create_dir_all(&dest).unwrap();
        let file = dest.join(TEST.local);
        fs::write(&file, b"abcdeX").unwrap();

        let assets = std::slice::from_ref(&TEST);
        assert_eq!(check_dir_status(&dest, assets), ModelStatus::Installed);
        assert!(!verify_installed_assets(&dest, assets, &AtomicBool::new(false)).unwrap());
        assert_eq!(fs::read(&file).unwrap(), b"abcdeX");

        let server = Server::start();
        server.route("/fixture.bin", Reply::ok(b"abcdef"));
        let cancelled = AtomicBool::new(true);
        let cancel_err = install_assets_into(
            base.path(),
            &staging,
            &dest,
            &damaged,
            assets,
            TEST.size,
            |_| server.url("/fixture.bin"),
            &cancelled,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(cancel_err.to_string().contains("Paused"));
        assert_eq!(fs::read(&file).unwrap(), b"abcdeX");

        let run = AtomicBool::new(false);
        install_assets_into(
            base.path(),
            &staging,
            &dest,
            &damaged,
            assets,
            TEST.size,
            |_| server.url("/fixture.bin"),
            &run,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"abcdef");
        assert!(verify_installed_assets(&dest, assets, &run).unwrap());
        assert!(!staging.exists());
    }
}
