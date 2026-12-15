# Say it

> **Local-first, ultra-lightweight, self-adapting voice dictation for Windows built in pure native Rust.**  
> Powered by **Moonshine AI** (`medium_streaming`), embedded **RNNoise** (`nnnoiseless`), **14x Hangover AGC**, **Encrypted Binary SSD Storage**, and an **SSD-backed Contextual Bandit RL engine** — packaged in a single native `~2.2 MB` Windows executable (`0` Python processes).

> [!TIP]
> **Just want to use Say it without installing Rust?**  
> Download **`Say-it-v0.2.1-win64.zip`** from **[Releases](../../releases)**, extract the bundle (`Say it.exe`, `moonshine.dll`, `onnxruntime.dll`, `WebView2Loader.dll`), and double-click **`Say it.exe`**.

---

## Core Architecture

```text
+--------------------------------------------------------------------------------------------------+
|                                   SAY IT (Single Native Process)                                 |
+--------------------------------------------------------------------------------------------------+
|  1. Global Hotkey Hook     |  WH_KEYBOARD_LL (Ctrl+Alt hold / Ctrl+Alt+Shift hands-free toggle)  |
|  2. Smart Audio Capture    |  WASAPI multi-channel -> Auto Bluetooth/Headset -> Laptop Failover  |
|  3. Neural Frontend (DSP)  |  48 kHz RNNoise denoiser -> 3:1 LPF decimate -> 14x Hangover AGC    |
|  4. Offline Speech Model   |  Moonshine medium_streaming C-ABI FFI + ONNX Runtime + Guard        |
|  5. RL & Personalization   |  Bandit policy.bin gating -> Phonetic rules -> Stems -> Refiner     |
|  6. Injection & Watcher    |  SendInput/Ctrl+V -> 22s IUIAutomation + LCS Diff Auto-Learner      |
|  7. Encrypted SSD Vault    |  DPAPI vault.key + "WB01" SHA256-CTR/CRC32/bincode (.bin on SSD)    |
+--------------------------------------------------------------------------------------------------+
```

```mermaid
flowchart LR
    A["Hotkey Hold (Ctrl+Alt)"] --> B{"Auto Mic Router"}
    B -->|"Bluetooth Buds Connected"| C["Show 'Connecting Bluetooth...'<br/>Wait First Audio Frame"]
    B -->|"Wired/Laptop Mic"| D["Open WASAPI Stream"]
    C -->|"Audio Arrives"| D
    C -->|"Timeout / Disconnect"| B2["Auto-Fallback to Laptop Mic"]
    B2 --> D
    D --> E["48 kHz RNNoise + 14x Hangover AGC<br/>(600ms hangover, 85Hz HPF)"]
    E --> F{"Sustained Speech?"}
    F -->|"Pure Noise"| G["Discard (0 Hallucinations)"]
    F -->|"Speech Confirmed"| H["Moonshine medium_streaming<br/>+ Low-Voice Fallback"]
    H --> I["RL Bandit Gate (policy.bin)<br/>Phonetic Rules + Refiner"]
    I --> J["Inject at Cursor<br/>(SendInput / Clipboard)"]
    J --> K["22s Edit Watcher<br/>(IUIAutomation + Keystroke Shadow)"]
    K -->|"Kept (+1) / Edited (+2 / -2)"| L["Encrypted SSD Vault<br/>(corrections/policy/history.bin)"]
```

---

## Key Features

> [!IMPORTANT]
> **Single Native Process & Flat RAM:** Built purely in Rust (`x86_64-pc-windows-gnu`). History, learned dictionaries, n-grams, per-UI profiles, and RL policy tables live in bounded encrypted `.bin` files on your SSD — never accumulating in RAM. Periodic `SetProcessWorkingSetSizeEx` trimming keeps idle Task Manager memory at ~`3–6 MB`.

