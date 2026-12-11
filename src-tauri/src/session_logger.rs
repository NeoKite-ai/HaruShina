use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncRead, AsyncReadExt};

const BUDGET_MS: f64 = 133.333_333;

#[derive(Clone, Serialize)]
pub struct SessionMetricsEvent {
    pub session_id: String,
    pub log_path: String,
    pub jsonl_path: String,
    pub status: String, // "loading" | "measured" | "tracking" | "lagging" | "stopped"
    pub elapsed_sec: f64,
    pub live_sec: f64,
    pub load_sec: Option<f64>,
    pub frame_ms_current: Option<f64>,
    pub frame_ms_avg: Option<f64>,
    pub frame_ms_max: Option<f64>,
    pub frame_ms_p95: Option<f64>,
    pub frame_ms_est: Option<f64>,
    pub measured_count: usize,
    pub behind_sec_last: Option<f64>,
    pub behind_sec_max: f64,
    pub drift_ms: f64,
    pub budget_ms: f64,
    pub cpu_avg: f64,
    pub cpu_max: f64,
    pub gpu_avg: f64,
    pub gpu_max: f64,
    pub mic_peak_max: f32,
    pub out_peak_max: f32,
}

struct ActiveSession {
    app: AppHandle,
    session_id: String,
    log_path: PathBuf,
    jsonl_path: PathBuf,
    log_file: File,
    jsonl_file: File,
    started_at: Instant,
    loaded_at: Option<Instant>,
    load_sec: Option<f64>,
    measured_ms: Vec<f64>,
    last_frame_ms: Option<f64>,
    last_behind_sec: Option<f64>,
    max_behind_sec: f64,
    est_frame_ms: Option<f64>,
    cpu_samples: Vec<f64>,
    gpu_samples: Vec<f64>,
    max_mic_peak: f32,
    max_out_peak: f32,
    first_transcript_sec: Option<f64>,
    first_audio_out_sec: Option<f64>,
    input_device: Option<String>,
    output_device: Option<String>,
    mic_zero_warnings: u32,
    stdout_chunks: u64,
    stderr_lines: u64,
    finished: bool,
}

static ACTIVE: OnceLock<Mutex<Option<ActiveSession>>> = OnceLock::new();

fn active_cell() -> &'static Mutex<Option<ActiveSession>> {
    ACTIVE.get_or_init(|| Mutex::new(None))
}

fn format_jst(now: SystemTime) -> (String, String) {
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs() as i64 + 9 * 3600;
    let millis = dur.subsec_millis();
    let days = total_secs.div_euclid(86400);
    let sec_of_day = total_secs.rem_euclid(86400);
    let hh = sec_of_day / 3600;
    let mm = (sec_of_day % 3600) / 60;
    let ss = sec_of_day % 60;

    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    let file_stamp = format!("{:04}{:02}{:02}_{:02}{:02}{:02}", y, m, d, hh, mm, ss);
    let iso_stamp = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}+09:00",
        y, m, d, hh, mm, ss, millis
    );
    (file_stamp, iso_stamp)
}

fn calc_stats(vals: &[f64]) -> (Option<f64>, Option<f64>, Option<f64>) {
    if vals.is_empty() {
        return (None, None, None);
    }
    let sum: f64 = vals.iter().sum();
    let avg = sum / vals.len() as f64;
    let mut sorted = vals.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let max = *sorted.last().unwrap();
    let p95_idx = (((sorted.len() - 1) as f64) * 0.95).round() as usize;
    let p95 = sorted[p95_idx.min(sorted.len() - 1)];
    (Some(avg), Some(max), Some(p95))
}

fn avg_and_max(vals: &[f64]) -> (f64, f64) {
    if vals.is_empty() {
        return (0.0, 0.0);
    }
    let sum: f64 = vals.iter().sum();
    let max = vals.iter().copied().fold(0.0_f64, f64::max);
    (sum / vals.len() as f64, max)
}

/// エンジンログから追加のタイミング表現 (ms/frame, ms/step, rtf など) を抽出
pub fn extract_extra_frame_ms(line: &str) -> Option<f64> {
    let lower = line.to_ascii_lowercase();
    for key in ["ms/frame", "ms/step", "ms / frame", "frame_ms=", "frame="] {
        if let Some(pos) = lower.find(key) {
            if key.ends_with('=') {
                let tail = &lower[pos + key.len()..];
                if let Some(v) = parse_leading_f64(tail) {
                    if v > 1.0 && v < 10000.0 {
                        return Some(v);
                    }
                }
            } else {
                let head = lower[..pos].trim_end();
                if let Some(v) = parse_trailing_f64(head) {
                    if v > 1.0 && v < 10000.0 {
                        return Some(v);
                    }
                }
            }
        }
    }
    if let Some(pos) = lower.find("rtf") {
        let tail = lower[pos + 3..].trim_start_matches(|c: char| c == '=' || c == ':' || c == ' ');
        if let Some(rtf) = parse_leading_f64(tail) {
            if rtf > 0.05 && rtf < 20.0 {
                return Some(rtf * BUDGET_MS);
            }
        }
    }
    None
}

