use std::collections::HashMap;

use super::registry::{CommandCategory, CommandPaletteVisibility, CommandSpec, SafetyTier};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MatchResult {
    pub(crate) command_index: usize,
    pub(crate) score: i64,
    pub(crate) title_indices: Vec<usize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SearchQuery<'a> {
    pub(crate) text: &'a str,
    pub(crate) category: Option<CommandCategory>,
    pub(crate) max_tier: Option<SafetyTier>,
    pub(crate) include_hidden_internal: bool,
    pub(crate) mcp_only: bool,
    pub(crate) limit: usize,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FuzzyHit {
    pub(crate) score: i64,
    pub(crate) indices: Vec<usize>,
}

#[must_use]
pub(crate) fn fuzzy_match(query: &str, text: &str) -> Option<FuzzyHit> {
    let q_chars: Vec<char> = query
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    if q_chars.is_empty() {
        return Some(FuzzyHit {
            score: 1,
            indices: Vec::new(),
        });
    }
    let t_chars: Vec<char> = text.chars().collect();
    let t_lower: Vec<char> = t_chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();

    if let Some(pos) = find_substring_chars(&t_lower, &q_chars) {
        let word_boundary = pos == 0 || is_boundary(t_chars[pos - 1]);
        let exact = pos == 0 && t_lower.len() == q_chars.len();
        let base = if exact {
            320
        } else if pos == 0 {
            240
        } else if word_boundary {
            190
        } else {
            130
        };
        let penalty = i64::try_from(pos.min(60)).unwrap_or(60);
        return Some(FuzzyHit {
            score: base - penalty,
            indices: (pos..pos + q_chars.len()).collect(),
        });
    }

    let mut indices = Vec::with_capacity(q_chars.len());
    let mut qi = 0_usize;
    let mut score = 0_i64;
    let mut prev_ti: Option<usize> = None;

    for (ti, &tc) in t_lower.iter().enumerate() {
        if tc == q_chars[qi] {
            let word_start = ti == 0 || is_boundary(t_chars[ti - 1]);
            let camel_start =
                ti > 0 && t_chars[ti].is_uppercase() && t_chars[ti - 1].is_lowercase();
            if word_start || camel_start {
                score += 32;
            } else {
                score += 10;
            }
            if let Some(prev) = prev_ti {
                if ti == prev + 1 {
                    score += 18;
                } else {
                    let gap = i64::try_from((ti - prev - 1).min(20)).unwrap_or(20);
                    score -= gap;
                }
            } else {
                let lead = i64::try_from(ti.min(30)).unwrap_or(30);
                score -= lead;
            }
            indices.push(ti);
            prev_ti = Some(ti);
            qi += 1;
            if qi == q_chars.len() {
                break;
            }
        }
    }

    (qi == q_chars.len()).then_some(FuzzyHit { score, indices })
}

fn find_substring_chars(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

const fn is_boundary(ch: char) -> bool {
    matches!(ch, ' ' | '.' | '_' | '-' | '/' | ':' | '(' | '[' | '>')
}

#[must_use]
pub(crate) fn rank_commands(
    specs: &[CommandSpec],
    query: &SearchQuery<'_>,
    frecency: &HashMap<String, f64>,
    available: impl Fn(&CommandSpec) -> bool,
) -> Vec<MatchResult> {
    let trimmed = query.text.trim();
    let tokens: Vec<String> = trimmed
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|t| !t.is_empty())
        .collect();

    let mut out = Vec::new();
    for (idx, spec) in specs.iter().enumerate() {
        if query.mcp_only && !spec.mcp_exposed {
            continue;
        }
        if !query.include_hidden_internal
            && trimmed.is_empty()
            && spec.palette == CommandPaletteVisibility::HiddenInternal
        {
            continue;
        }
        if let Some(cat) = query.category
            && spec.category != cat
        {
            continue;
        }
        if let Some(max_tier) = query.max_tier
            && spec.safety_tier > max_tier
        {
            continue;
        }

        let is_avail = available(spec);
        let frec_boost = frecency
            .get(spec.id)
            .copied()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map_or(0_i64, |v| {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "bounded frecency score fits i64"
                )]
                let scaled = (v.min(100.0) * 2.5) as i64;
                scaled
            });

        if tokens.is_empty() {
            let base = if is_avail { 100 } else { 10 };
            let visibility_bias = match spec.palette {
                CommandPaletteVisibility::Visible => 20,
                CommandPaletteVisibility::ContextualOnly => 5,
                CommandPaletteVisibility::HiddenInternal => -40,
            };
            out.push(MatchResult {
                command_index: idx,
                score: base + visibility_bias + frec_boost,
                title_indices: Vec::new(),
            });
            continue;
        }

        let Some((text_score, title_indices)) = score_spec_against_tokens(spec, trimmed, &tokens)
        else {
            continue;
        };

        let avail_bonus = if is_avail { 45 } else { -35 };
        out.push(MatchResult {
            command_index: idx,
            score: text_score + avail_bonus + frec_boost,
            title_indices,
        });
    }

    out.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| {
                specs[a.command_index]
                    .title
                    .cmp(specs[b.command_index].title)
            })
            .then_with(|| a.command_index.cmp(&b.command_index))
    });

    if query.limit > 0 && out.len() > query.limit {
        out.truncate(query.limit);
    }
    out
}