| Capability | How It Works |
| --- | --- |
| **Zero-Setup Voice Dictation** | Press and hold **`Ctrl + Alt`** (`Ctrl + Alt + Shift` for Hands-Free, or switch hotkey in Dashboard to `Ctrl + Win`, `Ctrl + Space`, `Right Alt`, or `F8`). |
| **Floating Status Pill** | Minimalist layered GDI+ bottom capsule (`56x16`) expands (`104x36`) with live audio bars, flashes **`"Connecting on Bluetooth headphone or earbuds..."`** while Bluetooth wakes, animates a spinner (`124x36`) while transcribing, and returns cleanly to idle. |
| **Low & Whisper Voice Accuracy** | Embedded **RNNoise** (`nnnoiseless`) strips fan hum & room noise at `48 kHz` before **anti-aliased `3:1` decimation** and **14x Hangover AGC** (`600 ms` sample-accurate hangover, `vad_threshold = 0.22`) plus a non-streaming quiet fallback pass. |
| **Auto Bluetooth / Headset Mic** | Default **`Auto (Prefer Bluetooth / Headset Mic)`** prioritizes connected Bluetooth earbuds/headphones first, then wired headsets, then built-in laptop array mics — with automatic mid-dictation failover if Bluetooth disconnects. |
| **Self-Learning Dictionary** | Edit any injected word right in your text box (`"plea"` → `"PLIEEEEEL"`), and Say it captures it via Windows UI Automation + LCS word diff, teaching both exact & phonetic rules (`phonetic_code` + `normalized_levenshtein`) per-app and globally. |
| **SSD Contextual Bandit RL** | Every accepted (`+1`), repaired (`+2`), reverted (`-2`), or `Ctrl+Z` aborted (`-1.5`) dictation updates `policy.bin` on SSD so unwanted fuzzy fixes, stem guesses, or point splits suppress themselves per app automatically. |
| **Smart Cleanup & Formatting** | Removes hesitation fillers (`um`, `uh`, `erm`) and stutters, inserts punctuation & `?` on questions, recognizes spoken cues (`new line`, `comma`), and converts spoken lists (`Point one... Point two...`, `First... Second...`) cleanly. |

---

## Project File Structure

```text
├── Say it.exe                     # Compiled Rust release executable (distributed via Releases)
├── moonshine.dll / onnxruntime.dll# Native Moonshine C-ABI & ONNX Runtime v1.23 DLLs
├── Cargo.toml / Cargo.lock        # Rust crates & LTO release config
├── build.rs                       # Compiles Windows .rc resource & links -mwindows
├── assets\
│   ├── wispr_byte.ico             # App / tray / shortcut logo
│   ├── beckett.wav                # Standard speech test audio
│   └── two_cities.wav             # Low-volume noisy speech verification clip
├── launcher\
│   └── wispr_byte.rc              # Windows executable icon & "Say it" version metadata
└── src\
    ├── main.rs                    # Single-instance IPC, controller loop, pipeline, WS trim
    ├── config.rs                  # AppConfig defaults & %LOCALAPPDATA%\SayIt paths
    ├── audio_dsp.rs               # WASAPI capture, BT/headset priority, RNNoise, 14x AGC
    ├── moonshine.rs               # C-ABI FFI bindings & WinHTTP HTTPS model downloader
    ├── bandit_rl.rs               # Contextual Bandit RL arms, priors, reward/penalty evaluator
    ├── binary_store.rs            # DPAPI vault.key & "WB01" encrypted bincode SSD engine
    ├── personalizer.rs            # RL-gated exact/phonetic corrections & per-UI styling
    ├── word_predictor.rs          # Phonetic encoders & slow-speech stem predictor
    ├── text_refiner.rs            # Filler removal, smart punctuation, contextual point lists
    ├── win_context.rs             # Active window/browser detector, IUIAutomation, Startup reg
    ├── hotkey.rs                  # WH_KEYBOARD_LL hook FSM & menu suppression
    ├── injector.rs                # Stuck-modifier release, SendInput UTF-16 & Ctrl+V injector
    ├── correction_watcher.rs      # 22s post-edit monitor (UIA + KeystrokeShadowBuffer)
    ├── tests.rs                   # 10 unit, DSP, UI re-entrancy, Moonshine & RL tests
    └── ui\
        ├── mod.rs                 # Win32 WM_APP message IDs
        ├── overlay_pill.rs        # Layered GDI+ floating pill overlay
        ├── dashboard.rs           # On-demand Win32 dark-mode Dashboard (destroyed on close)
        └── tray.rs                # Windows notification tray icon & menu
```