fn parse_leading_f64(s: &str) -> Option<f64> {
    let trimmed = s.trim_start();
    let end = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    if end == 0 {
        return None;
    }
    trimmed[..end].parse::<f64>().ok()
}

fn parse_trailing_f64(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    let mut i = bytes.len();
    while i > 0 {
        let c = bytes[i - 1] as char;
        if c.is_ascii_digit() || c == '.' {
            i -= 1;
        } else {
            break;
        }
    }
    if i == bytes.len() {
        return None;
    }
    s[i..].parse::<f64>().ok()
}

impl ActiveSession {
    fn write_text(&mut self, tag: &str, msg: &str) {
        let (_, iso) = format_jst(SystemTime::now());
        let elapsed = self.started_at.elapsed().as_secs_f64();
        let _ = writeln!(self.log_file, "[{} | +{:8.3}s] [{}] {}", iso, elapsed, tag, msg);
        let _ = self.log_file.flush();
    }

    fn write_json(&mut self, event: &str, data: serde_json::Value) {
        let (_, iso) = format_jst(SystemTime::now());
        let elapsed = self.started_at.elapsed().as_secs_f64();
        let row = serde_json::json!({
            "ts": iso,
            "elapsed_sec": (elapsed * 1000.0).round() / 1000.0,
            "event": event,
            "data": data
        });
        let _ = writeln!(self.jsonl_file, "{}", row);
        let _ = self.jsonl_file.flush();
    }

    fn build_metrics(&self, stopped: bool) -> SessionMetricsEvent {
        let elapsed_sec = self.started_at.elapsed().as_secs_f64();
        let live_sec = self
            .loaded_at
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let (frame_ms_avg, frame_ms_max, frame_ms_p95) = calc_stats(&self.measured_ms);
        let (cpu_avg, cpu_max) = avg_and_max(&self.cpu_samples);
        let (gpu_avg, gpu_max) = avg_and_max(&self.gpu_samples);

        let status = if stopped {
            "stopped"
        } else if self.last_behind_sec.is_some() || self.max_behind_sec > 0.0 {
            "lagging"
        } else if !self.measured_ms.is_empty() {
            "measured"
        } else if self.loaded_at.is_some() {
            "tracking"
        } else {
            "loading"
        };

        SessionMetricsEvent {
            session_id: self.session_id.clone(),
            log_path: self.log_path.to_string_lossy().to_string(),
            jsonl_path: self.jsonl_path.to_string_lossy().to_string(),
            status: status.to_string(),
            elapsed_sec,
            live_sec,
            load_sec: self.load_sec,
            frame_ms_current: self.last_frame_ms,
            frame_ms_avg,
            frame_ms_max,
            frame_ms_p95,
            frame_ms_est: self.est_frame_ms,
            measured_count: self.measured_ms.len(),
            behind_sec_last: self.last_behind_sec,
            behind_sec_max: self.max_behind_sec,
            drift_ms: self.max_behind_sec * 1000.0,
            budget_ms: BUDGET_MS,
            cpu_avg,
            cpu_max,
            gpu_avg,
            gpu_max,
            mic_peak_max: self.max_mic_peak,
            out_peak_max: self.max_out_peak,
        }
    }
}

