//! Result types, media-kind predicate, and display sorting for hybrid search.
use explorer::{
    KindFilter, compare_names, is_audio_extension, is_image_extension, is_video_extension,
};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};

pub(super) const LIMIT: usize = 100;
const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// Modality of an indexed file or search hit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub(crate) enum MediaKind {
    #[default]
    Text = 0,
    Image = 1,
    Audio = 2,
    Video = 3,
}

impl MediaKind {
    pub(crate) fn from_ext(ext: &str) -> Self {
        if is_image_extension(ext) {
            Self::Image
        } else if is_audio_extension(ext) {
            Self::Audio
        } else if is_video_extension(ext) {
            Self::Video
        } else {
            Self::Text
        }
    }

    pub(crate) fn from_path(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        Self::from_ext(ext)
    }

    pub(super) fn from_db(media_kind: i64) -> anyhow::Result<Self> {
        Ok(match media_kind {
            0 => Self::Text,
            1 => Self::Image,
            2 => Self::Audio,
            3 => Self::Video,
            _ => anyhow::bail!("Damaged search index"),
        })
    }

    pub(crate) const fn matches_filter(self, filter: KindFilter) -> bool {
        match filter {
            KindFilter::All => true,
            KindFilter::Images => matches!(self, Self::Image),
            KindFilter::Audio => matches!(self, Self::Audio),
            KindFilter::Video => matches!(self, Self::Video),
            KindFilter::Text => matches!(self, Self::Text),
        }
    }

    pub(crate) const fn as_index(self) -> usize {
        self as usize
    }

    pub(crate) const fn plural(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "images",
            Self::Audio => "audio",
            Self::Video => "videos",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct KindCounts([usize; 4]);

impl KindCounts {
    pub(crate) const ALL: [MediaKind; 4] = [
        MediaKind::Text,
        MediaKind::Image,
        MediaKind::Audio,
        MediaKind::Video,
    ];

    pub(crate) const fn get(self, kind: MediaKind) -> usize {
        self.0[kind.as_index()]
    }

    pub(crate) fn add(&mut self, kind: MediaKind, count: usize) {
        let slot = &mut self.0[kind.as_index()];
        *slot = slot.saturating_add(count);
    }

    pub(crate) fn total(self) -> usize {
        self.0.iter().copied().fold(0usize, usize::saturating_add)
    }

    pub(crate) fn is_empty(self) -> bool {
        self.total() == 0
    }

    pub(crate) fn saturating_add(self, other: Self) -> Self {
        Self([
            self.0[0].saturating_add(other.0[0]),
            self.0[1].saturating_add(other.0[1]),
            self.0[2].saturating_add(other.0[2]),
            self.0[3].saturating_add(other.0[3]),
        ])
    }

    pub(crate) fn saturating_sub(self, other: Self) -> Self {
        Self([
            self.0[0].saturating_sub(other.0[0]),
            self.0[1].saturating_sub(other.0[1]),
            self.0[2].saturating_sub(other.0[2]),
            self.0[3].saturating_sub(other.0[3]),
        ])
    }

    pub(crate) fn single_kind(self) -> Option<MediaKind> {
        let mut found = None;
        for kind in Self::ALL {
            if self.get(kind) > 0 {
                if found.is_some() {
                    return None;
                }
                found = Some(kind);
            }
        }
        found
    }
}

/// Matched millisecond range inside a windowed audio or video recording.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SegmentSpan {
    pub start_ms: u64,
    pub end_ms: u64,
}

/// One scored sub-file segment (audio/video window or text passage) for Stage
/// relevance sparklines (`STR-64`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SemanticSpan {
    /// Normalized start position along the file (`0.0..=1.0`).
    pub start_frac: f32,
    /// Normalized end position along the file (`0.0..=1.0`).
    pub end_frac: f32,
    /// Raw cosine similarity against the active query vector.
    pub score: f32,
    /// Visual relevance intensity (`0.0..=1.0`), normalized relative to file peak.
    pub intensity: f32,
    /// Window start timestamp for Audio/Video files (`None` for text passages).
    pub start_ms: Option<u64>,
    /// Approximate UTF-8 byte offset for Text passages (`None` for Audio/Video).
    pub byte_offset: Option<usize>,
}

