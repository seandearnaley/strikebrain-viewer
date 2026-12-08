//! Compact INT8 4-modality `EmbeddingGemma` 2 backend powered by ONNX Runtime (`ort`).
//!
//! Uses `ort` with `load-dynamic` against official Microsoft ONNX Runtime 1.32.0,
//! explicit `AutoDevicePolicy::PreferCPU` (see `docs/research/2026-12-08-quantized-multimodal-runtime-adr.md`
//! for why `CoreML` EP is avoided on dynamic `MatMulNBits` graphs), and modular
//! lazy loading for the vision (195 MB) and optional audio (340 MB) encoders.

use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use image::RgbImage;
use image::imageops::FilterType;
use lattice_tokenizer::common::Tokenizer as _;
use lattice_tokenizer::gemma_bpe::GemmaBpeTokenizer;
use ort::environment::Environment;
use ort::session::Session;
use ort::session::builder::{AutoDevicePolicy, GraphOptimizationLevel};
use ort::value::Tensor;

use super::{BackendCapabilities, SearchBackend, WIDTH, format_query, truncate_and_normalize};
use crate::search::audio_features::{MEL_BINS, extract_gemma4_log_mel};
use crate::search::pack::{self, ModelProfile};

const MAX_TOKENS: usize = 8192;
const TEXT_MICRO_BATCH: usize = 4;
const HIDDEN_SIZE: usize = 512;
const PATCH_SIZE: usize = 16;
const POOL_KERNEL: usize = 3;
const MAX_PATCHES: usize = 2520;
const PATCH_VALUES: usize = PATCH_SIZE * PATCH_SIZE * 3;

const PAD_TOKEN: i64 = 0;
const EOS_TOKEN: u32 = 1;
const BOS_TOKEN: u32 = 2;
const BOI_TOKEN: i64 = 255_999;
const IMAGE_TOKEN: i64 = 258_880;
const EOI_TOKEN: i64 = 258_882;
const BOA_TOKEN: i64 = 256_000;
const AUDIO_TOKEN: i64 = 258_881;
const EOA_TOKEN: i64 = 258_883;

/// Bundled ONNX Runtime version directory name used in dev and cache lookups.
pub(crate) const ORT_VERSION_DIR: &str = "v1.32.0";

#[cfg(target_os = "macos")]
const ORT_LIB_NAME: &str = "libonnxruntime.dylib";
#[cfg(target_os = "linux")]
const ORT_LIB_NAME: &str = "libonnxruntime.so";
#[cfg(target_os = "windows")]
const ORT_LIB_NAME: &str = "onnxruntime.dll";

static ORT_ENV: Mutex<Option<Environment>> = Mutex::new(None);

/// Resolves the dynamic ONNX Runtime shared library path without touching the network.
pub(crate) fn resolve_runtime_library(store: &Path) -> Result<PathBuf> {
    if let Some(override_path) = std::env::var_os("ORT_DYLIB_PATH")
        && !override_path.is_empty()
    {
        let path = PathBuf::from(override_path);
        ensure!(
            path.is_file(),
            "ORT_DYLIB_PATH points to a missing file: {}",
            path.display()
        );
        return Ok(path);
    }

    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        #[cfg(target_os = "macos")]
        {
            candidates.push(exe_dir.join("../Frameworks").join(ORT_LIB_NAME));
            candidates.push(exe_dir.join("../Frameworks/libonnxruntime.1.32.0.dylib"));
            candidates.push(exe_dir.join(ORT_LIB_NAME));
        }
        #[cfg(target_os = "linux")]
        {
            candidates.push(exe_dir.join("../lib/strikebrain-viewer").join(ORT_LIB_NAME));
            candidates.push(exe_dir.join(ORT_LIB_NAME));
        }
        #[cfg(target_os = "windows")]
        {
            candidates.push(exe_dir.join(ORT_LIB_NAME));
        }
        // Local cargo dev / test layouts (`target/<profile>/...` -> `target/ort/v1.32.0/`).
        candidates.push(
            exe_dir
                .join("../ort")
                .join(ORT_VERSION_DIR)
                .join(ORT_LIB_NAME),
        );
        candidates.push(
            exe_dir
                .join("../../ort")
                .join(ORT_VERSION_DIR)
                .join(ORT_LIB_NAME),
        );
    }

    candidates.push(
        store
            .join("runtime")
            .join(ORT_VERSION_DIR)
            .join(ORT_LIB_NAME),
    );

    if let Some(dirs) = crate::persist::project_dirs() {
        candidates.push(
            dirs.cache_dir()
                .join("ort")
                .join(ORT_VERSION_DIR)
                .join(ORT_LIB_NAME),
        );
    }

    if let Some(found) = candidates.into_iter().find(|path| path.is_file()) {
        return Ok(found);
    }

    bail!(
        "ONNX Runtime library ({ORT_LIB_NAME}) was not found. Run `just fetch-ort` or set ORT_DYLIB_PATH."
    );
}

