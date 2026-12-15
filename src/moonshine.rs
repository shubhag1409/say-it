//! Direct C-ABI FFI bindings to `moonshine.dll` + local model resolver & WinHTTP downloader.

use crate::config::AppPaths;
use libloading::{Library, Symbol};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_float, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr;

pub const MOONSHINE_HEADER_VERSION: i32 = 30000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ModelArch {
    Tiny = 0,
    Base = 1,
    TinyStreaming = 2,
    BaseStreaming = 3,
    SmallStreaming = 4,
    MediumStreaming = 5,
}

impl ModelArch {
    pub fn from_name(name: &str) -> Self {
        match name {
            "tiny" => Self::Tiny,
            "base" => Self::Base,
            "tiny_streaming" | "tiny-streaming" => Self::TinyStreaming,
            "base_streaming" | "base-streaming" => Self::BaseStreaming,
            "small_streaming" | "small-streaming" => Self::SmallStreaming,
            _ => Self::MediumStreaming,
        }
    }

    pub fn folder_slug(self) -> &'static str {
        match self {
            Self::Tiny => "tiny-en",
            Self::Base => "base-en",
            Self::TinyStreaming => "tiny-streaming-en",
            Self::BaseStreaming => "base-streaming-en",
            Self::SmallStreaming => "small-streaming-en",
            Self::MediumStreaming => "medium-streaming-en",
        }
    }

    pub fn is_streaming(self) -> bool {
        matches!(
            self,
            Self::TinyStreaming | Self::BaseStreaming | Self::SmallStreaming | Self::MediumStreaming
        )
    }
}

#[repr(C)]
struct TranscriberOptionC {
    name: *const c_char,
    value: *const c_char,
}

#[repr(C)]
struct TranscriptWordC {
    text: *const c_char,
    start: c_float,
    end: c_float,
    confidence: c_float,
}

#[repr(C)]
struct SpeakerSpanC {
    start_time: c_float,
    duration: c_float,
    speaker_id: u64,
    speaker_index: u32,
    start_char: u64,
    end_char: u64,
}

#[repr(C)]
struct TranscriptLineC {
    text: *const c_char,
    audio_data: *const c_float,
    audio_data_count: usize,
    start_time: c_float,
    duration: c_float,
    id: u64,
    is_complete: i8,
    is_updated: i8,
    is_new: i8,
    has_text_changed: i8,
    have_speakers_changed: i8,
    speaker_spans: *const SpeakerSpanC,
    speaker_span_count: u64,
    last_transcription_latency_ms: u32,
    words: *const TranscriptWordC,
    word_count: u64,
}

#[repr(C)]
struct TranscriptC {
    lines: *const TranscriptLineC,
    line_count: u64,
}

// Compile-time ABI size assertions matching moonshine-c-api.h (LP64/LLP64 64-bit layout)
const _: () = assert!(std::mem::size_of::<TranscriptWordC>() == 24);
const _: () = assert!(std::mem::size_of::<SpeakerSpanC>() == 40);
const _: () = assert!(std::mem::size_of::<TranscriptLineC>() == 88);
const _: () = assert!(std::mem::size_of::<TranscriptC>() == 16);

#[derive(Debug, Clone)]
pub struct WordConfidence {
    pub text: String,
    pub confidence: f32,
}

#[derive(Debug, Clone)]
pub struct TranscriptLine {
    pub id: u64,
    pub text: String,
    #[allow(dead_code)]
    pub is_complete: bool,
    pub words: Vec<WordConfidence>,
}

type FnErrorToString = unsafe extern "C" fn(i32) -> *const c_char;
type FnFreeBuffer = unsafe extern "C" fn(*mut c_void);
type FnLoadTranscriber = unsafe extern "C" fn(
    *const c_char,
    u32,
    *const TranscriberOptionC,
    u64,
    i32,
) -> i32;
type FnFreeTranscriber = unsafe extern "C" fn(i32);
type FnCreateStream = unsafe extern "C" fn(i32, u32) -> i32;
type FnFreeStream = unsafe extern "C" fn(i32, i32) -> i32;
type FnStartStream = unsafe extern "C" fn(i32, i32) -> i32;
type FnStopStream = unsafe extern "C" fn(i32, i32) -> i32;
type FnAddAudio = unsafe extern "C" fn(i32, i32, *const c_float, u64, i32, u32) -> i32;
type FnTranscribeStream = unsafe extern "C" fn(i32, i32, u32, *mut *const TranscriptC) -> i32;
type FnTranscribeNoStream =
    unsafe extern "C" fn(i32, *const c_float, u64, i32, u32, *mut *const TranscriptC) -> i32;
