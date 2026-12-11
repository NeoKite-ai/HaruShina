#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod session_logger;

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, RunEvent, State};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

const DEFAULT_MODEL_FILENAME: &str = "Haru-4B-Q8_0.gguf";
const DEFAULT_MODEL_URL: &str = "https://huggingface.co/sakasegawa/Haru-4B-GGUF/resolve/fc026182f7bbfaa0400b2d44358a5e9e327b957f/Haru-4B-Q8_0.gguf";
const DEFAULT_MODEL_EXPECTED_BYTES: u64 = 6_623_102_720;

struct AppState {
    base_dir: PathBuf,
    child: Arc<Mutex<Option<Child>>>,
    telemetry_running: Arc<AtomicBool>,
    download_running: Arc<AtomicBool>,
    download_cancel: Arc<AtomicBool>,
}

#[derive(Serialize, Clone)]
struct DownloadProgressEvent {
    status: String,
    downloaded_bytes: u64,
    total_bytes: u64,
    speed_mbps: f64,
    message: String,
}

#[derive(Serialize, Clone)]
struct ModelEntry {
    name: String,
    path: String,
    size_gb: f64,
    quant: String,
    status: String,
    note: String,
}

#[derive(Serialize, Clone)]
struct VoiceEntry {
    name: String,
    stem: String,
    path: String,
    is_compiled: bool,
    size_kb: u64,
}

#[derive(Serialize, Clone)]
struct EnvironmentReport {
    base_dir: String,
    speech_bin: Option<String>,
    devices: Vec<String>,
    recommended_device: String,
    models: Vec<ModelEntry>,
    voices: Vec<VoiceEntry>,
    has_partial_model: bool,
}

#[derive(Deserialize, Serialize, Clone)]
struct CharacterCard {
    id: String,
    title: String,
    language: String,
    name: String,
    persona: String,
    gender: String,
    backchannel: String,
    other_name: String,
    relationship: String,
    situation: String,
}

#[derive(Deserialize)]
struct SessionConfig {
    mode: String,
    model_path: String,
    device: String,
    vk_compat: bool,
    #[serde(default)]
    guidance_scale: Option<f64>,
    #[serde(default)]
    max_seconds: Option<f64>,
    #[serde(default)]
    temperature: Option<f64>,
    #[serde(default)]
    top_k: Option<u32>,
    #[serde(default)]
    high_priority: Option<bool>,
    #[serde(default)]
    low_overhead: Option<bool>,
    voice_path: Option<String>,
    port: Option<u16>,
    card: CharacterCard,
}

#[derive(Serialize, Clone)]
struct LogEvent {
    stream: String,
    line: String,
    frame_ms: Option<f64>,
    load_sec: Option<f64>,
    input_device: Option<String>,
    output_device: Option<String>,
    behind_sec: Option<f64>,
    mic_zero_warn: bool,
}

#[derive(Serialize, Clone)]
struct SessionStateEvent {
    running: bool,
    mode: String,
    message: String,
}

#[derive(Serialize, Clone)]
struct TelemetryEvent {
    mic_peak: f32,
    out_peak: f32,
    cpu_pct: f64,
    gpu_pct: f64,
}

