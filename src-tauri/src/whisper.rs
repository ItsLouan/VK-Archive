use crate::db::integrity::validate_archive_subpath;
use crate::db::queries::VoiceTranscribeTarget;
use crate::db::Database;
use crate::error::{redact_sensitive, AppError};
use crate::settings::AppSettings;
use reqwest::redirect::Policy;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

const TARGET_SAMPLE_RATE: u32 = 16_000;
const MAX_MODEL_BYTES: u64 = 1_600 * 1024 * 1024; // 1.6 GB
const MAX_DECODED_SAMPLES: usize = 48_000 * 60 * 60; // max 1 hour @ 48 kHz
const MAX_PIPE_BYTES: usize = 1024 * 1024; // 1 MiB cap for stdout/stderr draining
const FFMPEG_TIMEOUT_SECS: u64 = 120;
const WHISPER_TIMEOUT_SECS: u64 = 300;

const ALLOWED_HF_HOSTS: &[&str] = &[
    "huggingface.co",
    "cdn-lfs.huggingface.co",
    "cdn-lfs-us-1.huggingface.co",
    "cdn-lfs-eu-1.huggingface.co",
    "cdn-lfs.hf.co",
    "cdn-lfs-us-1.hf.co",
    "cdn-lfs-eu-1.hf.co",
    "xethub.hf.co",
    "cas-bridge.xethub.hf.co",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhisperModelInfo {
    pub id: String,
    pub label: String,
    pub file_name: String,
    pub approx_mb: u32,
    pub installed: bool,
    pub file_size_bytes: Option<u64>,
    pub local_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhisperStatusDto {
    pub binary_found: bool,
    pub binary_path: Option<String>,
    pub ffmpeg_found: bool,
    pub models_dir: String,
    pub active_model: String,
    pub language: String,
    pub running: bool,
    pub models: Vec<WhisperModelInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhisperDownloadProgressEvent {
    pub model_id: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhisperTranscribeRequest {
    pub peer_id: Option<i64>,
    pub attachment_ids: Option<Vec<i64>>,
    pub model_id: Option<String>,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhisperProgressEvent {
    pub state: String,
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
    pub current_attachment_id: Option<i64>,
    pub last_text: Option<String>,
    pub last_error: Option<String>,
}

impl WhisperProgressEvent {
    fn idle() -> Self {
        Self {
            state: "idle".into(),
            total: 0,
            completed: 0,
            failed: 0,
            current_attachment_id: None,
            last_text: None,
            last_error: None,
        }
    }
}

struct ModelCatalogEntry {
    id: &'static str,
    label: &'static str,
    file_name: &'static str,
    approx_mb: u32,
    sha256: &'static str,
}

const MODEL_CATALOG: &[ModelCatalogEntry] = &[
    ModelCatalogEntry {
        id: "tiny",
        label: "Tiny (быстрая, базовое качество)",
        file_name: "ggml-tiny.bin",
        approx_mb: 75,
        sha256: "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
    },
    ModelCatalogEntry {
        id: "base",
        label: "Base (баланс скорости и качества)",
        file_name: "ggml-base.bin",
        approx_mb: 142,
        sha256: "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
    },
    ModelCatalogEntry {
        id: "small",
        label: "Small (хорошее качество для русского)",
        file_name: "ggml-small.bin",
        approx_mb: 466,
        sha256: "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
    },
    ModelCatalogEntry {
        id: "medium-q5_0",
        label: "Medium Q5_0 (высокая точность, квантованная)",
        file_name: "ggml-medium-q5_0.bin",
        approx_mb: 539,
        sha256: "19fea4b380c3a618ec4723c3eef2eb785ffba0d0538cf43f8f235e7b3b34220f",
    },
];

fn models_dir(archive_root: &Path) -> PathBuf {
    archive_root.join("models").join("whisper")
}

fn find_catalog_model(model_id: &str) -> Result<&'static ModelCatalogEntry, AppError> {
    MODEL_CATALOG
        .iter()
        .find(|m| m.id == model_id)
        .ok_or_else(|| AppError::Other(format!("Неизвестная модель whisper.cpp: {model_id}")))
}

pub(crate) fn validate_hf_download_url(raw: &str) -> Result<Url, AppError> {
    let url = Url::parse(raw)
        .map_err(|_| AppError::UnsafeUrl("Некорректный URL модели whisper.cpp".into()))?;
    if url.scheme() != "https" {
        return Err(AppError::UnsafeUrl("Разрешён только HTTPS".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::UnsafeUrl("Учётные данные в URL запрещены".into()));
    }
    if url.port().is_some() {
        return Err(AppError::UnsafeUrl("Нестандартный порт в URL запрещён".into()));
    }
    let host = match url.host() {
        Some(Host::Domain(d)) => d.to_ascii_lowercase(),
        _ => return Err(AppError::UnsafeUrl("Прямые IP-адреса запрещены".into())),
    };
    let allowed = ALLOWED_HF_HOSTS.contains(&host.as_str());
    if !allowed {
        return Err(AppError::UnsafeUrl(format!(
            "Домен {host} не входит в белый список загрузки моделей Hugging Face"
        )));
    }
    Ok(url)
}

pub(crate) fn validate_whisper_binary_path(path: &Path) -> Result<PathBuf, AppError> {
    if !path.is_absolute() {
        return Err(AppError::UnsafePath(
            "Путь к whisper-cli должен быть абсолютным".into(),
        ));
    }
    let sym = fs::symlink_metadata(path).map_err(AppError::from)?;
    if sym.file_type().is_symlink() || !sym.file_type().is_file() {
        return Err(AppError::UnsafePath(
            "whisper-cli должен быть обычным исполняемым файлом (не симлинком)".into(),
        ));
    }
    let canon = fs::canonicalize(path)?;
    let name_lc = canon
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !name_lc.contains("whisper") {
        return Err(AppError::UnsafePath(
            "Имя исполняемого файла должно содержать «whisper» (например, whisper-cli)".into(),
        ));
    }
    Ok(canon)
}

fn find_executable_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        for name in names {
            let candidate = dir.join(name);
            if let Ok(sym) = fs::symlink_metadata(&candidate) {
                if !sym.file_type().is_symlink() && sym.file_type().is_file() {
                    if let Ok(canon) = fs::canonicalize(&candidate) {
                        return Some(canon);
                    }
                }
            }
        }
    }
    None
}

pub fn discover_whisper_binary(settings: &AppSettings) -> Option<PathBuf> {
    if let Some(custom) = settings.whisper_binary_path.as_deref() {
        if let Ok(valid) = validate_whisper_binary_path(Path::new(custom)) {
            return Some(valid);
        }
    }

    let local_dir = models_dir(&settings.archive_root);
    #[cfg(target_os = "windows")]
    let candidates = ["whisper-cli.exe", "whisper-cpp.exe"];
    #[cfg(not(target_os = "windows"))]
    let candidates = ["whisper-cli", "whisper-cpp"];

    for name in &candidates {
        let p = local_dir.join(name);
        if let Ok(valid) = validate_whisper_binary_path(&p) {
            return Some(valid);
        }
    }

    find_executable_in_path(&candidates)
}

pub fn discover_ffmpeg_binary() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let names = ["ffmpeg.exe"];
    #[cfg(not(target_os = "windows"))]
    let names = ["ffmpeg"];
    find_executable_in_path(&names)
}

async fn drain_capped<R: tokio::io::AsyncRead + Unpin>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = reader.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        if out.len() < cap {
            let take = (cap - out.len()).min(n);
            out.extend_from_slice(&chunk[..take]);
        }
    }
    out
}