fn shared_environment(store: &Path) -> Result<Environment> {
    let mut guard = ORT_ENV.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(env) = guard.as_ref() {
        return Ok(env.clone());
    }
    let lib_path = resolve_runtime_library(store)?;
    let env = ort::init_from(&lib_path)
        .map_err(|e| anyhow!("Load ONNX Runtime from {}: {e}", lib_path.display()))?
        .with_name("strikebrain-viewer")
        .build()
        .map_err(|e| anyhow!("Initialize ONNX Runtime environment: {e}"))?;
    *guard = Some(env.clone());
    Ok(env)
}

fn optimal_intra_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(4, NonZeroUsize::get)
        .clamp(1, 6)
}

fn open_cpu_session(env: &Environment, model_path: &Path, threads: usize) -> Result<Session> {
    Session::builder(env)
        .map_err(|e| anyhow!("Create ONNX session builder: {e}"))?
        .with_auto_device(AutoDevicePolicy::PreferCPU)
        .map_err(|e| anyhow!("Configure ONNX CPU device policy: {e}"))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| anyhow!("Configure ONNX graph optimization: {e}"))?
        .with_intra_threads(threads)
        .map_err(|e| anyhow!("Configure ONNX thread count: {e}"))?
        .commit_from_file(model_path)
        .map_err(|e| anyhow!("Load ONNX model {}: {e}", model_path.display()))
}

pub(crate) struct OnnxBackend {
    store: PathBuf,
    model_dir: PathBuf,
    env: Environment,
    threads: usize,
    tokenizer: GemmaBpeTokenizer,
    text: Session,
    vision: Option<Session>,
    audio: Option<Session>,
}

impl OnnxBackend {
    pub(crate) fn load(store: &Path) -> Result<Self> {
        let model_dir = pack::model_dir(store, ModelProfile::CompactQ8);
        let tok_text = fs::read_to_string(model_dir.join("tokenizer.json"))
            .context("Read Compact (Q8) tokenizer.json")?;
        let tokenizer = GemmaBpeTokenizer::from_tokenizer_json_str(&tok_text)
            .map_err(|e| anyhow!("Parse tokenizer.json: {e}"))?
            .with_max_seq_len(usize::MAX);

        let env = shared_environment(store)?;
        let threads = optimal_intra_threads();
        let text = open_cpu_session(&env, &model_dir.join("onnx/model_quantized.onnx"), threads)?;
        Ok(Self {
            store: store.to_owned(),
            model_dir,
            env,
            threads,
            tokenizer,
            text,
            vision: None,
            audio: None,
        })
    }

    fn tokenize(&self, text: &str) -> Vec<u32> {
        let encoded = self.tokenizer.tokenize_batch(&[text]).pop();
        let (body, len) = match &encoded {
            Some(item) => (item.input_ids.as_slice(), item.real_length),
            None => (&[][..], 0),
        };
        let keep = len.min(MAX_TOKENS.saturating_sub(2));
        let mut ids = Vec::with_capacity(keep + 2);
        ids.push(BOS_TOKEN);
        ids.extend_from_slice(&body[..keep]);
        ids.push(EOS_TOKEN);
        ids
    }

