use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use explorer::KindFilter;

use super::backend::WIDTH;
use super::pack::ModelProfile;
use super::results::{FileFilter, Hit, SearchOptions, Sensitivity};
use super::slab::dot;
use super::{SearchScope, slab_cache};
use crate::persist::SavedConcept;

const L2_LAMBDA: f32 = 0.05;
const STEPS: usize = 60;
const STEP_SIZE: f32 = 1.5;
const MOMENTUM: f32 = 0.85;
const MAX_BACKGROUND_SAMPLES: usize = 256;
const BACKGROUND_MASS_WITH_NEGATIVES: f32 = 0.15;
const BACKGROUND_MASS_ONLY_POSITIVES: f32 = 0.65;

#[must_use]
pub(crate) fn sigmoid(z: f32) -> f32 {
    if z >= 0.0 {
        1.0 / (1.0 + (-z).exp())
    } else {
        let ez = z.exp();
        ez / (1.0 + ez)
    }
}

#[must_use]
pub(crate) fn unit_direction(weights: &[f32]) -> Option<[f32; WIDTH]> {
    if weights.len() != WIDTH {
        return None;
    }
    let norm = weights.iter().map(|&v| v * v).sum::<f32>().sqrt();
    if !norm.is_finite() || norm <= f32::EPSILON {
        return None;
    }
    let mut out = [0.0_f32; WIDTH];
    for (dst, &src) in out.iter_mut().zip(weights) {
        *dst = src / norm;
    }
    Some(out)
}

