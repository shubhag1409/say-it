//! Personalization: exact & phonetic replacements, slow-speech prediction, and per-UI styling.

use crate::bandit_rl::{is_action_allowed_in_map, DecisionKind, DictationDecisionTrace};
use crate::binary_store::{AppProfile, BinaryStore, LearnedCorrection};
use crate::config::AppConfig;
use crate::moonshine::WordConfidence;
use crate::text_refiner::{clean_asr_artifacts, refine_sentence_with_options};
use crate::win_context::{default_flags_for_category, ActiveWindowContext};
use crate::word_predictor::{phonetic_code, tight_phonetic_code, WordPredictor};
use std::collections::{HashMap, HashSet};
use strsim::normalized_levenshtein;

#[derive(Debug, Clone)]
pub struct PersonalizationResult {
    pub raw_text: String,
    pub cleaned_text: String,
    pub final_text: String,
    pub applied_corrections: Vec<(String, String)>,
    pub predicted_completion: Option<(String, String)>,
    pub trace: DictationDecisionTrace,
}

pub struct Personalizer {
    pub predictor: WordPredictor,
}

impl Personalizer {
    pub fn new() -> Self {
        Self {
            predictor: WordPredictor::new(),
        }
    }

    pub fn get_or_create_profile(&self, store: &BinaryStore, ctx: &ActiveWindowContext) -> AppProfile {
        let (auto_cap, strip_period, lower_mode) = default_flags_for_category(&ctx.category);
        store.ensure_app_profile(
            &ctx.ui_id,
            &ctx.display_name,
            &ctx.category,
            auto_cap,
            strip_period,
            lower_mode,
        )
    }