type FnSetKeyterms = unsafe extern "C" fn(i32, *const c_char) -> i32;
type FnGetSttDeps =
    unsafe extern "C" fn(*const c_char, *const TranscriberOptionC, u64, *mut *mut c_void) -> i32;

pub struct MoonshineLib {
    _ort_lib: Option<Library>,
    _lib: Library,
    error_to_string: FnErrorToString,
    free_buffer: FnFreeBuffer,
    load_transcriber: FnLoadTranscriber,
    free_transcriber: FnFreeTranscriber,
    create_stream: FnCreateStream,
    free_stream: FnFreeStream,
    start_stream: FnStartStream,
    stop_stream: FnStopStream,
    add_audio: FnAddAudio,
    transcribe_stream: FnTranscribeStream,
    transcribe_no_stream: FnTranscribeNoStream,
    set_keyterms: FnSetKeyterms,
    get_stt_deps: FnGetSttDeps,
}

unsafe impl Send for MoonshineLib {}
unsafe impl Sync for MoonshineLib {}

fn find_moonshine_dll() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("moonshine.dll"));
            candidates.push(dir.join("dist").join("moonshine.dll"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("moonshine.dll"));
        candidates.push(cwd.join("dist").join("moonshine.dll"));
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dist").join("moonshine.dll"));
    candidates.push(PathBuf::from(
        r"C:\Users\shubh\projects\say-it\desktop\dist\moonshine.dll",
    ));
    candidates.into_iter().find(|p| p.exists()).map(|p| {
        if p.is_relative() {
            std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
        } else {
            p
        }
    })
}

impl MoonshineLib {
    pub fn load() -> Result<Self, String> {
        let mut dll_path = find_moonshine_dll().ok_or_else(|| {
            "moonshine.dll not found beside Say it.exe".to_string()
        })?;
        if dll_path.is_relative() {
            if let Ok(cwd) = std::env::current_dir() {
                dll_path = cwd.join(&dll_path);
            }
        }
        unsafe {
            // Load sibling onnxruntime.dll first using LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS
            // (0x00001100, matching Python ctypes.CDLL) so System32's older 1.17.1 is never picked up.
            const SEARCH_FLAGS: u32 = 0x0000_0100 | 0x0000_1000;
            let ort_lib = if let Some(ort_path) = dll_path
                .parent()
                .map(|d| d.join("onnxruntime.dll"))
                .filter(|p| p.exists())
            {
                let lib = libloading::os::windows::Library::load_with_flags(&ort_path, SEARCH_FLAGS)
                    .map_err(|e| format!("Failed loading {}: {e}", ort_path.display()))?;
                Some(Library::from(lib))
            } else {
                None
            };

            let win_lib = libloading::os::windows::Library::load_with_flags(&dll_path, SEARCH_FLAGS)
                .map_err(|e| format!("Failed loading {}: {e}", dll_path.display()))?;
            let lib = Library::from(win_lib);

            let error_to_string: Symbol<FnErrorToString> =
                lib.get(b"moonshine_error_to_string\0").map_err(|e| e.to_string())?;
            let free_buffer: Symbol<FnFreeBuffer> =
                lib.get(b"moonshine_free_buffer\0").map_err(|e| e.to_string())?;
            let load_transcriber: Symbol<FnLoadTranscriber> =
                lib.get(b"moonshine_load_transcriber_from_files\0").map_err(|e| e.to_string())?;
            let free_transcriber: Symbol<FnFreeTranscriber> =
                lib.get(b"moonshine_free_transcriber\0").map_err(|e| e.to_string())?;
            let create_stream: Symbol<FnCreateStream> =
                lib.get(b"moonshine_create_stream\0").map_err(|e| e.to_string())?;
            let free_stream: Symbol<FnFreeStream> =
                lib.get(b"moonshine_free_stream\0").map_err(|e| e.to_string())?;
            let start_stream: Symbol<FnStartStream> =
                lib.get(b"moonshine_start_stream\0").map_err(|e| e.to_string())?;
            let stop_stream: Symbol<FnStopStream> =
                lib.get(b"moonshine_stop_stream\0").map_err(|e| e.to_string())?;
            let add_audio: Symbol<FnAddAudio> =
                lib.get(b"moonshine_transcribe_add_audio_to_stream\0").map_err(|e| e.to_string())?;
            let transcribe_stream: Symbol<FnTranscribeStream> =
                lib.get(b"moonshine_transcribe_stream\0").map_err(|e| e.to_string())?;
            let transcribe_no_stream: Symbol<FnTranscribeNoStream> =
                lib.get(b"moonshine_transcribe_without_streaming\0").map_err(|e| e.to_string())?;
            let set_keyterms: Symbol<FnSetKeyterms> =
                lib.get(b"moonshine_transcriber_set_keyterms\0").map_err(|e| e.to_string())?;
            let get_stt_deps: Symbol<FnGetSttDeps> =
                lib.get(b"moonshine_get_stt_dependencies\0").map_err(|e| e.to_string())?;

            Ok(Self {
                _ort_lib: ort_lib,
                error_to_string: *error_to_string,
                free_buffer: *free_buffer,
                load_transcriber: *load_transcriber,
                free_transcriber: *free_transcriber,
                create_stream: *create_stream,
                free_stream: *free_stream,
                start_stream: *start_stream,
                stop_stream: *stop_stream,
                add_audio: *add_audio,
                transcribe_stream: *transcribe_stream,
                transcribe_no_stream: *transcribe_no_stream,
                set_keyterms: *set_keyterms,
                get_stt_deps: *get_stt_deps,
                _lib: lib,
            })
        }
    }