pub fn start_new_session(
    app: AppHandle,
    base_dir: &Path,
    mode: &str,
    binary_path: &str,
    args: &[String],
    env_vars: &[(String, String)],
    device: &str,
    model_path: &str,
    voice_path: Option<&str>,
    vk_compat: bool,
) -> Option<String> {
    finish_active("replaced_by_new_session", None);

    let logs_dir = base_dir.join("logs");
    let _ = fs::create_dir_all(&logs_dir);

    let (stamp, iso) = format_jst(SystemTime::now());
    let session_id = format!("session_{}", stamp);
    let log_path = logs_dir.join(format!("{}.log", session_id));
    let jsonl_path = logs_dir.join(format!("{}.jsonl", session_id));

    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok()?;
    let jsonl_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&jsonl_path)
        .ok()?;

    let model_size_mb = fs::metadata(model_path)
        .map(|m| m.len() as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);

    let mut sess = ActiveSession {
        app: app.clone(),
        session_id: session_id.clone(),
        log_path: log_path.clone(),
        jsonl_path,
        log_file,
        jsonl_file,
        started_at: Instant::now(),
        loaded_at: None,
        load_sec: None,
        measured_ms: Vec::new(),
        last_frame_ms: None,
        last_behind_sec: None,
        max_behind_sec: 0.0,
        est_frame_ms: None,
        cpu_samples: Vec::new(),
        gpu_samples: Vec::new(),
        max_mic_peak: 0.0,
        max_out_peak: 0.0,
        first_transcript_sec: None,
        first_audio_out_sec: None,
        input_device: None,
        output_device: None,
        mic_zero_warnings: 0,
        stdout_chunks: 0,
        stderr_lines: 0,
        finished: false,
    };

    sess.write_text("HEADER", "================ HARU STUDIO SESSION START ================");
    sess.write_text("CONFIG", &format!("session_id={} started_at={}", session_id, iso));
    sess.write_text("CONFIG", &format!("mode={} device={} vk_compat={}", mode, device, vk_compat));
    sess.write_text("CONFIG", &format!("binary={}", binary_path));
    sess.write_text("CONFIG", &format!("model={} ({:.1} MB)", model_path, model_size_mb));
    sess.write_text("CONFIG", &format!("voice={}", voice_path.unwrap_or("(default)")));
    sess.write_text("CONFIG", &format!("env={:?}", env_vars));
    sess.write_text("CONFIG", &format!("args={:?}", args));

    sess.write_json(
        "session_start",
        serde_json::json!({
            "session_id": session_id,
            "mode": mode,
            "device": device,
            "vk_compat": vk_compat,
            "binary": binary_path,
            "model_path": model_path,
            "model_size_mb": (model_size_mb * 10.0).round() / 10.0,
            "voice_path": voice_path,
            "env": env_vars,
            "args": args,
            "budget_ms": BUDGET_MS,
        }),
    );

    let metrics = sess.build_metrics(false);
    let path_str = log_path.to_string_lossy().to_string();

    if let Ok(mut guard) = active_cell().lock() {
        *guard = Some(sess);
    }

    let _ = app.emit("session-metrics", metrics);
    Some(path_str)
}

pub fn record_engine_line(
    stream: &str,
    line: &str,
    frame_ms: Option<f64>,
    load_sec: Option<f64>,
    input_device: Option<&str>,
    output_device: Option<&str>,
    behind_sec: Option<f64>,
    mic_zero_warn: bool,
) -> Option<f64> {
    let extra_ms = frame_ms.or_else(|| extract_extra_frame_ms(line));
    let mut emit_pair: Option<(AppHandle, SessionMetricsEvent)> = None;

    if let Ok(mut guard) = active_cell().lock() {
        if let Some(sess) = guard.as_mut() {
            if stream == "stdout" {
                sess.stdout_chunks += 1;
                if sess.first_transcript_sec.is_none() && !line.trim().is_empty() {
                    let t = sess.started_at.elapsed().as_secs_f64();
                    sess.first_transcript_sec = Some(t);
                    sess.write_text("MILESTONE", &format!("first_transcript_at=+{:.3}s", t));
                }
            } else {
                sess.stderr_lines += 1;
            }

            let mut important = false;

            if let Some(sec) = load_sec {
                sess.load_sec = Some(sec);
                if sess.loaded_at.is_none() {
                    sess.loaded_at = Some(Instant::now());
                }
                important = true;
            }

            if let Some(dev) = input_device {
                sess.input_device = Some(dev.to_string());
            }
            if let Some(dev) = output_device {
                sess.output_device = Some(dev.to_string());
            }
            if mic_zero_warn {
                sess.mic_zero_warnings += 1;
            }

            if let Some(ms) = extra_ms {
                sess.last_frame_ms = Some(ms);
                sess.measured_ms.push(ms);
                important = true;
            }

            if let Some(b) = behind_sec {
                sess.last_behind_sec = Some(b);
                if b > sess.max_behind_sec {
                    sess.max_behind_sec = b;
                }
                // 実効フレーム時間の逆算: live_sec 秒の間に (live_sec - b) 秒分の音声を処理
                let live_sec = sess
                    .loaded_at
                    .map(|t| t.elapsed().as_secs_f64())
                    .unwrap_or_else(|| sess.started_at.elapsed().as_secs_f64());
                if live_sec > b + 0.15 {
                    let est = BUDGET_MS * (live_sec / (live_sec - b));
                    sess.est_frame_ms = Some(est);
                    sess.write_text(
                        "TIMING_EST",
                        &format!(
                            "behind={:.3}s at live={:.3}s => est_avg_frame_ms={:.1}ms (budget={:.1}ms, ratio={:.2}x)",
                            b,
                            live_sec,
                            est,
                            BUDGET_MS,
                            est / BUDGET_MS
                        ),
                    );
                } else {
                    // ロード直後などの単発スパイク
                    let spike_ms = b * 1000.0;
                    sess.est_frame_ms = Some(spike_ms.max(BUDGET_MS));
                    sess.write_text(
                        "TIMING_SPIKE",
                        &format!(
                            "early/spike behind={:.3}s at live={:.3}s (spike >= {:.0}ms)",
                            b, live_sec, spike_ms
                        ),
                    );
                }
                important = true;
            }

            sess.write_text(if stream == "stderr" { "STDERR" } else { "STDOUT" }, line);
            sess.write_json(
                "engine_line",
                serde_json::json!({
                    "stream": stream,
                    "line": line,
                    "frame_ms": extra_ms,
                    "load_sec": load_sec,
                    "behind_sec": behind_sec,
                    "input_device": input_device,
                    "output_device": output_device,
                    "mic_zero_warn": mic_zero_warn,
                }),
            );

            if important {
                emit_pair = Some((sess.app.clone(), sess.build_metrics(false)));
            }
        }
    }

    if let Some((app, metrics)) = emit_pair {
        let _ = app.emit("session-metrics", metrics);
    }

    extra_ms
}