/// Sub-file semantic relevance profile attached to an opened Stage Search hit.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SemanticHeatmap {
    pub path: PathBuf,
    pub spans: Vec<SemanticSpan>,
    pub peak_index: usize,
}

/// Retrieval signal blend used by hybrid search.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    /// Fuse filename/path, full-text FTS5, and semantic embeddings (default).
    #[default]
    Hybrid,
    /// Pure semantic/visual/audio vector recall (no filename/FTS noise).
    Semantic,
    /// Fast exact lexical search (filenames + full-text FTS5/tags only).
    Exact,
}

impl SearchMode {
    pub(crate) const ALL: [Self; 3] = [Self::Hybrid, Self::Semantic, Self::Exact];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Hybrid => "Hybrid",
            Self::Semantic => "Semantic",
            Self::Exact => "Exact",
        }
    }

    pub(crate) const fn menu_label(self) -> &'static str {
        match self {
            Self::Hybrid => "Hybrid (Names + Text + AI)",
            Self::Semantic => "Semantic (AI meaning only)",
            Self::Exact => "Exact (Names & text only)",
        }
    }

    pub(crate) const fn includes_lexical(self) -> bool {
        !matches!(self, Self::Semantic)
    }

    pub(crate) const fn includes_semantic(self) -> bool {
        !matches!(self, Self::Exact)
    }
}

/// Minimum cosine similarity threshold for semantic and visual search.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sensitivity {
    /// Broader recall for exploratory conceptual search.
    Broad,
    /// Balanced recall and precision (default).
    #[default]
    Balanced,
    /// Tighter cosine threshold for close matches only.
    Strict,
}

impl Sensitivity {
    pub(crate) const ALL: [Self; 3] = [Self::Broad, Self::Balanced, Self::Strict];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Broad => "Broad",
            Self::Balanced => "Balanced",
            Self::Strict => "Strict",
        }
    }

    pub(crate) const fn semantic_min_score(self) -> f32 {
        match self {
            Self::Broad => 0.15,
            Self::Balanced => 0.20,
            Self::Strict => 0.30,
        }
    }

    pub(crate) const fn similar_min_score(self) -> f32 {
        match self {
            Self::Broad => 0.10,
            Self::Balanced => 0.15,
            Self::Strict => 0.25,
        }
    }
}

/// File-size bucket filter applied to search hits.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum SizeFilter {
    #[default]
    Any,
    Under1Mb,
    Between1And50Mb,
    Over50Mb,
}

impl SizeFilter {
    pub(crate) const ALL: [Self; 4] = [
        Self::Any,
        Self::Under1Mb,
        Self::Between1And50Mb,
        Self::Over50Mb,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Any => "Any size",
            Self::Under1Mb => "< 1 MB",
            Self::Between1And50Mb => "1–50 MB",
            Self::Over50Mb => "> 50 MB",
        }
    }

    pub(crate) const fn matches(self, bytes: u64) -> bool {
        const MB: u64 = 1024 * 1024;
        match self {
            Self::Any => true,
            Self::Under1Mb => bytes < MB,
            Self::Between1And50Mb => bytes >= MB && bytes <= 50 * MB,
            Self::Over50Mb => bytes > 50 * MB,
        }
    }
}

/// Recency window filter applied against file modification timestamps.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ModifiedFilter {
    #[default]
    Any,
    Day,
    Week,
    Month,
    Year,
}

impl ModifiedFilter {
    pub(crate) const ALL: [Self; 5] = [Self::Any, Self::Day, Self::Week, Self::Month, Self::Year];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Any => "Any time",
            Self::Day => "Past 24 hours",
            Self::Week => "Past 7 days",
            Self::Month => "Past 30 days",
            Self::Year => "Past year",
        }
    }

    pub(crate) fn matches(self, modified_ns: i64, now_ns: i64) -> bool {
        let days = match self {
            Self::Any => return true,
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 30,
            Self::Year => 365,
        };
        if modified_ns <= 0 {
            return false;
        }
        let cutoff = now_ns.saturating_sub(days * NANOS_PER_DAY);
        modified_ns >= cutoff
    }
}

/// Maximum number of ranked hits returned for a query.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ResultLimit {
    Top50,
    #[default]
    Top100,
    Top250,
}

impl ResultLimit {
    pub(crate) const ALL: [Self; 3] = [Self::Top50, Self::Top100, Self::Top250];

