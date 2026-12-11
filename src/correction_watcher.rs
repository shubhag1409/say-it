//! Post-injection auto-learner: watches focused edit box via IUIAutomation + KeystrokeShadowBuffer.

use crate::bandit_rl::{
    evaluate_trace_outcomes, BanditOutcome, DecisionKind, DictationDecisionTrace,
};
use crate::binary_store::BinaryStore;
use crate::config::GLOBAL_APP_ID;
use crate::hotkey::{UserKeyEvent, VK_BACK, VK_DELETE, VK_END, VK_HOME, VK_LEFT, VK_RETURN, VK_RIGHT};
use crate::win_context::{get_active_window_context, read_focused_element_text, ActiveWindowContext};
use crate::word_predictor::{phonetic_code, tight_phonetic_code};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use strsim::normalized_levenshtein;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrectionCandidate {
    pub spoken_phrase: String,
    pub target_text: String,
}

#[derive(Debug, Clone, Default)]
pub struct FormatAdaptation {
    pub strip_trailing_period: Option<bool>,
    pub lowercase_mode: Option<bool>,
    pub auto_capitalize: Option<bool>,
}

fn tokenize_words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| w.trim_matches(|c: char| ".,!?;:\"'()[]{}".contains(c)).to_string())
        .filter(|w| !w.is_empty())
        .collect()
}