fn score_spec_against_tokens(
    spec: &CommandSpec,
    full_query: &str,
    tokens: &[String],
) -> Option<(i64, Vec<usize>)> {
    if spec.id.eq_ignore_ascii_case(full_query) {
        let len = spec.title.chars().count();
        return Some((1000, (0..len).collect()));
    }

    let mut total_score = 0_i64;
    let mut highlight_indices = Vec::new();

    if let Some(full_title) = fuzzy_match(full_query, spec.title) {
        highlight_indices = full_title.indices;
        total_score += full_title.score + 80;
    }

    for token in tokens {
        let mut best_token: Option<(i64, Vec<usize>)> = None;

        if let Some(hit) = fuzzy_match(token, spec.title) {
            best_token = Some((hit.score + 60, hit.indices));
        }
        if let Some(hit) = fuzzy_match(token, spec.id) {
            let candidate = hit.score + 45;
            if best_token.as_ref().is_none_or(|(s, _)| candidate > *s) {
                best_token = Some((candidate, Vec::new()));
            }
        }
        for kw in spec.keywords {
            if let Some(hit) = fuzzy_match(token, kw) {
                let candidate = hit.score + 35;
                if best_token.as_ref().is_none_or(|(s, _)| candidate > *s) {
                    best_token = Some((candidate, Vec::new()));
                }
            }
        }
        if let Some(hit) = fuzzy_match(token, spec.category.label()) {
            let candidate = hit.score + 20;
            if best_token.as_ref().is_none_or(|(s, _)| candidate > *s) {
                best_token = Some((candidate, Vec::new()));
            }
        }
        if let Some(hit) = fuzzy_match(token, spec.summary) {
            let candidate = hit.score + 10;
            if best_token.as_ref().is_none_or(|(s, _)| candidate > *s) {
                best_token = Some((candidate, Vec::new()));
            }
        }

        let (score, idxs) = best_token?;
        total_score += score;
        if highlight_indices.is_empty() && !idxs.is_empty() {
            highlight_indices.extend(idxs);
        }
    }

    highlight_indices.sort_unstable();
    highlight_indices.dedup();
    Some((total_score, highlight_indices))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{SearchQuery, fuzzy_match, rank_commands};
    use crate::commands::registry::CommandRegistry;

    #[test]
    fn fuzzy_matches_acronyms_prefixes_and_rejects_missing_chars() {
        let exact = fuzzy_match("Toggle Sidebar", "Toggle Sidebar").unwrap();
        let prefix = fuzzy_match("toggle", "Toggle Sidebar").unwrap();
        let acronym = fuzzy_match("tsb", "Toggle Sidebar").unwrap();
        assert!(exact.score > prefix.score);
        assert!(prefix.score > acronym.score);
        assert_eq!(acronym.indices, vec![0, 7, 11]);
        assert!(fuzzy_match("xyz", "Toggle Sidebar").is_none());
    }

    #[test]
    fn ranks_exact_id_and_multi_token_intent_queries() {
        let reg = CommandRegistry::global();
        let hits = rank_commands(
            reg.all(),
            &SearchQuery {
                text: "atlas compass",
                limit: 10,
                ..SearchQuery::default()
            },
            &HashMap::new(),
            |_| true,
        );
        assert_ne!(hits.len(), 0);
        assert_eq!(
            reg.all()[hits[0].command_index].id,
            "atlas.set_compass_axes"
        );

        let exact = rank_commands(
            reg.all(),
            &SearchQuery {
                text: "view.toggle_sidebar",
                limit: 5,
                ..SearchQuery::default()
            },
            &HashMap::new(),
            |_| true,
        );
        assert_eq!(reg.all()[exact[0].command_index].id, "view.toggle_sidebar");
    }

    #[test]
    fn frecency_boosts_recently_used_commands_on_empty_query() {
        let reg = CommandRegistry::global();
        let mut frecency = HashMap::new();
        frecency.insert("view.folder_atlas".to_owned(), 80.0);
        let hits = rank_commands(
            reg.all(),
            &SearchQuery {
                text: "",
                limit: 5,
                ..SearchQuery::default()
            },
            &frecency,
            |_| true,
        );
        assert_eq!(reg.all()[hits[0].command_index].id, "view.folder_atlas");
    }
}
