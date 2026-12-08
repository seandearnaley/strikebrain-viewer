//! Full BF16 `EmbeddingGemma` 2 backend powered by `lattice-model-embeddinggemma2`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, bail, ensure};
use image::RgbImage;
use lattice_model_embeddinggemma2::EmbeddingGemma2Model;
use lattice_model_embeddinggemma2::image::EmbeddingGemma2Rgb8Image;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use lattice_model_embeddinggemma2::metal::MetalEmbeddingGemma2State;
use lattice_model_embeddinggemma2::model::EmbeddingGemma2Part;

use super::{BackendCapabilities, SearchBackend, WIDTH, format_query};
use crate::search::pack::{self, ModelProfile};

pub(crate) struct LatticeBackend {
    model: EmbeddingGemma2Model,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    metal: MetalEmbeddingGemma2State,
}

impl LatticeBackend {
    pub(crate) fn load(store: &Path) -> Result<Self> {
        let dir = pack::model_dir(store, ModelProfile::FullBf16);
        let model = EmbeddingGemma2Model::from_model_dir(&dir)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let metal = MetalEmbeddingGemma2State::new(&model)?;
        Ok(Self {
            model,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            metal,
        })
    }

    fn encode_formatted_single(&mut self, formatted: &str) -> Result<Vec<f32>> {
        let ids = self.model.tokenize(formatted)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let vectors = self
            .model
            .encode_ids_at_widths_metal(&mut self.metal, &ids, &[WIDTH])?;
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let vectors = self.model.encode_ids_at_widths(&ids, &[WIDTH])?;
        vectors.into_iter().next().context("Missing text embedding")
    }
}

impl SearchBackend for LatticeBackend {
    fn capabilities(&self) -> BackendCapabilities {
        // Metal runs one sequence per forward pass, so single-passage jobs keep
        // interactive query preemption under one GPU dispatch.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let text_batch_size = 1;
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let text_batch_size = 4;

        BackendCapabilities {
            profile: ModelProfile::FullBf16,
            revision: ModelProfile::FullBf16.revision(),
            embedding_dim: WIDTH,
            text: true,
            vision: true,
            audio: false,
            text_batch_size,
        }
    }

    fn encode_query(&mut self, query: &str) -> Result<Vec<f32>> {
        self.encode_formatted_single(&format_query(query))
    }

    fn encode_text_batch(
        &mut self,
        formatted_passages: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>> {
        if formatted_passages.is_empty() {
            return Ok(Vec::new());
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let mut out = Vec::with_capacity(formatted_passages.len());
            for formatted in formatted_passages {
                ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                out.push(self.encode_formatted_single(formatted)?);
            }
            Ok(out)
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            if formatted_passages.len() == 1 {
                return Ok(vec![self.encode_formatted_single(&formatted_passages[0])?]);
            }
            let mut batch = Vec::with_capacity(formatted_passages.len());
            for formatted in formatted_passages {
                ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                batch.push(self.model.tokenize(formatted)?);
            }
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            Ok(self.model.encode_ids_batch(&batch, WIDTH)?)
        }
    }

    fn encode_image(&mut self, rgb: &RgbImage, cancel: &AtomicBool) -> Result<Vec<f32>> {
        let part = EmbeddingGemma2Part::Image(EmbeddingGemma2Rgb8Image::new(
            rgb.width() as usize,
            rgb.height() as usize,
            rgb.as_raw().clone(),
        )?);
        let mut cancelled = || cancel.load(Ordering::Relaxed);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let (encoded, _) = self.model.encode_parts_at_widths_metal(
            &mut self.metal,
            &[part],
            &[WIDTH],
            &mut cancelled,
        )?;
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let encoded = self
            .model
            .encode_parts_at_widths(&[part], &[WIDTH], &mut cancelled)?;
        encoded
            .embeddings
            .into_iter()
            .next()
            .context("Missing image embedding")
    }

    fn encode_audio(&mut self, _pcm_16k_mono: &[f32], _cancel: &AtomicBool) -> Result<Vec<f32>> {
        bail!("Full (BF16) model does not support audio; switch to Compact (Q8) in Index Settings");
    }
}
