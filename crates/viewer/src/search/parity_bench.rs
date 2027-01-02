//! Paired BF16 vs. Balanced (Q8) retrieval quality, latency, throughput, and
//! worker RSS benchmark gate.
//!
//! Normal `just check` runs the deterministic metric and probe unit tests only.
//! Run the full real-model gate locally via `just bench-models <store>`.

use std::collections::HashMap;
use std::f32::consts::PI;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use anyhow::{Context as _, Result, ensure};
use explorer::{KindFilter, ScanOptions};
use image::{ImageBuffer, Rgb, RgbImage};

use super::Entry;
use super::backend::{self, SearchBackend};
use super::encoder::format_passage;
use super::hybrid::{self, SearchScope};
use super::index::{self, Index};
use super::pack::{self, IndexingResources, ModelProfile, SearchSettings};
use super::results::{Hit, MatchProvenance, Query};

const DOCS: &[(&str, &str)] = &[
    (
        "src/search/rrf.rs",
        "pub fn fuse_rrf_scores(k_rrf_damping_60: f32, ranks: &[usize]) -> f32 { \
         Reciprocal rank fusion merges semantic vector cosine rankings with BM25 FTS5 lexical scores. }",
    ),
    (
        "docs/search_notes.md",
        "# Hybrid Search Design\n\
         Overview of reciprocal rank fusion, BM25 lexical scoring, and vector ranking formulas with damping constant k.",
    ),
    (
        "src/stage/disk_cache.rs",
        "pub struct SbtDiskCache; impl SbtDiskCache { pub fn evict_lru_shards(&self) {} } \
         Adaptive disk thumbnail cache stores raw RGBA, Q85 JPEG, or fast PNG tiles in a 512 MB LRU directory.",
    ),
    (
        "docs/cache_overview.md",
        "# Thumbnail Cache Architecture\n\
         Disk thumbnail cache strategy using adaptive raw RGBA, JPEG, and PNG tiles with a 512 MB LRU eviction budget.",
    ),
    (
        "src/db/wal_writer.rs",
        "pub fn commit_wal_batch_atomic() {} \
         SQLite WAL mode lets concurrent readers query indexed rows while background workers commit vector batches.",
    ),
    (
        "docs/sqlite_notes.md",
        "# SQLite Concurrency\n\
         Write-ahead logging lets readers query indexed files concurrently while background workers write batches.",
    ),
    (
        "src/audio/decoder.rs",
        "pub struct SymphoniaPcmDecoder; impl SymphoniaPcmDecoder { pub fn decode_gapless() {} } \
         Decodes WAV, FLAC, MP3, and OGG audio files into interleaved PCM frames for low-latency playback.",
    ),
    (
        "src/ui/sidebar_tree.rs",
        "pub struct ExplorerSidebar; impl ExplorerSidebar { pub fn render_rows() {} } \
         Virtualized collapsible folder tree with keyboard navigation, checkboxes, and gitignore filtering.",
    ),
    (
        "src/net/updater.rs",
        "pub fn verify_sha256_manifest() {} \
         Checks GitHub release digests, hardened runtime codesign tickets, and notarization status before staging.",
    ),
    (
        "docs/astronomy.md",
        "# Mars\nMars is called the Red Planet because iron oxide dust blankets its rocky canyons and Olympus Mons.",
    ),
    (
        "docs/cooking.md",
        "# Marinara Sauce\nSimmer ripe tomatoes with roasted garlic, extra-virgin olive oil, and fresh basil leaves.",
    ),
    (
        "docs/music_production.md",
        "# 808 Sub-Bass\nTune a punchy 808 kick drum with tight pitch envelope decay to anchor hip-hop low end.",
    ),
    (
        "docs/gardening.md",
        "# Spring Rose Care\nPrune rose canes above outward buds, spread organic compost mulch, and set drip irrigation.",
    ),
    (
        "docs/architecture.md",
        "# Roman Aqueducts\nSemicircular stone arches and hydraulic concrete channels carried spring water across valleys.",
    ),
    (
        "docs/oceanography.md",
        "# Abyssal Trenches\nDeep-sea hydrothermal vents support bioluminescent jellyfish and chemosynthetic tube worms.",
    ),
    (
        "logs/sync_node_alpha.log",
        "[2026-12-08T10:14:02Z] WARN worker_pool: shard retry scheduled code=ERR_WAL_4821 region=us-east attempt=2",
    ),
    (
        "logs/sync_node_beta.log",
        "[2026-12-08T10:14:02Z] WARN worker_pool: shard retry scheduled code=ERR_WAL_9317 region=us-east attempt=2",
    ),
    (
        "logs/sync_node_gamma.log",
        "[2026-12-08T10:14:02Z] WARN worker_pool: shard retry scheduled code=ERR_WAL_2104 region=us-east attempt=2",
    ),
    (
        "presets/drum_rack_01.txt",
        "pack=strikebrain_drums bank=analog tempo=128bpm key=Fmin preset_id=SB_KIT_042A velocity_layers=4",
    ),
    (
        "presets/drum_rack_02.txt",
        "pack=strikebrain_drums bank=analog tempo=128bpm key=Fmin preset_id=SB_KIT_097Z velocity_layers=4",
    ),
    (
        "presets/drum_rack_03.txt",
        "pack=strikebrain_drums bank=analog tempo=128bpm key=Fmin preset_id=SB_KIT_551M velocity_layers=4",
    ),
];

struct EvalQuery {
    text: &'static str,
    relevant: &'static [&'static str],
    category: &'static str,
}