fn resolve_base_dir() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("models").exists() || cwd.join("ui").exists() {
            return cwd;
        }
        if let Some(parent) = cwd.parent() {
            if parent.join("models").exists() || parent.join("ui").exists() {
                return parent.to_path_buf();
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn ensure_workspace_dirs(base: &Path) {
    for sub in ["models", "voices", "presets", "bin"] {
        let _ = fs::create_dir_all(base.join(sub));
    }
}

fn find_speech_binary(base: &Path) -> Option<String> {
    let candidates = [
        base.join("bin").join("speech.exe"),
        base.join("bin").join("speech"),
        base.join("speech.exe"),
    ];
    for c in candidates {
        if c.exists() {
            return Some(c.to_string_lossy().to_string());
        }
    }
    let mut cmd = std::process::Command::new("speech");
    cmd.arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if cmd.status().map(|s| s.success()).unwrap_or(false) {
        return Some("speech".to_string());
    }
    None
}

fn classify_model(name: &str, size_gb: f64) -> (String, String, String) {
    let upper = name.to_uppercase();
    if upper.ends_with(".SAFETENSORS") {
        return (
            "SAFETENSORS".into(),
            "unsupported".into(),
            "GGUF 形式が必要です (sakasegawa/Haru-4B-GGUF)".into(),
        );
    }
    if upper.contains("Q8_0") {
        (
            "Q8_0".into(),
            "recommended".into(),
            "推奨バランス（音質維持・約 6.6GB）".into(),
        )
    } else if upper.contains("F16") || upper.contains("BF16") {
        (
            "F16".into(),
            "heavy".into(),
            "最高品質（約 10.6GB）。遅延時は Q8_0 を推奨".into(),
        )
    } else if upper.contains("Q6_K") {
        (
            "Q6_K".into(),
            "warning".into(),
            "軽量だが Q8_0 比で発話の安定性が低下する場合あり".into(),
        )
    } else if upper.contains("Q5_K") || upper.contains("Q4_K") || upper.contains("Q4_") {
        (
            "Q4/Q5".into(),
            "warning".into(),
            "4〜5bit 量子化は発話が破綻しやすいため Q8_0 以上を推奨".into(),
        )
    } else {
        let note = format!("GGUF モデル ({:.2} GB)", size_gb);
        ("GGUF".into(), "recommended".into(), note)
    }
}

fn scan_models(base: &Path) -> Vec<ModelEntry> {
    let dir = base.join("models");
    let mut list = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let lower = name.to_lowercase();
            if !(lower.ends_with(".gguf") || lower.ends_with(".safetensors")) {
                continue;
            }
            if lower.ends_with(".voice.gguf") {
                continue;
            }
            let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let size_gb = (size_bytes as f64) / 1_073_741_824.0;
            let (quant, status, note) = classify_model(&name, size_gb);
            list.push(ModelEntry {
                name,
                path: path.to_string_lossy().to_string(),
                size_gb,
                quant,
                status,
                note,
            });
        }
    }
    list.sort_by(|a, b| {
        let rank = |s: &str| match s {
            "recommended" => 0,
            "heavy" => 1,
            "warning" => 2,
            _ => 3,
        };
        rank(&a.status)
            .cmp(&rank(&b.status))
            .then_with(|| a.name.cmp(&b.name))
    });
    list
}

fn scan_voices(base: &Path) -> Vec<VoiceEntry> {
    let dir = base.join("voices");
    let mut list = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let lower = name.to_lowercase();
            let is_compiled = lower.ends_with(".voice.gguf");
            let is_audio = lower.ends_with(".wav")
                || lower.ends_with(".flac")
                || lower.ends_with(".ogg")
                || lower.ends_with(".mp3");
            if !is_compiled && !is_audio {
                continue;
            }
            let stem = name
                .trim_end_matches(".voice.gguf")
                .split('.')
                .next()
                .unwrap_or("voice")
                .to_string();
            let size_kb = entry.metadata().map(|m| m.len() / 1024).unwrap_or(0);
            list.push(VoiceEntry {
                name,
                stem,
                path: path.to_string_lossy().to_string(),
                is_compiled,
                size_kb,
            });
        }
    }
    list.sort_by(|a, b| {
        b.is_compiled
            .cmp(&a.is_compiled)
            .then_with(|| a.name.cmp(&b.name))
    });
    list
}

async fn detect_devices(speech_bin: &str) -> (Vec<String>, String) {
    let mut cmd = Command::new(speech_bin);
    cmd.arg("devices")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut devices = Vec::new();
    if let Ok(output) = cmd.output().await {
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(first_token) = trimmed.split_whitespace().next() {
                let clean = first_token.trim_end_matches(':');
                if clean.starts_with("Vulkan")
                    || clean.starts_with("CUDA")
                    || clean.starts_with("Metal")
                    || clean == "CPU"
                {
                    if !devices.contains(&clean.to_string()) {
                        devices.push(clean.to_string());
                    }
                }
            }
        }
    }
    if devices.is_empty() {
        devices.push("Vulkan0".to_string());
        devices.push("CPU".to_string());
    }
    let recommended = devices
        .iter()
        .find(|d| d.starts_with("Vulkan"))
        .cloned()
        .unwrap_or_else(|| devices[0].clone());
    (devices, recommended)
}