/// Pure-Rust decoder using Symphonia for MP3, WAV, and Ogg Vorbis -> 16 kHz mono 16-bit PCM WAV.
pub(crate) fn decode_to_wav_16k_mono_rust(
    input_path: &Path,
    wav_out: &Path,
) -> Result<(), AppError> {
    let file = File::open(input_path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = input_path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| AppError::Other(format!("Symphonia probe: {e}")))?;

    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| AppError::Other("В аудиофайле не найдено декодируемых дорожек".into()))?;
    let track_id = track.id;

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| AppError::Other(format!("Symphonia codec: {e}")))?;

    let mut sample_rate = track.codec_params.sample_rate.unwrap_or(TARGET_SAMPLE_RATE);
    let mut mono_f32: Vec<f32> = Vec::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => continue,
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        sample_rate = spec.rate;
        let channels = spec.channels.count().max(1);

        let buf = sample_buf.get_or_insert_with(|| {
            SampleBuffer::<f32>::new(decoded.capacity() as u64, spec)
        });
        buf.copy_interleaved_ref(decoded);
        let samples = buf.samples();

        for frame in samples.chunks(channels) {
            if mono_f32.len() >= MAX_DECODED_SAMPLES {
                return Err(AppError::Other(
                    "Аудиофайл слишком длинный для офлайн-расшифровки (лимит 1 час)".into(),
                ));
            }
            let sum: f32 = frame.iter().copied().sum();
            mono_f32.push(sum / (channels as f32));
        }
    }

    if mono_f32.is_empty() {
        return Err(AppError::Other("Не удалось декодировать аудиопоток".into()));
    }

    let resampled = resample_linear(&mono_f32, sample_rate, TARGET_SAMPLE_RATE);
    write_pcm16_wav(wav_out, TARGET_SAMPLE_RATE, &resampled)
}

