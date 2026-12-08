//! The encoder only accepts local files. Its output is normalized by the
//! vendor at the requested Matryoshka width.
use std::io::{BufReader, Read as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, ensure};
use image::{DynamicImage, ImageDecoder as _, ImageReader};
use lattice_model_embeddinggemma2::EmbeddingGemma2Model;
use lattice_model_embeddinggemma2::image::EmbeddingGemma2Rgb8Image;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use lattice_model_embeddinggemma2::metal::MetalEmbeddingGemma2State;
use lattice_model_embeddinggemma2::model::{EmbeddingGemma2Part, EmbeddingGemma2Task};

use crate::stage::load::{IMAGE_LIMIT, TEXT_LIMIT};

pub(super) const WIDTH: usize = 256;

/// Output of encoding one local file: normalized vectors plus the extracted
/// UTF-8 document text (for text files) so FTS5 indexes it in the same pass.
pub(super) struct EncodedFile {
    pub vectors: Vec<f32>,
    pub text: Option<String>,
}

impl EncodedFile {
    pub(super) const fn vectors_only(vectors: Vec<f32>) -> Self {
        Self {
            vectors,
            text: None,
        }
    }
}

pub(super) struct Encoder {
    model: EmbeddingGemma2Model,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    metal: MetalEmbeddingGemma2State,
}

impl Encoder {
    pub(super) fn load(dir: &Path) -> Result<Self> {
        let model = EmbeddingGemma2Model::from_model_dir(dir)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let metal = MetalEmbeddingGemma2State::new(&model)?;
        Ok(Self {
            model,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            metal,
        })
    }

    fn text(&mut self, text: &str, task: EmbeddingGemma2Task) -> Result<Vec<f32>> {
        let ids = self.model.tokenize(&task.format(text))?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let vectors = self
            .model
            .encode_ids_at_widths_metal(&mut self.metal, &ids, &[WIDTH])?;
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let vectors = self.model.encode_ids_at_widths(&ids, &[WIDTH])?;
        vectors.into_iter().next().context("Missing text embedding")
    }

    pub(super) fn query(&mut self, text: &str) -> Result<Vec<f32>> {
        self.text(text, EmbeddingGemma2Task::Query)
    }

    fn encode_image(&mut self, file: std::fs::File, cancel: &AtomicBool) -> Result<EncodedFile> {
        ensure!(
            file.metadata()?.len() <= IMAGE_LIMIT,
            "Image exceeds the viewer's size limit"
        );
        let mut decoder = ImageReader::new(BufReader::new(file))
            .with_guessed_format()?
            .into_decoder()?;
        let orientation = decoder.orientation()?;
        let mut image = DynamicImage::from_decoder(decoder)?;
        image.apply_orientation(orientation);
        let rgb = image.into_rgb8();
        let part = EmbeddingGemma2Part::Image(EmbeddingGemma2Rgb8Image::new(
            rgb.width() as usize,
            rgb.height() as usize,
            rgb.into_raw(),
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
        let vectors = encoded
            .embeddings
            .into_iter()
            .next()
            .context("Missing image embedding")?;
        Ok(EncodedFile::vectors_only(vectors))
    }

    pub(super) fn file(
        &mut self,
        mut source: super::index::SourceFile,
        picture: bool,
        cancel: &AtomicBool,
        path: &Path,
        log: &super::Journal,
        mut progress: impl FnMut(usize, usize),
    ) -> Result<EncodedFile> {
        log.event(
            "encoding",
            serde_json::json!({"path":path.to_string_lossy(),"image":picture}),
        )?;
        progress(0, 0);
        if picture {
            return self.encode_image(source.file, cancel);
        }
        ensure!(
            source.file.metadata()?.len() <= TEXT_LIMIT,
            "Text exceeds the viewer's size limit"
        );
        let mut bytes = Vec::new();
        source
            .file
            .by_ref()
            .take(TEXT_LIMIT + 1)
            .read_to_end(&mut bytes)
            .context("Read text file")?;
        ensure!(
            bytes.len() as u64 <= TEXT_LIMIT,
            "Text exceeds the viewer's size limit"
        );
        ensure!(!bytes.contains(&0), "Unsupported binary file");
        let text =
            String::from_utf8(bytes).context("Unsupported text encoding (expected UTF-8)")?;
        // Bound attention cost, and give every passage a chance to match.
        let mut rest = text.as_str();
        let mut milestone = 0;
        let mut reused = 0;
        let mut displayed = None;
        let mut vectors = Vec::new();
        while !rest.is_empty() {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            let (passage, tail) = rest.split_at(rest.floor_char_boundary(rest.len().min(1024)));
            if !passage.trim().is_empty() {
                let mut encode = || self.text(passage, EmbeddingGemma2Task::Document);
                let vector = if text.len() as u64 > super::index::PASSAGE_CACHE_MIN {
                    let (vector, cached) = source.passage(passage, encode)?;
                    reused += usize::from(cached);
                    vector
                } else {
                    encode()?
                };
                vectors.extend(vector);
            }
            rest = tail;
            let done = text.len() - rest.len();
            let percent = done.saturating_mul(100) / text.len();
            if displayed != Some(percent) {
                progress(done, text.len());
                displayed = Some(percent);
            }
            // One record per twentieth of a long document, independent of UI repaint cadence.
            let part = done.saturating_mul(20) / text.len();
            if part > milestone && text.len() as u64 > super::index::PASSAGE_CACHE_MIN {
                log.event(
                    "text_progress",
                    serde_json::json!({"path":path.to_string_lossy(),"bytes":done,"total_bytes":text.len()}),
                )?;
                milestone = part;
            }
        }
        if text.len() as u64 > super::index::PASSAGE_CACHE_MIN {
            log.event("document_encoded",serde_json::json!({"path":path.to_string_lossy(),"passages":vectors.len()/WIDTH,"reused":reused}))?;
        }
        ensure!(!vectors.is_empty(), "Empty text file");
        Ok(EncodedFile {
            vectors,
            text: Some(text),
        })
    }
}
