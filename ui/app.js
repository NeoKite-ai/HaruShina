const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const DEFAULT_PRESETS = [
  {
    id: "haru-default",
    title: "ハル（落ち着いた大学生）",
    language: "ja",
    name: "ハル",
    persona: "落ち着いた話し方をする女子大学生。聞き上手で、自然な相づちを打ちながら気さくに会話する。",
    gender: "female",
    backchannel: "mid",
    other_name: "",
    relationship: "親しい友人",
    situation: "静かな部屋でリラックスして雑談している。"
  },
  {
    id: "late-night-radio",
    title: "深夜ラジオ風パーソナリティ",
    language: "ja",
    name: "ミナト",
    persona: "少し低めの落ち着いた声で話すラジオパーソナリティ。ユーモアがあり、相手の話を優しく広げる。",
    gender: "male",
    backchannel: "high",
    other_name: "リスナーさん",
    relationship: "パーソナリティと常連リスナー",
    situation: "深夜のスタジオで1対1の電話トークをしている。"
  },
  {
    id: "tech-buddy",
    title: "開発の相棒（アイデア出し）",
    language: "ja",
    name: "アオイ",
    persona: "好奇心旺盛なエンジニア仲間。テンポよく相づちを打ち、アイデアを一緒に楽しく膨らませる。",
    gender: "female",
    backchannel: "high",
    other_name: "",
    relationship: "開発仲間",
    situation: "新しいアプリのアイデアを雑談しながらブレインストーミングしている。"
  }
];

const state = {
  env: null,
  selectedModel: null,
  presets: [],
  running: false,
  logLines: [],
  transcript: "",
  callStartMs: 0,
  timerHandle: null,
  loadedModel: false,
  highOutTicks: 0
};

const el = (id) => document.getElementById(id);

document.addEventListener("visibilitychange", () => {
  document.body.classList.toggle("paused-anim", document.hidden);
});

function switchView(view) {
  const isCall = view === "call";
  el("setupView").classList.toggle("hidden", isCall);
  el("callView").classList.toggle("hidden", !isCall);
  el("tabSetupBtn").classList.toggle("active", !isCall);
  el("tabCallBtn").classList.toggle("active", isCall);
}

function appendLog(prefix, text) {
  const ts = new Date().toTimeString().slice(0, 8);
  state.logLines.push(`[${ts}] ${prefix} ${text}`);
  if (state.logLines.length > 200) state.logLines.shift();
  const joined = state.logLines.join("\n");
  for (const id of ["consoleLog", "callConsoleLog"]) {
    const box = el(id);
    if (box) {
      box.textContent = joined;
      box.scrollTop = box.scrollHeight;
    }
  }
}

function showDiagAlert(msg) {
  const b = el("diagBanner");
  b.textContent = msg;
  b.classList.remove("hidden");
}

function clearDiagAlert() {
  const b = el("diagBanner");
  b.textContent = "";
  b.classList.add("hidden");
}

function startCallTimer() {
  stopCallTimer();
  state.callStartMs = Date.now();
  state.timerHandle = setInterval(() => {
    const sec = Math.floor((Date.now() - state.callStartMs) / 1000);
    const mm = String(Math.floor(sec / 60)).padStart(2, "0");
    const ss = String(sec % 60).padStart(2, "0");
    el("callTimer").textContent = `${mm}:${ss}`;
  }, 1000);
}

function stopCallTimer() {
  if (state.timerHandle) {
    clearInterval(state.timerHandle);
    state.timerHandle = null;
  }
}