const TEXT_QUERIES: &[EvalQuery] = &[
    EvalQuery {
        text: "combine lexical bm25 and vector rankings with reciprocal rank fusion",
        relevant: &["src/search/rrf.rs", "docs/search_notes.md"],
        category: "conceptual",
    },
    EvalQuery {
        text: "how does the 512 mb thumbnail disk cache evict old tiles",
        relevant: &["src/stage/disk_cache.rs", "docs/cache_overview.md"],
        category: "conceptual",
    },
    EvalQuery {
        text: "concurrent sqlite readers while background indexing commits",
        relevant: &["src/db/wal_writer.rs", "docs/sqlite_notes.md"],
        category: "conceptual",
    },
    EvalQuery {
        text: "which planet is covered in red iron oxide dust",
        relevant: &["docs/astronomy.md"],
        category: "conceptual",
    },
    EvalQuery {
        text: "italian tomato garlic basil pasta sauce recipe",
        relevant: &["docs/cooking.md"],
        category: "conceptual",
    },
    EvalQuery {
        text: "deep ocean hydrothermal vents and glowing jellyfish",
        relevant: &["docs/oceanography.md"],
        category: "conceptual",
    },
    EvalQuery {
        text: "k_rrf_damping_60",
        relevant: &["src/search/rrf.rs"],
        category: "identifier",
    },
    EvalQuery {
        text: "SbtDiskCache",
        relevant: &["src/stage/disk_cache.rs"],
        category: "identifier",
    },
    EvalQuery {
        text: "commit_wal_batch_atomic",
        relevant: &["src/db/wal_writer.rs"],
        category: "identifier",
    },
    EvalQuery {
        text: "verify_sha256_manifest",
        relevant: &["src/net/updater.rs"],
        category: "identifier",
    },
    EvalQuery {
        text: "ERR_WAL_9317",
        relevant: &["logs/sync_node_beta.log"],
        category: "identifier",
    },
    EvalQuery {
        text: "ERR_WAL_2104",
        relevant: &["logs/sync_node_gamma.log"],
        category: "identifier",
    },
    EvalQuery {
        text: "SB_KIT_097Z",
        relevant: &["presets/drum_rack_02.txt"],
        category: "identifier",
    },
    EvalQuery {
        text: "SB_KIT_551M",
        relevant: &["presets/drum_rack_03.txt"],
        category: "identifier",
    },
];

const IMAGE_QUERIES: &[EvalQuery] = &[
    EvalQuery {
        text: "golden sunset over dark ocean water",
        relevant: &["media/sunset_ocean.png"],
        category: "image",
    },
    EvalQuery {
        text: "red and white geometric checkerboard pattern",
        relevant: &["media/red_checkerboard.png"],
        category: "image",
    },
    EvalQuery {
        text: "green forest trees under a blue sky",
        relevant: &["media/green_forest.png"],
        category: "image",
    },
    EvalQuery {
        text: "night sky filled with stars and a crescent moon",
        relevant: &["media/starry_night.png"],
        category: "image",
    },
];

const AUDIO_QUERIES: &[EvalQuery] = &[
    EvalQuery {
        text: "deep punchy 808 sub bass kick drum beat",
        relevant: &["samples/punchy_808_kick.wav"],
        category: "audio",
    },
    EvalQuery {
        text: "crisp snare and hi-hat percussion hits",
        relevant: &["samples/crisp_snare_hats.wav"],
        category: "audio",
    },
    EvalQuery {
        text: "warm analog synthesizer chord pad",
        relevant: &["samples/warm_analog_pad.wav"],
        category: "audio",
    },
    EvalQuery {
        text: "loud alternating emergency alarm siren tone",
        relevant: &["samples/alarm_siren.wav"],
        category: "audio",
    },
];

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na * nb)
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "evaluation ranks are small (<= 10)"
)]
fn ndcg_at_k(ranked: &[String], relevant: &[&str], k: usize) -> f64 {
    let dcg: f64 = ranked
        .iter()
        .take(k)
        .enumerate()
        .filter(|(_, item)| relevant.contains(&item.as_str()))
        .map(|(idx, _)| 1.0 / ((idx + 2) as f64).log2())
        .sum();
    let ideal_count = relevant.len().min(k);
    if ideal_count == 0 {
        return 1.0;
    }
    let idcg: f64 = (0..ideal_count)
        .map(|idx| 1.0 / ((idx + 2) as f64).log2())
        .sum();
    dcg / idcg
}

#[expect(
    clippy::cast_precision_loss,
    reason = "relevant document sets are small"
)]
fn recall_at_k(ranked: &[String], relevant: &[&str], k: usize) -> f64 {
    if relevant.is_empty() {
        return 1.0;
    }
    let found = ranked
        .iter()
        .take(k)
        .filter(|item| relevant.contains(&item.as_str()))
        .count();
    found as f64 / relevant.len() as f64
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "deterministic percentile index over latency samples"
)]
fn percentile_ms(samples: &[f64], p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "synthetic RGB image generation uses bounded 0..=255 channels"
)]
fn synth_images() -> Vec<(&'static str, RgbImage)> {
    let sunset = ImageBuffer::from_fn(480, 360, |x, y| {
        let fx = x as f32 / 480.0;
        let fy = y as f32 / 360.0;
        if fy < 0.62 {
            let d = ((fx - 0.5).powi(2) + (fy - 0.42).powi(2)).sqrt();
            if d < 0.11 {
                Rgb([255, 240, 140])
            } else {
                Rgb([
                    (120.0 + 135.0 * (fy / 0.62)) as u8,
                    (40.0 + 120.0 * (fy / 0.62)) as u8,
                    (110.0 - 70.0 * (fy / 0.62)) as u8,
                ])
            }
        } else {
            let reflect = (1.0 - ((fx - 0.5).abs() * 8.0).min(1.0)) * 0.7;
            Rgb([
                (15.0 + 210.0 * reflect) as u8,
                (30.0 + 130.0 * reflect) as u8,
                (70.0 + 20.0 * reflect) as u8,
            ])
        }
    });
    let checker = ImageBuffer::from_fn(384, 384, |x, y| {
        if ((x / 48) + (y / 48)) % 2 == 0 {
            Rgb([220, 30, 30])
        } else {
            Rgb([245, 245, 245])
        }
    });
    let forest = ImageBuffer::from_fn(480, 360, |x, y| {
        let fy = y as f32 / 360.0;
        if fy < 0.28 {
            Rgb([130, 195, 240])
        } else {
            let trunk = ((x / 30) % 3 == 0) && fy > 0.72;
            if trunk {
                Rgb([90, 55, 30])
            } else {
                let shade = ((x * 7 + y * 13) % 40) as u8;
                Rgb([25 + shade / 2, 105 + shade, 35 + shade / 3])
            }
        }
    });
    let starry = ImageBuffer::from_fn(480, 360, |x, y| {
        let fx = x as f32 / 480.0;
        let fy = y as f32 / 360.0;
        let moon_outer = ((fx - 0.72).powi(2) + (fy - 0.25).powi(2)).sqrt() < 0.08;
        let moon_cut = ((fx - 0.75).powi(2) + (fy - 0.23).powi(2)).sqrt() < 0.07;
        if moon_outer && !moon_cut {
            Rgb([250, 246, 210])
        } else if (x * 197 + y * 353) % 499 == 0 {
            Rgb([245, 248, 255])
        } else {
            Rgb([10, 14, 38])
        }
    });
    let stripes = ImageBuffer::from_fn(384, 384, |_x, y| {
        if (y / 32) % 2 == 0 {
            Rgb([20, 110, 215])
        } else {
            Rgb([110, 215, 245])
        }
    });
    let flower = ImageBuffer::from_fn(384, 384, |x, y| {
        let dx = x as f32 / 384.0 - 0.5;
        let dy = y as f32 / 384.0 - 0.5;
        let r = (dx * dx + dy * dy).sqrt();
        if r < 0.14 {
            Rgb([75, 45, 20])
        } else if r < 0.34 {
            Rgb([250, 205, 25])
        } else {
            Rgb([40, 125, 45])
        }
    });
    vec![
        ("media/sunset_ocean.png", sunset),
        ("media/red_checkerboard.png", checker),
        ("media/green_forest.png", forest),
        ("media/starry_night.png", starry),
        ("media/blue_wave_stripes.png", stripes),
        ("media/yellow_sunflower.png", flower),
    ]
}