    fn run_text_ids_batch(&mut self, batch: &[Vec<u32>]) -> Result<Vec<Vec<f32>>> {
        let batch_size = batch.len();
        let max_len = batch.iter().map(Vec::len).max().unwrap_or(1);
        let mut ids = vec![PAD_TOKEN; batch_size * max_len];
        let mut mask = vec![0i64; batch_size * max_len];
        for (row, seq) in batch.iter().enumerate() {
            for (col, &tok) in seq.iter().enumerate() {
                ids[row * max_len + col] = i64::from(tok);
                mask[row * max_len + col] = 1;
            }
        }
        let t_ids = Tensor::from_array(([batch_size, max_len], ids))
            .map_err(|e| anyhow!("Build input_ids tensor: {e}"))?;
        let t_mask = Tensor::from_array(([batch_size, max_len], mask))
            .map_err(|e| anyhow!("Build attention_mask tensor: {e}"))?;
        let empty_img = Tensor::from_array(([0usize, HIDDEN_SIZE], Vec::<f32>::new()))
            .map_err(|e| anyhow!("Build empty image_features tensor: {e}"))?;
        let empty_vid = Tensor::from_array(([0usize, HIDDEN_SIZE], Vec::<f32>::new()))
            .map_err(|e| anyhow!("Build empty video_features tensor: {e}"))?;
        let empty_aud = Tensor::from_array(([0usize, HIDDEN_SIZE], Vec::<f32>::new()))
            .map_err(|e| anyhow!("Build empty audio_features tensor: {e}"))?;

        let outputs = self
            .text
            .run(ort::inputs![
                "input_ids" => t_ids,
                "attention_mask" => t_mask,
                "image_features" => empty_img,
                "video_features" => empty_vid,
                "audio_features" => empty_aud,
            ])
            .map_err(|e| anyhow!("Run ONNX text encoder: {e}"))?;

        let (shape, data) = outputs["sentence_embedding"]
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow!("Extract sentence_embedding tensor: {e}"))?;
        ensure!(
            shape.len() == 2 && usize::try_from(shape[0]).ok() == Some(batch_size),
            "Unexpected sentence_embedding shape: {shape:?}"
        );
        let dim = usize::try_from(shape[1]).context("Invalid embedding dimension")?;
        let mut out = Vec::with_capacity(batch_size);
        for row in 0..batch_size {
            out.push(truncate_and_normalize(
                &data[row * dim..(row + 1) * dim],
                WIDTH,
            )?);
        }
        Ok(out)
    }

    fn ensure_vision(&mut self) -> Result<&mut Session> {
        if self.vision.is_none() {
            let path = self.model_dir.join("onnx/vision_encoder_quantized.onnx");
            self.vision = Some(open_cpu_session(&self.env, &path, self.threads)?);
        }
        Ok(self.vision.as_mut().expect("vision session initialized"))
    }

    fn ensure_audio(&mut self) -> Result<&mut Session> {
        if self.audio.is_none() {
            ensure!(
                pack::audio_installed(&self.store),
                "Audio encoder is not installed; download it in Index Settings"
            );
            let path = pack::audio_dir(&self.store).join("audio_encoder_quantized.onnx");
            self.audio = Some(open_cpu_session(&self.env, &path, self.threads)?);
        }
        Ok(self.audio.as_mut().expect("audio session initialized"))
    }
}

