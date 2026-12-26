//! Runtime-agnostic multimodal embedding backend abstraction for
//! `EmbeddingGemma` 2, backed by the bundled `llama.cpp` server (`llama`).

pub(super) mod llama;
pub(crate) use llama::encode_bmp_for_budget;

use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use image::RgbImage;

use super::diagnostics::Journal;
use super::pack::{SearchSettings, VisionDetail};

/// Output Matryoshka vector width (256d L2-normalized).
pub(crate) const WIDTH: usize = 256;

/// Actual execution device selected by a loaded [`SearchBackend`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComputeDevice {
    Gpu,
    Cpu,
}

/// Runtime capabilities reported by a loaded [`SearchBackend`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackendCapabilities {
    pub device: ComputeDevice,
    pub vision_detail: VisionDetail,
    pub vision: bool,
    pub audio: bool,
    /// Preferred number of text passages submitted per background actor batch.
    pub text_batch_size: usize,
    /// Preferred number of images submitted per background actor batch.
    pub image_batch_size: usize,
    /// Preferred number of audio windows submitted per background actor batch.
    pub audio_batch_size: usize,
}

/// Unified batch-native multimodal embedding interface.
pub(crate) trait SearchBackend: Send + 'static {
    /// Static and active-modality capabilities of this backend instance.
    fn capabilities(&self) -> BackendCapabilities;

    /// Encodes a user search query with `EmbeddingGemma` 2's query prompt prefix.
    fn encode_query(&mut self, query: &str) -> Result<Vec<f32>>;

    /// Encodes a batch of already-formatted titled document passages.
    fn encode_text_batch(
        &mut self,
        formatted_passages: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>>;

    /// Encodes a batch of oriented RGB8 images using at most `max_soft_tokens`
    /// vision soft tokens per image.
    fn encode_image_batch(
        &mut self,
        images: &[&RgbImage],
        max_soft_tokens: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>>;

    /// Encodes one oriented RGB8 image using at most `max_soft_tokens`.
    #[cfg(test)]
    fn encode_image(
        &mut self,
        rgb: &RgbImage,
        max_soft_tokens: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<f32>> {
        self.encode_image_batch(&[rgb], max_soft_tokens, cancel)?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("Missing image embedding"))
    }

    /// Encodes a batch of 16 kHz mono float32 audio clips (<= 30 s each).
    fn encode_audio_batch(
        &mut self,
        clips_16k_mono: &[&[f32]],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>>;

    /// Encodes one 16 kHz mono float32 audio clip (<= 30 s).
    #[cfg(test)]
    fn encode_audio(&mut self, pcm_16k_mono: &[f32], cancel: &AtomicBool) -> Result<Vec<f32>> {
        self.encode_audio_batch(&[pcm_16k_mono], cancel)?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("Missing audio embedding"))
    }

    /// OS process ID of an external worker holding loaded weights, when any.
    #[cfg(test)]
    fn worker_pid(&self) -> Option<u32> {
        None
    }
}

/// Loads the unified `llama.cpp` [`SearchBackend`] for `settings` from `store`.
pub(super) fn load_backend(
    store: &Path,
    settings: SearchSettings,
) -> Result<Box<dyn SearchBackend>> {
    Journal::run(
        store,
        "model_load",
        None,
        &AtomicBool::new(false),
        |log| -> Result<Box<dyn SearchBackend>> {
            Ok(Box::new(llama::LlamaBackend::load(store, settings, log)?))
        },
    )
}

pub(super) fn encode_query_read_only(
    store: &Path,
    settings: SearchSettings,
    query: &str,
) -> Result<Vec<f32>> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let key_dir = std::env::temp_dir().join(format!(
        "strikebrain-viewer-cli-{}-{nonce:x}",
        std::process::id()
    ));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&key_dir)?;
    let result = (|| {
        let mut backend = llama::LlamaBackend::load_read_only(store, settings, key_dir.clone())?;
        backend.encode_query(query)
    })();
    let _removed = std::fs::remove_dir_all(&key_dir);
    result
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