#[expect(
    clippy::cast_precision_loss,
    reason = "synthetic 16 kHz audio sample counts fit comfortably in f32"
)]
fn synth_audios() -> Vec<(&'static str, Vec<f32>)> {
    let sr = 16_000.0_f32;
    let kick = {
        let mut out = vec![0.0_f32; 32_000];
        for beat in 0..4 {
            let offset = beat * 8_000;
            let mut phase = 0.0_f32;
            for i in 0..7_000 {
                let t = i as f32 / sr;
                let freq = 48.0 + 145.0 * (-t * 28.0).exp();
                phase += 2.0 * PI * freq / sr;
                out[offset + i] += phase.sin() * (-t * 5.5).exp() * 0.9;
            }
        }
        out
    };
    let snare = {
        let mut out = vec![0.0_f32; 32_000];
        let mut seed = 0x1234_5678_u32;
        for hit in 0..8 {
            let offset = hit * 4_000;
            for i in 0..2_400 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((seed >> 8) as f32 / (1_u32 << 24) as f32) * 2.0 - 1.0;
                let t = i as f32 / sr;
                out[offset + i] += noise * (-t * 32.0).exp() * 0.85;
            }
        }
        out
    };
    let pad: Vec<f32> = {
        let freqs = [261.63_f32, 329.63, 392.00, 493.88, 587.33];
        (0..48_000)
            .map(|i| {
                let t = i as f32 / sr;
                let env = (t * 2.0).min(1.0) * ((3.0 - t) * 2.0).min(1.0);
                let sum: f32 = freqs
                    .iter()
                    .map(|&f| (2.0 * PI * f * t).sin() + 0.25 * (4.0 * PI * f * t).sin())
                    .sum();
                (sum / freqs.len() as f32) * env * 0.6
            })
            .collect()
    };
    let vinyl = {
        let mut out = vec![0.0_f32; 32_000];
        let mut seed = 0x9E37_79B9_u32;
        for sample in &mut out {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let u = (seed >> 8) as f32 / (1_u32 << 24) as f32;
            *sample = if u > 0.996 {
                0.75 * (u - 0.996) / 0.004
            } else {
                (u * 2.0 - 1.0) * 0.02
            };
        }
        out
    };
    let siren: Vec<f32> = {
        let mut phase = 0.0_f32;
        (0..32_000_usize)
            .map(|i| {
                let freq = if (i / 8_000).is_multiple_of(2) {
                    880.0
                } else {
                    1320.0
                };
                phase += 2.0 * PI * freq / sr;
                phase.sin() * 0.65
            })
            .collect()
    };
    let arp: Vec<f32> = {
        let notes = [110.0_f32, 130.81, 164.81, 220.0];
        let mut phase = 0.0_f32;
        (0..32_000)
            .map(|i| {
                let step = (i / 2_000) % notes.len();
                let local_t = (i % 2_000) as f32 / sr;
                phase += 2.0 * PI * notes[step] / sr;
                phase.sin() * (-local_t * 14.0).exp() * 0.75
            })
            .collect()
    };
    vec![
        ("samples/punchy_808_kick.wav", kick),
        ("samples/crisp_snare_hats.wav", snare),
        ("samples/warm_analog_pad.wav", pad),
        ("samples/vinyl_crackle.wav", vinyl),
        ("samples/alarm_siren.wav", siren),
        ("samples/bass_arpeggio.wav", arp),
    ]
}