pub fn extract_corrections(
    injected_text: &str,
    edited_text: &str,
) -> (Vec<CorrectionCandidate>, FormatAdaptation) {
    let orig_raw = injected_text.trim();
    let edit_raw = edited_text.trim();
    let mut fmt = FormatAdaptation::default();
    if orig_raw.is_empty() || edit_raw.is_empty() || orig_raw == edit_raw {
        return (Vec::new(), fmt);
    }

    let orig_tokens = tokenize_words(orig_raw);
    let edit_tokens = tokenize_words(edit_raw);
    if orig_tokens.is_empty() || edit_tokens.is_empty() {
        return (Vec::new(), fmt);
    }

    let orig_lower: Vec<String> = orig_tokens.iter().map(|t| t.to_lowercase()).collect();
    let edit_lower: Vec<String> = edit_tokens.iter().map(|t| t.to_lowercase()).collect();

    if orig_lower == edit_lower {
        if orig_raw.ends_with('.') && !edit_raw.ends_with('.') {
            fmt.strip_trailing_period = Some(true);
        } else if !orig_raw.ends_with('.') && edit_raw.ends_with('.') {
            fmt.strip_trailing_period = Some(false);
        }

        let o0_up = orig_tokens[0].chars().next().is_some_and(|c| c.is_uppercase());
        let e0_low = edit_tokens[0].chars().next().is_some_and(|c| c.is_lowercase());
        if o0_up && e0_low {
            fmt.auto_capitalize = Some(false);
            if edit_tokens.len() > 1 && edit_tokens.iter().all(|t| t.chars().all(|c| !c.is_uppercase())) {
                fmt.lowercase_mode = Some(true);
            }
        }

        let mut cands = Vec::new();
        for (idx, (o, e)) in orig_tokens.iter().zip(edit_tokens.iter()).enumerate() {
            if o != e {
                if idx == 0 && o.to_lowercase() == *o && *e == capitalize_simple(o) {
                    continue;
                }
                cands.push(CorrectionCandidate {
                    spoken_phrase: o.clone(),
                    target_text: e.clone(),
                });
            }
        }
        return (cands, fmt);
    }

    // LCS-based diff opcodes on word sequences
    let n = orig_lower.len();
    let m = edit_lower.len();
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if orig_lower[i] == edit_lower[j] {
                1 + dp[i + 1][j + 1]
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut equal_spans = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if orig_lower[i] == edit_lower[j] {
            equal_spans.push((i, j));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }

    let has_anchor = !equal_spans.is_empty();
    let mut cands = Vec::new();
    let (mut prev_i, mut prev_j) = (0, 0);
    equal_spans.push((n, m));

    for (eq_i, eq_j) in equal_spans {
        let src_len = eq_i - prev_i;
        let dst_len = eq_j - prev_j;
        if src_len > 0 && dst_len > 0 && src_len <= 3 && dst_len <= 4 {
            if !(orig_tokens.len() >= 5 && (src_len as f32 / orig_tokens.len() as f32) > 0.65 && !has_anchor) {
                let src_phrase = orig_tokens[prev_i..eq_i].join(" ");
                let dst_phrase = edit_tokens[prev_j..eq_j].join(" ");
                if !src_phrase.eq_ignore_ascii_case(&dst_phrase) || src_phrase != dst_phrase {
                    let allow = if !has_anchor {
                        let p_src = phonetic_code(&src_phrase);
                        let p_dst = phonetic_code(&dst_phrase);
                        let ratio = normalized_levenshtein(&src_phrase.to_lowercase(), &dst_phrase.to_lowercase()) * 100.0;
                        let prefix_ok = src_phrase.len() >= 2
                            && dst_phrase.len() >= 2
                            && src_phrase[..2].eq_ignore_ascii_case(&dst_phrase[..2]);
                        p_src == p_dst || prefix_ok || ratio >= 42.0
                    } else {
                        true
                    };
                    if allow {
                        cands.push(CorrectionCandidate {
                            spoken_phrase: src_phrase,
                            target_text: dst_phrase,
                        });
                    }
                }
            }
        }
        prev_i = eq_i + 1;
        prev_j = eq_j + 1;
    }

    (cands, fmt)
}

fn capitalize_simple(s: &str) -> String {
    let mut cs = s.chars();
    match cs.next() {
        Some(f) => format!("{}{}", f.to_uppercase(), cs.as_str().to_lowercase()),
        None => String::new(),
    }
}

pub fn isolate_edited_region(
    baseline_full: &str,
    current_full: &str,
    injected: &str,
    pre_injection: Option<&str>,
) -> Option<String> {
    if current_full.is_empty() || injected.is_empty() || current_full == baseline_full {
        return None;
    }

    let mut start_idx = None;
    if let Some(pre) = pre_injection {
        if baseline_full.len() >= pre.len() {
            let p = pre
                .char_indices()
                .zip(baseline_full.char_indices())
                .take_while(|((_, a), (_, b))| a == b)
                .last()
                .map(|((i, c), _)| i + c.len_utf8())
                .unwrap_or(0);
            let search_from = p.saturating_sub(4);
            let search_from = baseline_full.floor_char_boundary(search_from);
            if let Some(rel) = baseline_full[search_from..].find(injected) {
                start_idx = Some(search_from + rel);
            }
        }
    }
    let start_idx = start_idx.or_else(|| baseline_full.rfind(injected))?;
    let end_idx = start_idx + injected.len();
    let prefix = &baseline_full[..start_idx];
    let suffix = &baseline_full[end_idx..];

    let mut working = current_full;
    if !prefix.is_empty() {
        if let Some(stripped) = working.strip_prefix(prefix) {
            working = stripped;
        } else {
            let tail_start = prefix.len().saturating_sub(40);
            let tail_start = prefix.ceil_char_boundary(tail_start);
            let tail = &prefix[tail_start..];
            let pos = working.find(tail)?;
            working = &working[pos + tail.len()..];
        }
    }
    if !suffix.is_empty() {
        if let Some(stripped) = working.strip_suffix(suffix) {
            working = stripped;
        } else {
            let head_end = suffix.len().min(40);
            let head_end = suffix.floor_char_boundary(head_end);
            let head = &suffix[..head_end];
            if let Some(pos) = working.rfind(head) {
                working = &working[..pos];
            }
        }
    }
    Some(working.to_string())
}

pub struct KeystrokeShadowBuffer {
    buf: Vec<char>,
    cursor: usize,
    pub dirty: bool,
    pub aborted: bool,
}

impl KeystrokeShadowBuffer {
    pub fn new(initial: &str) -> Self {
        let buf: Vec<char> = initial.chars().collect();
        let cursor = buf.len();
        Self {
            buf,
            cursor,
            dirty: false,
            aborted: false,
        }
    }

    pub fn apply_key(&mut self, ev: &UserKeyEvent) -> bool {
        if ev.vk == VK_RETURN {
            return true;
        }
        if ev.vk == VK_LEFT {
            if ev.ctrl {
                while self.cursor > 0 && self.buf[self.cursor - 1].is_whitespace() {
                    self.cursor -= 1;
                }
                while self.cursor > 0 && !self.buf[self.cursor - 1].is_whitespace() {
                    self.cursor -= 1;
                }
            } else {
                self.cursor = self.cursor.saturating_sub(1);
            }
            return false;
        }
        if ev.vk == VK_RIGHT {
            if ev.ctrl {
                while self.cursor < self.buf.len() && !self.buf[self.cursor].is_whitespace() {
                    self.cursor += 1;
                }
                while self.cursor < self.buf.len() && self.buf[self.cursor].is_whitespace() {
                    self.cursor += 1;
                }
            } else {
                self.cursor = (self.cursor + 1).min(self.buf.len());
            }
            return false;
        }
        if ev.vk == VK_HOME {
            self.cursor = 0;
            return false;
        }
        if ev.vk == VK_END {
            self.cursor = self.buf.len();
            return false;
        }
        if ev.vk == VK_BACK {
            if ev.ctrl {
                while self.cursor > 0 && self.buf[self.cursor - 1].is_whitespace() {
                    self.cursor -= 1;
                    self.buf.remove(self.cursor);
                }
                while self.cursor > 0 && !self.buf[self.cursor - 1].is_whitespace() {
                    self.cursor -= 1;
                    self.buf.remove(self.cursor);
                }
            } else if self.cursor > 0 {
                self.cursor -= 1;
                self.buf.remove(self.cursor);
            }
            self.dirty = true;
            return false;
        }
        if ev.vk == VK_DELETE {
            if self.cursor < self.buf.len() {
                self.buf.remove(self.cursor);
                self.dirty = true;
            }
            return false;
        }
        if ev.ctrl {
            if matches!(ev.vk, 0x5A | 0x59 | 0x58 | 0x56) {
                self.aborted = true;
            }
            return false;
        }
        if !ev.ch.is_empty() && ev.ch != "\n" {
            for c in ev.ch.chars() {
                self.buf.insert(self.cursor, c);
                self.cursor += 1;
            }
            self.dirty = true;
        }
        false
    }

    pub fn text(&self) -> String {
        self.buf.iter().collect()
    }
}

struct WatchSession {
    history_id: u64,
    ctx: ActiveWindowContext,
    injected: String,
    trace: DictationDecisionTrace,
    pre_uia: Option<String>,
    baseline_uia: Option<String>,
    uia_sig: Option<String>,
    started_at: Instant,
    last_activity_at: Instant,
    shadow: KeystrokeShadowBuffer,
    latest_uia_edited: Option<String>,
    committed: bool,
}

pub struct CorrectionWatcher {
    store: Arc<BinaryStore>,
    watch_seconds: f32,
    session: Arc<Mutex<Option<WatchSession>>>,
    stop_flag: Arc<AtomicBool>,
    set_observe: Arc<dyn Fn(bool) + Send + Sync>,
    on_learned: Arc<dyn Fn(Vec<CorrectionCandidate>, ActiveWindowContext) + Send + Sync>,
}

impl CorrectionWatcher {
    pub fn new(
        store: Arc<BinaryStore>,
        watch_seconds: f32,
        set_observe: impl Fn(bool) + Send + Sync + 'static,
        on_learned: impl Fn(Vec<CorrectionCandidate>, ActiveWindowContext) + Send + Sync + 'static,
    ) -> Self {
        Self {
            store,
            watch_seconds,
            session: Arc::new(Mutex::new(None)),
            stop_flag: Arc::new(AtomicBool::new(false)),
            set_observe: Arc::new(set_observe),
            on_learned: Arc::new(on_learned),
        }
    }

    pub fn capture_pre_injection_text(&self) -> Option<String> {
        read_focused_element_text(8000).map(|(t, _)| t)
    }

    pub fn start_watch(
        &self,
        history_id: u64,
        ctx: ActiveWindowContext,
        injected_text: String,
        pre_uia: Option<String>,
        trace: DictationDecisionTrace,
    ) {
        self.stop_watch(true);
        let clean = injected_text.trim().to_string();
        if clean.is_empty() {
            return;
        }

        let sess_arc = Arc::clone(&self.session);
        let stop_arc = Arc::clone(&self.stop_flag);
        let obs = Arc::clone(&self.set_observe);
        let store = Arc::clone(&self.store);
        let on_learned = Arc::clone(&self.on_learned);
        let max_secs = self.watch_seconds;

        thread::spawn(move || {
            thread::sleep(Duration::from_millis(140));
            let uia = read_focused_element_text(8000);
            let now = Instant::now();
            {
                let mut guard = sess_arc.lock().unwrap();
                stop_arc.store(false, Ordering::Relaxed);
                *guard = Some(WatchSession {
                    history_id,
                    ctx: ctx.clone(),
                    injected: clean.clone(),
                    trace,
                    pre_uia,
                    baseline_uia: uia.as_ref().map(|x| x.0.clone()),
                    uia_sig: uia.as_ref().map(|x| x.1.clone()),
                    started_at: now,
                    last_activity_at: now,
                    shadow: KeystrokeShadowBuffer::new(&clean),
                    latest_uia_edited: None,
                    committed: false,
                });
                obs(true);
            }

            while !stop_arc.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(350));
                let (elapsed, idle, fg_hwnd, base_opt, uia_sig_opt, pre_opt, inj_copy) = {
                    let guard = sess_arc.lock().unwrap();
                    let Some(s) = guard.as_ref() else {
                        return;
                    };
                    if s.committed {
                        return;
                    }
                    (
                        s.started_at.elapsed().as_secs_f32(),
                        s.last_activity_at.elapsed().as_secs_f32(),
                        s.ctx.hwnd,
                        s.baseline_uia.clone(),
                        s.uia_sig.clone(),
                        s.pre_uia.clone(),
                        s.injected.clone(),
                    )
                };

                let fg = get_active_window_context();
                if fg.hwnd != fg_hwnd {
                    break;
                }

                if let Some(base) = base_opt {
                    if let Some((cur_txt, cur_sig)) = read_focused_element_text(8000) {
                        if uia_sig_opt.as_deref() != Some(cur_sig.as_str()) {
                            break;
                        }
                        if let Some(edited) =
                            isolate_edited_region(&base, &cur_txt, &inj_copy, pre_opt.as_deref())
                        {
                            let mut guard = sess_arc.lock().unwrap();
                            if let Some(s) = guard.as_mut() {
                                if s.latest_uia_edited.as_deref() != Some(edited.as_str()) {
                                    s.latest_uia_edited = Some(edited);
                                    s.last_activity_at = Instant::now();
                                }
                            }
                        }
                    }
                }

                let has_edit = {
                    let guard = sess_arc.lock().unwrap();
                    guard.as_ref().is_some_and(|s| {
                        s.latest_uia_edited
                            .as_deref()
                            .is_some_and(|u| u.trim() != s.injected)
                            || (s.shadow.dirty && !s.shadow.aborted)
                    })
                };

                if (has_edit && idle >= 1.6) || elapsed >= max_secs {
                    break;
                }
            }

            obs(false);
            let taken = sess_arc.lock().unwrap().take();
            if let Some(s) = taken {
                commit_session(&store, s, &*on_learned);
            }
        });
    }

    pub fn handle_user_key_event(&self, ev: &UserKeyEvent) {
        let done = {
            let mut guard = self.session.lock().unwrap();
            if let Some(s) = guard.as_mut() {
                if !s.committed {
                    s.last_activity_at = Instant::now();
                    s.shadow.apply_key(ev)
                } else {
                    false
                }
            } else {
                false
            }
        };
        if done {
            self.stop_watch(true);
        }
    }

    pub fn stop_watch(&self, commit: bool) {
        self.stop_flag.store(true, Ordering::Relaxed);
        (self.set_observe)(false);
        let taken = self.session.lock().unwrap().take();
        if commit {
            if let Some(s) = taken {
                commit_session(&self.store, s, &*self.on_learned);
            }
        }
    }
}

