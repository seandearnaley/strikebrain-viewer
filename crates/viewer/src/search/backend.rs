//! Runtime-agnostic inference backend abstraction for `EmbeddingGemma` 2.
//!
//! Indexing and hybrid search talk exclusively to [`SearchBackend`], keeping
//! SQLite storage, orchestration, and UI code decoupled from any single ML
//! runtime (`ort` ONNX INT8 vs. `lattice-model-embeddinggemma2` BF16).

pub(super) mod lattice;
pub(super) mod onnx;

use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use image::RgbImage;

use super::pack::ModelProfile;

/// Output Matryoshka vector width (256d L2-normalized).
pub(crate) const WIDTH: usize = 256;

/// Runtime capabilities reported by a loaded [`SearchBackend`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackendCapabilities {
    pub profile: ModelProfile,
    pub revision: &'static str,
    pub embedding_dim: usize,
    pub text: bool,
    pub vision: bool,
    pub audio: bool,
    /// Preferred number of text passages submitted per background actor job.
    pub text_batch_size: usize,
}

/// Unified multimodal embedding interface implemented by each ML runtime.
pub(crate) trait SearchBackend: Send + 'static {
    /// Static and installed-modality capabilities of this backend instance.
    fn capabilities(&self) -> BackendCapabilities;

    /// Encodes a user search query with `EmbeddingGemma` 2's query prompt prefix.
    fn encode_query(&mut self, query: &str) -> Result<Vec<f32>>;

    /// Encodes a batch of already-formatted titled document passages.
    fn encode_text_batch(
        &mut self,
        formatted_passages: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>>;

    /// Encodes one oriented RGB8 image into a normalized [`WIDTH`]-dim vector.
    fn encode_image(&mut self, rgb: &RgbImage, cancel: &AtomicBool) -> Result<Vec<f32>>;

    /// Encodes a 16 kHz mono float32 audio clip (<= 30 s) into a normalized
    /// [`WIDTH`]-dim vector.
    fn encode_audio(&mut self, pcm_16k_mono: &[f32], cancel: &AtomicBool) -> Result<Vec<f32>>;
}

/// Loads the concrete [`SearchBackend`] for `profile` from `store`.
pub(super) fn load_backend(store: &Path, profile: ModelProfile) -> Result<Box<dyn SearchBackend>> {
    match profile {
        ModelProfile::CompactQ8 => Ok(Box::new(onnx::OnnxBackend::load(store)?)),
        ModelProfile::FullBf16 => Ok(Box::new(lattice::LatticeBackend::load(store)?)),
    }
}

/// Formats a search query with `EmbeddingGemma` 2's retrieval query prompt.
pub(super) fn format_query(query: &str) -> String {
    format!("task: search result | query: {query}")
}

/// Truncates a full 768-dim `EmbeddingGemma` 2 vector to `dim` leading Matryoshka
/// dimensions and L2-normalizes it.
pub(super) fn truncate_and_normalize(vector: &[f32], dim: usize) -> Result<Vec<f32>> {
    anyhow::ensure!(
        vector.len() >= dim,
        "Embedding dimension {} is smaller than requested width {dim}",
        vector.len()
    );
    let slice = &vector[..dim];
    let norm_sq: f32 = slice.iter().map(|&v| v * v).sum();
    let norm = norm_sq.sqrt();
    anyhow::ensure!(
        norm.is_finite() && norm > 0.0,
        "Model produced non-finite or zero-norm embedding"
    );
    Ok(slice.iter().map(|&v| v / norm).collect())
}
