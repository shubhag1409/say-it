//! Encrypted binary SSD storage engine for Say it.
//!
//! All state (`config.bin`, `history.bin`, `corrections.bin`, `profiles.bin`, `ngrams.bin`)
//! lives in binary DPAPI-keyed encrypted records on SSD — never plaintext, JSON, or CSV,
//! and dictation history is appended straight to disk rather than held in RAM.

use crate::bandit_rl::{
    extract_app_win_probs, make_arm_key, BanditArm, BanditOutcome, PolicyBlob, MAX_POLICY_ARMS,
};
use crate::config::{AppConfig, AppPaths, UiAppearanceConfig, GLOBAL_APP_ID};
use crc32fast::Hasher as Crc32;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 4] = b"WB01";
const MAX_NGRAM_ENTRIES: usize = 4000;
const MAX_HISTORY_KEEP: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearnedCorrection {
    pub id: u64,
    pub app_id: String,
    pub spoken_norm: String,
    pub target_text: String,
    pub phonetic_key: String,
    pub target_phonetic: String,
    pub use_count: u32,
    pub learn_count: u32,
    pub confidence: f32,
    pub created_at: f64,
    pub last_used_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppProfile {
    pub app_id: String,
    pub display_name: String,
    pub category: String,
    pub auto_capitalize: bool,
    pub strip_trailing_period: bool,
    pub lowercase_mode: bool,
    pub custom_keyterms: Vec<String>,
    pub dictation_count: u32,
    pub correction_count: u32,
    pub last_seen_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DictationRecord {
    pub id: u64,
    pub created_at: f64,
    pub app_id: String,
    pub app_title: String,
    pub raw_text: String,
    pub final_text: String,
    pub corrected_text: String,
    pub audio_duration_s: f32,
    pub inference_ms: f32,
    pub model_arch: String,
    pub correction_learned: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CorrectionsBlob {
    next_id: u64,
    items: Vec<LearnedCorrection>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ProfilesBlob {
    items: HashMap<String, AppProfile>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct NgramsBlob {
    words: HashMap<String, HashMap<String, u32>>,
    bigrams: HashMap<String, HashMap<(String, String), u32>>,
}

static NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn fresh_nonce() -> [u8; 16] {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let c = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed) as u128;
    let pid = std::process::id() as u128;
    let mut h = Sha256::new();
    h.update(t.to_le_bytes());
    h.update(c.to_le_bytes());
    h.update(pid.to_le_bytes());
    let dig = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&dig[..16]);
    out
}

fn stream_xor(key: &[u8; 32], nonce: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut block_idx: u64 = 0;
    let mut pos = 0;
    while pos < data.len() {
        let mut h = Sha256::new();
        h.update(key);
        h.update(nonce);
        h.update(block_idx.to_le_bytes());
        let pad = h.finalize();
        let take = (data.len() - pos).min(32);
        for i in 0..take {
            out.push(data[pos + i] ^ pad[i]);
        }
        pos += take;
        block_idx += 1;
    }
    out
}

fn encode_frame(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let nonce = fresh_nonce();
    let mut crc = Crc32::new();
    crc.update(&nonce);
    crc.update(plain);
    let checksum = crc.finalize();
    let cipher = stream_xor(key, &nonce, plain);

    let mut frame = Vec::with_capacity(4 + 16 + 4 + 4 + cipher.len());
    frame.extend_from_slice(MAGIC);
    frame.extend_from_slice(&nonce);
    frame.extend_from_slice(&checksum.to_le_bytes());
    frame.extend_from_slice(&(cipher.len() as u32).to_le_bytes());
    frame.extend_from_slice(&cipher);
    frame
}

fn decode_frames(key: &[u8; 32], bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut idx = 0;
    while idx + 28 <= bytes.len() {
        if &bytes[idx..idx + 4] != MAGIC {
            break;
        }
        let mut nonce = [0u8; 16];
        nonce.copy_from_slice(&bytes[idx + 4..idx + 20]);
        let expected_crc = u32::from_le_bytes(bytes[idx + 20..idx + 24].try_into().unwrap());
        let len = u32::from_le_bytes(bytes[idx + 24..idx + 28].try_into().unwrap()) as usize;
        idx += 28;
        if idx + len > bytes.len() {
            break;
        }
        let plain = stream_xor(key, &nonce, &bytes[idx..idx + len]);
        idx += len;
        let mut crc = Crc32::new();
        crc.update(&nonce);
        crc.update(&plain);
        if crc.finalize() == expected_crc {
            out.push(plain);
        }
    }
    out
}

#[cfg(windows)]
fn dpapi_protect(plain: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB, CryptProtectData,
    };

    unsafe {
        let mut in_blob = CRYPT_INTEGER_BLOB {
            cbData: plain.len() as u32,
            pbData: plain.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();
        if CryptProtectData(
            &mut in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .is_ok()
        {
            let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
            let res = slice.to_vec();
            let _ = LocalFree(HLOCAL(out_blob.pbData as _));
            Some(res)
        } else {
            None
        }
    }
}

#[cfg(windows)]
fn dpapi_unprotect(enc: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB, CryptUnprotectData,
    };

    unsafe {
        let mut in_blob = CRYPT_INTEGER_BLOB {
            cbData: enc.len() as u32,
            pbData: enc.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();
        if CryptUnprotectData(
            &mut in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .is_ok()
        {
            let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
            let res = slice.to_vec();
            let _ = LocalFree(HLOCAL(out_blob.pbData as _));
            Some(res)
        } else {
            None
        }
    }
}

fn load_or_create_vault_key(key_path: &Path) -> [u8; 32] {
    if let Ok(enc) = std::fs::read(key_path) {
        if let Some(dec) = dpapi_unprotect(&enc) {
            if dec.len() == 32 {
                let mut k = [0u8; 32];
                k.copy_from_slice(&dec);
                return k;
            }
        }
        if enc.len() == 32 {
            let mut k = [0u8; 32];
            k.copy_from_slice(&enc);
            return k;
        }
    }

    let n1 = fresh_nonce();
    let n2 = fresh_nonce();
    let mut h = Sha256::new();
    h.update(n1);
    h.update(n2);
    h.update(key_path.to_string_lossy().as_bytes());
    let dig = h.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&dig);

    if let Some(enc) = dpapi_protect(&key) {
        let _ = std::fs::write(key_path, enc);
    } else {
        let _ = std::fs::write(key_path, &key);
    }
    key
}

pub struct BinaryStore {
    pub paths: AppPaths,
    key: [u8; 32],
    lock: Mutex<()>,
    next_history_id: AtomicU64,
}

impl BinaryStore {
    pub fn open(paths: AppPaths) -> Self {
        let key_path = paths.data_dir.join("vault.key");
        let key = load_or_create_vault_key(&key_path);
        let store = Self {
            paths,
            key,
            lock: Mutex::new(()),
            next_history_id: AtomicU64::new(1),
        };
        let last_id = store
            .read_recent_history(1)
            .first()
            .map(|r| r.id)
            .unwrap_or(0);
        store.next_history_id.store(last_id + 1, Ordering::Relaxed);
        store
    }

    fn config_path(&self) -> PathBuf {
        self.paths.data_dir.join("config.bin")
    }
    fn appearance_path(&self) -> PathBuf {
        self.paths.data_dir.join("appearance.bin")
    }
    fn history_path(&self) -> PathBuf {
        self.paths.data_dir.join("history.bin")
    }
    fn corrections_path(&self) -> PathBuf {
        self.paths.data_dir.join("corrections.bin")
    }
    fn profiles_path(&self) -> PathBuf {
        self.paths.data_dir.join("profiles.bin")
    }
    fn ngrams_path(&self) -> PathBuf {
        self.paths.data_dir.join("ngrams.bin")
    }
    fn policy_path(&self) -> PathBuf {
        self.paths.data_dir.join("policy.bin")
    }

    fn write_blob_fast<T: Serialize>(&self, path: &Path, val: &T) {
        if let Ok(plain) = bincode::serialize(val) {
            let frame = encode_frame(&self.key, &plain);
            let tmp = path.with_extension("bin.tmp");
            if let Ok(mut f) = File::create(&tmp) {
                if f.write_all(&frame).is_ok() {
                    drop(f);
                    let _ = std::fs::rename(&tmp, path);
                }
            }
        }
    }

    fn write_blob<T: Serialize>(&self, path: &Path, val: &T) {
        if let Ok(plain) = bincode::serialize(val) {
            let frame = encode_frame(&self.key, &plain);
            let tmp = path.with_extension("bin.tmp");
            if let Ok(mut f) = File::create(&tmp) {
                if f.write_all(&frame).is_ok() {
                    let _ = f.sync_data();
                    drop(f);
                    let _ = std::fs::rename(&tmp, path);
                }
            }
        }
    }

    fn read_blob<T: for<'de> Deserialize<'de> + Default>(&self, path: &Path) -> T {
        let Ok(bytes) = std::fs::read(path) else {
            return T::default();
        };
        let frames = decode_frames(&self.key, &bytes);
        if let Some(last) = frames.last() {
            if let Ok(val) = bincode::deserialize(last) {
                return val;
            }
        }
        T::default()
    }

    // ------------------------------------------------------------------
    // Config (binary)
    // ------------------------------------------------------------------

    pub fn load_config(&self) -> AppConfig {
        let path = self.config_path();
        if !path.exists() {
            let cfg = AppConfig::default();
            self.save_config(&cfg);
            return cfg;
        }
        let _g = self.lock.lock().unwrap();
        let Ok(bytes) = std::fs::read(&path) else {
            return AppConfig::default();
        };
        for frame in decode_frames(&self.key, &bytes).into_iter().rev() {
            if let Ok(cfg) = bincode::deserialize::<AppConfig>(&frame) {
                return cfg;
            }
        }
        AppConfig::default()
    }

    pub fn save_config(&self, cfg: &AppConfig) {
        let _g = self.lock.lock().unwrap();
        self.write_blob(&self.config_path(), cfg);
    }

    // ------------------------------------------------------------------
    // Dictation History (append-only encrypted binary on SSD, NOT kept in RAM!)
    // ------------------------------------------------------------------

    pub fn append_history(
        &self,
        app_id: &str,
        app_title: &str,
        raw_text: &str,
        final_text: &str,
        audio_duration_s: f32,
        inference_ms: f32,
        model_arch: &str,
    ) -> u64 {
        let id = self.next_history_id.fetch_add(1, Ordering::Relaxed);
        let rec = DictationRecord {
            id,
            created_at: now_unix_secs(),
            app_id: app_id.to_string(),
            app_title: app_title.to_string(),
            raw_text: raw_text.to_string(),
            final_text: final_text.to_string(),
            corrected_text: String::new(),
            audio_duration_s,
            inference_ms,
            model_arch: model_arch.to_string(),
            correction_learned: String::new(),
        };
        if let Ok(plain) = bincode::serialize(&rec) {
            let frame = encode_frame(&self.key, &plain);
            let _g = self.lock.lock().unwrap();
            let path = self.history_path();
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
                let _ = f.write_all(&frame);
            }
        }
        id
    }

    pub fn update_history_correction(&self, history_id: u64, corrected_text: &str, summary: &str) {
        let _g = self.lock.lock().unwrap();
        let path = self.history_path();
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let mut records: Vec<DictationRecord> = decode_frames(&self.key, &bytes)
            .into_iter()
            .filter_map(|p| bincode::deserialize::<DictationRecord>(&p).ok())
            .collect();
        let mut changed = false;
        for r in records.iter_mut().rev() {
            if r.id == history_id {
                r.corrected_text = corrected_text.to_string();
                r.correction_learned = summary.to_string();
                changed = true;
                break;
            }
        }
        if changed {
            if records.len() > MAX_HISTORY_KEEP {
                let drop_n = records.len() - MAX_HISTORY_KEEP;
                records.drain(0..drop_n);
            }
            let tmp = path.with_extension("bin.tmp");
            if let Ok(mut f) = File::create(&tmp) {
                for r in &records {
                    if let Ok(plain) = bincode::serialize(r) {
                        let frame = encode_frame(&self.key, &plain);
                        let _ = f.write_all(&frame);
                    }
                }
                let _ = f.sync_data();
                drop(f);
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    pub fn read_recent_history(&self, limit: usize) -> Vec<DictationRecord> {
        let _g = self.lock.lock().unwrap();
        let path = self.history_path();
        let Ok(mut f) = File::open(&path) else {
            return Vec::new();
        };
        let mut bytes = Vec::new();
        if f.read_to_end(&mut bytes).is_err() {
            return Vec::new();
        }
        let mut records: Vec<DictationRecord> = decode_frames(&self.key, &bytes)
            .into_iter()
            .filter_map(|p| bincode::deserialize::<DictationRecord>(&p).ok())
            .collect();
        records.reverse();
        if records.len() > limit {
            records.truncate(limit);
        }
        records
    }

    pub fn history_summary_stats(&self) -> (usize, f32) {
        let (_, count, avg) = self.read_history_for_dashboard(0);
        (count, avg)
    }

    pub fn read_history_for_dashboard(&self, limit: usize) -> (Vec<DictationRecord>, usize, f32) {
        let _g = self.lock.lock().unwrap();
        let path = self.history_path();
        let Ok(mut f) = File::open(&path) else {
            return (Vec::new(), 0, 0.0);
        };
        let mut bytes = Vec::new();
        if f.read_to_end(&mut bytes).is_err() {
            return (Vec::new(), 0, 0.0);
        }
        let mut records: Vec<DictationRecord> = decode_frames(&self.key, &bytes)
            .into_iter()
            .filter_map(|p| bincode::deserialize::<DictationRecord>(&p).ok())
            .collect();
        let total_count = records.len();
        let recent_stat_slice = &records[records.len().saturating_sub(200)..];
        let lat_sum: f32 = recent_stat_slice
            .iter()
            .filter(|r| r.inference_ms > 0.0)
            .map(|r| r.inference_ms)
            .sum();
        let lat_n = recent_stat_slice.iter().filter(|r| r.inference_ms > 0.0).count();
        let avg = if lat_n > 0 { lat_sum / lat_n as f32 } else { 0.0 };

        records.reverse();
        if records.len() > limit {
            records.truncate(limit);
        }
        (records, total_count, avg)
    }

    // ------------------------------------------------------------------
    // Learned Corrections (SSD binary)
    // ------------------------------------------------------------------

    pub fn upsert_correction(
        &self,
        spoken_norm: &str,
        target_text: &str,
        phonetic_key: &str,
        target_phonetic: &str,
        app_id: &str,
        confidence: f32,
    ) -> LearnedCorrection {
        let now = now_unix_secs();
        let spoken_clean = spoken_norm.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let target_clean = target_text.split_whitespace().collect::<Vec<_>>().join(" ");

        let _g = self.lock.lock().unwrap();
        let path = self.corrections_path();
        let mut blob: CorrectionsBlob = self.read_blob(&path);
        if blob.next_id == 0 {
            blob.next_id = 1;
        }

        if let Some(existing) = blob
            .items
            .iter_mut()
            .find(|c| c.app_id == app_id && c.spoken_norm == spoken_clean)
        {
            existing.target_text = target_clean;
            existing.phonetic_key = phonetic_key.to_string();
            existing.target_phonetic = target_phonetic.to_string();
            existing.learn_count = existing.learn_count.saturating_add(1);
            existing.confidence = existing.confidence.max(confidence);
            existing.last_used_at = now;
            let cloned = existing.clone();
            self.write_blob(&path, &blob);
            return cloned;
        }

        let item = LearnedCorrection {
            id: blob.next_id,
            app_id: app_id.to_string(),
            spoken_norm: spoken_clean,
            target_text: target_clean,
            phonetic_key: phonetic_key.to_string(),
            target_phonetic: target_phonetic.to_string(),
            use_count: 0,
            learn_count: 1,
            confidence,
            created_at: now,
            last_used_at: now,
        };
        blob.next_id += 1;
        blob.items.push(item.clone());
        self.write_blob(&path, &blob);
        item
    }

    pub fn get_corrections(&self, app_id: Option<&str>) -> Vec<LearnedCorrection> {
        let _g = self.lock.lock().unwrap();
        let blob: CorrectionsBlob = self.read_blob(&self.corrections_path());
        let mut items: Vec<LearnedCorrection> = match app_id {
            None => blob.items,
            Some(aid) => blob
                .items
                .into_iter()
                .filter(|c| c.app_id == aid || c.app_id == GLOBAL_APP_ID)
                .collect(),
        };
        items.sort_by(|a, b| {
            let a_pri = if app_id == Some(a.app_id.as_str()) { 0 } else { 1 };
            let b_pri = if app_id == Some(b.app_id.as_str()) { 0 } else { 1 };
            a_pri
                .cmp(&b_pri)
                .then_with(|| b.learn_count.cmp(&a.learn_count))
                .then_with(|| b.use_count.cmp(&a.use_count))
                .then_with(|| b.last_used_at.total_cmp(&a.last_used_at))
        });
        items
    }

    pub fn mark_corrections_used(&self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let now = now_unix_secs();
        let _g = self.lock.lock().unwrap();
        let path = self.corrections_path();
        let mut blob: CorrectionsBlob = self.read_blob(&path);
        let mut changed = false;
        for c in &mut blob.items {
            if ids.contains(&c.id) {
                c.use_count = c.use_count.saturating_add(1);
                c.last_used_at = now;
                changed = true;
            }
        }
        if changed {
            self.write_blob(&path, &blob);
        }
    }

    pub fn delete_correction(&self, id: u64) {
        let _g = self.lock.lock().unwrap();
        let path = self.corrections_path();
        let mut blob: CorrectionsBlob = self.read_blob(&path);
        let before = blob.items.len();
        blob.items.retain(|c| c.id != id);
        if blob.items.len() != before {
            self.write_blob(&path, &blob);
        }
    }

    pub fn get_keyterms_for_app(&self, app_id: &str, limit: usize) -> Vec<String> {
        let corrs = self.get_corrections(Some(app_id));
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for c in corrs {
            let low = c.target_text.to_lowercase();
            if !c.target_text.is_empty() && !c.target_text.contains(',') && seen.insert(low) {
                out.push(c.target_text);
                if out.len() >= limit {
                    return out;
                }
            }
        }
        if let Some(prof) = self.get_app_profile(app_id) {
            for t in prof.custom_keyterms {
                let low = t.to_lowercase();
                if !t.is_empty() && !t.contains(',') && seen.insert(low) {
                    out.push(t);
                    if out.len() >= limit {
                        break;
                    }
                }
            }
        }
        out
    }

    // ------------------------------------------------------------------
    // Per-UI App Profiles (SSD binary)
    // ------------------------------------------------------------------

    pub fn ensure_app_profile(
        &self,
        app_id: &str,
        display_name: &str,
        category: &str,
        auto_capitalize: bool,
        strip_trailing_period: bool,
        lowercase_mode: bool,
    ) -> AppProfile {
        let now = now_unix_secs();
        let _g = self.lock.lock().unwrap();
        let path = self.profiles_path();
        let mut blob: ProfilesBlob = self.read_blob(&path);
        let prof = blob
            .items
            .entry(app_id.to_string())
            .and_modify(|p| {
                p.last_seen_at = now;
                if !display_name.is_empty() {
                    p.display_name = display_name.to_string();
                }
            })
            .or_insert_with(|| AppProfile {
                app_id: app_id.to_string(),
                display_name: display_name.to_string(),
                category: category.to_string(),
                auto_capitalize,
                strip_trailing_period,
                lowercase_mode,
                custom_keyterms: Vec::new(),
                dictation_count: 0,
                correction_count: 0,
                last_seen_at: now,
            })
            .clone();
        self.write_blob(&path, &blob);
        prof
    }

    pub fn get_app_profile(&self, app_id: &str) -> Option<AppProfile> {
        let _g = self.lock.lock().unwrap();
        let blob: ProfilesBlob = self.read_blob(&self.profiles_path());
        blob.items.get(app_id).cloned()
    }

    pub fn list_app_profiles(&self) -> Vec<AppProfile> {
        let _g = self.lock.lock().unwrap();
        let blob: ProfilesBlob = self.read_blob(&self.profiles_path());
        let mut list: Vec<AppProfile> = blob.items.into_values().collect();
        list.sort_by(|a, b| {
            b.dictation_count
                .cmp(&a.dictation_count)
                .then_with(|| b.last_seen_at.total_cmp(&a.last_seen_at))
        });
        list
    }

    pub fn update_app_profile_flags(
        &self,
        app_id: &str,
        auto_capitalize: Option<bool>,
        strip_trailing_period: Option<bool>,
        lowercase_mode: Option<bool>,
    ) {
        let _g = self.lock.lock().unwrap();
        let path = self.profiles_path();
        let mut blob: ProfilesBlob = self.read_blob(&path);
        if let Some(p) = blob.items.get_mut(app_id) {
            if let Some(v) = auto_capitalize {
                p.auto_capitalize = v;
            }
            if let Some(v) = strip_trailing_period {
                p.strip_trailing_period = v;
            }
            if let Some(v) = lowercase_mode {
                p.lowercase_mode = v;
            }
            self.write_blob(&path, &blob);
        }
    }

    pub fn increment_app_counts(&self, app_id: &str, dictations: u32, corrections: u32) {
        let now = now_unix_secs();
        let _g = self.lock.lock().unwrap();
        let path = self.profiles_path();
        let mut blob: ProfilesBlob = self.read_blob(&path);
        if let Some(p) = blob.items.get_mut(app_id) {
            p.dictation_count = p.dictation_count.saturating_add(dictations);
            p.correction_count = p.correction_count.saturating_add(corrections);
            p.last_seen_at = now;
            self.write_blob(&path, &blob);
        }
    }

    // ------------------------------------------------------------------
    // Adaptive Word & Bigram N-grams (bounded binary on SSD)
    // ------------------------------------------------------------------

    pub fn record_text_stats(&self, text: &str, app_id: &str, weight: u32) {
        let tokens: Vec<String> = text
            .split_whitespace()
            .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '-'))
            .filter(|t| !t.is_empty())
            .map(|t| t.to_string())
            .collect();
        if tokens.is_empty() {
            return;
        }
        let _g = self.lock.lock().unwrap();
        let path = self.ngrams_path();
        let mut blob: NgramsBlob = self.read_blob(&path);

        let mut scopes = vec![GLOBAL_APP_ID.to_string()];
        if !app_id.is_empty() && app_id != GLOBAL_APP_ID {
            scopes.push(app_id.to_string());
        }

        for scope in scopes {
            let wmap = blob.words.entry(scope.clone()).or_default();
            for tok in &tokens {
                *wmap.entry(tok.clone()).or_insert(0) += weight;
            }
            if wmap.len() > MAX_NGRAM_ENTRIES {
                let mut pairs: Vec<(String, u32)> = wmap.drain().collect();
                pairs.sort_by(|a, b| b.1.cmp(&a.1));
                pairs.truncate(MAX_NGRAM_ENTRIES / 2);
                *wmap = pairs.into_iter().collect();
            }

            let bmap = blob.bigrams.entry(scope).or_default();
            for pair in tokens.windows(2) {
                let k = (pair[0].to_lowercase(), pair[1].clone());
                *bmap.entry(k).or_insert(0) += weight;
            }
            if bmap.len() > MAX_NGRAM_ENTRIES {
                let mut pairs: Vec<((String, String), u32)> = bmap.drain().collect();
                pairs.sort_by(|a, b| b.1.cmp(&a.1));
                pairs.truncate(MAX_NGRAM_ENTRIES / 2);
                *bmap = pairs.into_iter().collect();
            }
        }
        self.write_blob(&path, &blob);
    }

    pub fn get_user_vocab_counts(&self, app_id: Option<&str>) -> HashMap<String, u32> {
        let _g = self.lock.lock().unwrap();
        let blob: NgramsBlob = self.read_blob(&self.ngrams_path());
        let mut out = HashMap::new();
        if let Some(m) = blob.words.get(GLOBAL_APP_ID) {
            for (k, v) in m {
                *out.entry(k.clone()).or_insert(0) += *v;
            }
        }
        if let Some(aid) = app_id {
            if aid != GLOBAL_APP_ID {
                if let Some(m) = blob.words.get(aid) {
                    for (k, v) in m {
                        *out.entry(k.clone()).or_insert(0) += v.saturating_mul(3);
                    }
                }
            }
        }
        out
    }

    pub fn get_bigram_candidates(&self, prev_word: &str, app_id: Option<&str>) -> Vec<(String, u32)> {
        let key = prev_word.trim().to_lowercase();
        let _g = self.lock.lock().unwrap();
        let blob: NgramsBlob = self.read_blob(&self.ngrams_path());
        let mut scores: HashMap<String, u32> = HashMap::new();
        if let Some(m) = blob.bigrams.get(GLOBAL_APP_ID) {
            for ((p, n), c) in m {
                if p == &key {
                    *scores.entry(n.clone()).or_insert(0) += *c;
                }
            }
        }
        if let Some(aid) = app_id {
            if aid != GLOBAL_APP_ID {
                if let Some(m) = blob.bigrams.get(aid) {
                    for ((p, n), c) in m {
                        if p == &key {
                            *scores.entry(n.clone()).or_insert(0) += c.saturating_mul(3);
                        }
                    }
                }
            }
        }
        let mut vec: Vec<(String, u32)> = scores.into_iter().collect();
        vec.sort_by(|a, b| b.1.cmp(&a.1));
        vec
    }

    // ------------------------------------------------------------------
    // Online Contextual Bandit RL Policy (bounded binary policy.bin on SSD)
    // ------------------------------------------------------------------

    pub fn load_policy_win_probs(&self, app_id: &str) -> HashMap<String, f32> {
        let _g = self.lock.lock().unwrap();
        let blob: PolicyBlob = self.read_blob(&self.policy_path());
        extract_app_win_probs(&blob, app_id)
    }

    pub fn read_policy_gain_bias(&self) -> f32 {
        let _g = self.lock.lock().unwrap();
        let blob: PolicyBlob = self.read_blob(&self.policy_path());
        blob.gain_bias.clamp(-0.35, 0.55)
    }

    pub fn read_policy_gain_bias_for_mic(&self, mic_name: &str) -> f32 {
        let _g = self.lock.lock().unwrap();
        let blob: PolicyBlob = self.read_blob(&self.policy_path());
        let key = format!("mic_gain|{}", mic_name.trim().to_lowercase());
        blob.arms
            .get(&key)
            .map(|a| a.reward_sum.clamp(-0.35, 0.55))
            .unwrap_or_else(|| blob.gain_bias.clamp(-0.35, 0.55))
    }

    pub fn read_policy_summary(&self) -> (usize, f32, f32) {
        let _g = self.lock.lock().unwrap();
        let blob: PolicyBlob = self.read_blob(&self.policy_path());
        let logic_arms = blob
            .arms
            .keys()
            .filter(|k| !k.starts_with("mic_gain|"))
            .count();
        (logic_arms, blob.total_rewards, blob.total_penalties)
    }

    pub fn record_bandit_outcomes(&self, outcomes: &[BanditOutcome], gain_delta: f32) {
        self.record_bandit_outcomes_for_mic(outcomes, "", gain_delta);
    }

    pub fn record_bandit_outcomes_for_mic(
        &self,
        outcomes: &[BanditOutcome],
        mic_name: &str,
        gain_delta: f32,
    ) {
        if outcomes.is_empty() && gain_delta.abs() < 1e-5 {
            return;
        }
        let now = now_unix_secs();
        let _g = self.lock.lock().unwrap();
        let path = self.policy_path();
        let mut blob: PolicyBlob = self.read_blob(&path);

        if gain_delta.abs() >= 1e-5 {
            if mic_name.trim().is_empty() {
                blob.gain_bias = (blob.gain_bias + gain_delta).clamp(-0.35, 0.55);
            } else {
                let mkey = format!("mic_gain|{}", mic_name.trim().to_lowercase());
                let entry = blob
                    .arms
                    .entry(mkey.clone())
                    .or_insert_with(|| BanditArm::new(mkey, now));
                entry.reward_sum = (entry.reward_sum + gain_delta).clamp(-0.35, 0.55);
                entry.pulls = entry.pulls.saturating_add(1);
                entry.last_updated = now;
            }
        }

        for out in outcomes {
            if out.reward >= 0.0 {
                blob.total_rewards += out.reward;
            } else {
                blob.total_penalties += -out.reward;
            }

            let app_key = make_arm_key(out.kind, &out.app_id, &out.action);
            blob.arms
                .entry(app_key.clone())
                .or_insert_with(|| BanditArm::new(app_key, now))
                .update(out.reward, now);

            if !out.app_id.is_empty() && out.app_id != GLOBAL_APP_ID {
                let glob_key = make_arm_key(out.kind, GLOBAL_APP_ID, &out.action);
                blob.arms
                    .entry(glob_key.clone())
                    .or_insert_with(|| BanditArm::new(glob_key, now))
                    .update(out.reward * 0.5, now);
            }
        }

        if blob.arms.len() > MAX_POLICY_ARMS {
            let mut ranked: Vec<(String, BanditArm)> = blob.arms.drain().collect();
            ranked.sort_by(|a, b| {
                b.1.pulls
                    .cmp(&a.1.pulls)
                    .then_with(|| b.1.last_updated.total_cmp(&a.1.last_updated))
            });
            ranked.truncate(MAX_POLICY_ARMS);
            blob.arms = ranked.into_iter().collect();
        }

        self.write_blob_fast(&path, &blob);
    }

    pub fn load_appearance(&self) -> UiAppearanceConfig {
        let _g = self.lock.lock().unwrap();
        self.read_blob(&self.appearance_path())
    }

    pub fn save_appearance(&self, cfg: &UiAppearanceConfig) {
        let _g = self.lock.lock().unwrap();
        self.write_blob(&self.appearance_path(), cfg);
    }

    pub fn delete_history(&self, id: u64) {
        let _g = self.lock.lock().unwrap();
        let path = self.history_path();
        let Ok(mut f) = File::open(&path) else {
            return;
        };
        let mut bytes = Vec::new();
        if f.read_to_end(&mut bytes).is_err() {
            return;
        }
        drop(f);
        let mut records: Vec<DictationRecord> = decode_frames(&self.key, &bytes)
            .into_iter()
            .filter_map(|p| bincode::deserialize::<DictationRecord>(&p).ok())
            .filter(|r| r.id != id)
            .collect();
        if records.len() > MAX_HISTORY_KEEP {
            records = records.split_off(records.len() - MAX_HISTORY_KEEP);
        }
        let tmp = path.with_extension("bin.tmp");
        if let Ok(mut out) = File::create(&tmp) {
            for r in &records {
                if let Ok(plain) = bincode::serialize(r) {
                    let frame = encode_frame(&self.key, &plain);
                    let _ = out.write_all(&frame);
                }
            }
            let _ = out.sync_data();
            drop(out);
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}