fn commit_session(
    store: &BinaryStore,
    mut sess: WatchSession,
    on_learned: &(impl Fn(Vec<CorrectionCandidate>, ActiveWindowContext) + ?Sized),
) {
    if sess.committed {
        return;
    }
    sess.committed = true;
    let elapsed = sess.started_at.elapsed().as_secs_f32();
    let aborted = sess.shadow.aborted;

    let edited_text = sess
        .latest_uia_edited
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty() && *u != sess.injected)
        .map(str::to_string)
        .or_else(|| {
            if sess.shadow.dirty && !aborted {
                let t = sess.shadow.text();
                let tr = t.trim();
                if !tr.is_empty() && tr != sess.injected {
                    Some(tr.to_string())
                } else {
                    None
                }
            } else {
                None
            }
        });

    let mut outcomes = evaluate_trace_outcomes(
        &sess.trace,
        &sess.injected,
        edited_text.as_deref(),
        aborted,
        elapsed,
    );
    let gain_delta: f32 = if !sess.trace.was_quiet_boosted {
        0.0
    } else if aborted {
        -0.05
    } else if edited_text.is_none() && elapsed >= 1.5 {
        0.03
    } else {
        0.0
    };

    let Some(edited) = edited_text else {
        if !outcomes.is_empty() || gain_delta.abs() >= 1e-5 {
            store.record_bandit_outcomes_for_mic(&outcomes, &sess.trace.mic_name, gain_delta);
        }
        return;
    };

    let (cands, fmt) = extract_corrections(&sess.injected, &edited);
    let mut learned = Vec::new();
    for c in cands {
        let p_key = phonetic_code(&c.spoken_phrase);
        let t_phon = tight_phonetic_code(&c.spoken_phrase);
        store.upsert_correction(
            &c.spoken_phrase,
            &c.target_text,
            &p_key,
            &t_phon,
            &sess.ctx.ui_id,
            1.0,
        );
        store.upsert_correction(
            &c.spoken_phrase,
            &c.target_text,
            &p_key,
            &t_phon,
            GLOBAL_APP_ID,
            0.95,
        );
        outcomes.push(BanditOutcome {
            kind: DecisionKind::ExactRule,
            app_id: sess.ctx.ui_id.clone(),
            action: format!("{}->{}", c.spoken_phrase.to_lowercase(), c.target_text),
            reward: 2.0,
        });
        learned.push(c);
    }

    if !outcomes.is_empty() || gain_delta.abs() >= 1e-5 {
        store.record_bandit_outcomes_for_mic(&outcomes, &sess.trace.mic_name, gain_delta);
    }

    if fmt.strip_trailing_period.is_some()
        || fmt.lowercase_mode.is_some()
        || fmt.auto_capitalize.is_some()
    {
        store.update_app_profile_flags(
            &sess.ctx.ui_id,
            fmt.auto_capitalize,
            fmt.strip_trailing_period,
            fmt.lowercase_mode,
        );
    }

    if !learned.is_empty() {
        store.increment_app_counts(&sess.ctx.ui_id, 0, learned.len() as u32);
        store.record_text_stats(&edited, &sess.ctx.ui_id, 2);
        let summary = learned
            .iter()
            .map(|c| format!("{} -> {}", c.spoken_phrase, c.target_text))
            .collect::<Vec<_>>()
            .join(", ");
        store.update_history_correction(sess.history_id, &edited, &summary);
        on_learned(learned, sess.ctx);
    }
}