---

## Encrypted Runtime SSD Storage (`%LOCALAPPDATA%\SayIt\`)

```text
%LOCALAPPDATA%\SayIt\
├── data\
│   ├── vault.key          # Windows DPAPI-protected 256-bit master key
│   ├── config.bin         # Active user settings
│   ├── corrections.bin    # Custom word/phrase & phonetic mappings
│   ├── profiles.bin       # Per-app capitalization, period & usage stats
│   ├── history.bin        # Bounded append-only dictation history (max 2,000)
│   ├── ngrams.bin         # Bounded user vocabulary & bigrams (max 4,000)
│   └── policy.bin         # Bounded Contextual Bandit RL weights & mic gain bias (max 512)
├── logs\
│   └── say_it.log         # Startup & model readiness log
└── models\                # Downloaded / local Moonshine ONNX weights
```

All `.bin` records use a custom `"WB01"` binary frame (`4B magic + 16B nonce + 4B CRC32 + 4B length + SHA-256 CTR encrypted bincode`). Existing `%LOCALAPPDATA%\WisprByte\data\` files migrate automatically on first launch.

---

## Tech Stack & Models Used

- **Language & Toolchain:** Rust `2021` (`x86_64-pc-windows-gnu`, `opt-level = 3`, `lto = "thin"`, `strip = "symbols"`)
- **Crates:** `windows 0.58`, `cpal 0.15`, `nnnoiseless 0.5`, `libloading 0.8`, `serde` / `bincode 1.3`, `sha2 0.10`, `crc32fast 1.4`, `strsim 0.11`, `serde_json`
- **Speech Recognition:** [Moonshine AI](https://huggingface.co/moonshine-ai/moonshine) `medium-streaming-en` (`quantized_26_11_02`, `256.83 MB` ONNX) via `moonshine.dll` + ONNX Runtime (`1.23.20251021.3`), plus selectable `small_streaming` & `tiny_streaming`
- **Audio Denoising:** Embedded pure-Rust **RNNoise** (`nnnoiseless 0.5.2`) at `48 kHz`

---

## Quick Start (Prebuilt Release)

1. Download **`Say-it-v0.2.0-win64.zip`** from **[Releases](../../releases)** and extract all 3 files (`Say it.exe`, `moonshine.dll`, `onnxruntime.dll`) into the same folder.
2. Double-click **`Say it.exe`**.
   - On first launch while online, Moonshine `medium-streaming-en` (`~257 MB`) automatically downloads once into `%LOCALAPPDATA%\SayIt\models\`.
   - Click the **bottom pill** or **System Tray icon** anytime to open the Settings & Dictionary Dashboard.

> [!NOTE]
> **Transferring 100% Offline to Another Laptop (Zero Downloads Required):**  
> Copy `Say it.exe`, `moonshine.dll`, and `onnxruntime.dll` to any folder on the destination Windows 10/11 PC, and place the `medium-streaming-en\` model folder inside `<folder>\models\medium-streaming-en\` right beside `Say it.exe` (or inside `%LOCALAPPDATA%\SayIt\models\medium-streaming-en\`). Ensure **Microsoft Visual C++ 2015–2022 Redistributable (x64)** (`VCRUNTIME140.dll` / `MSVCP140.dll`, required by `onnxruntime.dll` & `moonshine.dll`) is installed on Windows.

---

## Building & Testing From Source (Windows)

```powershell
# 1. Install Rust (gnu target + MinGW-w64) and place moonshine.dll + onnxruntime.dll in repo root
$env:PATH = "$env:USERPROFILE\.cargo\bin;C:\mingw64\bin;" + $env:PATH

# 2. Run all 10 unit, DSP, UI responsiveness, Moonshine & RL tests
cargo test --release -- --nocapture

# 3. Build optimized Windows GUI executable
cargo build --release
Copy-Item "target\release\say_it.exe" "Say it.exe" -Force
```