fn parse_engine_line(line: &str) -> (Option<f64>, Option<f64>, Option<String>, Option<String>, Option<f64>, bool) {
    let lower = line.to_lowercase();
    let mut frame_ms = None;
    let mut load_sec = None;
    let mut input_device = None;
    let mut output_device = None;
    let mut behind_sec = None;
    let mic_zero_warn = lower.contains("nothing but zeros");

    // 1. "Loaded haru-4b on Vulkan0 in 8.90 s"
    if lower.contains("loaded ") {
        if let Some(in_idx) = lower.rfind(" in ") {
            let rest = lower[in_idx + 4..].trim();
            if let Some(s_idx) = rest.find('s') {
                if let Ok(v) = rest[..s_idx].trim().parse::<f64>() {
                    load_sec = Some(v);
                }
            }
        }
    }

    // 2. "talking through <IN> at 48000 Hz and <OUT>;"
    if let Some(tt_idx) = line.find("talking through ") {
        let after_tt = &line[tt_idx + "talking through ".len()..];
        if let Some(at_idx) = after_tt.find(" at ") {
            input_device = Some(after_tt[..at_idx].trim().to_string());
            let after_at = &after_tt[at_idx + 4..];
            if let Some(and_idx) = after_at.find(" and ") {
                let after_and = &after_at[and_idx + 5..];
                let end_idx = after_and.find(';').unwrap_or(after_and.len());
                output_device = Some(after_and[..end_idx].trim().to_string());
            }
        }
    }

    // 3. "fallen 1.3 s behind"
    if let Some(f_idx) = lower.find("fallen ") {
        let rest = &lower[f_idx + 7..];
        if let Some(s_idx) = rest.find(" s behind") {
            if let Ok(v) = rest[..s_idx].trim().parse::<f64>() {
                behind_sec = Some(v);
            }
        }
    }

    // 4. "xx ms"
    if let Some(idx) = lower.find("ms") {
        let prefix = lower[..idx].trim_end();
        let num_start = prefix
            .rfind(|c: char| !(c.is_ascii_digit() || c == '.'))
            .map(|i| i + 1)
            .unwrap_or(0);
        if let Ok(val) = prefix[num_start..].parse::<f64>() {
            if (5.0..=2000.0).contains(&val) {
                frame_ms = Some(val);
            }
        }
    }

    (frame_ms, load_sec, input_device, output_device, behind_sec, mic_zero_warn)
}

fn start_telemetry_worker(app: AppHandle, running_flag: Arc<AtomicBool>) {
    running_flag.store(true, Ordering::SeqCst);
    std::thread::spawn(move || {
        #[cfg(windows)]
        {
            use windows::core::{w, PCWSTR};
            use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
            use windows::Win32::Media::Audio::{
                eCapture, eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
            };
            use windows::Win32::System::Com::{
                CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
            };
            use windows::Win32::System::Performance::{
                PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
                PdhGetFormattedCounterArrayW, PdhGetFormattedCounterValue, PdhOpenQueryW,
                PDH_FMT_COUNTERVALUE, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
                PDH_HCOUNTER, PDH_HQUERY,
            };

            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }

            let get_meters = || -> (Option<IAudioMeterInformation>, Option<IAudioMeterInformation>) {
                unsafe {
                    let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(
                        &MMDeviceEnumerator,
                        None,
                        CLSCTX_ALL,
                    ) else {
                        return (None, None);
                    };
                    let mic_meter = enumerator
                        .GetDefaultAudioEndpoint(eCapture, eConsole)
                        .ok()
                        .and_then(|d| d.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None).ok());
                    let out_meter = enumerator
                        .GetDefaultAudioEndpoint(eRender, eConsole)
                        .ok()
                        .and_then(|d| d.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None).ok());
                    (mic_meter, out_meter)
                }
            };

            let (mut mic_meter, mut out_meter) = get_meters();

            let mut query = PDH_HQUERY::default();
            let mut cpu_counter = PDH_HCOUNTER::default();
            let mut gpu_counter = PDH_HCOUNTER::default();
            let pdh_ok = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) == 0 };

            if pdh_ok {
                unsafe {
                    if PdhAddEnglishCounterW(
                        query,
                        w!("\\Processor Information(_Total)\\% Processor Utility"),
                        0,
                        &mut cpu_counter,
                    ) != 0
                    {
                        let _ = PdhAddEnglishCounterW(
                            query,
                            w!("\\Processor(_Total)\\% Processor Time"),
                            0,
                            &mut cpu_counter,
                        );
                    }
                    let _ = PdhAddEnglishCounterW(
                        query,
                        w!("\\GPU Engine(*)\\Utilization Percentage"),
                        0,
                        &mut gpu_counter,
                    );
                    let _ = PdhCollectQueryData(query);
                }
            }

            let mut tick: u32 = 0;
            let mut last_cpu = 0.0_f64;
            let mut last_gpu = 0.0_f64;

            while running_flag.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(250));
                if !running_flag.load(Ordering::SeqCst) {
                    break;
                }

                // 10秒ごとに既定オーディオデバイス変更を再取得
                if tick % 40 == 39 {
                    let (m, o) = get_meters();
                    mic_meter = m;
                    out_meter = o;
                }

                let mic_peak = mic_meter
                    .as_ref()
                    .and_then(|m| unsafe { m.GetPeakValue().ok() })
                    .unwrap_or(0.0);
                let out_peak = out_meter
                    .as_ref()
                    .and_then(|m| unsafe { m.GetPeakValue().ok() })
                    .unwrap_or(0.0);

                // CPU / GPU は 5秒 (20 ticks) ごとに低負荷サンプリング
                if pdh_ok && tick % 20 == 0 {
                    unsafe {
                        if PdhCollectQueryData(query) == 0 {
                            let mut c_val = PDH_FMT_COUNTERVALUE::default();
                            if PdhGetFormattedCounterValue(
                                cpu_counter,
                                PDH_FMT_DOUBLE,
                                None,
                                &mut c_val,
                            ) == 0
                                && c_val.CStatus == 0
                            {
                                last_cpu = c_val.Anonymous.doubleValue.clamp(0.0, 100.0);
                            }

                            let mut buf_size: u32 = 0;
                            let mut item_count: u32 = 0;
                            let _ = PdhGetFormattedCounterArrayW(
                                gpu_counter,
                                PDH_FMT_DOUBLE,
                                &mut buf_size,
                                &mut item_count,
                                None,
                            );
                            if buf_size > 0 && item_count > 0 {
                                let mut buf = vec![0u8; buf_size as usize];
                                if PdhGetFormattedCounterArrayW(
                                    gpu_counter,
                                    PDH_FMT_DOUBLE,
                                    &mut buf_size,
                                    &mut item_count,
                                    Some(buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W),
                                ) == 0
                                {
                                    let items = std::slice::from_raw_parts(
                                        buf.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W,
                                        item_count as usize,
                                    );
                                    let mut max_engine = 0.0_f64;
                                    for item in items {
                                        if item.FmtValue.CStatus == 0 {
                                            let v = item.FmtValue.Anonymous.doubleValue;
                                            if v > max_engine {
                                                max_engine = v;
                                            }
                                        }
                                    }
                                    last_gpu = max_engine.clamp(0.0, 100.0);
                                }
                            }
                        }
                    }
                }

                let _ = app.emit(
                    "call-telemetry",
                    TelemetryEvent {
                        mic_peak,
                        out_peak,
                        cpu_pct: last_cpu,
                        gpu_pct: last_gpu,
                    },
                );
                session_logger::record_telemetry(mic_peak, out_peak, last_cpu, last_gpu, tick);
                tick = tick.wrapping_add(1);
            }

            if pdh_ok {
                unsafe {
                    let _ = PdhCloseQuery(query);
                }
            }
        }
    });
}