    fn err_msg(&self, code: i32) -> String {
        unsafe {
            let p = (self.error_to_string)(code);
            if p.is_null() {
                format!("Moonshine error {code}")
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }

    pub fn resolve_or_download_model(
        &self,
        paths: &AppPaths,
        language: &str,
        arch: ModelArch,
        on_progress: impl Fn(f32, &str),
    ) -> Result<PathBuf, String> {
        // 1. Check portable <exe_dir>/models/<arch> folder first (zero-copy USB support)
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let portable_models = dir.join("models").join(arch.folder_slug());
                if let Some(found) = find_model_dir_with_files(&portable_models) {
                    return Ok(found);
                }
            }
        }

        // 2. Check existing moonshine_voice cache (avoids re-downloading already cached models)
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let mv_cache = PathBuf::from(local)
                .join("moonshine_voice")
                .join("moonshine_voice")
                .join("Cache")
                .join("download.moonshine.ai")
                .join("model")
                .join(arch.folder_slug());
            if let Some(found) = find_model_dir_with_files(&mv_cache) {
                return Ok(found);
            }
        }

        // 3. Check SayIt/models/
        let local_models = paths.models_dir.join(arch.folder_slug());
        if let Some(found) = find_model_dir_with_files(&local_models) {
            return Ok(found);
        }

        // 3. Query native moonshine.dll dependency manifest and download into WisprByte/models/
        let manifest_json = self.get_stt_dependencies_json(language, arch)?;
        let parsed: serde_json::Value =
            serde_json::from_str(&manifest_json).map_err(|e| format!("Invalid manifest: {e}"))?;
        let group = parsed["groups"]
            .as_array()
            .and_then(|g| g.first())
            .ok_or_else(|| "Empty STT download manifest".to_string())?;
        let base_url = group["base_url"]
            .as_str()
            .ok_or_else(|| "Missing base_url".to_string())?;
        let files = group["files"]
            .as_array()
            .ok_or_else(|| "Missing files array".to_string())?;

        let target_dir = paths.models_dir.join(arch.folder_slug()).join("latest");
        std::fs::create_dir_all(&target_dir)
            .map_err(|e| format!("Failed creating model dir: {e}"))?;