/// Perturbed image queries (cropped/shifted/re-toned) to measure Image <-> Image
/// nearest-neighbor retrieval quality for cross-modal "Find Similar".
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped 0..=255 pixel adjustments"
)]
fn synth_image_probes(images: &[(&'static str, RgbImage)]) -> Vec<(&'static str, RgbImage)> {
    images
        .iter()
        .take(4)
        .map(|(rel, img)| {
            let w = img.width();
            let h = img.height();
            let probe = ImageBuffer::from_fn(w.saturating_sub(32), h.saturating_sub(32), |x, y| {
                let p = img.get_pixel(x + 16, y + 16);
                Rgb([
                    (f32::from(p[0]) * 0.92).min(255.0) as u8,
                    (f32::from(p[1]) * 0.95).min(255.0) as u8,
                    (f32::from(p[2]) * 1.04).min(255.0) as u8,
                ])
            });
            (*rel, probe)
        })
        .collect()
}

/// Slightly gain- and phase-perturbed audio probes to measure Audio <-> Audio
/// nearest-neighbor retrieval quality for sample-library "Find Similar".
fn synth_audio_probes(audios: &[(&'static str, Vec<f32>)]) -> Vec<(&'static str, Vec<f32>)> {
    audios
        .iter()
        .take(4)
        .map(|(rel, pcm)| {
            let mut shifted = vec![0.0_f32; pcm.len()];
            let delay = 240_usize.min(pcm.len() / 8);
            for (i, &s) in pcm.iter().enumerate() {
                if i + delay < shifted.len() {
                    shifted[i + delay] = (s * 0.82).clamp(-1.0, 1.0);
                }
            }
            (*rel, shifted)
        })
        .collect()
}

/// Minimum BF16 / Q8 `llama-server` resident memory ratio required by the gate.
const MIN_WORKER_RSS_REDUCTION: f64 = 1.5;

fn parse_positive_u64(raw: &str, label: &str) -> Result<u64> {
    let trimmed = raw.trim();
    let value: u64 = trimmed
        .parse()
        .with_context(|| format!("Parse {label} from {trimmed:?}"))?;
    ensure!(value > 0, "{label} must be positive");
    Ok(value)
}

#[cfg(unix)]
fn process_resident_bytes(pid: u32) -> Result<u64> {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("Run ps to measure llama-server RSS")?;
    ensure!(
        output.status.success(),
        "ps exited with {} for pid {pid}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let kib = parse_positive_u64(&String::from_utf8_lossy(&output.stdout), "ps rss KiB")?;
    kib.checked_mul(1024)
        .context("ps rss KiB overflowed byte count")
}

#[cfg(windows)]
fn process_resident_bytes(pid: u32) -> Result<u64> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = Command::new("powershell")
        .env_remove("PSModulePath")
        .args([
            "-NoProfile",
            "-Command",
            &format!("(Get-Process -Id {pid}).WorkingSet64"),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("Run PowerShell to measure llama-server WorkingSet64")?;
    ensure!(
        output.status.success(),
        "PowerShell exited with {} for pid {pid}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    parse_positive_u64(
        &String::from_utf8_lossy(&output.stdout),
        "process WorkingSet64",
    )
}

struct ProfileRun {
    load_ms: f64,
    worker_rss_bytes: u64,
    query_latencies_ms: Vec<f64>,
    doc_batch_ms: f64,
    doc_bytes: usize,
    image_ms_avg: f64,
    audio_ms_avg: Option<f64>,
    query_vecs: HashMap<String, Vec<f32>>,
    doc_vecs: HashMap<String, Vec<f32>>,
    image_vecs: HashMap<String, Vec<f32>>,
    audio_vecs: HashMap<String, Vec<f32>>,
    image_probe_vecs: Vec<(String, Vec<f32>)>,
    audio_probe_vecs: Vec<(String, Vec<f32>)>,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "small corpus counts convert cleanly for averages"
)]
fn run_profile(
    store: &Path,
    profile: ModelProfile,
    images: &[(&str, RgbImage)],
    audios: &[(&str, Vec<f32>)],
    image_probes: &[(&str, RgbImage)],
    audio_probes: &[(&str, Vec<f32>)],
) -> ProfileRun {
    let cancel = AtomicBool::new(false);
    let settings = SearchSettings {
        profile,
        resources: IndexingResources::Max,
        ..SearchSettings::default()
    };
    let vision_tokens = settings.vision_detail.max_tokens();
    let t_load = Instant::now();
    let mut backend: Box<dyn SearchBackend> =
        backend::load_backend(store, settings).expect("load search backend");
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

    // Warmup one query before latency timing.
    let _ = backend.encode_query("warmup query").expect("warmup query");

    let mut query_vecs = HashMap::new();
    let mut query_latencies_ms = Vec::new();
    for q in TEXT_QUERIES
        .iter()
        .chain(IMAGE_QUERIES.iter())
        .chain(AUDIO_QUERIES.iter())
    {
        if query_vecs.contains_key(q.text) {
            continue;
        }
        let t = Instant::now();
        let v = backend.encode_query(q.text).expect("encode query");
        query_latencies_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        query_vecs.insert(q.text.to_owned(), v);
    }

    let formatted_docs: Vec<String> = DOCS
        .iter()
        .map(|(rel, body)| format_passage(Path::new(rel), body))
        .collect();
    let doc_bytes: usize = DOCS.iter().map(|(_, body)| body.len()).sum();
    let t_docs = Instant::now();
    let encoded_docs = backend
        .encode_text_batch(&formatted_docs, &cancel)
        .expect("encode docs");
    let doc_batch_ms = t_docs.elapsed().as_secs_f64() * 1000.0;
    let doc_vecs: HashMap<String, Vec<f32>> = DOCS
        .iter()
        .zip(encoded_docs)
        .map(|((rel, _), v)| ((*rel).to_owned(), v))
        .collect();

    let t_img = Instant::now();
    let mut image_vecs = HashMap::new();
    for (rel, rgb) in images {
        let v = backend
            .encode_image(rgb, vision_tokens, &cancel)
            .expect("encode image");
        image_vecs.insert((*rel).to_owned(), v);
    }
    let image_ms_avg = t_img.elapsed().as_secs_f64() * 1000.0 / images.len() as f64;

    let mut image_probe_vecs = Vec::new();
    for (rel, rgb) in image_probes {
        let v = backend
            .encode_image(rgb, vision_tokens, &cancel)
            .expect("encode image probe");
        image_probe_vecs.push(((*rel).to_owned(), v));
    }

    let mut audio_vecs = HashMap::new();
    let mut audio_probe_vecs = Vec::new();
    let audio_ms_avg = if backend.capabilities().audio {
        let t_aud = Instant::now();
        for (rel, pcm) in audios {
            let v = backend.encode_audio(pcm, &cancel).expect("encode audio");
            audio_vecs.insert((*rel).to_owned(), v);
        }
        let avg = t_aud.elapsed().as_secs_f64() * 1000.0 / audios.len() as f64;
        for (rel, pcm) in audio_probes {
            let v = backend
                .encode_audio(pcm, &cancel)
                .expect("encode audio probe");
            audio_probe_vecs.push(((*rel).to_owned(), v));
        }
        Some(avg)
    } else {
        None
    };

    let worker_pid = backend
        .worker_pid()
        .expect("llama-server worker process must report its PID");
    let worker_rss_bytes =
        process_resident_bytes(worker_pid).expect("measure llama-server resident memory");

    ProfileRun {
        load_ms,
        worker_rss_bytes,
        query_latencies_ms,
        doc_batch_ms,
        doc_bytes,
        image_ms_avg,
        audio_ms_avg,
        query_vecs,
        doc_vecs,
        image_vecs,
        audio_vecs,
        image_probe_vecs,
        audio_probe_vecs,
    }
}

fn rank_semantic_keys(
    query_vec: &[f32],
    corpus: &HashMap<String, Vec<f32>>,
    kind: KindFilter,
) -> Vec<String> {
    let entries: Vec<Entry> = corpus
        .iter()
        .map(|(rel, vec)| Entry {
            hit: Hit {
                path: PathBuf::from(rel),
                kind: if rel.starts_with("media/") {
                    super::results::MediaKind::Image
                } else {
                    super::results::MediaKind::Text
                },
                size: 100,
                modified: 1,
                provenance: MatchProvenance::default(),
                snippet: None,
                span: None,
            },
            vectors: index::f32_to_f16(vec),
            spans: Vec::new(),
        })
        .collect();
    hybrid::rank_semantic(&entries, query_vec, kind, 20)
        .into_iter()
        .map(|h| h.path.to_string_lossy().into_owned())
        .collect()
}

struct EvalSummary {
    sem_ndcg: f64,
    sem_recall: f64,
    hyb_ndcg: f64,
    hyb_recall: f64,
    sem_top1: Vec<Option<String>>,
    hyb_top1: Vec<Option<String>>,
}

/// Runs the paired BF16 vs. Balanced (Q8) retrieval quality, latency, and
/// throughput benchmark gate against real pinned models installed in
/// `STRIKEBRAIN_VIEWER_SEARCH_DIR`.
#[test]
#[ignore = "requires both BF16 and Balanced (Q8) models installed in STRIKEBRAIN_VIEWER_SEARCH_DIR"]
#[expect(
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    reason = "opt-in benchmark harness prints its full empirical report"
)]
fn paired_bf16_vs_q8_benchmark_gate() {
    let store = PathBuf::from(
        std::env::var_os("STRIKEBRAIN_VIEWER_SEARCH_DIR")
            .expect("set STRIKEBRAIN_VIEWER_SEARCH_DIR containing both BF16 and Balanced Q8 packs"),
    );
    assert!(
        pack::installed_for(&store, ModelProfile::FullBf16),
        "Full (BF16) pack must be installed in {}",
        store.display()
    );
    assert!(
        pack::installed_for(&store, ModelProfile::BalancedQ8),
        "Balanced (Q8) pack must be installed in {}",
        store.display()
    );

    let images = synth_images();
    let audios = synth_audios();
    let image_probes = synth_image_probes(&images);
    let audio_probes = synth_audio_probes(&audios);

    // Materialize a temporary workspace with all text + image fixtures so Hybrid RRF
    // exercises the real explorer::Tree filename ranker and SQLite FTS5 BM25 index.
    let tmp = tempfile::tempdir().unwrap();
    let root = explorer::canonical(tmp.path()).unwrap();
    for (rel, body) in DOCS {
        let abs = root.join(rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, body).unwrap();
    }
    for (rel, rgb) in &images {
        let abs = root.join(rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        rgb.save(&abs).unwrap();
    }
    let tree = explorer::scan(&root, ScanOptions::default(), &AtomicBool::new(false)).unwrap();
    let idx_store = tempfile::tempdir().unwrap();
    for profile in ModelProfile::ALL {
        let mut db = Index::open(idx_store.path(), profile, &root).unwrap();
        for (rel, body) in DOCS {
            let meta = std::fs::symlink_metadata(root.join(rel)).unwrap();
            db.upsert_text_for_test(
                rel,
                i64::try_from(meta.len()).unwrap(),
                index::file_stamp(&meta),
                body,
            )
            .unwrap();
        }
    }

    let bf16 = run_profile(
        &store,
        ModelProfile::FullBf16,
        &images,
        &audios,
        &image_probes,
        &audio_probes,
    );
    let q8 = run_profile(
        &store,
        ModelProfile::BalancedQ8,
        &images,
        &audios,
        &image_probes,
        &audio_probes,
    );

    // 1. Embedding Cosine Parity (BF16 vs. Balanced Q8)
    let mut text_cos = Vec::new();
    for (k, v_bf16) in &bf16.query_vecs {
        text_cos.push(cosine(v_bf16, &q8.query_vecs[k]));
    }
    for (k, v_bf16) in &bf16.doc_vecs {
        text_cos.push(cosine(v_bf16, &q8.doc_vecs[k]));
    }
    let mean_text_cos = text_cos.iter().sum::<f32>() / text_cos.len() as f32;
    let min_text_cos = text_cos.iter().copied().fold(f32::INFINITY, f32::min);

    let img_cos: Vec<f32> = bf16
        .image_vecs
        .iter()
        .map(|(k, v_bf16)| cosine(v_bf16, &q8.image_vecs[k]))
        .collect();
    let mean_img_cos = img_cos.iter().sum::<f32>() / img_cos.len() as f32;
    let min_img_cos = img_cos.iter().copied().fold(f32::INFINITY, f32::min);

    let audio_cos: Vec<f32> = bf16
        .audio_vecs
        .iter()
        .filter_map(|(k, v_bf16)| q8.audio_vecs.get(k).map(|v_q8| cosine(v_bf16, v_q8)))
        .collect();
    let audio_cos_stats = (!audio_cos.is_empty()).then(|| {
        let mean = audio_cos.iter().sum::<f32>() / audio_cos.len() as f32;
        let min = audio_cos.iter().copied().fold(f32::INFINITY, f32::min);
        (mean, min)
    });

    // 2. Semantic-only and Hybrid RRF Retrieval Evaluation (Text + Image)
    let mut bf16_corpus = bf16.doc_vecs.clone();
    bf16_corpus.extend(bf16.image_vecs.clone());
    let mut q8_corpus = q8.doc_vecs.clone();
    q8_corpus.extend(q8.image_vecs.clone());

    let eval_set = |run: &ProfileRun,
                    corpus: &HashMap<String, Vec<f32>>,
                    profile: ModelProfile,
                    queries: &[EvalQuery],
                    kind: KindFilter|
     -> EvalSummary {
        let mut sem_ndcg = 0.0;
        let mut sem_rec = 0.0;
        let mut hyb_ndcg = 0.0;
        let mut hyb_rec = 0.0;
        let mut sem_top1 = Vec::new();
        let mut hyb_top1 = Vec::new();

        for q in queries {
            let qv = &run.query_vecs[q.text];
            let sem_ranked = rank_semantic_keys(qv, corpus, kind);
            sem_ndcg += ndcg_at_k(&sem_ranked, q.relevant, 10);
            sem_rec += recall_at_k(&sem_ranked, q.relevant, 10);
            sem_top1.push(sem_ranked.first().cloned());

            // Full Hybrid RRF (filename + SQLite FTS5 + semantic)
            let query_obj = Query {
                text: q.text.to_owned(),
                kind,
                ..Query::default()
            };
            let (filenames, fts_hits, _) = hybrid::phase1_lexical(
                Some(idx_store.path()),
                profile,
                std::slice::from_ref(&root),
                &SearchScope::AllFolders,
                Some(&tree),
                &query_obj,
            )
            .unwrap();
            let sem_hits: Vec<Hit> = sem_ranked
                .iter()
                .map(|rel| Hit {
                    path: root.join(rel),
                    kind: if rel.starts_with("media/") {
                        super::results::MediaKind::Image
                    } else {
                        super::results::MediaKind::Text
                    },
                    size: 100,
                    modified: 1,
                    provenance: MatchProvenance {
                        semantic: true,
                        ..MatchProvenance::default()
                    },
                    snippet: None,
                    span: None,
                })
                .collect();
            let fused: Vec<String> = hybrid::fuse_rrf(&filenames, &fts_hits, &sem_hits, 10)
                .into_iter()
                .filter_map(|h| {
                    h.path
                        .strip_prefix(&root)
                        .ok()
                        .map(|p| p.to_string_lossy().replace('\\', "/"))
                })
                .collect();
            hyb_ndcg += ndcg_at_k(&fused, q.relevant, 10);
            hyb_rec += recall_at_k(&fused, q.relevant, 10);
            hyb_top1.push(fused.first().cloned());
        }
        let n = queries.len() as f64;
        EvalSummary {
            sem_ndcg: sem_ndcg / n,
            sem_recall: sem_rec / n,
            hyb_ndcg: hyb_ndcg / n,
            hyb_recall: hyb_rec / n,
            sem_top1,
            hyb_top1,
        }
    };

    let bf_text = eval_set(
        &bf16,
        &bf16_corpus,
        ModelProfile::FullBf16,
        TEXT_QUERIES,
        KindFilter::Text,
    );
    let q8_text = eval_set(
        &q8,
        &q8_corpus,
        ModelProfile::BalancedQ8,
        TEXT_QUERIES,
        KindFilter::Text,
    );

    let ident_queries: Vec<EvalQuery> = TEXT_QUERIES
        .iter()
        .filter(|q| q.category == "identifier")
        .map(|q| EvalQuery {
            text: q.text,
            relevant: q.relevant,
            category: q.category,
        })
        .collect();
    let q8_ident = eval_set(
        &q8,
        &q8_corpus,
        ModelProfile::BalancedQ8,
        &ident_queries,
        KindFilter::Text,
    );
    let bf_ident = eval_set(
        &bf16,
        &bf16_corpus,
        ModelProfile::FullBf16,
        &ident_queries,
        KindFilter::Text,
    );

    let bf_img = eval_set(
        &bf16,
        &bf16_corpus,
        ModelProfile::FullBf16,
        IMAGE_QUERIES,
        KindFilter::Images,
    );
    let q8_img = eval_set(
        &q8,
        &q8_corpus,
        ModelProfile::BalancedQ8,
        IMAGE_QUERIES,
        KindFilter::Images,
    );

    let top1_flips_sem = bf_text
        .sem_top1
        .iter()
        .chain(&bf_img.sem_top1)
        .zip(q8_text.sem_top1.iter().chain(&q8_img.sem_top1))
        .filter(|(a, b)| a != b)
        .count();
    let top1_flips_hyb = bf_text
        .hyb_top1
        .iter()
        .chain(&bf_img.hyb_top1)
        .zip(q8_text.hyb_top1.iter().chain(&q8_img.hyb_top1))
        .filter(|(a, b)| a != b)
        .count();
    let total_paired_queries = TEXT_QUERIES.len() + IMAGE_QUERIES.len();

    // 3. Same-Modal Similarity (Image <-> Image and Audio <-> Audio)
    let eval_nn =
        |probes: &[(String, Vec<f32>)], gallery: &HashMap<String, Vec<f32>>| -> (f64, usize) {
            let mut ndcg_sum = 0.0;
            let mut top1_hits = 0_usize;
            for (expected, pv) in probes {
                let mut scored: Vec<(String, f32)> = gallery
                    .iter()
                    .map(|(k, v)| (k.clone(), cosine(pv, v)))
                    .collect();
                scored.sort_by(|a, b| b.1.total_cmp(&a.1));
                let ranked: Vec<String> = scored.into_iter().map(|(k, _)| k).collect();
                ndcg_sum += ndcg_at_k(&ranked, &[expected.as_str()], 10);
                if ranked.first() == Some(expected) {
                    top1_hits += 1;
                }
            }
            (ndcg_sum / probes.len() as f64, top1_hits)
        };
    let (bf_i2i_ndcg, bf_i2i_top1) = eval_nn(&bf16.image_probe_vecs, &bf16.image_vecs);
    let (q8_i2i_ndcg, q8_i2i_top1) = eval_nn(&q8.image_probe_vecs, &q8.image_vecs);
    let q8_a2a = if q8.audio_probe_vecs.is_empty() {
        None
    } else {
        Some(eval_nn(&q8.audio_probe_vecs, &q8.audio_vecs))
    };

    // 4. Audio Modality Evaluation (Balanced Q8 + Audio encoder)
    let mut audio_ndcg = None;
    let mut audio_rec = None;
    if !q8.audio_vecs.is_empty() {
        let mut ndcg_sum = 0.0;
        let mut rec_sum = 0.0;
        for q in AUDIO_QUERIES {
            let qv = &q8.query_vecs[q.text];
            let mut scored: Vec<(String, f32)> = q8
                .audio_vecs
                .iter()
                .map(|(k, v)| (k.clone(), cosine(qv, v)))
                .collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1));
            let ranked: Vec<String> = scored.into_iter().map(|(k, _)| k).collect();
            ndcg_sum += ndcg_at_k(&ranked, q.relevant, 10);
            rec_sum += recall_at_k(&ranked, q.relevant, 10);
        }
        audio_ndcg = Some(ndcg_sum / AUDIO_QUERIES.len() as f64);
        audio_rec = Some(rec_sum / AUDIO_QUERIES.len() as f64);
    }

    let bf_p50 = percentile_ms(&bf16.query_latencies_ms, 0.50);
    let bf_p95 = percentile_ms(&bf16.query_latencies_ms, 0.95);
    let q8_p50 = percentile_ms(&q8.query_latencies_ms, 0.50);
    let q8_p95 = percentile_ms(&q8.query_latencies_ms, 0.95);
    let bf_docs_s = DOCS.len() as f64 / (bf16.doc_batch_ms / 1000.0);
    let q8_docs_s = DOCS.len() as f64 / (q8.doc_batch_ms / 1000.0);
    let bf_kb_s = (bf16.doc_bytes as f64 / 1024.0) / (bf16.doc_batch_ms / 1000.0);
    let q8_kb_s = (q8.doc_bytes as f64 / 1024.0) / (q8.doc_batch_ms / 1000.0);
    let bf_rss_mib = bf16.worker_rss_bytes as f64 / (1024.0 * 1024.0);
    let q8_rss_mib = q8.worker_rss_bytes as f64 / (1024.0 * 1024.0);
    let worker_rss_ratio = bf16.worker_rss_bytes as f64 / q8.worker_rss_bytes as f64;

    println!("\n=== Paired BF16 vs. Balanced (Q8) Benchmark Gate ===");
    println!(
        "Cosine parity: text mean={mean_text_cos:.5} (min={min_text_cos:.5}), image mean={mean_img_cos:.5} (min={min_img_cos:.5})"
    );
    if let Some((mean_audio_cos, min_audio_cos)) = audio_cos_stats {
        println!(
            "Audio parity:  mean={mean_audio_cos:.5} (min={min_audio_cos:.5}, n={})",
            audio_cos.len()
        );
    }
    println!(
        "Worker RSS:    BF16={bf_rss_mib:.1} MiB | Q8={q8_rss_mib:.1} MiB | reduction={worker_rss_ratio:.2}x (gate >= {MIN_WORKER_RSS_REDUCTION:.2}x)"
    );
    println!(
        "Text Semantic:   BF16 NDCG@10={:.4} Rec@10={:.4} | Q8 NDCG@10={:.4} Rec@10={:.4}",
        bf_text.sem_ndcg, bf_text.sem_recall, q8_text.sem_ndcg, q8_text.sem_recall
    );
    println!(
        "Text Hybrid RRF: BF16 NDCG@10={:.4} Rec@10={:.4} | Q8 NDCG@10={:.4} Rec@10={:.4}",
        bf_text.hyb_ndcg, bf_text.hyb_recall, q8_text.hyb_ndcg, q8_text.hyb_recall
    );
    println!(
        "Identifiers:     BF16 Sem={:.4} Hyb={:.4} | Q8 Sem={:.4} Hyb={:.4}",
        bf_ident.sem_ndcg, bf_ident.hyb_ndcg, q8_ident.sem_ndcg, q8_ident.hyb_ndcg
    );
    println!(
        "Image Semantic:  BF16 NDCG@10={:.4} Rec@10={:.4} | Q8 NDCG@10={:.4} Rec@10={:.4}",
        bf_img.sem_ndcg, bf_img.sem_recall, q8_img.sem_ndcg, q8_img.sem_recall
    );
    println!(
        "Image Hybrid:    BF16 NDCG@10={:.4} Rec@10={:.4} | Q8 NDCG@10={:.4} Rec@10={:.4}",
        bf_img.hyb_ndcg, bf_img.hyb_recall, q8_img.hyb_ndcg, q8_img.hyb_recall
    );
    println!(
        "Image <-> Image: BF16 NDCG@10={bf_i2i_ndcg:.4} Top1={bf_i2i_top1}/{} | Q8 NDCG@10={q8_i2i_ndcg:.4} Top1={q8_i2i_top1}/{}",
        image_probes.len(),
        image_probes.len()
    );
    println!(
        "Top-1 flips (n={total_paired_queries}): semantic={top1_flips_sem}, hybrid={top1_flips_hyb}"
    );
    if let (Some(n), Some(r), Some(ms)) = (audio_ndcg, audio_rec, q8.audio_ms_avg) {
        println!("Audio (Q8):      NDCG@10={n:.4}, Rec@10={r:.4}, avg encode={ms:.1} ms/clip");
    }
    if let Some((a2a_ndcg, a2a_top1)) = q8_a2a {
        println!(
            "Audio <-> Audio: Q8 NDCG@10={a2a_ndcg:.4} Top1={a2a_top1}/{}",
            audio_probes.len()
        );
    }
    println!(
        "Latency & Throughput:\n  BF16: load={:.1} ms, query p50={bf_p50:.1} ms p95={bf_p95:.1} ms, docs={bf_docs_s:.1}/s ({bf_kb_s:.1} KB/s), img={:.1} ms/img\n  Q8:   load={:.1} ms, query p50={q8_p50:.1} ms p95={q8_p95:.1} ms, docs={q8_docs_s:.1}/s ({q8_kb_s:.1} KB/s), img={:.1} ms/img",
        bf16.load_ms, bf16.image_ms_avg, q8.load_ms, q8.image_ms_avg
    );

    if let Some(report_path) = std::env::var_os("STRIKEBRAIN_PARITY_REPORT") {
        let json = serde_json::json!({
            "mean_text_cosine": mean_text_cos,
            "min_text_cosine": min_text_cos,
            "mean_image_cosine": mean_img_cos,
            "min_image_cosine": min_img_cos,
            "mean_audio_cosine": audio_cos_stats.map(|(m, _)| m),
            "min_audio_cosine": audio_cos_stats.map(|(_, m)| m),
            "worker_rss_ratio": worker_rss_ratio,
            "bf16": {
                "load_ms": bf16.load_ms,
                "worker_rss_bytes": bf16.worker_rss_bytes,
                "query_p50_ms": bf_p50,
                "query_p95_ms": bf_p95,
                "docs_per_sec": bf_docs_s,
                "image_ms_avg": bf16.image_ms_avg,
                "audio_ms_avg": bf16.audio_ms_avg,
                "text_sem_ndcg10": bf_text.sem_ndcg,
                "text_hyb_ndcg10": bf_text.hyb_ndcg,
                "identifier_sem_ndcg10": bf_ident.sem_ndcg,
                "identifier_hyb_ndcg10": bf_ident.hyb_ndcg,
                "image_sem_ndcg10": bf_img.sem_ndcg,
                "image_hyb_ndcg10": bf_img.hyb_ndcg,
                "image_to_image_ndcg10": bf_i2i_ndcg,
            },
            "q8": {
                "load_ms": q8.load_ms,
                "worker_rss_bytes": q8.worker_rss_bytes,
                "query_p50_ms": q8_p50,
                "query_p95_ms": q8_p95,
                "docs_per_sec": q8_docs_s,
                "image_ms_avg": q8.image_ms_avg,
                "audio_ms_avg": q8.audio_ms_avg,
                "text_sem_ndcg10": q8_text.sem_ndcg,
                "text_hyb_ndcg10": q8_text.hyb_ndcg,
                "identifier_sem_ndcg10": q8_ident.sem_ndcg,
                "identifier_hyb_ndcg10": q8_ident.hyb_ndcg,
                "image_sem_ndcg10": q8_img.sem_ndcg,
                "image_hyb_ndcg10": q8_img.hyb_ndcg,
                "image_to_image_ndcg10": q8_i2i_ndcg,
                "audio_ndcg10": audio_ndcg,
                "audio_to_audio_ndcg10": q8_a2a.map(|(n, _)| n),
            },
            "top1_flips_semantic": top1_flips_sem,
            "top1_flips_hybrid": top1_flips_hyb,
        });
        std::fs::write(report_path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    }

    // Hard ENG-14 quality gates:
    assert!(
        mean_text_cos >= 0.99,
        "Q8 text mean cosine {mean_text_cos:.5} dropped below 0.99 gate"
    );
    assert!(
        mean_img_cos >= 0.99,
        "Q8 image mean cosine {mean_img_cos:.5} dropped below 0.99 gate"
    );
    let text_ndcg_delta = (bf_text.hyb_ndcg - q8_text.hyb_ndcg).abs();
    let img_ndcg_delta = (bf_img.hyb_ndcg - q8_img.hyb_ndcg).abs();
    assert!(
        text_ndcg_delta < 0.01,
        "Q8 text Hybrid NDCG@10 delta {text_ndcg_delta:.4} exceeded 1% gate"
    );
    assert!(
        img_ndcg_delta < 0.01,
        "Q8 image Hybrid NDCG@10 delta {img_ndcg_delta:.4} exceeded 1% gate"
    );
    assert!(
        q8_ident.hyb_ndcg >= q8_ident.sem_ndcg && q8_ident.hyb_ndcg >= 0.99,
        "Hybrid RRF ({:.4}) must match or beat semantic-only ({:.4}) on identifier queries",
        q8_ident.hyb_ndcg,
        q8_ident.sem_ndcg
    );
    assert!(
        (bf_i2i_ndcg - q8_i2i_ndcg).abs() < 0.01 && q8_i2i_ndcg >= 0.99,
        "Image <-> Image similarity gate failed: BF16={bf_i2i_ndcg:.4}, Q8={q8_i2i_ndcg:.4}"
    );
    if let Some((a2a_ndcg, _)) = q8_a2a {
        assert!(
            a2a_ndcg >= 0.99,
            "Audio <-> Audio similarity gate failed: Q8={a2a_ndcg:.4}"
        );
    }
    if let Some((mean_audio_cos, _)) = audio_cos_stats {
        assert!(
            mean_audio_cos >= 0.99,
            "Q8 audio mean cosine {mean_audio_cos:.5} dropped below 0.99 gate"
        );
    }
    assert!(
        worker_rss_ratio >= MIN_WORKER_RSS_REDUCTION,
        "Q8 llama-server RSS reduction {worker_rss_ratio:.2}x (BF16={bf_rss_mib:.1} MiB, Q8={q8_rss_mib:.1} MiB) dropped below {MIN_WORKER_RSS_REDUCTION:.2}x gate"
    );
}

#[test]
fn ndcg_and_recall_metrics_compute_exact_ranking_scores() {
    let ranked = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
    assert!((ndcg_at_k(&ranked, &["a"], 10) - 1.0).abs() < 1e-9);
    assert!((ndcg_at_k(&ranked, &["b"], 10) - (1.0 / 3.0_f64.log2())).abs() < 1e-9);
    assert!((ndcg_at_k(&ranked, &["missing"], 10) - 0.0).abs() < 1e-9);
    assert!((recall_at_k(&ranked, &["a", "c", "missing"], 10) - (2.0 / 3.0)).abs() < 1e-9);
    assert!((percentile_ms(&[10.0, 20.0, 30.0, 40.0, 50.0], 0.5) - 30.0).abs() < 1e-9);
}

#[test]
fn process_resident_bytes_measures_current_process() {
    let bytes = process_resident_bytes(std::process::id()).expect("measure current process RSS");
    assert!(
        bytes >= 1024 * 1024,
        "expected at least 1 MiB RSS, got {bytes}"
    );
    assert_eq!(parse_positive_u64("  4096\n", "test").unwrap(), 4096);
    parse_positive_u64("0", "test").unwrap_err();
    parse_positive_u64("", "test").unwrap_err();
}