pub fn record_telemetry(mic_peak: f32, out_peak: f32, cpu_pct: f64, gpu_pct: f64, tick: u32) {
    let mut emit_pair: Option<(AppHandle, SessionMetricsEvent)> = None;

    if let Ok(mut guard) = active_cell().lock() {
        if let Some(sess) = guard.as_mut() {
            if mic_peak > sess.max_mic_peak {
                sess.max_mic_peak = mic_peak;
            }
            if out_peak > sess.max_out_peak {
                sess.max_out_peak = out_peak;
            }
            if out_peak > 0.03 && sess.first_audio_out_sec.is_none() && sess.loaded_at.is_some() {
                let t = sess.started_at.elapsed().as_secs_f64();
                sess.first_audio_out_sec = Some(t);
                sess.write_text("MILESTONE", &format!("first_audio_out_at=+{:.3}s (peak={:.2})", t, out_peak));
            }

            // 1秒周期 (250ms * 4 ticks) でログ記録＆UIメトリクス配信
            if tick % 4 == 0 {
                sess.cpu_samples.push(cpu_pct);
                sess.gpu_samples.push(gpu_pct);
                let live_sec = sess
                    .loaded_at
                    .map(|t| t.elapsed().as_secs_f64())
                    .unwrap_or(0.0);

                sess.write_text(
                    "TELEM",
                    &format!(
                        "live={:.1}s mic={:.2} out={:.2} cpu={:.1}% gpu={:.1}% behind_max={:.2}s",
                        live_sec, mic_peak, out_peak, cpu_pct, gpu_pct, sess.max_behind_sec
                    ),
                );
                sess.write_json(
                    "telemetry",
                    serde_json::json!({
                        "live_sec": (live_sec * 100.0).round() / 100.0,
                        "mic_peak": mic_peak,
                        "out_peak": out_peak,
                        "cpu_pct": (cpu_pct * 10.0).round() / 10.0,
                        "gpu_pct": (gpu_pct * 10.0).round() / 10.0,
                    }),
                );

                emit_pair = Some((sess.app.clone(), sess.build_metrics(false)));
            }
        }
    }

    if let Some((app, metrics)) = emit_pair {
        let _ = app.emit("session-metrics", metrics);
    }
}