    pub(crate) const fn count(self) -> usize {
        match self {
            Self::Top50 => 50,
            Self::Top100 => LIMIT,
            Self::Top250 => 250,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Top50 => "50 results",
            Self::Top100 => "100 results",
            Self::Top250 => "250 results",
        }
    }
}

/// User-selectable search mode, sensitivity, and metadata filters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SearchOptions {
    pub mode: SearchMode,
    pub sensitivity: Sensitivity,
    pub size: SizeFilter,
    pub modified: ModifiedFilter,
    pub limit: ResultLimit,
}

impl SearchOptions {
    pub(crate) fn is_default(self) -> bool {
        self == Self::default()
    }

    pub(crate) fn filter_count(self) -> usize {
        usize::from(self.size != SizeFilter::Any)
            + usize::from(self.modified != ModifiedFilter::Any)
            + usize::from(self.limit != ResultLimit::Top100)
    }

    pub(crate) fn has_metadata_filters(self) -> bool {
        self.size != SizeFilter::Any || self.modified != ModifiedFilter::Any
    }

    pub(crate) fn matches_metadata(self, size: u64, modified_ns: i64, now_ns: i64) -> bool {
        self.size.matches(size) && self.modified.matches(modified_ns, now_ns)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FileFilter {
    kind: KindFilter,
    options: SearchOptions,
    now_ns: i64,
}

impl FileFilter {
    pub(crate) fn new(kind: KindFilter, options: SearchOptions) -> Self {
        Self {
            kind,
            options,
            now_ns: unix_now_ns(),
        }
    }

    pub(crate) const fn admits_kind(self, kind: MediaKind) -> bool {
        kind.matches_filter(self.kind)
    }

    pub(crate) fn admits_every_file(self) -> bool {
        self.kind == KindFilter::All && !self.reads_metadata()
    }

    pub(crate) fn reads_metadata(self) -> bool {
        self.options.has_metadata_filters()
    }

    pub(crate) fn admits(self, kind: MediaKind, size: u64, modified_ns: i64) -> bool {
        self.admits_kind(kind)
            && self
                .options
                .matches_metadata(size, modified_ns, self.now_ns)
    }
}

impl From<KindFilter> for FileFilter {
    fn from(kind: KindFilter) -> Self {
        Self::new(kind, SearchOptions::default())
    }
}

pub(crate) fn unix_now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

/// Steering polarity for one semantic seed term in Stage Search.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum SeedPolarity {
    /// Pull results toward this seed (`+`).
    #[default]
    Positive,
    /// Push results away from this seed (`−`).
    Negative,
}

impl SeedPolarity {
    /// Flips `Positive` to `Negative` and vice versa.
    #[must_use]
    pub(crate) const fn toggle(self) -> Self {
        match self {
            Self::Positive => Self::Negative,
            Self::Negative => Self::Positive,
        }
    }
}

/// Source target of a semantic seed: either a file on disk or a pasted
/// clipboard image held in memory.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) enum SeedTarget {
    File(PathBuf),
    ClipboardImage {
        id: u64,
        label: String,
        bytes: Arc<Vec<u8>>,
    },
    AudioSlice {
        id: u64,
        label: String,
        pcm_16k: Arc<Vec<i16>>,
    },
}

impl SeedTarget {
    pub(crate) fn file_path(&self) -> Option<&Path> {
        match self {
            Self::File(path) => Some(path.as_path()),
            Self::ClipboardImage { .. } | Self::AudioSlice { .. } => None,
        }
    }

    pub(crate) fn display_name(&self) -> String {
        match self {
            Self::File(path) => path
                .file_name()
                .and_then(|s| s.to_str())
                .map_or_else(|| path.to_string_lossy().into_owned(), str::to_owned),
            Self::ClipboardImage { label, .. } | Self::AudioSlice { label, .. } => label.clone(),
        }
    }

    pub(crate) fn requires_media_encoder(&self) -> bool {
        match self {
            Self::File(path) => MediaKind::from_path(path) != MediaKind::Text,
            Self::ClipboardImage { .. } | Self::AudioSlice { .. } => true,
        }
    }
}

/// One positive (`+`) or negative (`−`) semantic steering seed in a [`Query`].
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) struct SeedTerm {
    pub target: SeedTarget,
    pub polarity: SeedPolarity,
}

impl SeedTerm {
    pub(crate) const fn positive_file(path: PathBuf) -> Self {
        Self {
            target: SeedTarget::File(path),
            polarity: SeedPolarity::Positive,
        }
    }