async fn kill_existing_child(
    child_arc: &Arc<Mutex<Option<Child>>>,
    telemetry_flag: &Arc<AtomicBool>,
) {
    telemetry_flag.store(false, Ordering::SeqCst);
    let mut guard = child_arc.lock().await;
    if let Some(mut child) = guard.take() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    session_logger::finish_active("stopped_or_replaced", None);
}

#[tauri::command]
async fn scan_environment(state: State<'_, AppState>) -> Result<EnvironmentReport, String> {
    ensure_workspace_dirs(&state.base_dir);
    let speech_bin = find_speech_binary(&state.base_dir);
    let (devices, recommended_device) = match &speech_bin {
        Some(bin) => detect_devices(bin).await,
        None => (vec!["Vulkan0".into(), "CPU".into()], "Vulkan0".into()),
    };
    Ok(EnvironmentReport {
        base_dir: state.base_dir.to_string_lossy().to_string(),
        speech_bin,
        devices,
        recommended_device,
        models: scan_models(&state.base_dir),
        voices: scan_voices(&state.base_dir),
        has_partial_model: state.base_dir.join("models").join(format!("{}.part", DEFAULT_MODEL_FILENAME)).exists(),
    })
}

#[tauri::command]
async fn open_sound_settings() -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "ms-settings:sound"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    Ok(())
}