pub fn finish_active(reason: &str, exit_code: Option<i32>) {
    let mut emit_pair: Option<(AppHandle, SessionMetricsEvent)> = None;

    if let Ok(mut guard) = active_cell().lock() {
        if let Some(mut sess) = guard.take() {
            if !sess.finished {
                sess.finished = true;
                let metrics = sess.build_metrics(true);
                sess.write_text("SUMMARY", "================ SESSION SUMMARY ================");
                sess.write_text(
                    "SUMMARY",
                    &format!(
                        "reason={} exit_code={:?} total_elapsed={:.2}s live_duration={:.2}s load_sec={:?}",
                        reason, exit_code, metrics.elapsed_sec, metrics.live_sec, metrics.load_sec
                    ),
                );
                sess.write_text(
                    "SUMMARY",
                    &format!(
                        "frame_ms: measured_n={} avg={:?} max={:?} p95={:?} est_from_behind={:?} behind_max={:.3}s drift={:.0}ms",
                        metrics.measured_count,
                        metrics.frame_ms_avg.map(|v| (v * 10.0).round() / 10.0),
                        metrics.frame_ms_max.map(|v| (v * 10.0).round() / 10.0),
                        metrics.frame_ms_p95.map(|v| (v * 10.0).round() / 10.0),
                        metrics.frame_ms_est.map(|v| (v * 10.0).round() / 10.0),
                        metrics.behind_sec_max,
                        metrics.drift_ms
                    ),
                );
                sess.write_text(
                    "SUMMARY",
                    &format!(
                        "resources: cpu_avg={:.1}% cpu_max={:.1}% gpu_avg={:.1}% gpu_max={:.1}% mic_max={:.2} out_max={:.2}",
                        metrics.cpu_avg,
                        metrics.cpu_max,
                        metrics.gpu_avg,
                        metrics.gpu_max,
                        metrics.mic_peak_max,
                        metrics.out_peak_max
                    ),
                );
                sess.write_text(
                    "SUMMARY",
                    &format!(
                        "devices: in={:?} out={:?} mic_zero_warns={} stdout_chunks={} stderr_lines={}",
                        sess.input_device,
                        sess.output_device,
                        sess.mic_zero_warnings,
                        sess.stdout_chunks,
                        sess.stderr_lines
                    ),
                );
                sess.write_json(
                    "session_summary",
                    serde_json::json!({
                        "reason": reason,
                        "exit_code": exit_code,
                        "metrics": &metrics,
                        "input_device": &sess.input_device,
                        "output_device": &sess.output_device,
                        "first_transcript_sec": sess.first_transcript_sec,
                        "first_audio_out_sec": sess.first_audio_out_sec,
                        "mic_zero_warnings": sess.mic_zero_warnings,
                    }),
                );
                emit_pair = Some((sess.app.clone(), metrics));
            }
        }
    }

    if let Some((app, metrics)) = emit_pair {
        let _ = app.emit("session-metrics", metrics);
    }
}

fn drain_valid_utf8(buf: &mut Vec<u8>) -> String {
    match std::str::from_utf8(buf) {
        Ok(s) => {
            let out = s.to_string();
            buf.clear();
            out
        }
        Err(e) => {
            let valid_up_to = e.valid_up_to();
            let mut out = String::from_utf8_lossy(&buf[..valid_up_to]).to_string();
            if let Some(err_len) = e.error_len() {
                out.push('\u{FFFD}');
                buf.drain(..valid_up_to + err_len);
            } else {
                buf.drain(..valid_up_to);
            }
            out
        }
    }
}

/// \n / \r 区切り + 120ms 無通信フラッシュで stdout/stderr を遅延なく取得
pub async fn read_stream_with_flush<R, F>(mut reader: R, mut on_line: F)
where
    R: AsyncRead + Unpin,
    F: FnMut(String),
{
    let mut raw = [0u8; 1024];
    let mut pending_bytes: Vec<u8> = Vec::new();
    let mut line_buf = String::new();

    loop {
        let read_res = if line_buf.is_empty() {
            Ok(reader.read(&mut raw).await)
        } else {
            tokio::time::timeout(Duration::from_millis(120), reader.read(&mut raw)).await
        };

        match read_res {
            Err(_) => {
                // 120ms 改行なしで待機していたテキストを即時フラッシュ
                if !line_buf.is_empty() {
                    let flushed = std::mem::take(&mut line_buf);
                    if !flushed.is_empty() {
                        on_line(flushed);
                    }
                }
            }
            Ok(Ok(0)) => {
                if !pending_bytes.is_empty() {
                    line_buf.push_str(&String::from_utf8_lossy(&pending_bytes));
                    pending_bytes.clear();
                }
                if !line_buf.is_empty() {
                    let flushed = std::mem::take(&mut line_buf);
                    if !flushed.is_empty() {
                        on_line(flushed);
                    }
                }
                break;
            }
            Ok(Ok(n)) => {
                pending_bytes.extend_from_slice(&raw[..n]);
                let decoded = drain_valid_utf8(&mut pending_bytes);
                for ch in decoded.chars() {
                    if ch == '\n' || ch == '\r' {
                        if !line_buf.is_empty() {
                            let completed = std::mem::take(&mut line_buf);
                            on_line(completed);
                        }
                    } else {
                        line_buf.push(ch);
                    }
                }
            }
            Ok(Err(_)) => break,
        }
    }
}