    pub(crate) const fn file(path: PathBuf, polarity: SeedPolarity) -> Self {
        Self {
            target: SeedTarget::File(path),
            polarity,
        }
    }

    pub(crate) fn clipboard_image(bytes: Vec<u8>) -> Self {
        Self::image_crop("Clipboard image".into(), bytes)
    }

    pub(crate) fn image_crop(label: String, bytes: Vec<u8>) -> Self {
        let digest = Sha256::digest(&bytes);
        let id = u64::from_le_bytes([
            digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
        ]);
        Self {
            target: SeedTarget::ClipboardImage {
                id,
                label,
                bytes: Arc::new(bytes),
            },
            polarity: SeedPolarity::Positive,
        }
    }

    pub(crate) fn audio_slice(label: String, pcm_16k: Vec<i16>) -> Self {
        let mut hasher = Sha256::new();
        for &s in &pcm_16k {
            hasher.update(s.to_le_bytes());
        }
        let digest = hasher.finalize();
        let id = u64::from_le_bytes([
            digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
        ]);
        Self {
            target: SeedTarget::AudioSlice {
                id,
                label,
                pcm_16k: Arc::new(pcm_16k),
            },
            polarity: SeedPolarity::Positive,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Query {
    pub text: String,
    pub kind: KindFilter,
    /// Ordered positive (`+`) and negative (`−`) example seeds for cross-modal
    /// "Find Similar" and vector-algebra steering.
    pub seeds: Vec<SeedTerm>,
    /// Match mode, semantic threshold, metadata filters, and result cap.
    pub options: SearchOptions,
}

impl Query {
    pub(crate) fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.seeds.is_empty()
    }

    pub(crate) fn has_seeds(&self) -> bool {
        !self.seeds.is_empty()
    }

    pub(crate) fn excluded_paths(&self) -> Vec<PathBuf> {
        self.seeds
            .iter()
            .filter_map(|s| s.target.file_path().map(Path::to_path_buf))
            .collect()
    }
}

/// Which retrieval signals contributed to a hybrid search hit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MatchProvenance {
    pub filename: bool,
    pub lexical: bool,
    pub semantic: bool,
    /// Peak semantic/visual/audio cosine similarity scaled to `0..=100`.
    pub score_pct: Option<u8>,
}

/// Matched text passage and exact location for snippet display and jump-to-match.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Snippet {
    pub text: String,
    /// 1-based line number of the first match in the document.
    pub line: usize,
    /// UTF-8 byte offset of the first match in the document.
    pub byte_offset: usize,
    /// Byte length of the matched span.
    pub match_len: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct Hit {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub size: u64,
    pub modified: i64,
    pub provenance: MatchProvenance,
    pub snippet: Option<Snippet>,
    pub span: Option<SegmentSpan>,
}

impl Hit {
    pub(crate) const fn is_image(&self) -> bool {
        matches!(self.kind, MediaKind::Image)
    }

    pub(crate) const fn is_audio(&self) -> bool {
        matches!(self.kind, MediaKind::Audio)
    }