#[must_use]
pub(crate) const fn min_probability_for(sensitivity: Sensitivity) -> f32 {
    match sensitivity {
        Sensitivity::Broad => 0.30,
        Sensitivity::Balanced => 0.50,
        Sensitivity::Strict => 0.65,
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "training sample counts fit comfortably in f32 mantissa"
)]
#[must_use]
pub(crate) fn train_linear_probe(
    positives: &[[f32; WIDTH]],
    negatives: &[[f32; WIDTH]],
    background: &[[f32; WIDTH]],
) -> Option<(Vec<f32>, f32)> {
    if positives.is_empty() {
        return None;
    }

    let pos_mean = mean_unit(positives)?;
    if negatives.is_empty() && background.is_empty() {
        let weights: Vec<f32> = pos_mean.iter().map(|&v| v * 4.0).collect();
        return Some((weights, -2.0));
    }

    let mut samples: Vec<(&[f32; WIDTH], f32, f32)> =
        Vec::with_capacity(positives.len() + negatives.len() + background.len());
    let pos_each = 1.0 / (positives.len() as f32);
    for vec in positives {
        samples.push((vec, 1.0, pos_each));
    }

    if negatives.is_empty() {
        let bg_each = BACKGROUND_MASS_ONLY_POSITIVES / (background.len() as f32);
        for vec in background {
            samples.push((vec, -1.0, bg_each));
        }
    } else {
        let neg_mass = if background.is_empty() {
            1.0
        } else {
            1.0 - BACKGROUND_MASS_WITH_NEGATIVES
        };
        let neg_each = neg_mass / (negatives.len() as f32);
        for vec in negatives {
            samples.push((vec, -1.0, neg_each));
        }
        if !background.is_empty() {
            let bg_each = BACKGROUND_MASS_WITH_NEGATIVES / (background.len() as f32);
            for vec in background {
                samples.push((vec, -1.0, bg_each));
            }
        }
    }

    let total_weight: f32 = samples.iter().map(|&(_, _, w)| w).sum();
    let inv_total = 1.0 / total_weight.max(f32::EPSILON);

    let mut w = [0.0_f32; WIDTH];
    let neg_anchor = if negatives.is_empty() {
        mean_unit(background)
    } else {
        mean_unit(negatives)
    };
    if let Some(neg_mean) = neg_anchor {
        for i in 0..WIDTH {
            w[i] = pos_mean[i] - neg_mean[i];
        }
        let norm = w.iter().map(|&v| v * v).sum::<f32>().sqrt();
        if norm > f32::EPSILON {
            for val in &mut w {
                *val /= norm;
            }
        }
    } else {
        w = pos_mean;
    }

    let mut b = 0.0_f32;
    let mut vel_w = [0.0_f32; WIDTH];
    let mut vel_b = 0.0_f32;
    let mut look_w = [0.0_f32; WIDTH];
    let mut grad_w = [0.0_f32; WIDTH];

    for _ in 0..STEPS {
        for i in 0..WIDTH {
            look_w[i] = MOMENTUM * vel_w[i] + w[i];
        }
        let look_b = MOMENTUM * vel_b + b;

        grad_w.fill(0.0);
        let mut grad_b = 0.0_f32;
        for &(x, y, sample_w) in &samples {
            let margin = dot(&look_w, x) + look_b;
            let coeff = -y * sample_w * sigmoid(-y * margin) * inv_total;
            for i in 0..WIDTH {
                grad_w[i] += coeff * x[i];
            }
            grad_b += coeff;
        }
        for i in 0..WIDTH {
            grad_w[i] += L2_LAMBDA * look_w[i];
            vel_w[i] = MOMENTUM * vel_w[i] - STEP_SIZE * grad_w[i];
            w[i] += vel_w[i];
        }
        vel_b = MOMENTUM * vel_b - STEP_SIZE * grad_b;
        b += vel_b;
    }

    if !b.is_finite() || w.iter().any(|v| !v.is_finite()) {
        return None;
    }
    Some((w.to_vec(), b))
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TrainedConcept {
    pub weights: Vec<f32>,
    pub bias: f32,
    pub example_vectors: BTreeMap<PathBuf, Vec<f32>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TrainOutcome {
    Trained(TrainedConcept),
    MissingExamples,
    NotIndexed,
}

fn cached_vector(cached: &BTreeMap<PathBuf, Vec<f32>>, path: &Path) -> Option<[f32; WIDTH]> {
    let raw = cached.get(path)?;
    if raw.len() != WIDTH || !raw.iter().all(|v| v.is_finite()) {
        return None;
    }
    let mut out = [0.0_f32; WIDTH];
    out.copy_from_slice(raw);
    Some(out)
}

pub(crate) fn train_concept_from_roots(
    store: &Path,
    profile: ModelProfile,
    roots: &[PathBuf],
    positives: &[PathBuf],
    negatives: &[PathBuf],
    cached: &BTreeMap<PathBuf, Vec<f32>>,
    require_all_examples: bool,
) -> Result<TrainOutcome> {
    if positives.is_empty() || roots.is_empty() {
        return Ok(TrainOutcome::NotIndexed);
    }

    let mut slabs = Vec::with_capacity(roots.len());
    for root in roots {
        slabs.push(slab_cache::get_or_load(store, profile, root)?);
    }

    let mut pos_vecs = Vec::with_capacity(positives.len());
    let mut neg_vecs = Vec::with_capacity(negatives.len());
    let mut example_vectors = BTreeMap::new();
    let mut excluded: HashSet<&Path> = HashSet::with_capacity(positives.len() + negatives.len());

    for path in positives {
        excluded.insert(path.as_path());
        if let Some(vec) = lookup_centroid(&slabs, path).or_else(|| cached_vector(cached, path)) {
            pos_vecs.push(vec);
            example_vectors.insert(path.clone(), vec.to_vec());
        } else if require_all_examples {
            return Ok(TrainOutcome::MissingExamples);
        }
    }
    for path in negatives {
        excluded.insert(path.as_path());
        if let Some(vec) = lookup_centroid(&slabs, path).or_else(|| cached_vector(cached, path)) {
            neg_vecs.push(vec);
            example_vectors.insert(path.clone(), vec.to_vec());
        } else if require_all_examples {
            return Ok(TrainOutcome::MissingExamples);
        }
    }
    if pos_vecs.is_empty() {
        return Ok(TrainOutcome::NotIndexed);
    }

    let per_root = (MAX_BACKGROUND_SAMPLES / slabs.len().max(1)).max(16);
    let mut background = Vec::new();
    for slab in &slabs {
        let guard = slab
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        background.extend(guard.sample_background_centroids(&excluded, per_root));
        if background.len() >= MAX_BACKGROUND_SAMPLES {
            background.truncate(MAX_BACKGROUND_SAMPLES);
            break;
        }
    }

    Ok(
        train_linear_probe(&pos_vecs, &neg_vecs, &background).map_or(
            TrainOutcome::NotIndexed,
            |(weights, bias)| {
                TrainOutcome::Trained(TrainedConcept {
                    weights,
                    bias,
                    example_vectors,
                })
            },
        ),
    )
}

#[derive(Clone, Debug)]
pub(crate) struct ConceptSearch {
    pub hits: Vec<Hit>,
    pub indexed: usize,
    pub direction: Option<[f32; WIDTH]>,
    pub capped: bool,
}

pub(crate) fn score_concept_roots(
    store: &Path,
    profile: ModelProfile,
    roots: &[PathBuf],
    scope: &SearchScope,
    concept: &SavedConcept,
    kind: KindFilter,
    options: SearchOptions,
) -> Result<ConceptSearch> {
    if roots.is_empty() {
        return Ok(ConceptSearch {
            hits: Vec::new(),
            indexed: 0,
            direction: None,
            capped: false,
        });
    }

    let (weights, bias) = if concept.weights.len() == WIDTH
        && concept.bias.is_finite()
        && concept.weights.iter().all(|v| v.is_finite())
    {
        (concept.weights.clone(), concept.bias)
    } else if let TrainOutcome::Trained(trained) = train_concept_from_roots(
        store,
        profile,
        roots,
        &concept.positives,
        &concept.negatives,
        &concept.example_vectors,
        false,
    )? {
        (trained.weights, trained.bias)
    } else {
        return Ok(ConceptSearch {
            hits: Vec::new(),
            indexed: 0,
            direction: None,
            capped: false,
        });
    };

    let min_prob = min_probability_for(options.sensitivity);
    let limit = options.limit.count();
    let probe_limit = limit.saturating_add(1);
    let filter = FileFilter::new(kind, options);
    let scope_dir = match scope {
        SearchScope::AllFolders => None,
        SearchScope::Folder(dir) => Some(dir.as_path()),
    };

    let mut combined: Vec<(f32, Hit)> = Vec::new();
    let mut indexed = 0_usize;
    for root in roots {
        let root_scope = match scope_dir {
            None => None,
            Some(dir) if dir.starts_with(root) => Some(dir),
            Some(dir) if root.starts_with(dir) => None,
            Some(_) => continue,
        };
        let slab = slab_cache::get_or_load(store, profile, root)?;
        let guard = slab
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        indexed += root_scope.map_or_else(
            || guard.indexed_count(kind),
            |dir| guard.indexed_count_in_scope(kind, dir),
        );
        combined.extend(guard.rank_linear_probe(
            root_scope,
            &weights,
            bias,
            filter,
            min_prob,
            probe_limit,
        ));
    }

    combined.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.path.cmp(&b.1.path)));
    let mut seen = HashSet::with_capacity(combined.len().min(probe_limit));
    let mut hits = Vec::with_capacity(combined.len().min(limit));
    let mut capped = false;
    for (_, hit) in combined {
        if seen.insert(hit.path.clone()) {
            if hits.len() >= limit {
                capped = true;
                break;
            }
            hits.push(hit);
        }
    }

    Ok(ConceptSearch {
        hits,
        indexed,
        direction: unit_direction(&weights),
        capped,
    })
}