        let total_files = files.len().max(1);
        for (idx, f) in files.iter().enumerate() {
            let name = f["name"].as_str().unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let url = f["url"]
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("{base_url}/{name}"));
            let dest = target_dir.join(name);
            let expected_size = f["size"].as_u64();
            if dest.exists()
                && expected_size
                    .map(|sz| dest.metadata().ok().map(|m| m.len()) == Some(sz))
                    .unwrap_or(true)
            {
                continue;
            }
            on_progress(idx as f32 / total_files as f32, name);
            download_https_file(&url, &dest)?;
        }
        on_progress(1.0, "Ready");
        Ok(target_dir)
    }

    fn get_stt_dependencies_json(&self, language: &str, arch: ModelArch) -> Result<String, String> {
        let lang_c = CString::new(language).map_err(|e| e.to_string())?;
        let opt_name = CString::new("model_arch").unwrap();
        let opt_val = CString::new((arch as u32).to_string()).unwrap();
        let opts = [TranscriberOptionC {
            name: opt_name.as_ptr(),
            value: opt_val.as_ptr(),
        }];
        let mut out_ptr: *mut c_void = ptr::null_mut();
        let err = unsafe {
            (self.get_stt_deps)(lang_c.as_ptr(), opts.as_ptr(), opts.len() as u64, &mut out_ptr)
        };
        if err != 0 {
            return Err(self.err_msg(err));
        }
        if out_ptr.is_null() {
            return Err("Empty dependency string".to_string());
        }
        let s = unsafe { CStr::from_ptr(out_ptr as *const c_char).to_string_lossy().into_owned() };
        unsafe { (self.free_buffer)(out_ptr) };
        Ok(s)
    }
}

fn find_model_dir_with_files(root: &Path) -> Option<PathBuf> {
    if !root.exists() {
        return None;
    }
    if root.join("tokenizer.bin").exists()
        && (root.join("encoder.ort").exists() || root.join("encoder_model.ort").exists())
    {
        return Some(root.to_path_buf());
    }
    if let Ok(entries) = std::fs::read_dir(root) {
        for ent in entries.flatten() {
            let p = ent.path();
            if p.is_dir() {
                if let Some(found) = find_model_dir_with_files(&p) {
                    return Some(found);
                }
            }
        }
    }
    None
}

#[cfg(windows)]
fn download_https_file(url: &str, dest: &Path) -> Result<(), String> {
    use std::io::Write;
    use windows::core::HSTRING;
    use windows::Win32::Networking::WinHttp::*;

    let without_scheme = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("Unsupported URL scheme: {url}"))?;
    let (host, path_part) = without_scheme
        .split_once('/')
        .ok_or_else(|| format!("Invalid URL: {url}"))?;

    unsafe {
        let agent = HSTRING::from("SayIt/0.2");
        let h_session = WinHttpOpen(
            &agent,
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            None,
            None,
            0,
        );
        if h_session.is_null() {
            return Err("WinHttpOpen failed".to_string());
        }

        let host_h = HSTRING::from(host);
        let h_connect = WinHttpConnect(h_session, &host_h, 443, 0);
        if h_connect.is_null() {
            let _ = WinHttpCloseHandle(h_session);
            return Err("WinHttpConnect failed".to_string());
        }

        let path_h = HSTRING::from(format!("/{path_part}"));
        let verb_h = HSTRING::from("GET");
        let h_req = WinHttpOpenRequest(
            h_connect,
            &verb_h,
            &path_h,
            None,
            None,
            ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if h_req.is_null() {
            let _ = WinHttpCloseHandle(h_connect);
            let _ = WinHttpCloseHandle(h_session);
            return Err("WinHttpOpenRequest failed".to_string());
        }

        let ok = WinHttpSendRequest(h_req, None, None, 0, 0, 0).is_ok()
            && WinHttpReceiveResponse(h_req, ptr::null_mut()).is_ok();
        if !ok {
            let _ = WinHttpCloseHandle(h_req);
            let _ = WinHttpCloseHandle(h_connect);
            let _ = WinHttpCloseHandle(h_session);
            return Err(format!("Failed downloading {url}"));
        }

        let tmp = dest.with_extension("part");
        let mut file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 32768];
        loop {
            let mut avail: u32 = 0;
            if WinHttpQueryDataAvailable(h_req, &mut avail).is_err() || avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(buf.len());
            let mut read: u32 = 0;
            if WinHttpReadData(h_req, buf.as_mut_ptr() as *mut c_void, to_read as u32, &mut read).is_err()
                || read == 0
            {
                break;
            }
            file.write_all(&buf[..read as usize]).map_err(|e| e.to_string())?;
        }
        let _ = file.sync_all();
        drop(file);
        let _ = std::fs::rename(&tmp, dest);

        let _ = WinHttpCloseHandle(h_req);
        let _ = WinHttpCloseHandle(h_connect);
        let _ = WinHttpCloseHandle(h_session);
    }
    Ok(())
}