#[tauri::command]
async fn open_logs_dir(state: State<'_, AppState>) -> Result<(), String> {
    let logs_dir = state.base_dir.join("logs");
    let _ = fs::create_dir_all(&logs_dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer")
            .arg(&logs_dir)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    Ok(())
}
#[tauri::command]
async fn open_voices_dir(state: State<'_, AppState>) -> Result<(), String> {
    let voices_dir = state.base_dir.join("voices");
    let _ = fs::create_dir_all(&voices_dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer")
            .arg(&voices_dir)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    Ok(())
}

#[tauri::command]
async fn cancel_model_download(state: State<'_, AppState>) -> Result<(), String> {
    state.download_cancel.store(true, Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
async fn download_default_model(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if state.download_running.swap(true, Ordering::SeqCst) {
        return Err("すでにモデルをダウンロード中です。".into());
    }
    state.download_cancel.store(false, Ordering::SeqCst);
    let models_dir = state.base_dir.join("models");
    let _ = fs::create_dir_all(&models_dir);
    let final_path = models_dir.join(DEFAULT_MODEL_FILENAME);
    let part_path = models_dir.join(format!("{}.part", DEFAULT_MODEL_FILENAME));

    if final_path.exists() {
        state.download_running.store(false, Ordering::SeqCst);
        let _ = app.emit("model-download-progress", DownloadProgressEvent {
            status: "done".into(), downloaded_bytes: DEFAULT_MODEL_EXPECTED_BYTES,
            total_bytes: DEFAULT_MODEL_EXPECTED_BYTES, speed_mbps: 0.0,
            message: "モデルはすでに配置されています。".into(),
        });
        return Ok(());
    }

    let running_flag = Arc::clone(&state.download_running);
    let cancel_flag = Arc::clone(&state.download_cancel);
    tokio::spawn(async move {
        use futures_util::StreamExt;
        use tokio::io::AsyncWriteExt;
        let res: Result<(), String> = async {
            let mut existing_len = tokio::fs::metadata(&part_path).await.map(|m| m.len()).unwrap_or(0);
            let client = reqwest::Client::builder().user_agent("HaruStudio/1.0").build()
                .map_err(|e| format!("HTTP クライアント初期化失敗: {}", e))?;
            let mut req = client.get(DEFAULT_MODEL_URL);
            if existing_len > 0 {
                req = req.header(reqwest::header::RANGE, format!("bytes={}-", existing_len));
            }
            let resp = req.send().await.map_err(|e| format!("接続エラー: {}", e))?;
            let status = resp.status();
            if !(status.is_success() || status == reqwest::StatusCode::PARTIAL_CONTENT) {
                return Err(format!("ダウンロード失敗 (HTTP {})", status.as_u16()));
            }
            let is_resumed = status == reqwest::StatusCode::PARTIAL_CONTENT;
            if !is_resumed { existing_len = 0; }
            let content_len = resp.content_length().unwrap_or(0);
            let total_bytes = if content_len > 0 { existing_len + content_len } else { DEFAULT_MODEL_EXPECTED_BYTES };

            let mut file = if is_resumed {
                tokio::fs::OpenOptions::new().create(true).append(true).open(&part_path).await
                    .map_err(|e| format!("ファイル追記失敗: {}", e))?
            } else {
                tokio::fs::File::create(&part_path).await.map_err(|e| format!("ファイル作成失敗: {}", e))?
            };

            let mut downloaded = existing_len;
            let mut stream = resp.bytes_stream();
            let mut last_emit = std::time::Instant::now();
            let mut last_bytes = downloaded;

            let _ = app.emit("model-download-progress", DownloadProgressEvent {
                status: "downloading".into(), downloaded_bytes: downloaded, total_bytes, speed_mbps: 0.0,
                message: if is_resumed { "途中からダウンロードを再開しています...".into() } else { "Hugging Face からダウンロードを開始しました...".into() },
            });

            while let Some(chunk_res) = stream.next().await {
                if cancel_flag.load(Ordering::SeqCst) {
                    let _ = file.flush().await;
                    let _ = app.emit("model-download-progress", DownloadProgressEvent {
                        status: "paused".into(), downloaded_bytes: downloaded, total_bytes, speed_mbps: 0.0,
                        message: "一時停止しました（「ダウンロード再開」で途中から続行できます）".into(),
                    });
                    return Ok(());
                }
                let chunk = chunk_res.map_err(|e| format!("受信中断: {}", e))?;
                file.write_all(&chunk).await.map_err(|e| format!("書き込み失敗: {}", e))?;
                downloaded += chunk.len() as u64;
                let elapsed = last_emit.elapsed().as_secs_f64();
                if elapsed >= 0.25 {
                    let speed_mbps = ((downloaded.saturating_sub(last_bytes) as f64) / 1_048_576.0) / elapsed;
                    last_emit = std::time::Instant::now();
                    last_bytes = downloaded;
                    let _ = app.emit("model-download-progress", DownloadProgressEvent {
                        status: "downloading".into(), downloaded_bytes: downloaded, total_bytes, speed_mbps,
                        message: format!("{:.2} / {:.2} GB ({:.1} MB/s)", downloaded as f64 / 1_073_741_824.0, total_bytes as f64 / 1_073_741_824.0, speed_mbps),
                    });
                }
            }
            file.flush().await.map_err(|e| format!("フラッシュ失敗: {}", e))?;
            drop(file);
            if downloaded < DEFAULT_MODEL_EXPECTED_BYTES {
                return Err(format!("ファイルサイズ不足 ({} / {} bytes)。再試行してください。", downloaded, DEFAULT_MODEL_EXPECTED_BYTES));
            }
            tokio::fs::rename(&part_path, &final_path).await.map_err(|e| format!("ファイル確定失敗: {}", e))?;
            let _ = app.emit("model-download-progress", DownloadProgressEvent {
                status: "done".into(), downloaded_bytes: downloaded, total_bytes, speed_mbps: 0.0,
                message: "Haru-4B-Q8_0.gguf のダウンロードが完了しました！".into(),
            });
            Ok(())
        }.await;
        running_flag.store(false, Ordering::SeqCst);
        if let Err(err_msg) = res {
            let _ = app.emit("model-download-progress", DownloadProgressEvent {
                status: "error".into(), downloaded_bytes: 0, total_bytes: DEFAULT_MODEL_EXPECTED_BYTES, speed_mbps: 0.0, message: err_msg,
            });
        }
    });
    Ok(())
}

#[tauri::command]
async fn compile_voice(
    state: State<'_, AppState>,
    model_path: String,
    voice_path: String,
) -> Result<String, String> {
    let bin = find_speech_binary(&state.base_dir)
        .ok_or_else(|| "speech.exe が見つかりません。".to_string())?;
    let src = PathBuf::from(&voice_path);
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "音声ファイル名が不正です。".to_string())?;
    let out_path = state
        .base_dir
        .join("voices")
        .join(format!("{}.voice.gguf", stem));

    let mut cmd = Command::new(bin);
    cmd.args([
        "voice",
        &model_path,
        &voice_path,
        &out_path.to_string_lossy(),
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = cmd
        .output()
        .await
        .map_err(|e| format!("speech voice 実行失敗: {}", e))?;

    if output.status.success() {
        Ok(out_path.to_string_lossy().to_string())
    } else {
        Err(format!(
            "変換エラー: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

#[tauri::command]
async fn start_session(
    app: AppHandle,
    state: State<'_, AppState>,
    cfg: SessionConfig,
) -> Result<(), String> {
    let bin = find_speech_binary(&state.base_dir).ok_or_else(|| {
        "speech.exe が見つかりません。".to_string()
    })?;

    if cfg.model_path.to_lowercase().ends_with(".safetensors") {
        return Err("safetensors 形式は非対応です。Haru-4B-Q8_0.gguf を使用してください。".into());
    }

    kill_existing_child(&state.child, &state.telemetry_running).await;

    let mut cmd = Command::new(&bin);
    let voice_alias = "active_voice";
    let mut args_log: Vec<String> = Vec::new();
    let mut env_log: Vec<(String, String)> = Vec::new();

    if cfg.mode == "serve" {
        let port = cfg.port.unwrap_or(8080);
        let base_args = vec![
            "serve".to_string(),
            cfg.model_path.clone(),
            "--host".to_string(),
            "127.0.0.1".to_string(),
            "--port".to_string(),
            port.to_string(),
            "--open".to_string(),
        ];
        args_log.extend(base_args);
        if !cfg.device.is_empty() {
            args_log.push("--device".into());
            args_log.push(cfg.device.clone());
        }
        if cfg.vk_compat {
            env_log.push(("GGML_VK_DISABLE_COOPMAT".into(), "1".into()));
            env_log.push(("GGML_VK_DISABLE_INTEGER_DOT_PRODUCT".into(), "1".into()));
        }
        if let Some(vp) = &cfg.voice_path {
            if !vp.is_empty() {
                args_log.push("--add-voice".into());
                args_log.push(format!("{}={}", voice_alias, vp));
            }
        }
    } else {
        args_log.push("talk".into());
        args_log.push(cfg.model_path.clone());
        args_log.push("--live".into());
        if !cfg.device.is_empty() {
            args_log.push("--device".into());
            args_log.push(cfg.device.clone());
        }
        if cfg.vk_compat {
            env_log.push(("GGML_VK_DISABLE_COOPMAT".into(), "1".into()));
            env_log.push(("GGML_VK_DISABLE_INTEGER_DOT_PRODUCT".into(), "1".into()));
        }
        if !cfg.card.language.trim().is_empty() {
            args_log.push("--language".into());
            args_log.push(cfg.card.language.trim().to_string());
        }
        if !cfg.card.name.trim().is_empty() {
            args_log.push("--name".into());
            args_log.push(cfg.card.name.trim().to_string());
        }
        if !cfg.card.persona.trim().is_empty() {
            args_log.push("--persona".into());
            args_log.push(cfg.card.persona.trim().to_string());
        }
        if !cfg.card.gender.trim().is_empty() && cfg.card.gender != "auto" {
            args_log.push("--gender".into());
            args_log.push(cfg.card.gender.trim().to_string());
        }
        if !cfg.card.backchannel.trim().is_empty() && cfg.card.backchannel != "auto" {
            args_log.push("--backchannel".into());
            args_log.push(cfg.card.backchannel.trim().to_string());
        }
        if !cfg.card.other_name.trim().is_empty() {
            args_log.push("--other-name".into());
            args_log.push(cfg.card.other_name.trim().to_string());
        }
        if !cfg.card.relationship.trim().is_empty() {
            args_log.push("--relationship".into());
            args_log.push(cfg.card.relationship.trim().to_string());
        }
        if !cfg.card.situation.trim().is_empty() {
            args_log.push("--situation".into());
            args_log.push(cfg.card.situation.trim().to_string());
        }
        if let Some(ms) = cfg.max_seconds {
            args_log.push("--max-seconds".into());
            args_log.push(format!("{}", ms.clamp(30.0, 3600.0)));
        }
        if let Some(gs) = cfg.guidance_scale {
            args_log.push("--guidance-scale".into());
            args_log.push(format!("{}", gs.clamp(1.0, 2.0)));
        }
        if let Some(temp) = cfg.temperature {
            args_log.push("--temperature".into());
            args_log.push(format!("{}", temp.clamp(0.0, 2.0)));
        }
        if let Some(tk) = cfg.top_k {
            args_log.push("--top-k".into());
            args_log.push(tk.min(248320).to_string());
        }
        if let Some(vp) = &cfg.voice_path {
            if !vp.is_empty() {
                args_log.push("--add-voice".into());
                args_log.push(format!("{}={}", voice_alias, vp));
                args_log.push("--voice".into());
                args_log.push(voice_alias.to_string());
            }
        }
    }

    cmd.args(&args_log);
    for (k, v) in &env_log {
        cmd.env(k, v);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const HIGH_PRIORITY_CLASS: u32 = 0x0000_0080;
        let flags = if cfg.high_priority.unwrap_or(true) {
            CREATE_NO_WINDOW | HIGH_PRIORITY_CLASS
        } else {
            CREATE_NO_WINDOW
        };
        cmd.creation_flags(flags);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("speech プロセス起動失敗: {}", e))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    {
        let mut guard = state.child.lock().await;
        *guard = Some(child);
    }

    let _log_path = session_logger::start_new_session(
        app.clone(),
        &state.base_dir,
        &cfg.mode,
        &bin,
        &args_log,
        &env_log,
        &cfg.device,
        &cfg.model_path,
        cfg.voice_path.as_deref(),
        cfg.vk_compat,
    );

    if !cfg.low_overhead.unwrap_or(true) {
        start_telemetry_worker(app.clone(), Arc::clone(&state.telemetry_running));
    }

    let _ = app.emit(
        "session-state",
        SessionStateEvent {
            running: true,
            mode: cfg.mode.clone(),
            message: if cfg.mode == "serve" {
                format!("Web Studio 稼働中 (http://127.0.0.1:{})", cfg.port.unwrap_or(8080))
            } else {
                format!(
                    "ライブ音声対話中 ({}{})",
                    cfg.device,
                    if cfg.vk_compat { " + Vulkan互換(CoopMat/IntDot無効)" } else { " + Vulkan標準" }
                )
            },
        },
    );

    if let Some(out) = stdout {
        let app_clone = app.clone();
        tokio::spawn(async move {
            session_logger::read_stream_with_flush(out, move |line| {
                let (frame_ms, load_sec, input_device, output_device, behind_sec, mic_zero_warn) =
                    parse_engine_line(&line);
                let resolved_ms = session_logger::record_engine_line(
                    "stdout",
                    &line,
                    frame_ms,
                    load_sec,
                    input_device.as_deref(),
                    output_device.as_deref(),
                    behind_sec,
                    mic_zero_warn,
                );
                let _ = app_clone.emit(
                    "session-log",
                    LogEvent {
                        stream: "stdout".into(),
                        line,
                        frame_ms: resolved_ms,
                        load_sec,
                        input_device,
                        output_device,
                        behind_sec,
                        mic_zero_warn,
                    },
                );
            })
            .await;
        });
    }

    if let Some(err) = stderr {
        let app_clone = app.clone();
        tokio::spawn(async move {
            session_logger::read_stream_with_flush(err, move |line| {
                let (frame_ms, load_sec, input_device, output_device, behind_sec, mic_zero_warn) =
                    parse_engine_line(&line);
                let resolved_ms = session_logger::record_engine_line(
                    "stderr",
                    &line,
                    frame_ms,
                    load_sec,
                    input_device.as_deref(),
                    output_device.as_deref(),
                    behind_sec,
                    mic_zero_warn,
                );
                let _ = app_clone.emit(
                    "session-log",
                    LogEvent {
                        stream: "stderr".into(),
                        line,
                        frame_ms: resolved_ms,
                        load_sec,
                        input_device,
                        output_device,
                        behind_sec,
                        mic_zero_warn,
                    },
                );
            })
            .await;
        });
    }

    let child_arc = Arc::clone(&state.child);
    let telem_arc = Arc::clone(&state.telemetry_running);
    let app_wait = app.clone();
    let mode_wait = cfg.mode.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            let mut guard = child_arc.lock().await;
            match guard.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => {
                        *guard = None;
                        telem_arc.store(false, Ordering::SeqCst);
                        session_logger::finish_active("process_exited", status.code());
                        let _ = app_wait.emit(
                            "session-state",
                            SessionStateEvent {
                                running: false,
                                mode: mode_wait,
                                message: format!("セッション終了 (code: {:?})", status.code()),
                            },
                        );
                        break;
                    }
                    Ok(None) => continue,
                    Err(_) => {
                        *guard = None;
                        telem_arc.store(false, Ordering::SeqCst);
                        session_logger::finish_active("wait_error", None);
                        break;
                    }
                },
                None => break,
            }
        }
    });

    Ok(())
}
#[tauri::command]
async fn stop_session(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    kill_existing_child(&state.child, &state.telemetry_running).await;
    let _ = app.emit(
        "session-state",
        SessionStateEvent {
            running: false,
            mode: "idle".into(),
            message: "停止しました（CPU・VRAM 解放済み）".into(),
        },
    );
    Ok(())
}

#[tauri::command]
async fn load_presets(state: State<'_, AppState>) -> Result<Vec<CharacterCard>, String> {
    let file = state.base_dir.join("presets").join("characters.json");
    if !file.exists() {
        return Ok(vec![]);
    }
    let raw = fs::read_to_string(file).map_err(|e| e.to_string())?;
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}

#[tauri::command]
async fn save_presets(
    state: State<'_, AppState>,
    presets: Vec<CharacterCard>,
) -> Result<(), String> {
    ensure_workspace_dirs(&state.base_dir);
    let file = state.base_dir.join("presets").join("characters.json");
    let raw = serde_json::to_string_pretty(&presets).map_err(|e| e.to_string())?;
    fs::write(file, raw).map_err(|e| e.to_string())
}

#[tauri::command]
fn set_window_minimized(app: AppHandle, minimized: bool) {
    use tauri::Manager;
    for w in app.webview_windows().values() {
        if minimized {
            let _ = w.minimize();
        } else {
            let _ = w.unminimize();
            let _ = w.set_focus();
        }
    }
}

fn main() {
    let base_dir = resolve_base_dir();
    ensure_workspace_dirs(&base_dir);

    let app_state = AppState {
        base_dir,
        child: Arc::new(Mutex::new(None)),
        telemetry_running: Arc::new(AtomicBool::new(false)),
        download_running: Arc::new(AtomicBool::new(false)),
        download_cancel: Arc::new(AtomicBool::new(false)),
    };
    let child_for_exit = Arc::clone(&app_state.child);
    let telem_for_exit = Arc::clone(&app_state.telemetry_running);

    let app = tauri::Builder::default()
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            scan_environment,
            open_sound_settings,
            open_logs_dir,
            open_voices_dir,
            download_default_model,
            cancel_model_download,
            compile_voice,
            start_session,
            stop_session,
            load_presets,
            save_presets,
            set_window_minimized
        ])
        .build(tauri::generate_context!())
        .expect("Haru Studio の初期化に失敗しました");

    app.run(move |_handle, event| {
        if let RunEvent::ExitRequested { .. } | RunEvent::Exit = event {
            telem_for_exit.store(false, Ordering::SeqCst);
            session_logger::finish_active("app_exit", None);
            if let Ok(mut guard) = child_for_exit.try_lock() {
                if let Some(mut child) = guard.take() {
                    let _ = child.start_kill();
                }
            }
        }
    });
}