function renderModels(models) {
  const list = el("modelList");
  const dlBox = el("modelDownloadBox");
  el("modelCount").textContent = String(models.length);
  list.innerHTML = "";

  if (!models.length) {
    list.innerHTML = `<div class="model-item"><div class="model-name">モデル未導入</div><div class="model-meta">下のボタンから推奨モデル（Haru-4B-Q8_0）を取得してください。</div></div>`;
    dlBox?.classList.remove("hidden");
    state.selectedModel = null;
    if (!state.running) el("startBtn").disabled = true;
    return;
  }

  dlBox?.classList.add("hidden");
  if (!state.running) el("startBtn").disabled = false;

  if (!state.selectedModel || !models.some((m) => m.path === state.selectedModel)) {
    const firstValid = models.find((m) => m.status !== "unsupported") || models[0];
    state.selectedModel = firstValid.path;
  }

  for (const m of models) {
    const div = document.createElement("div");
    div.className = `model-item ${m.path === state.selectedModel ? "selected" : ""}`;
    div.innerHTML = `
      <div class="model-top">
        <span class="model-name">${m.name}</span>
        <span class="badge ${m.status}">${m.quant}</span>
      </div>
      <div class="model-meta">
        <span>${m.size_gb.toFixed(2)} GB</span>
        <span>•</span>
        <span>${m.note}</span>
      </div>`;
    div.onclick = () => {
      state.selectedModel = m.path;
      renderModels(models);
      updateCompileBtn();
    };
    list.appendChild(div);
  }
}

function renderVoices(voices) {
  const sel = el("voiceSelect");
  const prev = sel.value;
  sel.innerHTML = `<option value="">（参照音声なし / モデル既定）</option>`;
  for (const v of voices) {
    const opt = document.createElement("option");
    opt.value = v.path;
    opt.dataset.compiled = String(v.is_compiled);
    const tag = v.is_compiled ? "⚡ 高速済" : "WAV/音声";
    opt.textContent = `[${tag}] ${v.name} (${v.size_kb} KB)`;
    sel.appendChild(opt);
  }
  if (prev && voices.some((v) => v.path === prev)) {
    sel.value = prev;
  } else {
    const compiled = voices.find((v) => v.is_compiled);
    if (compiled) sel.value = compiled.path;
  }
  updateCompileBtn();
}

function updateCompileBtn() {
  const sel = el("voiceSelect");
  const opt = sel.selectedOptions[0];
  const canCompile = Boolean(
    state.selectedModel && sel.value && opt && opt.dataset.compiled === "false" && !state.running
  );
  el("compileVoiceBtn").disabled = !canCompile;
}

function fillCardForm(card) {
  el("cardName").value = card.name || "";
  el("cardLang").value = card.language || "ja";
  el("cardBackchannel").value = card.backchannel || "mid";
  el("cardGender").value = card.gender || "auto";
  el("cardOtherName").value = card.other_name || "";
  el("cardRelation").value = card.relationship || "";
  el("cardPersona").value = card.persona || "";
  el("cardSituation").value = card.situation || "";
}

function readCardForm() {
  const curId = el("presetSelect").value || `custom-${Date.now()}`;
  const name = el("cardName").value.trim() || "ハル";
  return {
    id: curId,
    title: name,
    language: el("cardLang").value,
    name,
    persona: el("cardPersona").value.trim(),
    gender: el("cardGender").value,
    backchannel: el("cardBackchannel").value,
    other_name: el("cardOtherName").value.trim(),
    relationship: el("cardRelation").value.trim(),
    situation: el("cardSituation").value.trim()
  };
}

function renderPresets() {
  const sel = el("presetSelect");
  sel.innerHTML = "";
  for (const p of state.presets) {
    const opt = document.createElement("option");
    opt.value = p.id;
    opt.textContent = p.title;
    sel.appendChild(opt);
  }
}

async function refreshEnvironment() {
  try {
    const env = await invoke("scan_environment");
    state.env = env;

    const pill = el("enginePill");
    pill.classList.remove("ok", "err");
    if (env.speech_bin) {
      pill.classList.add("ok");
      el("engineText").textContent = `エンジン準備OK (${env.recommended_device})`;
    } else {
      pill.classList.add("err");
      el("engineText").textContent = "speech.exe 未配置";
    }

    const devSel = el("deviceSelect");
    devSel.innerHTML = "";
    for (const d of env.devices) {
      const opt = document.createElement("option");
      opt.value = d;
      opt.textContent = d.startsWith("Vulkan") ? `${d}（GPU 推奨）` : d;
      if (d === env.recommended_device) opt.selected = true;
      devSel.appendChild(opt);
    }

    renderModels(env.models);
    renderVoices(env.voices);
    appendLog("SYS", `ワークスペース読込完了: ${env.base_dir}`);
  } catch (e) {
    appendLog("ERR", String(e));
  }
}