pub struct MoonshineTranscriber {
    lib: &'static MoonshineLib,
    handle: i32,
    pub arch: ModelArch,
}

impl MoonshineTranscriber {
    pub fn open(
        lib: &'static MoonshineLib,
        model_path: &Path,
        arch: ModelArch,
        vad_threshold: f32,
        vad_max_segment_s: f32,
        keyterm_boost: f32,
    ) -> Result<Self, String> {
        let path_c = CString::new(model_path.to_string_lossy().as_ref()).map_err(|e| e.to_string())?;
        let kv_strings = [
            (
                CString::new("vad_threshold").unwrap(),
                CString::new(format!("{vad_threshold:.3}")).unwrap(),
            ),
            (
                CString::new("vad_max_segment_duration").unwrap(),
                CString::new(format!("{vad_max_segment_s:.1}")).unwrap(),
            ),
            (
                CString::new("keyterm_boost").unwrap(),
                CString::new(format!("{keyterm_boost:.2}")).unwrap(),
            ),
        ];
        let c_opts: Vec<TranscriberOptionC> = kv_strings
            .iter()
            .map(|(k, v)| TranscriberOptionC {
                name: k.as_ptr(),
                value: v.as_ptr(),
            })
            .collect();

        let handle = unsafe {
            (lib.load_transcriber)(
                path_c.as_ptr(),
                arch as u32,
                c_opts.as_ptr(),
                c_opts.len() as u64,
                MOONSHINE_HEADER_VERSION,
            )
        };
        if handle < 0 {
            return Err(lib.err_msg(handle));
        }
        Ok(Self { lib, handle, arch })
    }

    pub fn set_keyterms(&self, terms: &[String]) {
        if !self.arch.is_streaming() {
            return;
        }
        let joined = terms
            .iter()
            .filter(|t| !t.contains(','))
            .cloned()
            .collect::<Vec<_>>()
            .join(",");
        if let Ok(c) = CString::new(joined) {
            unsafe {
                let _ = (self.lib.set_keyterms)(self.handle, c.as_ptr());
            }
        }
    }

    pub fn create_stream(&self) -> Result<MoonshineStream, String> {
        let sh = unsafe { (self.lib.create_stream)(self.handle, 0) };
        if sh < 0 {
            return Err(self.lib.err_msg(sh));
        }
        let rc = unsafe { (self.lib.start_stream)(self.handle, sh) };
        if rc != 0 {
            unsafe {
                let _ = (self.lib.free_stream)(self.handle, sh);
            }
            return Err(self.lib.err_msg(rc));
        }
        Ok(MoonshineStream {
            lib: self.lib,
            tr_handle: self.handle,
            stream_handle: sh,
            stopped: false,
        })
    }

    pub fn transcribe_without_streaming(&self, samples: &[f32], sample_rate: u32) -> Result<String, String> {
        if samples.is_empty() {
            return Ok(String::new());
        }
        let mut out_ptr: *const TranscriptC = ptr::null();
        let rc = unsafe {
            (self.lib.transcribe_no_stream)(
                self.handle,
                samples.as_ptr(),
                samples.len() as u64,
                sample_rate as c_int,
                0,
                &mut out_ptr,
            )
        };
        if rc != 0 {
            return Err(self.lib.err_msg(rc));
        }
        Ok(parse_transcript_text(out_ptr))
    }
}

impl Drop for MoonshineTranscriber {
    fn drop(&mut self) {
        unsafe {
            (self.lib.free_transcriber)(self.handle);
        }
    }
}