    pub(crate) const fn is_video(&self) -> bool {
        matches!(self.kind, MediaKind::Video)
    }
}

fn name(path: &Path) -> &str {
    path.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Order {
    #[default]
    Relevance,
    Name,
    NameDescending,
    Newest,
    Largest,
}

impl Order {
    pub(crate) const ALL: [Self; 5] = [
        Self::Relevance,
        Self::Name,
        Self::NameDescending,
        Self::Newest,
        Self::Largest,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Relevance => "Relevance",
            Self::Name => "Name A–Z",
            Self::NameDescending => "Name Z–A",
            Self::Newest => "Newest first",
            Self::Largest => "Largest first",
        }
    }

    pub(crate) fn sorted(self, ranked: &[Hit]) -> Vec<Hit> {
        let mut order: Vec<_> = ranked.iter().collect();
        if self != Self::Relevance {
            order.sort_by(|a, b| {
                let by_name = || {
                    compare_names(name(&a.path), name(&b.path)).then_with(|| a.path.cmp(&b.path))
                };
                match self {
                    Self::Relevance => Ordering::Equal,
                    Self::Name => by_name(),
                    Self::NameDescending => by_name().reverse(),
                    Self::Newest => b.modified.cmp(&a.modified).then_with(by_name),
                    Self::Largest => b.size.cmp(&a.size).then_with(by_name),
                }
            });
        }
        order.into_iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{Entry, encoder, hybrid};

    #[test]
    fn kind_is_applied_before_the_match_limit_and_metadata_sorts_the_matches() {
        let mut entries = Vec::new();
        for i in 0..LIMIT + 5 {
            entries.push(entry(format!("image-{i}.png"), 1.0, 0, 0));
        }
        entries.extend([
            entry("z/file10.md".into(), 0.3, 1, 5),
            entry("a/file2.md".into(), 0.2, 9, 2),
        ]);
        let query_vec = vec![1.0; encoder::WIDTH];
        let hits = hybrid::rank_semantic(&entries, &query_vec, KindFilter::Text, LIMIT);
        let z = PathBuf::from("z/file10.md");
        let a = PathBuf::from("a/file2.md");
        let paths = |order: Order| {
            order
                .sorted(&hits)
                .into_iter()
                .map(|hit| hit.path)
                .collect::<Vec<_>>()
        };
        assert_eq!(paths(Order::Relevance), [z.clone(), a.clone()]);
        assert_eq!(paths(Order::Name), [a.clone(), z.clone()]);
        assert_eq!(paths(Order::NameDescending), [z.clone(), a.clone()]);
        assert_eq!(paths(Order::Largest), [a.clone(), z.clone()]);
        assert_eq!(paths(Order::Newest), [z, a]);
        let image_hits = hybrid::rank_semantic(&entries, &query_vec, KindFilter::Images, LIMIT);
        assert_eq!(image_hits.len(), LIMIT);
    }

    fn entry(path: String, score: f32, size: u64, modified: i64) -> Entry {
        let kind = MediaKind::from_path(Path::new(&path));
        Entry {
            hit: Hit {
                kind,
                path: path.into(),
                size,
                modified,
                provenance: MatchProvenance::default(),
                snippet: None,
                span: None,
            },
            vectors: vec![half::f16::from_f32(score); encoder::WIDTH],
            spans: Vec::new(),
        }
    }

    #[test]
    fn search_options_size_modified_and_sensitivity_filters_match_expected_ranges() {
        let mut opts = SearchOptions::default();
        assert!(opts.is_default());
        assert_eq!(opts.filter_count(), 0);
        assert!(!opts.has_metadata_filters());

        opts.size = SizeFilter::Under1Mb;
        opts.modified = ModifiedFilter::Week;
        opts.limit = ResultLimit::Top250;
        assert!(!opts.is_default());
        assert_eq!(opts.filter_count(), 3);
        assert!(opts.has_metadata_filters());

        assert!(SizeFilter::Under1Mb.matches(500_000));
        assert!(!SizeFilter::Under1Mb.matches(2 * 1024 * 1024));
        assert!(SizeFilter::Between1And50Mb.matches(5 * 1024 * 1024));
        assert!(SizeFilter::Over50Mb.matches(60 * 1024 * 1024));

        let now = 2_000_000_000 * 1_000_000_000_i64;
        let two_days_ago = now - 2 * NANOS_PER_DAY;
        let ten_days_ago = now - 10 * NANOS_PER_DAY;
        assert!(ModifiedFilter::Week.matches(two_days_ago, now));
        assert!(!ModifiedFilter::Week.matches(ten_days_ago, now));
        assert!(!ModifiedFilter::Week.matches(0, now));
        assert!(ModifiedFilter::Any.matches(0, now));

        assert!(
            Sensitivity::Broad.semantic_min_score() < Sensitivity::Balanced.semantic_min_score()
        );
        assert!(
            Sensitivity::Balanced.semantic_min_score() < Sensitivity::Strict.semantic_min_score()
        );
        assert!(SearchMode::Hybrid.includes_lexical() && SearchMode::Hybrid.includes_semantic());
        assert!(SearchMode::Exact.includes_lexical() && !SearchMode::Exact.includes_semantic());
        assert!(
            !SearchMode::Semantic.includes_lexical() && SearchMode::Semantic.includes_semantic()
        );
        assert_eq!(ResultLimit::Top50.count(), 50);
        assert_eq!(ResultLimit::Top100.count(), 100);
        assert_eq!(ResultLimit::Top250.count(), 250);
    }
}