fn resample_linear(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<i16> {
    if input.is_empty() || src_rate == 0 {
        return Vec::new();
    }
    if src_rate == dst_rate {
        return input
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
            .collect();
    }
    let ratio = f64::from(src_rate) / f64::from(dst_rate);
    let out_len = ((input.len() as f64) / ratio).ceil().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = (i as f64) * ratio;
        let idx0 = (pos.floor() as usize).min(input.len() - 1);
        let idx1 = (idx0 + 1).min(input.len() - 1);
        let frac = (pos - (idx0 as f64)) as f32;
        let sample = input[idx0] * (1.0 - frac) + input[idx1] * frac;
        out.push((sample.clamp(-1.0, 1.0) * 32767.0) as i16);
    }
    out
}

fn write_pcm16_wav(path: &Path, sample_rate: u32, samples: &[i16]) -> Result<(), AppError> {
    let data_bytes_usize = samples
        .len()
        .checked_mul(2)
        .ok_or_else(|| AppError::Other("Переполнение размера WAV".into()))?;
    let data_bytes = u32::try_from(data_bytes_usize)
        .map_err(|_| AppError::Other("Аудиофайл превышает 4 ГБ лимит WAV".into()))?;
    let riff_size = 36u32
        .checked_add(data_bytes)
        .ok_or_else(|| AppError::Other("Переполнение заголовка WAV".into()))?;
    let byte_rate = sample_rate * 2;

    let mut f = File::create(path)?;
    f.write_all(b"RIFF")?;
    f.write_all(&riff_size.to_le_bytes())?;
    f.write_all(b"WAVE")?;
    f.write_all(b"fmt ")?;
    f.write_all(&16u32.to_le_bytes())?; // PCM chunk size
    f.write_all(&1u16.to_le_bytes())?; // PCM format
    f.write_all(&1u16.to_le_bytes())?; // Mono
    f.write_all(&sample_rate.to_le_bytes())?;
    f.write_all(&byte_rate.to_le_bytes())?;
    f.write_all(&2u16.to_le_bytes())?; // Block align
    f.write_all(&16u16.to_le_bytes())?; // Bits per sample
    f.write_all(b"data")?;
    f.write_all(&data_bytes.to_le_bytes())?;
    for &s in samples {
        f.write_all(&s.to_le_bytes())?;
    }
    f.flush()?;
    Ok(())
}

pub(crate) fn clean_whisper_output(raw: &str) -> String {
    let mut parts = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = trimmed
            .replace("[BLANK_AUDIO]", "")
            .replace("(музыка)", "")
            .trim()
            .to_string();
        if !cleaned.is_empty() {
            parts.push(cleaned);
        }
    }
    parts.join(" ")
}