async function init() {
  try {
    const saved = await invoke("load_presets");
    state.presets = saved.length ? saved : DEFAULT_PRESETS;
  } catch {
    state.presets = DEFAULT_PRESETS;
  }
  renderPresets();
  fillCardForm(state.presets[0]);
  await refreshEnvironment();
  if (state.env?.has_partial_model && !state.selectedModel && el("downloadModelBtn")) {
    el("downloadModelBtn").textContent = "▶ ダウンロード再開（途中から）";
  }

  await listen("model-download-progress", async (ev) => {
    const { status, downloaded_bytes, total_bytes, message } = ev.payload;
    const pct = total_bytes > 0 ? Math.min(100, (downloaded_bytes / total_bytes) * 100) : 0;
    el("dlProgressBar").style.width = `${pct.toFixed(1)}%`;
    el("dlStatusText").textContent = `${message} (${pct.toFixed(1)}%)`;
    if (status === "downloading") {
      el("downloadModelBtn").disabled = true;
      el("cancelDownloadBtn").classList.remove("hidden");
    } else if (status === "paused" || status === "error") {
      el("downloadModelBtn").disabled = false;
      el("downloadModelBtn").textContent = status === "paused" ? "▶ ダウンロード再開" : "↻ 再試行（途中から再開）";
      el("cancelDownloadBtn").classList.add("hidden");
      appendLog(status === "error" ? "ERR" : "SYS", message);
    } else if (status === "done") {
      el("downloadModelBtn").disabled = false;
      el("cancelDownloadBtn").classList.add("hidden");
      appendLog("SYS", message);
      await refreshEnvironment();
    }
  });

  if (el("downloadModelBtn")) {
    el("downloadModelBtn").onclick = async () => {
      try {
        el("downloadModelBtn").disabled = true;
        await invoke("download_default_model");
      } catch (e) {
        el("downloadModelBtn").disabled = false;
        appendLog("ERR", String(e));
      }
    };
  }
  if (el("cancelDownloadBtn")) {
    el("cancelDownloadBtn").onclick = () => invoke("cancel_model_download");
  }
  if (el("openVoicesBtn")) {
    el("openVoicesBtn").onclick = () => invoke("open_voices_dir");
  }

  // リアルタイム音量・CPU/GPUテレメトリ
  await listen("call-telemetry", (ev) => {
    const { mic_peak, out_peak, cpu_pct, gpu_pct } = ev.payload;

    const micPct = Math.min(100, Math.round(mic_peak * 100));
    el("micPctVal").textContent = `${micPct} %`;
    el("micBar").style.width = `${micPct}%`;
    el("micStateTag").textContent = micPct > 3 ? "入力検知中" : "無音";

    const outPct = Math.min(100, Math.round(out_peak * 100));
    el("outPctVal").textContent = `${outPct} %`;
    el("outBar").style.width = `${outPct}%`;
    el("outStateTag").textContent = outPct > 3 ? "発話出力中" : "待機";

    // 発話テキストが空のまま大音量出力が続く場合はノイズ飽和を警告
    if (outPct >= 88 && state.transcript.trim().length === 0) {
      state.highOutTicks += 1;
      if (state.highOutTicks >= 8) {
        showDiagAlert("⚠ 音声出力が飽和（ノイズ）しています。一旦「通話を終了」し、Radeon 780M 互換モードの ON/OFF を切り替えてログと音質を確認してください。");
      }
    } else {
      state.highOutTicks = 0;
    }

    el("cpuVal").textContent = `${cpu_pct.toFixed(1)} %`;
    el("cpuBar").style.width = `${Math.min(100, cpu_pct)}%`;

    el("gpuVal").textContent = `${gpu_pct.toFixed(1)} %`;
    el("gpuBar").style.width = `${Math.min(100, gpu_pct)}%`;
  });

  // 詳細セッションメトリクス（実測 / 実効推定フレーム時間 + ログパス）
  await listen("session-metrics", (ev) => {
    const m = ev.payload;
    if (m.log_path && el("infoLogFile") && el("infoLogFile").textContent === "-") {
      const shortPath = m.log_path.split(/[\\/]/).slice(-2).join("\\");
      el("infoLogFile").textContent = shortPath;
      el("infoLogFile").title = m.log_path;
    }
    if (
      state.lowOverhead &&
      state.running &&
      state.loadedModel &&
      typeof m.frame_ms_est !== "number" &&
      typeof m.frame_ms_current !== "number"
    ) {
      return;
    }

    const bar = el("frameBar");
    const val = el("frameVal");
    const tag = el("frameStateTag");
    const sub = el("frameSubLabel");

    if (typeof m.frame_ms_current === "number") {
      const cur = m.frame_ms_current;
      const avg = typeof m.frame_ms_avg === "number" ? m.frame_ms_avg.toFixed(1) : "-";
      const max = typeof m.frame_ms_max === "number" ? m.frame_ms_max.toFixed(1) : "-";
      const p95 = typeof m.frame_ms_p95 === "number" ? m.frame_ms_p95.toFixed(1) : "-";
      const ratio = (cur / m.budget_ms) * 100;
      tag.textContent = `実測 (${m.measured_count}件)`;
      val.textContent = `${cur.toFixed(1)} ms`;
      bar.style.width = `${Math.min(100, (cur / 200) * 100)}%`;
      bar.style.backgroundColor = cur <= 115 ? "var(--green)" : cur <= 133.3 ? "var(--amber, #f59e0b)" : "var(--red)";
      sub.textContent = `平均 ${avg}ms / P95 ${p95}ms / 最大 ${max}ms | 予算比 ${ratio.toFixed(0)}% | 遅延 ${m.drift_ms.toFixed(0)}ms`;
    } else if (typeof m.frame_ms_est === "number") {
      const est = m.frame_ms_est;
      tag.textContent = "遅延から実効推定";
      val.textContent = `推定 ${est.toFixed(1)} ms`;
      bar.style.width = `${Math.min(100, (est / 200) * 100)}%`;
      bar.style.backgroundColor = "var(--red)";
      sub.textContent = `累積遅延 ${m.drift_ms.toFixed(0)}ms (稼働 ${m.live_sec.toFixed(1)}s) | 上限 133.3ms 超過`;
    } else if (m.status === "tracking") {
      tag.textContent = "リアルタイム監視中";
      val.textContent = `遅延 0.0s (${m.live_sec.toFixed(0)}s稼働)`;
      bar.style.width = `${Math.min(95, Math.max(15, m.gpu_avg))}%`;
      bar.style.backgroundColor = "var(--green)";
      sub.textContent = `毎フレームms未出力 | CPU平均 ${m.cpu_avg.toFixed(0)}% / GPU平均 ${m.gpu_avg.toFixed(0)}% (最大 ${m.gpu_max.toFixed(0)}%)`;
    }
  });

  // エンジンログ・発話字幕・状態解析
  await listen("session-log", (ev) => {
    const {
      stream,
      line,
      frame_ms,
      load_sec,
      input_device,
      output_device,
      behind_sec,
      mic_zero_warn
    } = ev.payload;

    const deferUi = state.lowOverhead && state.running && state.loadedModel && typeof behind_sec !== "number";
    if (deferUi) {
      state.pendingLogs.push({ prefix: stream === "stderr" ? "ENG" : "OUT", line });
      if (stream === "stdout" && line.trim().length > 0) {
        state.transcript += line;
      }
    } else {
      appendLog(stream === "stderr" ? "ENG" : "OUT", line);
      if (stream === "stdout" && line.trim().length > 0) {
        state.transcript += line;
        const tBox = el("liveTranscript");
        tBox.textContent = state.transcript;
        tBox.scrollTop = tBox.scrollHeight;
      }
    }

    if (typeof load_sec === "number") {
      state.loadedModel = true;
      el("infoLoadTime").textContent = `${load_sec.toFixed(2)} 秒`;
      el("callLiveBadge").textContent = state.lowOverhead ? "LIVE (省負荷)" : "LIVE 7.5Hz";
      el("callLiveBadge").className = "live-badge on";
      if (state.lowOverhead) {
        el("frameStateTag").textContent = "監視一時停止中";
        el("frameVal").textContent = "省負荷モード稼働中";
        el("liveTranscript").textContent = "（省負荷モードで通話中：GPU監視と画面更新を停止しています。通話終了後に発話テキストとログを一括表示します）";
      } else {
        el("frameStateTag").textContent = "実測/遅延監視中";
        el("frameVal").textContent = "計測開始...";
      }
      el("frameBar").style.width = "20%";
      el("frameBar").style.backgroundColor = "var(--green)";
      if (state.autoMinimize) {
        setTimeout(() => {
          if (state.running && state.autoMinimize) {
            invoke("set_window_minimized", { minimized: true }).catch(() => {});
          }
        }, 300);
      }
    }

    if (input_device) {
      el("micDeviceLabel").textContent = `入力: ${input_device}`;
      if (input_device.toLowerCase().includes("cable output") || input_device.toLowerCase().includes("virtual")) {
        showDiagAlert(`⚠ 入力デバイスが仮想ケーブル（${input_device}）になっています！「Windows サウンド設定」を開き、物理マイクを既定の録音デバイスに変更してください。`);
      }
    }

    if (output_device) {
      el("outDeviceLabel").textContent = `出力: ${output_device}`;
    }

    if (mic_zero_warn) {
      showDiagAlert("⚠ 3秒間マイク入力が完全にゼロ（無音）です。マイクのミュート解除、または「Windows サウンド設定」で正しいマイクが既定になっているか確認してください。");
    }

    if (typeof behind_sec === "number") {
      state.stoppedByBehind = true;
      el("frameVal").textContent = `遅延超過 (-${behind_sec.toFixed(1)}s)`;
      el("frameBar").style.width = "100%";
      el("frameBar").style.backgroundColor = "var(--red)";
      showDiagAlert(`⚠ 推論処理がリアルタイム速度（133.3ms/フレーム）に追いつかず ${behind_sec.toFixed(1)}秒 遅延したため自動停止しました。推論デバイスには「Vulkan0」を選択してください。`);
    }

    if (typeof frame_ms === "number") {
      el("frameVal").textContent = `${frame_ms.toFixed(1)} ms`;
      el("frameBar").style.width = `${Math.min(100, (frame_ms / 200) * 100)}%`;
    }
  });

  await listen("session-state", (ev) => {
    const { running, message } = ev.payload;
    state.running = running;
    document.body.classList.toggle("active", running);
    document.body.classList.toggle("idle", !running);
    el("startBtn").disabled = running;
    el("stopBtn").disabled = !running;
    el("sessionLabel").textContent = running ? "通話セッション稼働中" : "待機中";
    el("sessionSub").textContent = message;
    el("callStatusDetail").textContent = message;

    if (!running) {
      stopCallTimer();
      el("callLiveBadge").textContent = "STOPPED";
      el("callLiveBadge").className = "live-badge off";
      if (state.lowOverhead) {
        const tBox = el("liveTranscript");
        tBox.textContent = state.transcript.trim().length > 0
          ? state.transcript
          : "（発話テキストの記録はありません）";
        tBox.scrollTop = tBox.scrollHeight;
        if (Array.isArray(state.pendingLogs) && state.pendingLogs.length > 0) {
          for (const item of state.pendingLogs) {
            appendLog(item.prefix, item.line);
          }
          state.pendingLogs = [];
        }
      }
      if (!state.loadedModel) {
        el("frameVal").textContent = "停止中";
        el("frameBar").style.width = "0%";
      }
      const shouldReconnect =
        state.autoReconnect &&
        state.stoppedByBehind &&
        !state.manualStop &&
        (state.reconnectCount || 0) < 3;
      if (shouldReconnect) {
        state.reconnectCount = (state.reconnectCount || 0) + 1;
        state.stoppedByBehind = false;
        appendLog("SYS", `遅延停止を検知したため 1.5秒後に自動再接続します (${state.reconnectCount}/3回目)...`);
        state.reconnectTimer = setTimeout(() => {
          state.reconnectTimer = null;
          if (!state.running && !state.manualStop) {
            state.isReconnecting = true;
            el("startBtn").click();
          }
        }, 1500);
      } else if (state.autoMinimize) {
        invoke("set_window_minimized", { minimized: false }).catch(() => {});
      }
    }
    updateCompileBtn();
    appendLog("SYS", message);
  });

  el("tabSetupBtn").onclick = () => switchView("setup");
  el("tabCallBtn").onclick = () => switchView("call");
  el("refreshBtn").onclick = refreshEnvironment;
  el("soundSettingsBtn").onclick = () => invoke("open_sound_settings");
  if (el("openLogsBtn")) el("openLogsBtn").onclick = () => invoke("open_logs_dir");
  el("voiceSelect").onchange = updateCompileBtn;
  el("clearLogBtn").onclick = () => {
    state.logLines = [];
    el("consoleLog").textContent = "";
    el("callConsoleLog").textContent = "";
  };

  el("presetSelect").onchange = () => {
    const found = state.presets.find((p) => p.id === el("presetSelect").value);
    if (found) fillCardForm(found);
  };

  el("savePresetBtn").onclick = async () => {
    const card = readCardForm();
    const idx = state.presets.findIndex((p) => p.id === card.id);
    if (idx >= 0) {
      card.title = state.presets[idx].title;
      state.presets[idx] = card;
    } else {
      state.presets.push(card);
    }
    try {
      await invoke("save_presets", { presets: state.presets });
      renderPresets();
      el("presetSelect").value = card.id;
      appendLog("SYS", `プリセット「${card.title}」を保存しました`);
    } catch (e) {
      appendLog("ERR", String(e));
    }
  };

  el("compileVoiceBtn").onclick = async () => {
    const voicePath = el("voiceSelect").value;
    if (!state.selectedModel || !voicePath) return;
    el("compileVoiceBtn").disabled = true;
    appendLog("SYS", "参照音声を .voice.gguf にプリコンパイル中...");
    try {
      const out = await invoke("compile_voice", {
        modelPath: state.selectedModel,
        voicePath
      });
      appendLog("SYS", `変換完了: ${out}`);
      await refreshEnvironment();
  if (state.env?.has_partial_model && !state.selectedModel && el("downloadModelBtn")) {
    el("downloadModelBtn").textContent = "▶ ダウンロード再開（途中から）";
  }

  await listen("model-download-progress", async (ev) => {
    const { status, downloaded_bytes, total_bytes, message } = ev.payload;
    const pct = total_bytes > 0 ? Math.min(100, (downloaded_bytes / total_bytes) * 100) : 0;
    el("dlProgressBar").style.width = `${pct.toFixed(1)}%`;
    el("dlStatusText").textContent = `${message} (${pct.toFixed(1)}%)`;
    if (status === "downloading") {
      el("downloadModelBtn").disabled = true;
      el("cancelDownloadBtn").classList.remove("hidden");
    } else if (status === "paused" || status === "error") {
      el("downloadModelBtn").disabled = false;
      el("downloadModelBtn").textContent = status === "paused" ? "▶ ダウンロード再開" : "↻ 再試行（途中から再開）";
      el("cancelDownloadBtn").classList.add("hidden");
      appendLog(status === "error" ? "ERR" : "SYS", message);
    } else if (status === "done") {
      el("downloadModelBtn").disabled = false;
      el("cancelDownloadBtn").classList.add("hidden");
      appendLog("SYS", message);
      await refreshEnvironment();
    }
  });

  if (el("downloadModelBtn")) {
    el("downloadModelBtn").onclick = async () => {
      try {
        el("downloadModelBtn").disabled = true;
        await invoke("download_default_model");
      } catch (e) {
        el("downloadModelBtn").disabled = false;
        appendLog("ERR", String(e));
      }
    };
  }
  if (el("cancelDownloadBtn")) {
    el("cancelDownloadBtn").onclick = () => invoke("cancel_model_download");
  }
  if (el("openVoicesBtn")) {
    el("openVoicesBtn").onclick = () => invoke("open_voices_dir");
  }
    } catch (e) {
      appendLog("ERR", String(e));
    } finally {
      updateCompileBtn();
    }
  };

  if (el("stopBtn")) {
    el("stopBtn").addEventListener("click", () => {
      state.manualStop = true;
      if (state.reconnectTimer) {
        clearTimeout(state.reconnectTimer);
        state.reconnectTimer = null;
      }
    }, true);
  }

  el("startBtn").onclick = async () => {
    if (!state.selectedModel) {
      appendLog("ERR", "/models 内に使用可能な GGUF モデルがありません。");
      return;
    }
    if (state.reconnectTimer) {
      clearTimeout(state.reconnectTimer);
      state.reconnectTimer = null;
    }
    const reconnecting = !!state.isReconnecting;
    state.isReconnecting = false;
    state.manualStop = false;
    state.stoppedByBehind = false;
    if (!reconnecting) {
      state.reconnectCount = 0;
    }

    const card = readCardForm();
    const device = el("deviceSelect").value;
    const vkCompat = el("vkCompatCheck").checked;
    const highPriority = el("highPriorityCheck") ? el("highPriorityCheck").checked : true;
    const lowOverhead = el("lowOverheadCheck") ? el("lowOverheadCheck").checked : true;
    const autoMinimize = el("autoMinimizeCheck") ? el("autoMinimizeCheck").checked : false;
    const autoReconnect = el("autoReconnectCheck") ? el("autoReconnectCheck").checked : true;
    state.lowOverhead = lowOverhead;
    state.autoMinimize = autoMinimize;
    state.autoReconnect = autoReconnect;
    state.pendingLogs = [];
    const guidanceScale = parseFloat(el("guidanceScaleInput")?.value);
    const maxSeconds = parseFloat(el("maxSecondsInput")?.value);
    const temperature = parseFloat(el("temperatureInput")?.value);
    const topK = parseInt(el("topKInput")?.value, 10);
    const voiceOpt = el("voiceSelect").selectedOptions[0];
    const modelName = state.selectedModel.split(/[\\/]/).pop();

    // 通話モニター画面を初期化して即切り替え
    clearDiagAlert();
    if (reconnecting && state.transcript.trim().length > 0) {
      state.transcript += "\n--- [自動再接続] ---\n";
    } else {
      state.transcript = "";
    }
    state.loadedModel = false;
    state.highOutTicks = 0;
    el("liveTranscript").textContent = "（モデルロード完了後、ここにAIの発話テキストがリアルタイム表示されます）";
    el("callCharName").textContent = `${card.name} と通話中`;
    el("callLiveBadge").textContent = "LOADING";
    el("callLiveBadge").className = "live-badge";
    el("frameVal").textContent = "モデル読込中...";
    el("frameBar").style.width = "15%";
    el("infoLoadTime").textContent = "計測中...";
    el("infoDevice").textContent = device;
    const gsLabel = Number.isFinite(guidanceScale) ? guidanceScale : 1.5;
    const prioLabel = highPriority ? " / 優先度:高" : "";
    el("infoDecoder").textContent = (vkCompat ? "Vulkan互換 (CoopMat + IntDot無効)" : `Vulkan標準 (${device})`) + ` / CFG:${gsLabel}${prioLabel}`;
    el("infoModel").textContent = modelName || "-";
    el("infoVoice").textContent = voiceOpt ? voiceOpt.textContent : "モデル既定";
    el("gpuDeviceTag").textContent = device;

    switchView("call");
    startCallTimer();
    el("startBtn").disabled = true;

    try {
      await invoke("start_session", {
        cfg: {
          mode: el("modeSelect").value,
          model_path: state.selectedModel,
          device,
          vk_compat: vkCompat,
          guidance_scale: Number.isFinite(guidanceScale) ? guidanceScale : null,
          max_seconds: Number.isFinite(maxSeconds) ? maxSeconds : null,
          temperature: Number.isFinite(temperature) ? temperature : null,
          top_k: Number.isFinite(topK) ? topK : null,
          high_priority: highPriority,
          low_overhead: lowOverhead,
          voice_path: el("voiceSelect").value || null,
          port: 8080,
          card
        }
      });
    } catch (e) {
      el("startBtn").disabled = false;
      stopCallTimer();
      showDiagAlert(`起動エラー: ${String(e)}`);
      appendLog("ERR", String(e));
    }
  };

  el("stopBtn").onclick = async () => {
    await invoke("stop_session");
  };
}

init();