fn lookup_centroid(
    slabs: &[std::sync::Arc<std::sync::RwLock<super::slab::VectorSlab>>],
    path: &Path,
) -> Option<[f32; WIDTH]> {
    for slab in slabs {
        let guard = slab
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(vec) = guard.centroid_for(path) {
            return Some(vec);
        }
    }
    None
}

fn mean_unit(vectors: &[[f32; WIDTH]]) -> Option<[f32; WIDTH]> {
    if vectors.is_empty() {
        return None;
    }
    let mut sum = [0.0_f32; WIDTH];
    for vec in vectors {
        for (acc, &val) in sum.iter_mut().zip(vec) {
            *acc += val;
        }
    }
    let norm = sum.iter().map(|&v| v * v).sum::<f32>().sqrt();
    if !norm.is_finite() || norm <= f32::EPSILON {
        return None;
    }
    for val in &mut sum {
        *val /= norm;
    }
    Some(sum)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Indexed;

    fn basis(axis_a: usize, w_a: f32, axis_b: usize, w_b: f32) -> [f32; WIDTH] {
        let mut v = [0.0_f32; WIDTH];
        v[axis_a] = w_a;
        v[axis_b] = w_b;
        let norm = v.iter().map(|&x| x * x).sum::<f32>().sqrt();
        for x in &mut v {
            *x /= norm;
        }
        v
    }

    #[test]
    fn linear_probe_separates_few_shot_clusters_deterministically() {
        let pos = [
            basis(0, 1.0, 2, 0.2),
            basis(0, 0.9, 3, 0.3),
            basis(0, 0.95, 4, -0.2),
        ];
        let neg = [
            basis(1, 1.0, 2, 0.2),
            basis(1, 0.9, 3, -0.3),
            basis(1, 0.95, 4, 0.2),
        ];
        let (w1, b1) = train_linear_probe(&pos, &neg, &[]).unwrap();
        let (w2, b2) = train_linear_probe(&pos, &neg, &[]).unwrap();
        assert_eq!(w1, w2);
        assert!((b1 - b2).abs() < f32::EPSILON);

        let test_pos = basis(0, 0.92, 5, 0.25);
        let test_neg = basis(1, 0.92, 5, 0.25);
        let p_pos = sigmoid(dot(w1.as_slice().try_into().unwrap(), &test_pos) + b1);
        let p_neg = sigmoid(dot(w1.as_slice().try_into().unwrap(), &test_neg) + b1);
        assert!(p_pos > 0.75, "expected positive prob > 0.75, got {p_pos}");
        assert!(p_neg < 0.25, "expected negative prob < 0.25, got {p_neg}");
    }

    #[test]
    fn active_learning_negative_example_demotes_confounder() {
        let pos = [basis(0, 0.8, 1, 0.6), basis(0, 0.85, 2, 0.5)];
        let confounder = basis(0, 0.5, 1, 0.85);
        let target = basis(0, 0.9, 2, 0.4);
        let bg = [basis(10, 1.0, 11, 0.1), basis(12, 1.0, 13, 0.1)];

        let (w_before, b_before) = train_linear_probe(&pos, &[], &bg).unwrap();
        let p_conf_before =
            sigmoid(dot(w_before.as_slice().try_into().unwrap(), &confounder) + b_before);

        let (w_after, b_after) = train_linear_probe(&pos, &[confounder], &bg).unwrap();
        let p_conf_after =
            sigmoid(dot(w_after.as_slice().try_into().unwrap(), &confounder) + b_after);
        let p_target_after =
            sigmoid(dot(w_after.as_slice().try_into().unwrap(), &target) + b_after);

        assert!(p_conf_after < p_conf_before);
        assert!(p_target_after > p_conf_after + 0.2);
    }

    #[test]
    fn score_concept_roots_ranks_matching_files_and_exposes_compass_direction() {
        let fixture = Indexed::new(&[
            ("hero_a.txt", basis(0, 1.0, 4, 0.1).to_vec()),
            ("hero_b.txt", basis(0, 0.95, 5, 0.2).to_vec()),
            ("candidate.txt", basis(0, 0.9, 6, 0.2).to_vec()),
            ("noise_a.txt", basis(1, 1.0, 7, 0.1).to_vec()),
            ("noise_b.txt", basis(2, 1.0, 8, 0.1).to_vec()),
        ]);
        let roots = vec![fixture.root.clone()];
        let positives = vec![
            fixture.root.join("hero_a.txt"),
            fixture.root.join("hero_b.txt"),
        ];
        let negatives = vec![fixture.root.join("noise_a.txt")];
        let TrainOutcome::Trained(trained) = train_concept_from_roots(
            fixture.store.path(),
            ModelProfile::BalancedQ8,
            &roots,
            &positives,
            &negatives,
            &BTreeMap::new(),
            false,
        )
        .unwrap() else {
            panic!("expected trained concept");
        };

        let concept = SavedConcept {
            id: "concept-1".into(),
            name: "Hero".into(),
            positives,
            negatives,
            weights: trained.weights,
            bias: trained.bias,
            example_vectors: trained.example_vectors,
        };
        let found = score_concept_roots(
            fixture.store.path(),
            ModelProfile::BalancedQ8,
            &roots,
            &SearchScope::AllFolders,
            &concept,
            KindFilter::All,
            SearchOptions::default(),
        )
        .unwrap();

        assert_eq!(found.indexed, 5);
        assert!(found.direction.is_some());
        assert!(!found.capped);
        let paths: Vec<&Path> = found.hits.iter().map(|h| h.path.as_path()).collect();
        assert!(paths.contains(&fixture.root.join("candidate.txt").as_path()));
        assert!(!paths.contains(&fixture.root.join("noise_a.txt").as_path()));
    }

    #[test]
    fn refining_a_concept_with_a_closed_folder_keeps_cached_example_vectors() {
        let folder_a = Indexed::new(&[
            ("pos_a.txt", basis(0, 1.0, 4, 0.1).to_vec()),
            ("extra_neg.txt", basis(2, 1.0, 5, 0.1).to_vec()),
        ]);
        let folder_b = Indexed::new(&[
            ("pos_b.txt", basis(0, 0.95, 6, 0.2).to_vec()),
            ("neg_b.txt", basis(1, 1.0, 7, 0.1).to_vec()),
        ]);
        let both_roots = vec![folder_a.root.clone(), folder_b.root.clone()];
        let pos_a = folder_a.root.join("pos_a.txt");
        let pos_b = folder_b.root.join("pos_b.txt");
        let neg_b = folder_b.root.join("neg_b.txt");
        let extra_neg = folder_a.root.join("extra_neg.txt");

        crate::search::seed_vectors_for_test(
            folder_a.store.path(),
            &folder_b.root,
            &[
                (&pos_b, basis(0, 0.95, 6, 0.2).to_vec(), Vec::new()),
                (&neg_b, basis(1, 1.0, 7, 0.1).to_vec(), Vec::new()),
            ],
        )
        .unwrap();

        let TrainOutcome::Trained(initial) = train_concept_from_roots(
            folder_a.store.path(),
            ModelProfile::BalancedQ8,
            &both_roots,
            &[pos_a.clone(), pos_b.clone()],
            std::slice::from_ref(&neg_b),
            &BTreeMap::new(),
            false,
        )
        .unwrap() else {
            panic!("initial train should succeed");
        };
        assert_eq!(initial.example_vectors.len(), 3);

        let TrainOutcome::Trained(refined) = train_concept_from_roots(
            folder_a.store.path(),
            ModelProfile::BalancedQ8,
            std::slice::from_ref(&folder_a.root),
            &[pos_a.clone(), pos_b.clone()],
            &[neg_b.clone(), extra_neg.clone()],
            &initial.example_vectors,
            true,
        )
        .unwrap() else {
            panic!("refine with cached vectors should succeed");
        };
        assert_eq!(refined.example_vectors.len(), 4);
        assert!(refined.example_vectors.contains_key(&pos_b));
        assert!(refined.example_vectors.contains_key(&neg_b));

        let legacy = train_concept_from_roots(
            folder_a.store.path(),
            ModelProfile::BalancedQ8,
            std::slice::from_ref(&folder_a.root),
            &[pos_a, pos_b],
            &[neg_b, extra_neg],
            &BTreeMap::new(),
            true,
        )
        .unwrap();
        assert_eq!(legacy, TrainOutcome::MissingExamples);
    }

    #[test]
    fn a_concept_counts_the_files_of_its_scope_alone() {
        let fixture = Indexed::new(&[
            ("sea/a.txt", basis(0, 1.0, 4, 0.1).to_vec()),
            ("sea/b.png", basis(0, 1.0, 5, 0.1).to_vec()),
            ("seaside.txt", basis(0, 1.0, 6, 0.1).to_vec()),
        ]);
        let concept = SavedConcept {
            id: "concept-1".into(),
            name: "Sea".into(),
            positives: Vec::new(),
            negatives: Vec::new(),
            weights: basis(0, 1.0, 4, 0.1).to_vec(),
            bias: 0.0,
            example_vectors: BTreeMap::new(),
        };
        let indexed = |scope: SearchScope, kind| {
            let found = score_concept_roots(
                fixture.store.path(),
                ModelProfile::BalancedQ8,
                std::slice::from_ref(&fixture.root),
                &scope,
                &concept,
                kind,
                SearchOptions::default(),
            )
            .unwrap();
            assert_eq!(found.hits.len(), found.indexed);
            found.indexed
        };
        let sea = SearchScope::Folder(fixture.root.join("sea"));
        assert_eq!(indexed(SearchScope::AllFolders, KindFilter::All), 3);
        assert_eq!(indexed(sea.clone(), KindFilter::All), 2);
        assert_eq!(indexed(sea, KindFilter::Images), 1);
    }
}