async fn prepare_wav_16k(
    input_path: &Path,
    wav_out: &Path,
    cancel: &CancellationToken,
) -> Result<(), AppError> {
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }
    let in_owned = input_path.to_path_buf();
    let out_owned = wav_out.to_path_buf();
    let rust_res =
        tokio::task::spawn_blocking(move || decode_to_wav_16k_mono_rust(&in_owned, &out_owned))
            .await
            .map_err(|e| AppError::Other(e.to_string()))?;

    if rust_res.is_ok() {
        return Ok(());
    }

    // Fallback to ffmpeg (required for Ogg/Opus voice messages on Windows)
    let Some(ffmpeg_bin) = discover_ffmpeg_binary() else {
        return Err(AppError::Other(
            "Не удалось декодировать аудиофайл встроенным декодером (для .ogg Opus установите ffmpeg в PATH)".into(),
        ));
    };

    let mut cmd = Command::new(&ffmpeg_bin);
    cmd.args([
        "-nostdin",
        "-y",
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-i",
    ])
    .arg(input_path)
    .args(["-t", "3600", "-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"])
    .arg(wav_out)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| AppError::Other(format!("Ошибка запуска ffmpeg: {e}")))?;

    let stderr_task = child
        .stderr
        .take()
        .map(|se| tokio::spawn(drain_capped(se, MAX_PIPE_BYTES)));

    let status = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(AppError::Cancelled);
        }
        _ = tokio::time::sleep(Duration::from_secs(FFMPEG_TIMEOUT_SECS)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(AppError::Other("Превышено время ожидания ffmpeg".into()));
        }
        res = child.wait() => {
            res.map_err(|e| AppError::Other(format!("Ошибка ожидания ffmpeg: {e}")))?
        }
    };

    let stderr_buf = match stderr_task {
        Some(h) => h.await.unwrap_or_default(),
        None => Vec::new(),
    };

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_buf);
        return Err(AppError::Other(format!(
            "ffmpeg не смог декодировать файл: {}",
            stderr.trim()
        )));
    }
    Ok(())
}

#[derive(Clone)]
pub struct WhisperManager {
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    last_progress: Arc<Mutex<WhisperProgressEvent>>,
    download_lock: Arc<Mutex<()>>,
}

impl Default for WhisperManager {
    fn default() -> Self {
        Self::new()
    }
}

impl WhisperManager {
    pub fn new() -> Self {
        Self {
            active_cancel: Arc::new(Mutex::new(None)),
            last_progress: Arc::new(Mutex::new(WhisperProgressEvent::idle())),
            download_lock: Arc::new(Mutex::new(())),
        }
    }

    pub async fn status(&self, settings: &AppSettings) -> WhisperStatusDto {
        let dir = models_dir(&settings.archive_root);
        let bin = discover_whisper_binary(settings);
        let ffmpeg = discover_ffmpeg_binary();
        let running = self.active_cancel.lock().await.is_some();

        let models = MODEL_CATALOG
            .iter()
            .map(|entry| {
                let path = dir.join(entry.file_name);
                let meta = fs::symlink_metadata(&path).ok();
                let installed = meta
                    .as_ref()
                    .is_some_and(|m| !m.file_type().is_symlink() && m.is_file() && m.len() > 1024 * 1024);
                WhisperModelInfo {
                    id: entry.id.to_string(),
                    label: entry.label.to_string(),
                    file_name: entry.file_name.to_string(),
                    approx_mb: entry.approx_mb,
                    installed,
                    file_size_bytes: meta.map(|m| m.len()),
                    local_path: if installed {
                        Some(path.to_string_lossy().to_string())
                    } else {
                        None
                    },
                }
            })
            .collect();

        WhisperStatusDto {
            binary_found: bin.is_some(),
            binary_path: bin.map(|p| p.to_string_lossy().to_string()),
            ffmpeg_found: ffmpeg.is_some(),
            models_dir: dir.to_string_lossy().to_string(),
            active_model: settings.whisper_model.clone(),
            language: settings.whisper_language.clone(),
            running,
            models,
        }
    }

    pub async fn stop(&self) {
        let mut guard = self.active_cancel.lock().await;
        if let Some(cancel) = guard.take() {
            cancel.cancel();
        }
    }

