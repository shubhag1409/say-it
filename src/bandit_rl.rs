//! SSD-backed Online Contextual Bandit RL policy (`policy.bin`).
//!
//! Learns from implicit acceptance (+1 reward), user edits/repairs (+2 reward),
//! and user reversions / Ctrl+Z aborts (-2 penalty) without holding history or
//! growing policy state in RAM.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const MAX_POLICY_ARMS: usize = 512;
pub const PRIOR_ALPHA: f32 = 2.0;
pub const PRIOR_BETA: f32 = 1.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DecisionKind {
    ExactRule,
    PhoneticRule,
    StemPrediction,
    PointFormatting,
}

impl DecisionKind {
    pub fn as_tag(self) -> &'static str {
        match self {
            Self::ExactRule => "exact",
            Self::PhoneticRule => "phonetic",
            Self::StemPrediction => "stem",
            Self::PointFormatting => "points",
        }
    }

    pub fn min_allow_prob(self) -> f32 {
        match self {
            Self::ExactRule => 0.32,
            Self::PhoneticRule => 0.45,
            Self::StemPrediction => 0.48,
            Self::PointFormatting => 0.42,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BanditArm {
    pub arm_key: String,
    pub alpha: f32,
    pub beta: f32,
    pub reward_sum: f32,
    pub pulls: u32,
    pub last_updated: f64,
}

impl BanditArm {
    pub fn new(arm_key: String, now: f64) -> Self {
        Self {
            arm_key,
            alpha: PRIOR_ALPHA,
            beta: PRIOR_BETA,
            reward_sum: 0.0,
            pulls: 0,
            last_updated: now,
        }
    }

    /// Posterior success probability in (0.0, 1.0). Prior (2.0 / 3.0) = 0.667.
    pub fn win_prob(&self) -> f32 {
        let denom = (self.alpha + self.beta).max(1e-4);
        (self.alpha / denom).clamp(0.01, 0.99)
    }

    /// Discounted Bayesian reward/penalty update (keeps policy adaptive to recent preferences).
    pub fn update(&mut self, reward: f32, now: f64) {
        let discount = 0.96f32;
        self.alpha = (self.alpha * discount).max(0.5);
        self.beta = (self.beta * discount).max(0.5);

        if reward >= 0.0 {
            self.alpha += reward;
        } else {
            self.beta += -reward;
        }
        self.reward_sum += reward;
        self.pulls = self.pulls.saturating_add(1);
        self.last_updated = now;
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PolicyBlob {
    pub arms: HashMap<String, BanditArm>,
    pub gain_bias: f32,
    pub total_rewards: f32,
    pub total_penalties: f32,
}

#[derive(Debug, Clone)]
pub struct BanditOutcome {
    pub kind: DecisionKind,
    pub app_id: String,
    pub action: String,
    pub reward: f32,
}

/// Trace of actions applied to a single dictation, kept only for the short watch window (<= 22s).
#[derive(Debug, Clone, Default)]
pub struct DictationDecisionTrace {
    pub app_id: String,
    pub mic_name: String,
    pub applied_rules: Vec<(bool, String, String)>, // (is_phonetic, spoken, target)
    pub predicted_completion: Option<(String, String)>, // (stem, completed)
    pub used_point_format: bool,
    pub was_quiet_boosted: bool,
}

pub fn make_arm_key(kind: DecisionKind, app_id: &str, action: &str) -> String {
    let scope = if app_id.is_empty() { "__global__" } else { app_id };
    let norm_act = action.trim().to_lowercase();
    format!("{}|{}|{}", kind.as_tag(), scope, norm_act)
}

/// Computes temporary lookup map for one app (plus __global__) so personalization reads SSD once.
pub fn extract_app_win_probs(blob: &PolicyBlob, app_id: &str) -> HashMap<String, f32> {
    let mut out = HashMap::new();
    let app_marker = format!("|{app_id}|");
    for (k, arm) in &blob.arms {
        if k.contains(&app_marker) || k.contains("|__global__|") {
            out.insert(k.clone(), arm.win_prob());
        }
    }
    out
}

pub fn is_action_allowed_in_map(
    probs: &HashMap<String, f32>,
    kind: DecisionKind,
    app_id: &str,
    action: &str,
) -> bool {
    let min_p = kind.min_allow_prob();
    let app_key = make_arm_key(kind, app_id, action);
    if let Some(&p) = probs.get(&app_key) {
        return p >= min_p;
    }
    let global_key = make_arm_key(kind, "__global__", action);
    if let Some(&p) = probs.get(&global_key) {
        return p >= min_p;
    }
    true
}

/// Evaluates user feedback at end of watch window and emits contextual reward/penalty signals.
pub fn evaluate_trace_outcomes(
    trace: &DictationDecisionTrace,
    injected_text: &str,
    edited_text: Option<&str>,
    aborted_by_undo: bool,
    elapsed_secs: f32,
) -> Vec<BanditOutcome> {
    let mut outcomes = Vec::new();
    let app = if trace.app_id.is_empty() {
        "__global__".to_string()
    } else {
        trace.app_id.clone()
    };

    if aborted_by_undo && edited_text.is_none() {
        for (is_phonetic, spoken, target) in &trace.applied_rules {
            outcomes.push(BanditOutcome {
                kind: if *is_phonetic {
                    DecisionKind::PhoneticRule
                } else {
                    DecisionKind::ExactRule
                },
                app_id: app.clone(),
                action: format!("{spoken}->{target}"),
                reward: -1.5,
            });
        }
        if let Some((stem, completed)) = &trace.predicted_completion {
            outcomes.push(BanditOutcome {
                kind: DecisionKind::StemPrediction,
                app_id: app.clone(),
                action: format!("{stem}->{completed}"),
                reward: -1.5,
            });
        }
        if trace.used_point_format {
            outcomes.push(BanditOutcome {
                kind: DecisionKind::PointFormatting,
                app_id: app.clone(),
                action: "numbered_points".to_string(),
                reward: -1.5,
            });
        }
        return outcomes;
    }

    match edited_text {
        None => {
            // Accepted cleanly only if user actually paused/kept it (>= 1.5s) rather than instant re-tap
            if elapsed_secs >= 1.5 {
                for (is_phonetic, spoken, target) in &trace.applied_rules {
                    outcomes.push(BanditOutcome {
                        kind: if *is_phonetic {
                            DecisionKind::PhoneticRule
                        } else {
                            DecisionKind::ExactRule
                        },
                        app_id: app.clone(),
                        action: format!("{spoken}->{target}"),
                        reward: 1.0,
                    });
                }
                if let Some((stem, completed)) = &trace.predicted_completion {
                    outcomes.push(BanditOutcome {
                        kind: DecisionKind::StemPrediction,
                        app_id: app.clone(),
                        action: format!("{stem}->{completed}"),
                        reward: 1.0,
                    });
                }
                if trace.used_point_format {
                    outcomes.push(BanditOutcome {
                        kind: DecisionKind::PointFormatting,
                        app_id: app.clone(),
                        action: "numbered_points".to_string(),
                        reward: 1.0,
                    });
                }
            }
        }
        Some(edited) => {
            let ed_low = edited.to_lowercase();
            let inj_low = injected_text.to_lowercase();
            for (is_phonetic, spoken, target) in &trace.applied_rules {
                let target_low = target.to_lowercase();
                let still_has_target = ed_low.split_whitespace().any(|w| {
                    w.trim_matches(|c: char| ".,!?;:\"'()[]{}".contains(c)) == target_low
                }) || ed_low.contains(&target_low);
                let reward = if still_has_target && inj_low.contains(&target_low) {
                    1.0
                } else {
                    -2.0
                };
                outcomes.push(BanditOutcome {
                    kind: if *is_phonetic {
                        DecisionKind::PhoneticRule
                    } else {
                        DecisionKind::ExactRule
                    },
                    app_id: app.clone(),
                    action: format!("{spoken}->{target}"),
                    reward,
                });
            }

            if let Some((stem, completed)) = &trace.predicted_completion {
                let comp_low = completed.to_lowercase();
                let kept = ed_low.contains(&comp_low);
                outcomes.push(BanditOutcome {
                    kind: DecisionKind::StemPrediction,
                    app_id: app.clone(),
                    action: format!("{stem}->{completed}"),
                    reward: if kept { 1.0 } else { -2.0 },
                });
            }

            if trace.used_point_format {
                let kept_points = edited.contains('\n') && (edited.contains("1.") || edited.contains("2."));
                outcomes.push(BanditOutcome {
                    kind: DecisionKind::PointFormatting,
                    app_id: app.clone(),
                    action: "numbered_points".to_string(),
                    reward: if kept_points { 1.0 } else { -2.0 },
                });
            }
        }
    }

    outcomes
}