impl SearchBackend for OnnxBackend {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            profile: ModelProfile::CompactQ8,
            revision: ModelProfile::CompactQ8.revision(),
            embedding_dim: WIDTH,
            text: true,
            vision: true,
            audio: pack::audio_installed(&self.store),
            text_batch_size: TEXT_MICRO_BATCH,
        }
    }

    fn encode_query(&mut self, query: &str) -> Result<Vec<f32>> {
        let ids = self.tokenize(&format_query(query));
        self.run_text_ids_batch(&[ids])?
            .into_iter()
            .next()
            .context("Missing query embedding")
    }

    fn encode_text_batch(
        &mut self,
        formatted_passages: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>> {
        if formatted_passages.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(formatted_passages.len());
        for chunk in formatted_passages.chunks(TEXT_MICRO_BATCH) {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            let batch_ids: Vec<Vec<u32>> = chunk.iter().map(|s| self.tokenize(s)).collect();
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            out.extend(self.run_text_ids_batch(&batch_ids)?);
        }
        Ok(out)
    }

    fn encode_image(&mut self, rgb: &RgbImage, cancel: &AtomicBool) -> Result<Vec<f32>> {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        let (pixels, positions, valid_patches, expected_soft) = prepare_image_patches(rgb)?;
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");

        let t_pix = Tensor::from_array(([1usize, valid_patches, PATCH_VALUES], pixels))
            .map_err(|e| anyhow!("Build pixel_values tensor: {e}"))?;
        let t_pos = Tensor::from_array(([1usize, valid_patches, 2], positions))
            .map_err(|e| anyhow!("Build pixel_position_ids tensor: {e}"))?;

        let (actual_soft, hidden, img_feats) = {
            let vision = self.ensure_vision()?;
            let v_out = vision
                .run(ort::inputs![
                    "pixel_values" => t_pix,
                    "pixel_position_ids" => t_pos,
                ])
                .map_err(|e| anyhow!("Run ONNX vision encoder: {e}"))?;
            let (shape, data) = v_out["image_features"]
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow!("Extract image_features tensor: {e}"))?;
            ensure!(
                shape.len() == 2,
                "Unexpected image_features shape: {shape:?}"
            );
            (
                usize::try_from(shape[0]).context("Invalid vision token count")?,
                usize::try_from(shape[1]).context("Invalid vision feature width")?,
                data.to_vec(),
            )
        };
        ensure!(
            actual_soft == expected_soft && hidden == HIDDEN_SIZE,
            "Unexpected vision features shape [{actual_soft}, {hidden}]"
        );
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");

        let mut ids = Vec::with_capacity(actual_soft + 4);
        ids.push(i64::from(BOS_TOKEN));
        ids.push(BOI_TOKEN);
        ids.resize(ids.len() + actual_soft, IMAGE_TOKEN);
        ids.push(EOI_TOKEN);
        ids.push(i64::from(EOS_TOKEN));
        let seq_len = ids.len();
        let mask = vec![1i64; seq_len];

        let t_ids = Tensor::from_array(([1usize, seq_len], ids))
            .map_err(|e| anyhow!("Build image input_ids tensor: {e}"))?;
        let t_mask = Tensor::from_array(([1usize, seq_len], mask))
            .map_err(|e| anyhow!("Build image attention_mask tensor: {e}"))?;
        let t_img = Tensor::from_array(([actual_soft, hidden], img_feats))
            .map_err(|e| anyhow!("Build image_features tensor: {e}"))?;
        let empty_vid = Tensor::from_array(([0usize, HIDDEN_SIZE], Vec::<f32>::new()))
            .map_err(|e| anyhow!("Build empty video_features tensor: {e}"))?;
        let empty_aud = Tensor::from_array(([0usize, HIDDEN_SIZE], Vec::<f32>::new()))
            .map_err(|e| anyhow!("Build empty audio_features tensor: {e}"))?;

        let outputs = self
            .text
            .run(ort::inputs![
                "input_ids" => t_ids,
                "attention_mask" => t_mask,
                "image_features" => t_img,
                "video_features" => empty_vid,
                "audio_features" => empty_aud,
            ])
            .map_err(|e| anyhow!("Run ONNX multimodal fusion for image: {e}"))?;
        let (_shape, data) = outputs["sentence_embedding"]
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow!("Extract image sentence_embedding: {e}"))?;
        truncate_and_normalize(data, WIDTH)
    }

    fn encode_audio(&mut self, pcm_16k_mono: &[f32], cancel: &AtomicBool) -> Result<Vec<f32>> {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        ensure!(!pcm_16k_mono.is_empty(), "Empty audio input");
        let mel = extract_gemma4_log_mel(pcm_16k_mono);
        ensure!(
            mel.num_frames > 0,
            "Audio clip is too short to extract frames"
        );
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");

        let t_feats = Tensor::from_array(([1usize, mel.num_frames, MEL_BINS], mel.features))
            .map_err(|e| anyhow!("Build audio input_features tensor: {e}"))?;
        let t_mask = Tensor::from_array(([1usize, mel.num_frames], mel.mask))
            .map_err(|e| anyhow!("Build audio input_features_mask tensor: {e}"))?;

        let (n_tokens, hidden, aud_feats) = {
            let audio = self.ensure_audio()?;
            let a_out = audio
                .run(ort::inputs![
                    "input_features" => t_feats,
                    "input_features_mask" => t_mask,
                ])
                .map_err(|e| anyhow!("Run ONNX audio encoder: {e}"))?;
            let (shape, data) = a_out["audio_features"]
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow!("Extract audio_features tensor: {e}"))?;
            ensure!(
                shape.len() == 2,
                "Unexpected audio_features shape: {shape:?}"
            );
            (
                usize::try_from(shape[0]).context("Invalid audio token count")?,
                usize::try_from(shape[1]).context("Invalid audio feature width")?,
                data.to_vec(),
            )
        };
        ensure!(
            n_tokens > 0 && hidden == HIDDEN_SIZE,
            "Unexpected audio features shape [{n_tokens}, {hidden}]"
        );
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");

        let mut ids = Vec::with_capacity(n_tokens + 4);
        ids.push(i64::from(BOS_TOKEN));
        ids.push(BOA_TOKEN);
        ids.resize(ids.len() + n_tokens, AUDIO_TOKEN);
        ids.push(EOA_TOKEN);
        ids.push(i64::from(EOS_TOKEN));
        let seq_len = ids.len();
        let attn = vec![1i64; seq_len];

        let t_ids = Tensor::from_array(([1usize, seq_len], ids))
            .map_err(|e| anyhow!("Build audio input_ids tensor: {e}"))?;
        let t_mask = Tensor::from_array(([1usize, seq_len], attn))
            .map_err(|e| anyhow!("Build audio attention_mask tensor: {e}"))?;
        let empty_img = Tensor::from_array(([0usize, HIDDEN_SIZE], Vec::<f32>::new()))
            .map_err(|e| anyhow!("Build empty image_features tensor: {e}"))?;
        let empty_vid = Tensor::from_array(([0usize, HIDDEN_SIZE], Vec::<f32>::new()))
            .map_err(|e| anyhow!("Build empty video_features tensor: {e}"))?;
        let t_aud = Tensor::from_array(([n_tokens, hidden], aud_feats))
            .map_err(|e| anyhow!("Build audio_features tensor: {e}"))?;

        let outputs = self
            .text
            .run(ort::inputs![
                "input_ids" => t_ids,
                "attention_mask" => t_mask,
                "image_features" => empty_img,
                "video_features" => empty_vid,
                "audio_features" => t_aud,
            ])
            .map_err(|e| anyhow!("Run ONNX multimodal fusion for audio: {e}"))?;
        let (_shape, data) = outputs["sentence_embedding"]
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow!("Extract audio sentence_embedding: {e}"))?;
        truncate_and_normalize(data, WIDTH)
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "positive image dimensions floor cleanly into multiples of 48 within the 2520-patch budget"
)]
fn aspect_ratio_preserving_size(height: usize, width: usize) -> Result<(usize, usize)> {
    ensure!(height > 0 && width > 0, "Image dimensions must be positive");
    let side_mult = PATCH_SIZE * POOL_KERNEL;
    let total_px = (height as f64) * (width as f64);
    let target_px = (MAX_PATCHES * PATCH_SIZE * PATCH_SIZE) as f64;
    let factor = (target_px / total_px).sqrt();
    let mut th = ((factor * height as f64) / side_mult as f64).floor() as usize * side_mult;
    let mut tw = ((factor * width as f64) / side_mult as f64).floor() as usize * side_mult;
    let max_side = (MAX_PATCHES / (POOL_KERNEL * POOL_KERNEL)) * side_mult;
    if th == 0 && tw == 0 {
        bail!("Image aspect ratio cannot be resized into valid patches");
    }
    if th == 0 {
        th = side_mult;
        tw = (((width as f64 / height as f64).floor() as usize) * side_mult)
            .clamp(side_mult, max_side);
    } else if tw == 0 {
        tw = side_mult;
        th = (((height as f64 / width as f64).floor() as usize) * side_mult)
            .clamp(side_mult, max_side);
    }
    Ok((th, tw))
}

