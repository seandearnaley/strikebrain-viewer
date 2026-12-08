//! Rank within the requested media kind, then order the best matches for display.
use anyhow::Result;
use explorer::{KindFilter, compare_names};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use super::{Entry, encoder};

pub(super) const LIMIT: usize = 100;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Query {
    pub text: String,
    pub kind: KindFilter,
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
    pub image: bool,
    pub size: u64,
    pub modified: i64,
    pub provenance: MatchProvenance,
    pub snippet: Option<Snippet>,
}

pub(super) fn matches_kind(kind: KindFilter, image: bool) -> bool {
    kind == KindFilter::All || (kind == KindFilter::Images) == image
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

pub(super) struct Ranking {
    pub query: Query,
    vector: Vec<f32>,
    top: Vec<(f32, usize)>,
}

impl Ranking {
    pub(super) fn new(query: Query, encoder: &mut encoder::Encoder) -> Result<Self> {
        let vector = encoder.query(&query.text)?;
        Ok(Self {
            query,
            vector,
            top: Vec::new(),
        })
    }
    pub(super) fn update(
        &mut self,
        query: Query,
        encoder: &mut encoder::Encoder,
        entries: &[Entry],
    ) -> Result<()> {
        if query.text != self.query.text {
            self.vector = encoder.query(&query.text)?;
        }
        self.query = query;
        self.rebuild(entries);
        Ok(())
    }
    pub(super) fn rebuild(&mut self, entries: &[Entry]) {
        self.top.clear();
        for (i, entry) in entries.iter().enumerate() {
            self.add(i, entry);
        }
    }
    pub(super) fn add(&mut self, i: usize, entry: &Entry) {
        if !matches_kind(self.query.kind, entry.hit.image) {
            return;
        }
        let score = super::hybrid::max_cosine(&entry.vectors, &self.vector);
        if score < super::hybrid::MIN_SEMANTIC_SCORE || !score.is_finite() {
            return;
        }
        let pos = self.top.partition_point(|(other, _)| *other >= score);
        if pos < LIMIT {
            self.top.insert(pos, (score, i));
            self.top.truncate(LIMIT);
        }
    }
    pub(super) fn hits(&self, entries: &[Entry]) -> Vec<Hit> {
        self.top
            .iter()
            .map(|(_, i)| {
                let mut hit = entries[*i].hit.clone();
                hit.provenance.semantic = true;
                hit
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let mut ranking = Ranking {
            query: Query {
                text: "sea".into(),
                kind: KindFilter::Text,
            },
            vector: vec![1.0; encoder::WIDTH],
            top: Vec::new(),
        };
        ranking.rebuild(&entries);
        let hits = ranking.hits(&entries);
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
        ranking.query.kind = KindFilter::Images;
        ranking.rebuild(&entries);
        assert_eq!(ranking.hits(&entries).len(), LIMIT);
    }

    fn entry(path: String, score: f32, size: u64, modified: i64) -> Entry {
        Entry {
            hit: Hit {
                image: Path::new(&path)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("png")),
                path: path.into(),
                size,
                modified,
                provenance: MatchProvenance::default(),
                snippet: None,
            },
            vectors: vec![score; encoder::WIDTH],
        }
    }
}