    pub async fn download_model(
        &self,
        app: &AppHandle,
        settings: &AppSettings,
        model_id: &str,
    ) -> Result<WhisperModelInfo, AppError> {
        let _dl_guard = self.download_lock.lock().await;
        let entry = find_catalog_model(model_id)?;
        let raw_url = format!(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{}",
            entry.file_name
        );
        let valid_url = validate_hf_download_url(&raw_url)?;

        let dir = models_dir(&settings.archive_root);
        fs::create_dir_all(&dir)?;
        let dest = dir.join(entry.file_name);
        if let Ok(sym) = fs::symlink_metadata(&dest) {
            if sym.file_type().is_symlink() {
                return Err(AppError::UnsafePath(
                    "Целевой путь модели является симлинком".into(),
                ));
            }
        }
        let nonce: u32 = rand::random();
        let part = dir.join(format!("{}.{nonce:08x}.part", entry.file_name));

        let client = Client::builder()
            .timeout(Duration::from_secs(1800))
            .connect_timeout(Duration::from_secs(20))
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() >= 8 {
                    return attempt.error("Too many redirects");
                }
                if validate_hf_download_url(attempt.url().as_str()).is_err() {
                    return attempt.error("Disallowed redirect host");
                }
                attempt.follow()
            }))
            .build()
            .map_err(|e| AppError::Network(e.to_string()))?;

        let mut resp = client
            .get(valid_url)
            .send()
            .await
            .map_err(|e| AppError::Network(redact_sensitive(&e.to_string())))?;

        if !resp.status().is_success() {
            return Err(AppError::Network(format!(
                "HTTP {} при скачивании модели {}",
                resp.status(),
                entry.file_name
            )));
        }

        let total = resp.content_length();
        if let Some(t) = total {
            if t > MAX_MODEL_BYTES {
                return Err(AppError::Other(
                    "Размер файла модели превышает допустимый предел".into(),
                ));
            }
        }

        let mut file = OpenOptions::new().write(true).create_new(true).open(&part)?;
        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;
        let mut last_emit = 0u64;

        let stream_res: Result<(), AppError> = loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    downloaded = downloaded.saturating_add(chunk.len() as u64);
                    if downloaded > MAX_MODEL_BYTES {
                        break Err(AppError::Other("Превышен лимит размера модели".into()));
                    }
                    file.write_all(&chunk)?;
                    hasher.update(&chunk);
                    if downloaded.saturating_sub(last_emit) >= 512 * 1024 {
                        last_emit = downloaded;
                        let _ = app.emit(
                            "whisper:download-progress",
                            WhisperDownloadProgressEvent {
                                model_id: entry.id.to_string(),
                                downloaded_bytes: downloaded,
                                total_bytes: total,
                            },
                        );
                    }
                }
                Ok(None) => break Ok(()),
                Err(e) => break Err(AppError::Network(redact_sensitive(&e.to_string()))),
            }
        };

        if let Err(err) = stream_res {
            drop(file);
            let _ = fs::remove_file(&part);
            return Err(err);
        }

        let actual_sha = hex::encode(hasher.finalize());
        if actual_sha != entry.sha256 {
            drop(file);
            let _ = fs::remove_file(&part);
            return Err(AppError::Other(format!(
                "Контрольная сумма SHA-256 модели {} не совпала (ожидалась {}, получена {})",
                entry.file_name,
                &entry.sha256[..12],
                &actual_sha[..12]
            )));
        }

        file.flush()?;
        drop(file);
        fs::rename(&part, &dest)?;

        let _ = app.emit(
            "whisper:download-progress",
            WhisperDownloadProgressEvent {
                model_id: entry.id.to_string(),
                downloaded_bytes: downloaded,
                total_bytes: total.or(Some(downloaded)),
            },
        );

        Ok(WhisperModelInfo {
            id: entry.id.to_string(),
            label: entry.label.to_string(),
            file_name: entry.file_name.to_string(),
            approx_mb: entry.approx_mb,
            installed: true,
            file_size_bytes: Some(downloaded),
            local_path: Some(dest.to_string_lossy().to_string()),
        })
    }

    pub async fn start_transcribe(
        &self,
        app: AppHandle,
        db: Database,
        settings: AppSettings,
        req: WhisperTranscribeRequest,
    ) -> Result<(), AppError> {
        let bin_path = discover_whisper_binary(&settings).ok_or_else(|| {
            AppError::Other(
                "Не найден whisper-cli (whisper.cpp). Укажите путь к бинарному файлу или добавьте whisper-cli в PATH.".into(),
            )
        })?;

        let model_id = req
            .model_id
            .as_deref()
            .unwrap_or(&settings.whisper_model)
            .to_string();
        let entry = find_catalog_model(&model_id)?;
        let model_path = models_dir(&settings.archive_root).join(entry.file_name);
        let model_meta = fs::symlink_metadata(&model_path).map_err(|_| {
            AppError::Other(format!(
                "Модель {} не скачана. Нажмите «Скачать модель» в панели whisper.cpp.",
                entry.file_name
            ))
        })?;
        if model_meta.file_type().is_symlink() || !model_meta.is_file() {
            return Err(AppError::UnsafePath(
                "Файл модели не должен быть симлинком".into(),
            ));
        }

        let language = req
            .language
            .as_deref()
            .filter(|l| matches!(*l, "ru" | "auto" | "en"))
            .unwrap_or(&settings.whisper_language)
            .to_string();

        let targets: Vec<VoiceTranscribeTarget> = db.list_untranscribed_voice_targets(
            req.peer_id,
            req.attachment_ids.as_deref(),
        )?;
        if targets.is_empty() {
            return Err(AppError::Other(
                "Нет скачанных голосовых сообщений без расшифровки".into(),
            ));
        }

        let cancel = {
            let mut guard = self.active_cancel.lock().await;
            if guard.is_some() {
                return Err(AppError::Other(
                    "Офлайн-расшифровка уже выполняется".into(),
                ));
            }
            let token = CancellationToken::new();
            *guard = Some(token.clone());
            token
        };

        let mgr = self.clone();
        let archive_root = settings.archive_root.clone();
        tokio::spawn(async move {
            let total = targets.len();
            let mut completed = 0usize;
            let mut failed = 0usize;
            let mut last_error: Option<String> = None;
            let mut last_text: Option<String> = None;

            {
                let mut prog = mgr.last_progress.lock().await;
                *prog = WhisperProgressEvent {
                    state: "running".into(),
                    total,
                    completed: 0,
                    failed: 0,
                    current_attachment_id: None,
                    last_text: None,
                    last_error: None,
                };
                let _ = app.emit("whisper:progress", prog.clone());
            }

            for target in targets {
                if cancel.is_cancelled() {
                    break;
                }

                {
                    let mut prog = mgr.last_progress.lock().await;
                    prog.current_attachment_id = Some(target.attachment_id);
                    let _ = app.emit("whisper:progress", prog.clone());
                }

                match transcribe_single(
                    &archive_root,
                    &bin_path,
                    &model_path,
                    &language,
                    &target,
                    &cancel,
                )
                .await
                {
                    Ok(text) => {
                        if let Err(e) = db.save_local_voice_transcript(target.attachment_id, &text) {
                            failed += 1;
                            last_error = Some(e.to_string());
                        } else {
                            completed += 1;
                            last_text = Some(text);
                        }
                    }
                    Err(AppError::Cancelled) => break,
                    Err(e) => {
                        failed += 1;
                        last_error = Some(e.to_string());
                    }
                }

                let mut prog = mgr.last_progress.lock().await;
                prog.completed = completed;
                prog.failed = failed;
                prog.last_text = last_text.clone();
                prog.last_error = last_error.clone();
                let _ = app.emit("whisper:progress", prog.clone());
            }

            let final_state = if cancel.is_cancelled() {
                "stopped"
            } else {
                "completed"
            };
            {
                let mut guard = mgr.active_cancel.lock().await;
                *guard = None;
            }
            let mut prog = mgr.last_progress.lock().await;
            prog.state = final_state.into();
            prog.current_attachment_id = None;
            let _ = app.emit("whisper:progress", prog.clone());
        });

        Ok(())
    }
}

