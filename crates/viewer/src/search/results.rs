//! Result types, media-kind predicate, and display sorting for hybrid search.
use explorer::{
    KindFilter, compare_names, is_audio_extension, is_image_extension, is_video_extension,
};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

pub(super) const LIMIT: usize = 100;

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

    pub(crate) fn from_db(media_kind: Option<i64>, image: Option<bool>, path: &Path) -> Self {
        match media_kind {
            Some(0) => Self::Text,
            Some(1) => Self::Image,
            Some(2) => Self::Audio,
            Some(3) => Self::Video,
            _ => match image {
                Some(true) => Self::Image,
                Some(false) => match Self::from_path(path) {
                    Self::Audio => Self::Audio,
                    Self::Video => Self::Video,
                    Self::Image | Self::Text => Self::Text,
                },
                None => Self::from_path(path),
            },
        }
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
}

/// Matched millisecond range inside a windowed audio or video recording.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SegmentSpan {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Query {
    pub text: String,
    pub kind: KindFilter,
    /// Optional example file path for cross-modal "Find Similar" search.
    pub seed: Option<PathBuf>,
}

impl Query {
    pub(crate) fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.seed.is_none()
    }
}

/// Which retrieval signals contributed to a hybrid search hit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MatchProvenance {
    pub filename: bool,
    pub lexical: bool,
    pub semantic: bool,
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
}