pub struct MoonshineStream {
    lib: &'static MoonshineLib,
    tr_handle: i32,
    stream_handle: i32,
    stopped: bool,
}

impl MoonshineStream {
    pub fn add_audio(&self, samples: &[f32], sample_rate: u32) -> Result<(), String> {
        if samples.is_empty() {
            return Ok(());
        }
        let rc = unsafe {
            (self.lib.add_audio)(
                self.tr_handle,
                self.stream_handle,
                samples.as_ptr(),
                samples.len() as u64,
                sample_rate as c_int,
                0,
            )
        };
        if rc != 0 {
            return Err(self.lib.err_msg(rc));
        }
        Ok(())
    }

    pub fn update_transcription(&self) -> Result<Vec<TranscriptLine>, String> {
        let mut out_ptr: *const TranscriptC = ptr::null();
        let rc = unsafe {
            (self.lib.transcribe_stream)(self.tr_handle, self.stream_handle, 0, &mut out_ptr)
        };
        if rc != 0 {
            return Err(self.lib.err_msg(rc));
        }
        Ok(parse_transcript_lines(out_ptr))
    }

    pub fn stop_and_finalize(self) -> Result<String, String> {
        self.stop_and_finalize_with_confidence().map(|(t, _, _)| t)
    }

    pub fn stop_and_finalize_with_confidence(
        mut self,
    ) -> Result<(String, Vec<WordConfidence>, f32), String> {
        if !self.stopped {
            self.stopped = true;
            let rc = unsafe { (self.lib.stop_stream)(self.tr_handle, self.stream_handle) };
            if rc != 0 {
                return Err(self.lib.err_msg(rc));
            }
        }
        let lines = self.update_transcription()?;
        let mut texts = Vec::with_capacity(lines.len());
        let mut all_words = Vec::new();
        for l in lines {
            let trimmed = l.text.trim();
            if !trimmed.is_empty() {
                texts.push(trimmed.to_string());
            }
            all_words.extend(l.words);
        }
        let mean_conf = compute_mean_confidence(&all_words);
        Ok((texts.join(" "), all_words, mean_conf))
    }
}

impl Drop for MoonshineStream {
    fn drop(&mut self) {
        unsafe {
            if !self.stopped {
                let _ = (self.lib.stop_stream)(self.tr_handle, self.stream_handle);
            }
            let _ = (self.lib.free_stream)(self.tr_handle, self.stream_handle);
        }
    }
}

fn parse_transcript_lines(ptr: *const TranscriptC) -> Vec<TranscriptLine> {
    if ptr.is_null() {
        return Vec::new();
    }
    unsafe {
        let t = &*ptr;
        if t.lines.is_null() || t.line_count == 0 {
            return Vec::new();
        }
        let slice = std::slice::from_raw_parts(t.lines, t.line_count as usize);
        slice
            .iter()
            .map(|l| {
                let text = if l.text.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(l.text).to_string_lossy().into_owned()
                };
                let words = if !l.words.is_null() && l.word_count > 0 && l.word_count <= 4096 {
                    let wslice = std::slice::from_raw_parts(l.words, l.word_count as usize);
                    wslice
                        .iter()
                        .filter_map(|w| {
                            if w.text.is_null() {
                                return None;
                            }
                            let wt = CStr::from_ptr(w.text).to_string_lossy().trim().to_string();
                            if wt.is_empty() {
                                return None;
                            }
                            let conf = if w.confidence.is_finite() {
                                w.confidence.clamp(0.0, 1.0)
                            } else {
                                1.0
                            };
                            Some(WordConfidence {
                                text: wt,
                                confidence: conf,
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                TranscriptLine {
                    id: l.id,
                    text,
                    is_complete: l.is_complete != 0,
                    words,
                }
            })
            .collect()
    }
}

pub fn compute_mean_confidence(words: &[WordConfidence]) -> f32 {
    if words.is_empty() {
        return 1.0;
    }
    let sum: f32 = words.iter().map(|w| w.confidence).sum();
    (sum / words.len() as f32).clamp(0.0, 1.0)
}

fn parse_transcript_text(ptr: *const TranscriptC) -> String {
    parse_transcript_lines(ptr)
        .into_iter()
        .map(|l| l.text.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