async fn transcribe_single(
    archive_root: &Path,
    bin_path: &Path,
    model_path: &Path,
    language: &str,
    target: &VoiceTranscribeTarget,
    cancel: &CancellationToken,
) -> Result<String, AppError> {
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }
    let input_path = validate_archive_subpath(archive_root, &target.local_path)?;

    // Private per-invocation directory (0700 on Unix) auto-cleaned on Drop
    let work_dir = tempfile::Builder::new()
        .prefix("vkarchive_whisper_")
        .tempdir()?;
    let wav_path = work_dir.path().join("input.wav");
    let out_prefix = work_dir.path().join("transcript");
    let out_txt = work_dir.path().join("transcript.txt");

    prepare_wav_16k(&input_path, &wav_path, cancel).await?;
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    let mut cmd = Command::new(bin_path);
    cmd.arg("-m")
        .arg(model_path)
        .arg("-f")
        .arg(&wav_path)
        .arg("-l")
        .arg(language)
        .arg("-nt")
        .arg("-otxt")
        .arg("-of")
        .arg(&out_prefix)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| AppError::Other(format!("Не удалось запустить whisper-cli: {e}")))?;

    // Drain stdout and stderr concurrently BEFORE waiting to prevent OS pipe buffer deadlocks
    let stdout_task = child
        .stdout
        .take()
        .map(|so| tokio::spawn(drain_capped(so, MAX_PIPE_BYTES)));
    let stderr_task = child
        .stderr
        .take()
        .map(|se| tokio::spawn(drain_capped(se, MAX_PIPE_BYTES)));

    let status = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(AppError::Cancelled);
        }
        _ = tokio::time::sleep(Duration::from_secs(WHISPER_TIMEOUT_SECS)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(AppError::Other("Превышено время ожидания whisper-cli".into()));
        }
        res = child.wait() => {
            res.map_err(|e| AppError::Other(format!("Ошибка ожидания whisper-cli: {e}")))?
        }
    };

    let stdout_buf = match stdout_task {
        Some(h) => h.await.unwrap_or_default(),
        None => Vec::new(),
    };
    let stderr_buf = match stderr_task {
        Some(h) => h.await.unwrap_or_default(),
        None => Vec::new(),
    };

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_buf);
        return Err(AppError::Other(format!(
            "whisper-cli завершился с ошибкой: {}",
            stderr.trim()
        )));
    }

    let raw_text = if out_txt.is_file() {
        fs::read_to_string(&out_txt)?
    } else {
        String::from_utf8_lossy(&stdout_buf).to_string()
    };

    Ok(clean_whisper_output(&raw_text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn validates_huggingface_model_urls_and_blocks_ssrf() {
        assert!(validate_hf_download_url(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin"
        )
        .is_ok());
        assert!(validate_hf_download_url(
            "https://cas-bridge.xethub.hf.co/xet-bridge-us/abc"
        )
        .is_ok());
        assert!(validate_hf_download_url("https://cdn-lfs.hf.co/obj").is_ok());
        assert!(validate_hf_download_url("http://huggingface.co/model.bin").is_err());
        assert!(validate_hf_download_url("https://127.0.0.1/model.bin").is_err());
        assert!(validate_hf_download_url("https://evil.example/ggml-base.bin").is_err());
        assert!(validate_hf_download_url("https://evil.huggingface.co/model.bin").is_err());
    }

    #[test]
    fn validates_whisper_binary_name_and_blocks_arbitrary_executables() {
        let dir = tempdir().unwrap();
        let bad = dir.path().join("cmd.exe");
        let good = dir.path().join("whisper-cli.exe");
        fs::write(&bad, b"fake").unwrap();
        fs::write(&good, b"fake").unwrap();

        assert!(validate_whisper_binary_path(&bad).is_err());
        assert!(validate_whisper_binary_path(Path::new("whisper-cli.exe")).is_err());
        assert!(validate_whisper_binary_path(&good).is_ok());
    }

    #[test]
    fn decodes_and_resamples_wav_to_16khz_mono_in_pure_rust() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src_48k.wav");
        let dst = dir.path().join("dst_16k.wav");

        let src_samples: Vec<i16> = (0..4800)
            .map(|i| ((i as f32 * 0.05).sin() * 12000.0) as i16)
            .collect();
        write_pcm16_wav(&src, 48_000, &src_samples).unwrap();

        decode_to_wav_16k_mono_rust(&src, &dst).unwrap();
        let bytes = fs::read(&dst).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        let sr = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
        assert_eq!(sr, 16_000);
        let data_len = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]);
        assert_eq!(data_len, 1600 * 2);
    }

    #[test]
    fn cleans_whisper_transcript_output() {
        let raw = "  [BLANK_AUDIO]\n Привет, как дела? \n\n Всё отлично! \n";
        assert_eq!(clean_whisper_output(raw), "Привет, как дела? Всё отлично!");
    }
}