fn prepare_image_patches(rgb: &RgbImage) -> Result<(Vec<f32>, Vec<i64>, usize, usize)> {
    let (target_h, target_w) =
        aspect_ratio_preserving_size(rgb.height() as usize, rgb.width() as usize)?;
    let resized = image::imageops::resize(
        rgb,
        u32::try_from(target_w).context("Target image width overflow")?,
        u32::try_from(target_h).context("Target image height overflow")?,
        FilterType::CatmullRom,
    );
    let grid_h = target_h / PATCH_SIZE;
    let grid_w = target_w / PATCH_SIZE;
    let valid_patches = grid_h * grid_w;
    let soft_tokens = valid_patches / (POOL_KERNEL * POOL_KERNEL);

    let mut pixels = vec![0.0f32; valid_patches * PATCH_VALUES];
    let mut positions = vec![0i64; valid_patches * 2];
    let raw = resized.as_raw();
    let mut patch_idx = 0usize;
    for gy in 0..grid_h {
        for gx in 0..grid_w {
            positions[patch_idx * 2] = i64::try_from(gx).context("Patch x overflow")?;
            positions[patch_idx * 2 + 1] = i64::try_from(gy).context("Patch y overflow")?;
            let base = patch_idx * PATCH_VALUES;
            let mut k = 0usize;
            for dy in 0..PATCH_SIZE {
                for dx in 0..PATCH_SIZE {
                    let py = gy * PATCH_SIZE + dy;
                    let px = gx * PATCH_SIZE + dx;
                    let off = (py * target_w + px) * 3;
                    pixels[base + k] = f32::from(raw[off]) / 255.0;
                    pixels[base + k + 1] = f32::from(raw[off + 1]) / 255.0;
                    pixels[base + k + 2] = f32::from(raw[off + 2]) / 255.0;
                    k += 3;
                }
            }
            patch_idx += 1;
        }
    }
    Ok((pixels, positions, valid_patches, soft_tokens))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aspect_preserving_size_always_produces_multiples_of_48_within_patch_budget() {
        for (h, w) in [
            (100, 100),
            (1080, 1920),
            (4000, 3000),
            (64, 4096),
            (4096, 64),
        ] {
            let (th, tw) = aspect_ratio_preserving_size(h, w).unwrap();
            assert_eq!(th % 48, 0);
            assert_eq!(tw % 48, 0);
            assert!(th > 0 && tw > 0);
            let patches = (th / PATCH_SIZE) * (tw / PATCH_SIZE);
            assert!(patches <= MAX_PATCHES);
            assert_eq!(patches % (POOL_KERNEL * POOL_KERNEL), 0);
        }
    }

    #[test]
    fn prepare_image_patches_packs_expected_dimensions_and_positions() {
        let img = RgbImage::from_pixel(120, 80, image::Rgb([255, 128, 0]));
        let (pixels, positions, patches, soft) = prepare_image_patches(&img).unwrap();
        assert_eq!(pixels.len(), patches * PATCH_VALUES);
        assert_eq!(positions.len(), patches * 2);
        assert_eq!(soft * 9, patches);
        assert_eq!(positions[0], 0);
        assert_eq!(positions[1], 0);
        assert!((pixels[0] - 1.0).abs() < 1e-6);
        assert!((pixels[1] - (128.0 / 255.0)).abs() < 1e-3);
        assert!(pixels[2].abs() < 1e-6);
    }
}