    fn find_phonetic_match<'a>(
        &self,
        phrase: &str,
        corrections: &'a [LearnedCorrection],
    ) -> Option<&'a LearnedCorrection> {
        let words: Vec<&str> = phrase.split_whitespace().collect();
        if words.is_empty() || words.len() > 2 {
            return None;
        }
        let p_code = phonetic_code(phrase);
        let t_code = tight_phonetic_code(phrase);
        if p_code.is_empty() {
            return None;
        }

        let low_phrase = phrase.to_lowercase();
        let freq_rank = self.predictor.base_freq.get(&low_phrase).copied().unwrap_or(0);

        let mut best: Option<&LearnedCorrection> = None;
        let mut best_score = 0.0f64;

        for corr in corrections {
            if corr.spoken_norm.split_whitespace().count() != words.len() {
                continue;
            }
            if corr.phonetic_key != p_code {
                continue;
            }

            let ratio = normalized_levenshtein(&low_phrase, &corr.spoken_norm) * 100.0;
            let tight_match = !corr.target_phonetic.is_empty() && corr.target_phonetic == t_code;

            if freq_rank > 250 && !(tight_match && ratio >= 68.0) {
                continue;
            }

            let score = if tight_match && ratio >= 48.0 {
                ratio + 25.0 + (corr.learn_count as f64 * 3.0).min(15.0)
            } else if ratio >= 72.0 {
                ratio + (corr.learn_count as f64 * 3.0).min(15.0)
            } else {
                continue;
            };

            if score > best_score {
                best_score = score;
                best = Some(corr);
            }
        }
        best
    }

    #[allow(dead_code)]
    pub fn apply_learned_corrections(
        &self,
        store: &BinaryStore,
        text: &str,
        app_id: &str,
    ) -> (String, Vec<(String, String)>, HashSet<usize>) {
        let policy_probs = store.load_policy_win_probs(app_id);
        let (out, applied, protected, _) =
            self.apply_learned_corrections_with_policy(store, text, app_id, &policy_probs, &[]);
        (out, applied, protected)
    }

    fn apply_learned_corrections_with_policy(
        &self,
        store: &BinaryStore,
        text: &str,
        app_id: &str,
        policy_probs: &HashMap<String, f32>,
        word_confs: &[WordConfidence],
    ) -> (String, Vec<(String, String)>, HashSet<usize>, Vec<(bool, String, String)>) {
        let corrections = store.get_corrections(Some(app_id));
        if corrections.is_empty() || text.is_empty() {
            return (text.to_string(), Vec::new(), HashSet::new(), Vec::new());
        }

        let mut conf_map: HashMap<String, f32> = HashMap::new();
        for wc in word_confs {
            let key = wc
                .text
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
                .to_lowercase();
            if !key.is_empty() {
                conf_map
                    .entry(key)
                    .and_modify(|v| *v = v.min(wc.confidence))
                    .or_insert(wc.confidence);
            }
        }

        let mut exact_map: HashMap<&str, &LearnedCorrection> = HashMap::new();
        for c in &corrections {
            exact_map.entry(c.spoken_norm.as_str()).or_insert(c);
        }

        let chunks: Vec<&str> = text.split_whitespace().collect();
        if chunks.is_empty() {
            return (text.to_string(), Vec::new(), HashSet::new(), Vec::new());
        }

        let stripped: Vec<(&str, &str, &str)> = chunks.iter().map(|c| strip_edge_punct(c)).collect();
        let mut applied = Vec::new();
        let mut trace_rules = Vec::new();
        let mut used_ids = Vec::new();
        let mut out_chunks = Vec::new();
        let mut protected_indices = HashSet::new();

        let mut i = 0;
        let n = chunks.len();
        while i < n {
            let mut matched = false;
            let max_w = (n - i).min(4);
            for width in (1..=max_w).rev() {
                let core_words: Vec<&str> = (i..i + width).map(|k| stripped[k].1).collect();
                if core_words.iter().any(|w| w.is_empty()) {
                    continue;
                }
                let internal_punct = (i..i + width - 1).any(|k| !stripped[k].2.is_empty())
                    || (i + 1..i + width).any(|k| !stripped[k].0.is_empty());
                if internal_punct {
                    continue;
                }

                let phrase_norm = core_words
                    .iter()
                    .map(|w| w.to_lowercase())
                    .collect::<Vec<_>>()
                    .join(" ");

                let mut chosen: Option<(bool, &LearnedCorrection)> = None;
                if let Some(c) = exact_map.get(phrase_norm.as_str()).copied() {
                    let act = format!("{}->{}", c.spoken_norm, c.target_text);
                    if is_action_allowed_in_map(policy_probs, DecisionKind::ExactRule, app_id, &act) {
                        chosen = Some((false, c));
                    }
                } else if width <= 2 {
                    // Only fire fuzzy phonetic replacements when ASR confidence is uncertain (or unavailable)
                    // so clearly-heard words aren't rewritten by false-positive phonetic matches.
                    let all_high_conf = !conf_map.is_empty()
                        && core_words.iter().all(|w| {
                            conf_map
                                .get(&w.to_lowercase())
                                .is_some_and(|&c| c >= 0.80)
                        });
                    if !all_high_conf {
                        if let Some(c) = self.find_phonetic_match(&phrase_norm, &corrections) {
                            let act = format!("{}->{}", c.spoken_norm, c.target_text);
                            if is_action_allowed_in_map(
                                policy_probs,
                                DecisionKind::PhoneticRule,
                                app_id,
                                &act,
                            ) {
                                chosen = Some((true, c));
                            }
                        }
                    }
                }

                if let Some((is_phonetic, c)) = chosen {
                    let lead_p = stripped[i].0;
                    let trail_p = stripped[i + width - 1].2;
                    let out_idx = out_chunks.len();
                    out_chunks.push(format!("{lead_p}{}{trail_p}", c.target_text));
                    protected_indices.insert(out_idx);
                    applied.push((core_words.join(" "), c.target_text.clone()));
                    trace_rules.push((is_phonetic, c.spoken_norm.clone(), c.target_text.clone()));
                    used_ids.push(c.id);
                    i += width;
                    matched = true;
                    break;
                }
            }

            if !matched {
                out_chunks.push(chunks[i].to_string());
                i += 1;
            }
        }

        store.mark_corrections_used(&used_ids);
        (out_chunks.join(" "), applied, protected_indices, trace_rules)
    }

    pub fn format_for_ui(
        &self,
        text: &str,
        profile: Option<&AppProfile>,
        protected_indices: &HashSet<usize>,
        per_app_adaptation: bool,
    ) -> String {
        let mut s = text.trim().to_string();
        if s.is_empty() {
            return s;
        }
        let Some(prof) = profile else {
            return s;
        };
        if !per_app_adaptation {
            return s;
        }

        if prof.lowercase_mode {
            let tokens: Vec<String> = s
                .split(' ')
                .enumerate()
                .map(|(idx, tok)| {
                    if protected_indices.contains(&idx) {
                        tok.to_string()
                    } else {
                        tok.to_lowercase()
                    }
                })
                .collect();
            s = tokens.join(" ");
        } else if prof.auto_capitalize && !protected_indices.contains(&0) {
            if let Some(first) = s.chars().next() {
                if first.is_alphabetic() && first.is_lowercase() {
                    let mut out = String::with_capacity(s.len());
                    for u in first.to_uppercase() {
                        out.push(u);
                    }
                    out.push_str(&s[first.len_utf8()..]);
                    s = out;
                }
            }
        }

        if prof.strip_trailing_period && s.ends_with('.') && !s.ends_with("..") {
            s.pop();
        }
        s.trim().to_string()
    }

    pub fn personalize(
        &self,
        store: &BinaryStore,
        raw_text: &str,
        ctx: &ActiveWindowContext,
        cfg: &AppConfig,
    ) -> PersonalizationResult {
        self.personalize_with_context(store, raw_text, &[], ctx, cfg, None)
    }

    pub fn personalize_with_context(
        &self,
        store: &BinaryStore,
        raw_text: &str,
        word_confs: &[WordConfidence],
        ctx: &ActiveWindowContext,
        cfg: &AppConfig,
        text_before: Option<&str>,
    ) -> PersonalizationResult {
        let cleaned = clean_asr_artifacts(raw_text);
        if cleaned.is_empty() {
            return PersonalizationResult {
                raw_text: raw_text.to_string(),
                cleaned_text: String::new(),
                final_text: String::new(),
                applied_corrections: Vec::new(),
                predicted_completion: None,
                trace: DictationDecisionTrace {
                    app_id: ctx.ui_id.clone(),
                    ..Default::default()
                },
            };
        }

        let profile = self.get_or_create_profile(store, ctx);
        // Load RL arm win-probabilities from SSD once per dictation and drop on exit (zero RAM accumulation)
        let policy_probs = store.load_policy_win_probs(&ctx.ui_id);

        let (mut replaced, applied, protected_indices, trace_rules) =
            self.apply_learned_corrections_with_policy(
                store,
                &cleaned,
                &ctx.ui_id,
                &policy_probs,
                word_confs,
            );

        let mut predicted_pair = None;
        if cfg.slow_speech_mode && cfg.word_prediction_enabled {
            let (next_text, pred) = self
                .predictor
                .complete_trailing_stem(store, &replaced, Some(&ctx.ui_id));
            if let Some((ref stem, ref comp)) = pred {
                let act = format!("{stem}->{comp}");
                if is_action_allowed_in_map(&policy_probs, DecisionKind::StemPrediction, &ctx.ui_id, &act) {
                    replaced = next_text;
                    predicted_pair = pred;
                }
            }
        }

        let protected_words: HashSet<String> = applied.iter().map(|(_, d)| d.clone()).collect();
        let mid_sentence = text_before.is_some_and(cursor_is_mid_sentence);
        let should_cap = if mid_sentence {
            false
        } else if cfg.per_app_adaptation {
            profile.auto_capitalize
        } else {
            true
        };
        let allow_points = cfg.smart_punctuation
            && is_action_allowed_in_map(
                &policy_probs,
                DecisionKind::PointFormatting,
                &ctx.ui_id,
                "numbered_points",
            );
        let mut used_point_format = false;
        if cfg.remove_fillers || cfg.smart_punctuation {
            let refined = refine_sentence_with_options(
                &replaced,
                cfg.remove_fillers,
                cfg.smart_punctuation,
                allow_points,
                should_cap,
                &protected_words,
            );
            used_point_format = allow_points && refined.contains('\n') && refined.contains("1. ");
            replaced = refined;
        }

        let mut ui_profile = profile.clone();
        if mid_sentence {
            ui_profile.auto_capitalize = false;
        }
        let mut final_text = self.format_for_ui(
            &replaced,
            Some(&ui_profile),
            &protected_indices,
            cfg.per_app_adaptation,
        );
        if text_before.is_some_and(cursor_needs_leading_space)
            && !final_text.is_empty()
            && !final_text.starts_with(|c: char| c.is_whitespace() || ",.;:!?)]}".contains(c))
        {
            final_text.insert(0, ' ');
        }
        if cfg.append_trailing_space && !final_text.is_empty() && !final_text.ends_with(' ') {
            final_text.push(' ');
        }

        let trace = DictationDecisionTrace {
            app_id: ctx.ui_id.clone(),
            mic_name: String::new(),
            applied_rules: trace_rules,
            predicted_completion: predicted_pair.clone(),
            used_point_format,
            was_quiet_boosted: false,
        };

        PersonalizationResult {
            raw_text: raw_text.to_string(),
            cleaned_text: cleaned,
            final_text,
            applied_corrections: applied,
            predicted_completion: predicted_pair,
            trace,
        }
    }
}

fn strip_edge_punct(tok: &str) -> (&str, &str, &str) {
    let mut start = 0;
    for (i, ch) in tok.char_indices() {
        if ch.is_alphanumeric() || ch == '_' {
            start = i;
            break;
        }
        start = i + ch.len_utf8();
    }
    let mut end = start;
    for (i, ch) in tok[start..].char_indices() {
        if ch.is_alphanumeric() || ch == '_' {
            end = start + i + ch.len_utf8();
        }
    }
    (&tok[..start], &tok[start..end], &tok[end..])
}

pub fn cursor_needs_leading_space(before: &str) -> bool {
    let Some(last) = before.chars().last() else {
        return false;
    };
    !last.is_whitespace() && !"([{\"'`/\\@#".contains(last)
}

pub fn cursor_is_mid_sentence(before: &str) -> bool {
    let trimmed = before.trim_end();
    if trimmed.is_empty() {
        return false;
    }
    let Some(last) = trimmed.chars().last() else {
        return false;
    };
    !".!?\n\r:([{\"'".contains(last)
}
