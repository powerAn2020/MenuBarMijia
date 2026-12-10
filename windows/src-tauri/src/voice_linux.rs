//! Linux local offline speech recognition (sherpa-onnx + cpal + subprocess worker).
//!
//! Architecture:
//! - Audio capture uses `cpal` (ALSA backend, works via PipeWire/PulseAudio ALSA plugins)
//!   with mono downmix, `sherpa_onnx::LinearResampler` to 16 kHz, and energy-based VAD
//!   (auto-stop after 1.2 s trailing silence following speech onset, 15 s hard cap).
//! - Inference runs in a dedicated `--voice-worker` subprocess spawned from `current_exe()`
//!   BEFORE Tauri/GTK/WebKit initialization. The worker lazily loads `OfflineRecognizer`
//!   on first transcription and auto-exits after 90 s of idle time so the OS reclaims 100%
//!   of ONNX Runtime and model RAM.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

pub const DEFAULT_MODEL_ID: &str = "sense-voice-int8";
pub const LIGHTWEIGHT_MODEL_ID: &str = "paraformer-zh-small-int8";

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
pub const TRAILING_SILENCE_MS: u64 = 1_200;
pub const MAX_RECORDING_MS: u64 = 15_000;
pub const WORKER_IDLE_TIMEOUT_SECS: u64 = 90;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VoiceModelInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub size_mb: u32,
    pub installed: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VoiceStatus {
    pub supported: bool,
    pub active_model_id: String,
    pub custom_model_dir: Option<String>,
    pub ready: bool,
    pub recording: bool,
    pub transcribing: bool,
    pub downloading_model_id: Option<String>,
    pub download_percent: Option<u8>,
    pub models: Vec<VoiceModelInfo>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VoiceStatePayload {
    pub phase: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VoiceResultPayload {
    pub text: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VoiceErrorPayload {
    pub message: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VoiceDownloadProgressPayload {
    pub model_id: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub percent: u8,
    pub phase: String,
}

pub fn is_local_voice_supported() -> bool {
    cfg!(target_os = "linux")
}

#[cfg(not(target_os = "linux"))]
pub fn run_voice_worker_if_requested() -> bool {
    false
}

#[cfg(not(target_os = "linux"))]
pub fn shutdown_voice_worker() {}

#[cfg(not(target_os = "linux"))]
fn unsupported_status() -> VoiceStatus {
    VoiceStatus {
        supported: false,
        active_model_id: DEFAULT_MODEL_ID.to_string(),
        custom_model_dir: None,
        ready: false,
        recording: false,
        transcribing: false,
        downloading_model_id: None,
        download_percent: None,
        models: Vec::new(),
    }
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub fn voice_get_status() -> Result<VoiceStatus, String> {
    Ok(unsupported_status())
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub fn voice_select_model(_model_id: String) -> Result<VoiceStatus, String> {
    Err("本地离线语音仅支持 Linux 版本".to_string())
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub fn voice_set_custom_model_dir(_dir: Option<String>) -> Result<VoiceStatus, String> {
    Err("本地离线语音仅支持 Linux 版本".to_string())
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub async fn voice_download_model(_app: AppHandle, _model_id: String) -> Result<VoiceStatus, String> {
    Err("本地离线语音仅支持 Linux 版本".to_string())
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub fn voice_delete_model(_model_id: String) -> Result<VoiceStatus, String> {
    Err("本地离线语音仅支持 Linux 版本".to_string())
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub fn voice_start_recording(_app: AppHandle) -> Result<(), String> {
    Err("本地离线语音仅支持 Linux 版本".to_string())
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub fn voice_stop_recording(_app: AppHandle) -> Result<(), String> {
    Err("本地离线语音仅支持 Linux 版本".to_string())
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use super::*;
    use bzip2::read::BzDecoder;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, SampleFormat, SizedSample, Stream};
    use flate2::read::GzDecoder;
    use ring::digest::{Context as DigestContext, SHA256};
    use sherpa_onnx::{
        LinearResampler, OfflineParaformerModelConfig, OfflineRecognizer, OfflineRecognizerConfig,
        OfflineSenseVoiceModelConfig, OfflineTransducerModelConfig, Wave,
    };
    use std::ffi::OsStr;
    use std::fs::{self, File};
    use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
    use std::path::{Component, Path, PathBuf};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
    use std::sync::{Arc, LazyLock, Mutex};
    use std::time::{Duration, Instant};
    use tar::{Archive, EntryType};
    use tauri::Emitter;

    const WORKER_ARG: &str = "--voice-worker";
    const MAX_ARCHIVE_EXTRACTED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
    const TRAILING_SILENCE_SAMPLES: usize =
        (TARGET_SAMPLE_RATE as usize * TRAILING_SILENCE_MS as usize) / 1000;
    pub const MAX_CAPTURE_SAMPLES: usize =
        (TARGET_SAMPLE_RATE as usize * MAX_RECORDING_MS as usize) / 1000;
    const PRE_ROLL_SAMPLES: usize = (TARGET_SAMPLE_RATE as usize * 300) / 1000;
    const MIN_ONSET_ACTIVE_SAMPLES: usize = (TARGET_SAMPLE_RATE as usize * 80) / 1000;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ModelFamily {
        SenseVoice,
        Paraformer,
        Transducer,
    }

    impl ModelFamily {
        pub fn as_str(self) -> &'static str {
            match self {
                ModelFamily::SenseVoice => "sense-voice",
                ModelFamily::Paraformer => "paraformer",
                ModelFamily::Transducer => "transducer",
            }
        }

        pub fn from_hint(raw: &str) -> Option<Self> {
            match raw.trim().to_ascii_lowercase().as_str() {
                "sense-voice" | "sensevoice" => Some(ModelFamily::SenseVoice),
                "paraformer" => Some(ModelFamily::Paraformer),
                "transducer" => Some(ModelFamily::Transducer),
                _ => None,
            }
        }
    }

    #[derive(Debug, Clone, Copy)]
    pub struct CatalogModel {
        pub id: &'static str,
        pub name: &'static str,
        pub description: &'static str,
        pub size_mb: u32,
        pub url: &'static str,
        pub sha256: &'static str,
        pub family: ModelFamily,
    }

    pub const MODEL_CATALOG: &[CatalogModel] = &[
        CatalogModel {
            id: DEFAULT_MODEL_ID,
            name: "SenseVoice-small int8",
            description: "中/英/日/韩/粤多语高精度离线识别，自动标点（约 228 MB，推荐）",
            size_mb: 228,
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2",
            sha256: "7d1efa2138a65b0b488df37f8b89e3d91a60676e416f515b952358d83dfd347e",
            family: ModelFamily::SenseVoice,
        },
        CatalogModel {
            id: LIGHTWEIGHT_MODEL_ID,
            name: "Paraformer-zh-small int8",
            description: "中文轻量快速离线识别，占用内存更低（约 75 MB）",
            size_mb: 75,
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-paraformer-zh-small-2024-03-09.tar.bz2",
            sha256: "da92b3db5218c5be53aad53e57d1b6e63e7fc98a0e054fbdd6dbe18e9c6b1450",
            family: ModelFamily::Paraformer,
        },
    ];

    pub fn catalog_model(id: &str) -> Option<&'static CatalogModel> {
        MODEL_CATALOG.iter().find(|m| m.id == id)
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "camelCase")]
    pub struct VoicePersistedConfig {
        pub active_model_id: String,
        pub custom_model_dir: Option<String>,
    }

    impl Default for VoicePersistedConfig {
        fn default() -> Self {
            Self {
                active_model_id: DEFAULT_MODEL_ID.to_string(),
                custom_model_dir: None,
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ResolvedModelFiles {
        SenseVoice {
            model: PathBuf,
            tokens: PathBuf,
        },
        Paraformer {
            model: PathBuf,
            tokens: PathBuf,
        },
        Transducer {
            encoder: PathBuf,
            decoder: PathBuf,
            joiner: PathBuf,
            tokens: PathBuf,
        },
    }

    impl ResolvedModelFiles {
        pub fn family(&self) -> ModelFamily {
            match self {
                ResolvedModelFiles::SenseVoice { .. } => ModelFamily::SenseVoice,
                ResolvedModelFiles::Paraformer { .. } => ModelFamily::Paraformer,
                ResolvedModelFiles::Transducer { .. } => ModelFamily::Transducer,
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ArchiveFormat {
        TarBz2,
        TarGz,
    }

    impl ArchiveFormat {
        pub fn from_url_or_path(raw: &str) -> Option<Self> {
            let lower = raw.trim().to_ascii_lowercase();
            if lower.ends_with(".tar.bz2") || lower.ends_with(".tbz2") {
                Some(Self::TarBz2)
            } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
                Some(Self::TarGz)
            } else {
                None
            }
        }
    }

    fn xdg_data_home() -> Option<PathBuf> {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|home| PathBuf::from(home).join(".local").join("share"))
            })
    }

    fn xdg_config_home() -> Option<PathBuf> {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|home| PathBuf::from(home).join(".config"))
            })
    }

    pub fn models_root_dir() -> Result<PathBuf, String> {
        xdg_data_home()
            .map(|base| base.join("MenuBarMijia").join("models"))
            .ok_or_else(|| "无法定位 XDG_DATA_HOME 或 HOME 目录".to_string())
    }

    pub fn voice_config_path() -> Result<PathBuf, String> {
        xdg_config_home()
            .map(|base| base.join("MenuBarMijia").join("voice.json"))
            .ok_or_else(|| "无法定位 XDG_CONFIG_HOME 或 HOME 目录".to_string())
    }

    pub fn read_voice_config(path: &Path) -> VoicePersistedConfig {
        let Ok(raw) = fs::read_to_string(path) else {
            return VoicePersistedConfig::default();
        };
        let Ok(mut cfg) = serde_json::from_str::<VoicePersistedConfig>(&raw) else {
            return VoicePersistedConfig::default();
        };
        if catalog_model(&cfg.active_model_id).is_none() {
            cfg.active_model_id = DEFAULT_MODEL_ID.to_string();
        }
        cfg.custom_model_dir = cfg
            .custom_model_dir
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        cfg
    }

    pub fn write_voice_config(path: &Path, cfg: &VoicePersistedConfig) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("创建语音配置目录失败：{err}"))?;
        }
        let body = serde_json::to_string_pretty(cfg)
            .map_err(|err| format!("序列化语音配置失败：{err}"))?;
        fs::write(path, body).map_err(|err| format!("保存语音配置失败：{err}"))
    }

    fn is_non_empty_file(path: &Path) -> bool {
        fs::metadata(path)
            .map(|meta| meta.is_file() && meta.len() > 0)
            .unwrap_or(false)
    }

    /// Validates that `dir` contains `tokens.txt` and at least one non-empty `*.onnx` file,
    /// and resolves which sherpa-onnx model family layout to configure.
    pub fn validate_model_dir(
        dir: &Path,
        family_hint: Option<ModelFamily>,
    ) -> Result<ResolvedModelFiles, String> {
        if !dir.is_dir() {
            return Err(format!("模型目录不存在或不是文件夹：{}", dir.display()));
        }
        let tokens = dir.join("tokens.txt");
        if !is_non_empty_file(&tokens) {
            return Err(format!("模型目录缺少有效的 tokens.txt：{}", dir.display()));
        }

        let mut onnx_files: Vec<PathBuf> = fs::read_dir(dir)
            .map_err(|err| format!("无法读取模型目录 {}：{err}", dir.display()))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| {
                path.extension().and_then(OsStr::to_str) == Some("onnx") && is_non_empty_file(path)
            })
            .collect();
        onnx_files.sort();

        if onnx_files.is_empty() {
            return Err(format!("模型目录缺少 *.onnx 模型文件：{}", dir.display()));
        }

        let pick_by_prefix = |prefix: &str| -> Option<PathBuf> {
            let mut candidates: Vec<&PathBuf> = onnx_files
                .iter()
                .filter(|path| {
                    path.file_name()
                        .and_then(OsStr::to_str)
                        .is_some_and(|name| name.to_ascii_lowercase().starts_with(prefix))
                })
                .collect();
            candidates.sort_by_key(|path| {
                let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
                (!name.contains(".int8."), name.to_string())
            });
            candidates.first().map(|p| (*p).clone())
        };

        if let (Some(encoder), Some(decoder), Some(joiner)) = (
            pick_by_prefix("encoder"),
            pick_by_prefix("decoder"),
            pick_by_prefix("joiner"),
        ) {
            if family_hint.is_none() || family_hint == Some(ModelFamily::Transducer) {
                return Ok(ResolvedModelFiles::Transducer {
                    encoder,
                    decoder,
                    joiner,
                    tokens,
                });
            }
        }

        let primary_onnx = onnx_files
            .iter()
            .find(|p| p.file_name().and_then(OsStr::to_str) == Some("model.int8.onnx"))
            .or_else(|| {
                onnx_files
                    .iter()
                    .find(|p| p.file_name().and_then(OsStr::to_str) == Some("model.onnx"))
            })
            .unwrap_or(&onnx_files[0])
            .clone();

        let family = family_hint.unwrap_or_else(|| {
            let dir_hint = dir.to_string_lossy().to_ascii_lowercase();
            let file_hint = primary_onnx
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if is_non_empty_file(&dir.join("am.mvn"))
                || dir_hint.contains("paraformer")
                || file_hint.contains("paraformer")
            {
                ModelFamily::Paraformer
            } else {
                ModelFamily::SenseVoice
            }
        });

        match family {
            ModelFamily::Paraformer => Ok(ResolvedModelFiles::Paraformer {
                model: primary_onnx,
                tokens,
            }),
            ModelFamily::SenseVoice | ModelFamily::Transducer => Ok(ResolvedModelFiles::SenseVoice {
                model: primary_onnx,
                tokens,
            }),
        }
    }

    pub fn validate_model_download_url(raw: &str) -> Result<reqwest::Url, String> {
        let url = reqwest::Url::parse(raw.trim())
            .map_err(|err| format!("模型下载地址无效：{err}"))?;
        if url.scheme() != "https"
            || url.port_or_known_default() != Some(443)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("模型下载地址必须是无附加参数的 https://github.com 地址".to_string());
        }
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        if host != "github.com" {
            return Err(format!("拒绝从非 GitHub 地址下载模型：{host}"));
        }
        if !url.path().starts_with("/k2-fsa/sherpa-onnx/releases/download/") {
            return Err("拒绝下载非 k2-fsa/sherpa-onnx 官方模型附件".to_string());
        }
        Ok(url)
    }

    pub fn model_download_redirect_allowed(next: &reqwest::Url) -> bool {
        if next.scheme() != "https"
            || next.port_or_known_default() != Some(443)
            || !next.username().is_empty()
            || next.password().is_some()
        {
            return false;
        }
        let host = next.host_str().unwrap_or("").to_ascii_lowercase();
        host == "github.com"
            || host == "githubusercontent.com"
            || host.ends_with(".githubusercontent.com")
    }

    fn sanitize_relative_tar_path(path: &Path) -> Result<PathBuf, String> {
        let mut clean = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => clean.push(part),
                Component::CurDir => {}
                Component::ParentDir => {
                    return Err(format!(
                        "压缩包包含不安全的上级目录跳转路径：{}",
                        path.display()
                    ));
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(format!("压缩包包含不安全的绝对路径：{}", path.display()));
                }
            }
        }
        Ok(clean)
    }

    fn ensure_no_symlink_ancestors(root: &Path, target: &Path) -> Result<(), String> {
        let rel = target
            .strip_prefix(root)
            .map_err(|_| "解压目标路径越界".to_string())?;
        let mut cursor = root.to_path_buf();
        for comp in rel.components() {
            cursor.push(comp);
            if let Ok(meta) = fs::symlink_metadata(&cursor) {
                if meta.file_type().is_symlink() {
                    return Err(format!("解压路径包含符号链接：{}", cursor.display()));
                }
            }
        }
        Ok(())
    }

    /// Safely unpacks a `.tar.bz2` or `.tar.gz` archive into `dest_dir`, rejecting `..`,
    /// absolute paths, symlinks, hard links, and special device entries.
    pub fn safe_extract_tar<R: Read>(
        reader: R,
        format: ArchiveFormat,
        dest_dir: &Path,
    ) -> Result<(), String> {
        fs::create_dir_all(dest_dir)
            .map_err(|err| format!("创建模型解压目录失败：{err}"))?;
        let canonical_dest = fs::canonicalize(dest_dir)
            .map_err(|err| format!("规范化模型解压目录失败：{err}"))?;

        let decoder: Box<dyn Read> = match format {
            ArchiveFormat::TarBz2 => Box::new(BzDecoder::new(reader)),
            ArchiveFormat::TarGz => Box::new(GzDecoder::new(reader)),
        };
        let mut archive = Archive::new(decoder);
        let mut total_bytes: u64 = 0;

        let entries = archive
            .entries()
            .map_err(|err| format!("读取模型压缩包目录失败：{err}"))?;

        for entry_res in entries {
            let mut entry = entry_res.map_err(|err| format!("解析模型压缩包条目失败：{err}"))?;
            let entry_type = entry.header().entry_type();
            if matches!(entry_type, EntryType::Symlink | EntryType::Link) {
                return Err("压缩包包含不被允许的符号链接或硬链接".to_string());
            }
            if !matches!(
                entry_type,
                EntryType::Regular | EntryType::Continuous | EntryType::Directory
            ) {
                return Err(format!("压缩包包含不被支持的条目类型：{entry_type:?}"));
            }

            let raw_path = entry
                .path()
                .map_err(|err| format!("读取压缩包条目路径失败：{err}"))?
                .into_owned();
            let rel_path = sanitize_relative_tar_path(&raw_path)?;
            if rel_path.as_os_str().is_empty() {
                if entry_type == EntryType::Directory {
                    continue;
                }
                return Err("压缩包包含空路径文件条目".to_string());
            }

            let out_path = canonical_dest.join(&rel_path);
            if !out_path.starts_with(&canonical_dest) {
                return Err(format!("压缩包条目越界：{}", raw_path.display()));
            }
            ensure_no_symlink_ancestors(&canonical_dest, &out_path)?;

            if entry_type == EntryType::Directory {
                fs::create_dir_all(&out_path)
                    .map_err(|err| format!("创建目录 {} 失败：{err}", out_path.display()))?;
                continue;
            }

            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|err| format!("创建父目录 {} 失败：{err}", parent.display()))?;
            }
            let mut out_file = File::create(&out_path)
                .map_err(|err| format!("写入文件 {} 失败：{err}", out_path.display()))?;
            let copied = io::copy(&mut entry, &mut out_file)
                .map_err(|err| format!("解压文件 {} 失败：{err}", out_path.display()))?;
            total_bytes = total_bytes.saturating_add(copied);
            if total_bytes > MAX_ARCHIVE_EXTRACTED_BYTES {
                return Err("模型压缩包解压体积超过安全上限（2 GB）".to_string());
            }
        }

        Ok(())
    }

    /// Unpacks an archive into a staging directory and promotes the single unwrapped
    /// model folder (when present) into `target_dir`.
    pub fn unpack_model_archive(
        archive_path: &Path,
        format: ArchiveFormat,
        target_dir: &Path,
        family_hint: Option<ModelFamily>,
    ) -> Result<(), String> {
        let parent = target_dir
            .parent()
            .ok_or_else(|| "模型目标目录无效".to_string())?;
        fs::create_dir_all(parent)
            .map_err(|err| format!("创建模型根目录失败：{err}"))?;

        let suffix = format!(
            ".staging-{}-{}",
            std::process::id(),
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
        );
        let staging_dir = parent.join(format!(
            "{}{}",
            target_dir
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or("model"),
            suffix
        ));
        if staging_dir.exists() {
            let _ = fs::remove_dir_all(&staging_dir);
        }

        let result = (|| -> Result<(), String> {
            let file = File::open(archive_path)
                .map_err(|err| format!("无法打开模型压缩包：{err}"))?;
            safe_extract_tar(BufReader::new(file), format, &staging_dir)?;

            // Official k2-fsa archives wrap files in a single `<archive-stem>/` directory.
            let candidate_root = {
                let mut entries: Vec<PathBuf> = fs::read_dir(&staging_dir)
                    .map_err(|err| format!("检查解压目录失败：{err}"))?
                    .filter_map(|e| e.ok().map(|entry| entry.path()))
                    .collect();
                entries.sort();
                if entries.len() == 1 && entries[0].is_dir() {
                    entries.remove(0)
                } else {
                    staging_dir.clone()
                }
            };

            validate_model_dir(&candidate_root, family_hint)?;

            if target_dir.exists() {
                fs::remove_dir_all(target_dir)
                    .map_err(|err| format!("清理旧模型目录失败：{err}"))?;
            }

            if candidate_root == staging_dir {
                fs::rename(&staging_dir, target_dir)
                    .map_err(|err| format!("移动模型目录失败：{err}"))?;
            } else {
                fs::rename(&candidate_root, target_dir)
                    .map_err(|err| format!("移动模型目录失败：{err}"))?;
                let _ = fs::remove_dir_all(&staging_dir);
            }
            Ok(())
        })();

        if result.is_err() {
            let _ = fs::remove_dir_all(&staging_dir);
        }
        result
    }

    fn hex_lower(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }

    // -------------------------------------------------------------------------
    // Energy-based VAD & Audio Helpers (16 kHz mono)
    // -------------------------------------------------------------------------

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum VadOutcome {
        Continue,
        StopTrailingSilence,
        StopMaxDuration,
    }

    #[derive(Debug, Clone)]
    pub struct EnergyVad {
        samples: Vec<f32>,
        noise_floor: f32,
        speech_started: bool,
        onset_sample_index: usize,
        active_speech_samples: usize,
        trailing_silence_samples: usize,
        trailing_silence_limit: usize,
        max_samples: usize,
    }

    impl EnergyVad {
        pub fn new(trailing_silence_samples: usize, max_samples: usize) -> Self {
            Self {
                samples: Vec::with_capacity(TARGET_SAMPLE_RATE as usize * 4),
                noise_floor: 0.004,
                speech_started: false,
                onset_sample_index: 0,
                active_speech_samples: 0,
                trailing_silence_samples: 0,
                trailing_silence_limit: trailing_silence_samples,
                max_samples,
            }
        }

        pub fn default_16k() -> Self {
            Self::new(TRAILING_SILENCE_SAMPLES, MAX_CAPTURE_SAMPLES)
        }

        #[cfg(test)]
        pub fn speech_started(&self) -> bool {
            self.speech_started
        }

        #[cfg(test)]
        pub fn total_samples(&self) -> usize {
            self.samples.len()
        }

        /// Pushes 16 kHz mono `f32` samples and returns whether capture should stop.
        pub fn push_samples(&mut self, chunk: &[f32]) -> VadOutcome {
            if chunk.is_empty() {
                return if self.samples.len() >= self.max_samples {
                    VadOutcome::StopMaxDuration
                } else {
                    VadOutcome::Continue
                };
            }

            let remaining = self.max_samples.saturating_sub(self.samples.len());
            let take = chunk.len().min(remaining);
            let slice = &chunk[..take];
            let chunk_start = self.samples.len();
            self.samples.extend_from_slice(slice);

            let rms = dc_removed_rms(slice);
            let threshold = (self.noise_floor * 3.0).clamp(0.010, 0.050);
            if rms >= threshold {
                self.active_speech_samples = self.active_speech_samples.saturating_add(slice.len());
                self.trailing_silence_samples = 0;
                if !self.speech_started && self.active_speech_samples >= MIN_ONSET_ACTIVE_SAMPLES {
                    self.speech_started = true;
                    self.onset_sample_index =
                        chunk_start.saturating_sub(self.active_speech_samples);
                }
            } else {
                if !self.speech_started {
                    // Decay active count when noise falls back below threshold before onset.
                    self.active_speech_samples = 0;
                    self.noise_floor = (self.noise_floor * 0.92 + rms * 0.08).clamp(0.001, 0.025);
                } else {
                    self.trailing_silence_samples =
                        self.trailing_silence_samples.saturating_add(slice.len());
                }
            }

            if self.samples.len() >= self.max_samples {
                VadOutcome::StopMaxDuration
            } else if self.speech_started
                && self.trailing_silence_samples >= self.trailing_silence_limit
            {
                VadOutcome::StopTrailingSilence
            } else {
                VadOutcome::Continue
            }
        }

        /// Returns captured utterance samples trimmed to a short pre-roll before speech onset
        /// (or all samples if manual stop happened before formal onset).
        pub fn finalize(self) -> Vec<f32> {
            if !self.speech_started {
                return self.samples;
            }
            let start = self.onset_sample_index.saturating_sub(PRE_ROLL_SAMPLES);
            self.samples[start..].to_vec()
        }
    }

    pub fn dc_removed_rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let n = samples.len() as f32;
        let mean = samples.iter().copied().sum::<f32>() / n;
        let power = samples
            .iter()
            .map(|&s| {
                let centered = s - mean;
                centered * centered
            })
            .sum::<f32>()
            / n;
        power.sqrt()
    }

    pub fn downmix_to_mono_f32<T>(data: &[T], channels: usize) -> Vec<f32>
    where
        T: Copy,
        f32: FromSample<T>,
    {
        if channels <= 1 {
            return data.iter().map(|&s| f32::from_sample_(s)).collect();
        }
        let mut out = Vec::with_capacity(data.len() / channels + 1);
        let inv = 1.0 / channels as f32;
        for frame in data.chunks(channels) {
            let sum: f32 = frame.iter().map(|&s| f32::from_sample_(s)).sum();
            out.push(sum * inv);
        }
        out
    }

    pub fn write_wav_16k_mono(path: &Path, samples: &[f32]) -> Result<(), String> {
        let num_samples = samples.len() as u32;
        let data_bytes = num_samples
            .checked_mul(2)
            .ok_or_else(|| "音频数据过长".to_string())?;
        let riff_size = data_bytes.saturating_add(36);

        let file = File::create(path)
            .map_err(|err| format!("创建临时音频文件失败：{err}"))?;
        let mut w = BufWriter::new(file);
        w.write_all(b"RIFF").map_err(|e| e.to_string())?;
        w.write_all(&riff_size.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(b"WAVE").map_err(|e| e.to_string())?;
        w.write_all(b"fmt ").map_err(|e| e.to_string())?;
        w.write_all(&16u32.to_le_bytes()).map_err(|e| e.to_string())?; // PCM fmt chunk size
        w.write_all(&1u16.to_le_bytes()).map_err(|e| e.to_string())?; // PCM format
        w.write_all(&1u16.to_le_bytes()).map_err(|e| e.to_string())?; // mono
        w.write_all(&TARGET_SAMPLE_RATE.to_le_bytes())
            .map_err(|e| e.to_string())?;
        w.write_all(&(TARGET_SAMPLE_RATE * 2).to_le_bytes())
            .map_err(|e| e.to_string())?;
        w.write_all(&2u16.to_le_bytes()).map_err(|e| e.to_string())?; // block align
        w.write_all(&16u16.to_le_bytes()).map_err(|e| e.to_string())?; // bits per sample
        w.write_all(b"data").map_err(|e| e.to_string())?;
        w.write_all(&data_bytes.to_le_bytes()).map_err(|e| e.to_string())?;

        for &s in samples {
            let clamped = s.clamp(-1.0, 1.0);
            let i16_val = (clamped * 32767.0).round() as i16;
            w.write_all(&i16_val.to_le_bytes()).map_err(|e| e.to_string())?;
        }
        w.flush().map_err(|e| e.to_string())
    }

    // -------------------------------------------------------------------------
    // Subprocess Worker (--voice-worker) Protocol & Execution
    // -------------------------------------------------------------------------

    #[derive(Debug, Deserialize)]
    #[serde(tag = "cmd", rename_all = "snake_case")]
    pub enum WorkerRequest {
        Ping,
        Transcribe {
            model_dir: String,
            #[serde(default)]
            model_kind: Option<String>,
            #[serde(default)]
            wav_path: Option<String>,
            #[serde(default)]
            pcm_path: Option<String>,
            #[serde(default)]
            sample_rate: Option<u32>,
            #[serde(default)]
            samples: Option<Vec<f32>>,
        },
        Shutdown,
    }

    #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
    pub struct WorkerResponse {
        pub ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub pong: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub error: Option<String>,
    }

    impl WorkerResponse {
        pub fn pong() -> Self {
            Self {
                ok: true,
                pong: Some(true),
                text: None,
                error: None,
            }
        }

        pub fn ok_empty() -> Self {
            Self {
                ok: true,
                pong: None,
                text: None,
                error: None,
            }
        }

        pub fn text(text: String) -> Self {
            Self {
                ok: true,
                pong: None,
                text: Some(text),
                error: None,
            }
        }

        fn err(msg: impl Into<String>) -> Self {
            Self {
                ok: false,
                pong: None,
                text: None,
                error: Some(msg.into()),
            }
        }
    }

    pub trait TranscribeBackend {
        fn transcribe(
            &mut self,
            model_dir: &str,
            model_kind: Option<&str>,
            wav_path: Option<&str>,
            pcm_path: Option<&str>,
            sample_rate: Option<u32>,
            samples: Option<&[f32]>,
        ) -> Result<String, String>;
    }

    struct LoadedRecognizer {
        cache_key: (PathBuf, ModelFamily),
        recognizer: OfflineRecognizer,
    }

    #[derive(Default)]
    struct SherpaWorkerBackend {
        loaded: Option<LoadedRecognizer>,
    }

    impl SherpaWorkerBackend {
        fn ensure_recognizer(
            &mut self,
            model_dir: &Path,
            model_kind: Option<&str>,
        ) -> Result<&OfflineRecognizer, String> {
            let hint = model_kind.and_then(ModelFamily::from_hint);
            let resolved = validate_model_dir(model_dir, hint)?;
            let family = resolved.family();
            let canonical_dir = fs::canonicalize(model_dir).unwrap_or_else(|_| model_dir.to_path_buf());
            let desired_key = (canonical_dir, family);

            let needs_reload = self
                .loaded
                .as_ref()
                .is_none_or(|entry| entry.cache_key != desired_key);

            if needs_reload {
                // Drop old recognizer first so peak RAM stays minimal during model switch.
                self.loaded = None;
                let recognizer = build_offline_recognizer(&resolved)?;
                self.loaded = Some(LoadedRecognizer {
                    cache_key: desired_key,
                    recognizer,
                });
            }

            Ok(&self
                .loaded
                .as_ref()
                .expect("recognizer loaded")
                .recognizer)
        }
    }

    impl TranscribeBackend for SherpaWorkerBackend {
        fn transcribe(
            &mut self,
            model_dir: &str,
            model_kind: Option<&str>,
            wav_path: Option<&str>,
            pcm_path: Option<&str>,
            sample_rate: Option<u32>,
            samples: Option<&[f32]>,
        ) -> Result<String, String> {
            let recognizer = self.ensure_recognizer(Path::new(model_dir), model_kind)?;
            let stream = recognizer.create_stream();

            if let Some(raw_samples) = samples {
                let rate = sample_rate.unwrap_or(TARGET_SAMPLE_RATE) as i32;
                stream.accept_waveform(rate, raw_samples);
            } else if let Some(path) = wav_path {
                let wave = Wave::read(path)
                    .ok_or_else(|| format!("无法读取音频 WAV 文件：{path}"))?;
                stream.accept_waveform(wave.sample_rate(), wave.samples());
            } else if let Some(path) = pcm_path {
                let bytes = fs::read(path)
                    .map_err(|err| format!("无法读取音频 PCM 文件 {path}：{err}"))?;
                if bytes.len() % 4 != 0 {
                    return Err("PCM 文件字节数不是 f32 对齐".to_string());
                }
                let mut pcm = Vec::with_capacity(bytes.len() / 4);
                for chunk in bytes.chunks_exact(4) {
                    pcm.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
                let rate = sample_rate.unwrap_or(TARGET_SAMPLE_RATE) as i32;
                stream.accept_waveform(rate, &pcm);
            } else {
                return Err("缺少音频数据（wav_path / pcm_path / samples）".to_string());
            }

            recognizer.decode(&stream);
            let text = stream
                .get_result()
                .map(|res| res.text.trim().to_string())
                .unwrap_or_default();
            Ok(text)
        }
    }

    fn build_offline_recognizer(resolved: &ResolvedModelFiles) -> Result<OfflineRecognizer, String> {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 4) as i32;

        let mut config = OfflineRecognizerConfig::default();
        config.model_config.num_threads = threads;
        config.model_config.debug = false;
        config.model_config.provider = Some("cpu".to_string());

        match resolved {
            ResolvedModelFiles::SenseVoice { model, tokens } => {
                config.model_config.sense_voice = OfflineSenseVoiceModelConfig {
                    model: Some(model.to_string_lossy().into_owned()),
                    language: Some("auto".to_string()),
                    use_itn: true,
                };
                config.model_config.tokens = Some(tokens.to_string_lossy().into_owned());
            }
            ResolvedModelFiles::Paraformer { model, tokens } => {
                config.model_config.paraformer = OfflineParaformerModelConfig {
                    model: Some(model.to_string_lossy().into_owned()),
                };
                config.model_config.tokens = Some(tokens.to_string_lossy().into_owned());
            }
            ResolvedModelFiles::Transducer {
                encoder,
                decoder,
                joiner,
                tokens,
            } => {
                config.model_config.transducer = OfflineTransducerModelConfig {
                    encoder: Some(encoder.to_string_lossy().into_owned()),
                    decoder: Some(decoder.to_string_lossy().into_owned()),
                    joiner: Some(joiner.to_string_lossy().into_owned()),
                };
                config.model_config.tokens = Some(tokens.to_string_lossy().into_owned());
            }
        }

        OfflineRecognizer::create(&config)
            .ok_or_else(|| "初始化 sherpa-onnx 离线识别引擎失败，请检查模型文件完整性".to_string())
    }

    pub fn run_worker_event_loop<B: TranscribeBackend, W: Write>(
        rx: Receiver<Option<String>>,
        out: &mut W,
        backend: &mut B,
        idle_timeout: Duration,
    ) {
        let write_resp = |out: &mut W, resp: &WorkerResponse| -> bool {
            let Ok(line) = serde_json::to_string(resp) else {
                return false;
            };
            writeln!(out, "{line}").is_ok() && out.flush().is_ok()
        };

        loop {
            let line = match rx.recv_timeout(idle_timeout) {
                Ok(Some(line)) => line,
                Ok(None) | Err(RecvTimeoutError::Disconnected) | Err(RecvTimeoutError::Timeout) => {
                    break;
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<WorkerRequest>(trimmed) {
                Ok(WorkerRequest::Ping) => {
                    if !write_resp(out, &WorkerResponse::pong()) {
                        break;
                    }
                }
                Ok(WorkerRequest::Shutdown) => {
                    let _ = write_resp(out, &WorkerResponse::ok_empty());
                    break;
                }
                Ok(WorkerRequest::Transcribe {
                    model_dir,
                    model_kind,
                    wav_path,
                    pcm_path,
                    sample_rate,
                    samples,
                }) => {
                    let resp = match backend.transcribe(
                        &model_dir,
                        model_kind.as_deref(),
                        wav_path.as_deref(),
                        pcm_path.as_deref(),
                        sample_rate,
                        samples.as_deref(),
                    ) {
                        Ok(text) => WorkerResponse::text(text),
                        Err(err) => WorkerResponse::err(err),
                    };
                    if !write_resp(out, &resp) {
                        break;
                    }
                }
                Err(err) => {
                    if !write_resp(out, &WorkerResponse::err(format!("无效请求：{err}"))) {
                        break;
                    }
                }
            }
        }
    }

    pub fn has_worker_arg<I, S>(args: I) -> bool
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        args.into_iter().skip(1).any(|a| a.as_ref() == WORKER_ARG)
    }

    pub fn run_voice_worker_if_requested() -> bool {
        if !has_worker_arg(std::env::args_os()) {
            return false;
        }

        let (tx, rx) = mpsc::channel::<Option<String>>();
        std::thread::spawn(move || {
            let stdin = io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            let mut buf = String::new();
            loop {
                buf.clear();
                match reader.read_line(&mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(None);
                        break;
                    }
                    Ok(_) => {
                        if tx.send(Some(buf.clone())).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let stdout = io::stdout();
        let mut writer = BufWriter::new(stdout.lock());
        let mut backend = SherpaWorkerBackend::default();
        run_worker_event_loop(
            rx,
            &mut writer,
            &mut backend,
            Duration::from_secs(WORKER_IDLE_TIMEOUT_SECS),
        );
        true
    }

    // -------------------------------------------------------------------------
    // Parent-side Worker Process Client & App State
    // -------------------------------------------------------------------------

    struct WorkerProcess {
        child: Child,
        stdin: BufWriter<ChildStdin>,
        stdout: BufReader<ChildStdout>,
    }

    impl WorkerProcess {
        fn spawn() -> Result<Self, String> {
            let exe = std::env::current_exe()
                .map_err(|err| format!("无法获取当前可执行文件路径：{err}"))?;
            let mut child = Command::new(exe)
                .arg(WORKER_ARG)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|err| format!("启动离线语音识别子进程失败：{err}"))?;
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| "无法连接语音子进程标准输入".to_string())?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| "无法连接语音子进程标准输出".to_string())?;
            Ok(Self {
                child,
                stdin: BufWriter::new(stdin),
                stdout: BufReader::new(stdout),
            })
        }

        fn send_json_line(&mut self, payload: &serde_json::Value) -> Result<WorkerResponse, String> {
            let encoded = serde_json::to_string(payload)
                .map_err(|err| format!("序列化语音请求失败：{err}"))?;
            writeln!(self.stdin, "{encoded}")
                .and_then(|_| self.stdin.flush())
                .map_err(|err| format!("发送语音请求失败：{err}"))?;

            let mut line = String::new();
            let read = self
                .stdout
                .read_line(&mut line)
                .map_err(|err| format!("读取语音识别结果失败：{err}"))?;
            if read == 0 {
                return Err("语音识别子进程已退出".to_string());
            }
            serde_json::from_str::<WorkerResponse>(line.trim())
                .map_err(|err| format!("解析语音识别结果失败：{err}"))
        }

        fn shutdown(mut self) {
            let _ = self.send_json_line(&serde_json::json!({ "cmd": "shutdown" }));
            let _ = self.child.wait();
        }
    }

    static WORKER_CLIENT: LazyLock<Mutex<Option<WorkerProcess>>> = LazyLock::new(|| Mutex::new(None));
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

    pub fn shutdown_voice_worker() {
        if let Ok(mut guard) = WORKER_CLIENT.lock() {
            if let Some(worker) = guard.take() {
                worker.shutdown();
            }
        }
    }

    fn transcribe_via_worker(
        model_dir: &Path,
        family: ModelFamily,
        wav_path: &Path,
    ) -> Result<String, String> {
        let payload = serde_json::json!({
            "cmd": "transcribe",
            "model_dir": model_dir.to_string_lossy(),
            "model_kind": family.as_str(),
            "wav_path": wav_path.to_string_lossy(),
        });

        let mut guard = WORKER_CLIENT
            .lock()
            .map_err(|_| "语音识别服务锁不可用".to_string())?;

        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(WorkerProcess::spawn()?);
            }
            let worker = guard.as_mut().expect("worker spawned");
            match worker.send_json_line(&payload) {
                Ok(resp) => {
                    if resp.ok {
                        return Ok(resp.text.unwrap_or_default());
                    }
                    return Err(resp.error.unwrap_or_else(|| "语音识别失败".to_string()));
                }
                Err(err) => {
                    // Worker may have exited due to 90 s idle timeout; respawn once.
                    if let Some(mut old) = guard.take() {
                        let _ = old.child.kill();
                        let _ = old.child.wait();
                    }
                    if attempt == 1 {
                        return Err(err);
                    }
                }
            }
        }

        Err("语音识别子进程无响应".to_string())
    }

    #[derive(Default)]
    struct VoiceRuntimeState {
        recording: bool,
        transcribing: bool,
        downloading_model_id: Option<String>,
        download_percent: Option<u8>,
        stop_tx: Option<Sender<()>>,
        session_id: u64,
    }

    static VOICE_STATE: LazyLock<Mutex<VoiceRuntimeState>> =
        LazyLock::new(|| Mutex::new(VoiceRuntimeState::default()));

    fn resolve_active_model_target(
        cfg: &VoicePersistedConfig,
        models_root: &Path,
    ) -> Result<(PathBuf, ModelFamily), String> {
        if let Some(custom_dir) = cfg.custom_model_dir.as_deref() {
            let dir = PathBuf::from(custom_dir);
            let resolved = validate_model_dir(&dir, None)?;
            return Ok((dir, resolved.family()));
        }
        let catalog = catalog_model(&cfg.active_model_id)
            .ok_or_else(|| format!("未知的语音模型：{}", cfg.active_model_id))?;
        let dir = models_root.join(catalog.id);
        let resolved = validate_model_dir(&dir, Some(catalog.family))?;
        Ok((dir, resolved.family()))
    }

    pub fn build_voice_status(
        cfg: &VoicePersistedConfig,
        models_root: &Path,
        recording: bool,
        transcribing: bool,
        downloading_model_id: Option<String>,
        download_percent: Option<u8>,
    ) -> VoiceStatus {
        let models: Vec<VoiceModelInfo> = MODEL_CATALOG
            .iter()
            .map(|entry| {
                let installed =
                    validate_model_dir(&models_root.join(entry.id), Some(entry.family)).is_ok();
                VoiceModelInfo {
                    id: entry.id.to_string(),
                    name: entry.name.to_string(),
                    description: entry.description.to_string(),
                    size_mb: entry.size_mb,
                    installed,
                }
            })
            .collect();

        let ready = resolve_active_model_target(cfg, models_root).is_ok();

        VoiceStatus {
            supported: true,
            active_model_id: cfg.active_model_id.clone(),
            custom_model_dir: cfg.custom_model_dir.clone(),
            ready,
            recording,
            transcribing,
            downloading_model_id,
            download_percent,
            models,
        }
    }

    fn current_voice_status() -> Result<VoiceStatus, String> {
        let cfg_path = voice_config_path()?;
        let models_root = models_root_dir()?;
        let cfg = read_voice_config(&cfg_path);
        let guard = VOICE_STATE
            .lock()
            .map_err(|_| "语音状态锁不可用".to_string())?;
        Ok(build_voice_status(
            &cfg,
            &models_root,
            guard.recording,
            guard.transcribing,
            guard.downloading_model_id.clone(),
            guard.download_percent,
        ))
    }

    pub fn get_status() -> Result<VoiceStatus, String> {
        current_voice_status()
    }

    pub fn select_model(model_id: String) -> Result<VoiceStatus, String> {
        let trimmed = model_id.trim();
        let _entry = catalog_model(trimmed)
            .ok_or_else(|| format!("不支持的离线语音模型：{trimmed}"))?;
        let cfg_path = voice_config_path()?;
        let mut cfg = read_voice_config(&cfg_path);
        cfg.active_model_id = trimmed.to_string();
        cfg.custom_model_dir = None;
        write_voice_config(&cfg_path, &cfg)?;
        shutdown_voice_worker();
        current_voice_status()
    }

    pub fn set_custom_model_dir(dir: Option<String>) -> Result<VoiceStatus, String> {
        let cfg_path = voice_config_path()?;
        let mut cfg = read_voice_config(&cfg_path);
        let normalized = dir
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty());

        if let Some(ref path_str) = normalized {
            validate_model_dir(Path::new(path_str), None)?;
        }

        cfg.custom_model_dir = normalized;
        write_voice_config(&cfg_path, &cfg)?;
        shutdown_voice_worker();
        current_voice_status()
    }

    pub fn delete_model(model_id: String) -> Result<VoiceStatus, String> {
        let trimmed = model_id.trim();
        if catalog_model(trimmed).is_none() {
            return Err(format!("未知的离线语音模型：{trimmed}"));
        }
        let models_root = models_root_dir()?;
        let dir = models_root.join(trimmed);
        shutdown_voice_worker();
        if dir.exists() {
            fs::remove_dir_all(&dir)
                .map_err(|err| format!("删除语音模型目录失败：{err}"))?;
        }
        current_voice_status()
    }

    fn emit_download_progress(
        app: &AppHandle,
        model_id: &str,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        percent: u8,
        phase: &str,
    ) {
        if let Ok(mut guard) = VOICE_STATE.lock() {
            if matches!(phase, "done" | "error") {
                guard.downloading_model_id = None;
                guard.download_percent = None;
            } else {
                guard.downloading_model_id = Some(model_id.to_string());
                guard.download_percent = Some(percent);
            }
        }
        let _ = app.emit(
            "voice:download-progress",
            VoiceDownloadProgressPayload {
                model_id: model_id.to_string(),
                downloaded_bytes,
                total_bytes,
                percent,
                phase: phase.to_string(),
            },
        );
    }

    pub async fn download_model(app: AppHandle, model_id: String) -> Result<VoiceStatus, String> {
        let trimmed = model_id.trim().to_string();
        let entry = catalog_model(&trimmed)
            .ok_or_else(|| format!("未知的离线语音模型：{trimmed}"))?;
        let url = validate_model_download_url(entry.url)?;
        let format = ArchiveFormat::from_url_or_path(entry.url)
            .ok_or_else(|| "不支持的模型压缩包格式".to_string())?;

        {
            let mut guard = VOICE_STATE
                .lock()
                .map_err(|_| "语音状态锁不可用".to_string())?;
            if let Some(ref active_dl) = guard.downloading_model_id {
                return Err(format!("正在下载模型 {active_dl}，请稍后再试"));
            }
            guard.downloading_model_id = Some(trimmed.clone());
            guard.download_percent = Some(0);
        }

        emit_download_progress(&app, &trimmed, 0, None, 0, "downloading");

        let models_root = match models_root_dir() {
            Ok(root) => root,
            Err(err) => {
                emit_download_progress(&app, &trimmed, 0, None, 0, "error");
                return Err(err);
            }
        };
        if let Err(err) = fs::create_dir_all(&models_root) {
            emit_download_progress(&app, &trimmed, 0, None, 0, "error");
            return Err(format!("创建模型目录失败：{err}"));
        }

        let archive_tmp = models_root.join(format!(
            ".download-{}-{}.tmp",
            entry.id,
            std::process::id()
        ));

        let dl_result: Result<(), String> = async {
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() >= 5 {
                        return attempt.stop();
                    }
                    if model_download_redirect_allowed(attempt.url()) {
                        attempt.follow()
                    } else {
                        attempt.stop()
                    }
                }))
                .connect_timeout(Duration::from_secs(20))
                .user_agent("MenuBarMijia-Desktop")
                .build()
                .map_err(|err| format!("无法初始化下载客户端：{err}"))?;

            let mut resp = client
                .get(url)
                .send()
                .await
                .map_err(|err| format!("请求语音模型失败：{err}"))?;
            if !resp.status().is_success() {
                return Err(format!("下载语音模型失败（HTTP {}）", resp.status().as_u16()));
            }

            let total_bytes = resp.content_length();
            let file = File::create(&archive_tmp)
                .map_err(|err| format!("创建临时模型压缩包失败：{err}"))?;
            let mut writer = BufWriter::new(file);
            let mut hasher = DigestContext::new(&SHA256);
            let mut downloaded: u64 = 0;
            let mut last_percent: u8 = 0;
            let mut last_emit = Instant::now();

            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|err| format!("下载语音模型数据流中断：{err}"))?
            {
                writer
                    .write_all(&chunk)
                    .map_err(|err| format!("写入模型缓存失败：{err}"))?;
                hasher.update(&chunk);
                downloaded = downloaded.saturating_add(chunk.len() as u64);

                let percent = total_bytes
                    .filter(|&t| t > 0)
                    .map(|total| ((downloaded.saturating_mul(100)) / total).min(99) as u8)
                    .unwrap_or(0);

                if percent != last_percent || last_emit.elapsed() >= Duration::from_millis(250) {
                    last_percent = percent;
                    last_emit = Instant::now();
                    emit_download_progress(
                        &app,
                        &trimmed,
                        downloaded,
                        total_bytes,
                        percent,
                        "downloading",
                    );
                }
            }
            writer
                .flush()
                .map_err(|err| format!("刷新模型缓存失败：{err}"))?;
            drop(writer);

            emit_download_progress(
                &app,
                &trimmed,
                downloaded,
                total_bytes,
                99,
                "verifying",
            );

            let actual_hex = hex_lower(hasher.finish().as_ref());
            if actual_hex != entry.sha256 {
                return Err(format!(
                    "模型 SHA-256 校验失败（期望 {}，实际 {}）",
                    entry.sha256, actual_hex
                ));
            }

            emit_download_progress(
                &app,
                &trimmed,
                downloaded,
                total_bytes,
                99,
                "extracting",
            );

            shutdown_voice_worker();

            let target_dir = models_root.join(entry.id);
            let archive_for_unpack = archive_tmp.clone();
            let family = entry.family;
            tauri::async_runtime::spawn_blocking(move || {
                unpack_model_archive(&archive_for_unpack, format, &target_dir, Some(family))
            })
            .await
            .map_err(|err| format!("解压语音模型任务异常：{err}"))??;

            // If no active model was ready yet (and no custom dir), switch to the newly downloaded one.
            if let Ok(cfg_path) = voice_config_path() {
                let mut cfg = read_voice_config(&cfg_path);
                if cfg.custom_model_dir.is_none()
                    && resolve_active_model_target(&cfg, &models_root).is_err()
                {
                    cfg.active_model_id = entry.id.to_string();
                    let _ = write_voice_config(&cfg_path, &cfg);
                }
            }

            emit_download_progress(&app, &trimmed, downloaded, total_bytes, 100, "done");
            Ok(())
        }
        .await;

        let _ = fs::remove_file(&archive_tmp);
        if let Err(err) = dl_result {
            emit_download_progress(&app, &trimmed, 0, None, 0, "error");
            return Err(err);
        }

        current_voice_status()
    }

    fn emit_voice_state(app: &AppHandle, phase: &str) {
        let _ = app.emit(
            "voice:state",
            VoiceStatePayload {
                phase: phase.to_string(),
            },
        );
    }

    fn emit_voice_error(app: &AppHandle, message: &str) {
        let _ = app.emit(
            "voice:error",
            VoiceErrorPayload {
                message: message.to_string(),
            },
        );
    }

    fn open_cpal_16k_stream(
        vad: Arc<Mutex<EnergyVad>>,
        vad_stop_tx: Sender<()>,
        vad_stop_sent: Arc<AtomicBool>,
    ) -> Result<Stream, String> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| "未检测到可用的麦克风输入设备".to_string())?;
        let supported = device
            .default_input_config()
            .map_err(|err| format!("无法获取麦克风默认音频配置：{err}"))?;

        let sample_format = supported.sample_format();
        let channels = supported.channels() as usize;
        let input_rate = supported.sample_rate() as i32;
        let config = supported.into();

        let resampler = if input_rate != TARGET_SAMPLE_RATE as i32 {
            Some(
                LinearResampler::create(input_rate, TARGET_SAMPLE_RATE as i32)
                    .ok_or_else(|| format!("不支持从 {input_rate} Hz 重采样到 16000 Hz"))?,
            )
        } else {
            None
        };

        let resampler = Arc::new(Mutex::new(resampler));

        fn build_for_type<T>(
            device: &cpal::Device,
            config: cpal::StreamConfig,
            channels: usize,
            resampler: Arc<Mutex<Option<LinearResampler>>>,
            vad: Arc<Mutex<EnergyVad>>,
            vad_stop_tx: Sender<()>,
            vad_stop_sent: Arc<AtomicBool>,
        ) -> Result<Stream, String>
        where
            T: SizedSample,
            f32: FromSample<T>,
        {
            let err_fn = |err: cpal::Error| {
                eprintln!("cpal voice input stream error: {err}");
            };
            device
                .build_input_stream(
                    config,
                    move |data: &[T], _: &cpal::InputCallbackInfo| {
                        let mono = downmix_to_mono_f32(data, channels);
                        let pcm_16k = if let Ok(guard) = resampler.lock() {
                            if let Some(ref rs) = *guard {
                                rs.resample(&mono, false)
                            } else {
                                mono
                            }
                        } else {
                            mono
                        };
                        if let Ok(mut guard) = vad.lock() {
                            let outcome = guard.push_samples(&pcm_16k);
                            if outcome != VadOutcome::Continue
                                && !vad_stop_sent.swap(true, Ordering::SeqCst)
                            {
                                let _ = vad_stop_tx.send(());
                            }
                        }
                    },
                    err_fn,
                    None,
                )
                .map_err(|err| format!("打开麦克风输入流失败：{err}"))
        }

        let stream = match sample_format {
            SampleFormat::F32 => build_for_type::<f32>(
                &device,
                config,
                channels,
                resampler,
                vad,
                vad_stop_tx,
                vad_stop_sent,
            )?,
            SampleFormat::F64 => build_for_type::<f64>(
                &device,
                config,
                channels,
                resampler,
                vad,
                vad_stop_tx,
                vad_stop_sent,
            )?,
            SampleFormat::I16 => build_for_type::<i16>(
                &device,
                config,
                channels,
                resampler,
                vad,
                vad_stop_tx,
                vad_stop_sent,
            )?,
            SampleFormat::U16 => build_for_type::<u16>(
                &device,
                config,
                channels,
                resampler,
                vad,
                vad_stop_tx,
                vad_stop_sent,
            )?,
            SampleFormat::I32 => build_for_type::<i32>(
                &device,
                config,
                channels,
                resampler,
                vad,
                vad_stop_tx,
                vad_stop_sent,
            )?,
            SampleFormat::U32 => build_for_type::<u32>(
                &device,
                config,
                channels,
                resampler,
                vad,
                vad_stop_tx,
                vad_stop_sent,
            )?,
            SampleFormat::I8 => build_for_type::<i8>(
                &device,
                config,
                channels,
                resampler,
                vad,
                vad_stop_tx,
                vad_stop_sent,
            )?,
            SampleFormat::U8 => build_for_type::<u8>(
                &device,
                config,
                channels,
                resampler,
                vad,
                vad_stop_tx,
                vad_stop_sent,
            )?,
            other => {
                return Err(format!("不支持的麦克风采样格式：{other:?}"));
            }
        };

        stream
            .play()
            .map_err(|err| format!("启动麦克风录音失败：{err}"))?;
        Ok(stream)
    }

    pub fn start_recording(app: AppHandle) -> Result<(), String> {
        let cfg = read_voice_config(&voice_config_path()?);
        let models_root = models_root_dir()?;
        let (model_dir, family) = resolve_active_model_target(&cfg, &models_root)
            .map_err(|_| "请先下载或配置本地离线语音模型".to_string())?;

        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let session_id = {
            let mut guard = VOICE_STATE
                .lock()
                .map_err(|_| "语音状态锁不可用".to_string())?;
            if guard.recording || guard.transcribing {
                return Err("正在语音输入或识别中，请稍候".to_string());
            }
            guard.session_id = guard.session_id.saturating_add(1);
            guard.recording = true;
            guard.stop_tx = Some(stop_tx.clone());
            guard.session_id
        };

        let vad = Arc::new(Mutex::new(EnergyVad::default_16k()));
        let vad_stop_sent = Arc::new(AtomicBool::new(false));
        let stream = match open_cpal_16k_stream(Arc::clone(&vad), stop_tx, vad_stop_sent) {
            Ok(stream) => stream,
            Err(err) => {
                if let Ok(mut guard) = VOICE_STATE.lock() {
                    if guard.session_id == session_id {
                        guard.recording = false;
                        guard.stop_tx = None;
                    }
                }
                emit_voice_state(&app, "idle");
                return Err(err);
            }
        };

        emit_voice_state(&app, "recording");

        std::thread::spawn(move || {
            let _ = stop_rx.recv_timeout(Duration::from_millis(MAX_RECORDING_MS));
            // Stop and release microphone stream immediately before transcription.
            drop(stream);

            if let Ok(mut guard) = VOICE_STATE.lock() {
                if guard.session_id == session_id {
                    guard.recording = false;
                    guard.transcribing = true;
                    guard.stop_tx = None;
                }
            }
            emit_voice_state(&app, "transcribing");

            let samples = match vad.lock() {
                Ok(guard) => guard.clone().finalize(),
                Err(_) => Vec::new(),
            };

            if samples.len() < (TARGET_SAMPLE_RATE as usize / 5) {
                emit_voice_error(&app, "未检测到有效语音，请重试");
            } else {
                let wav_path = std::env::temp_dir().join(format!(
                    "menubarmijia-voice-{}-{}.wav",
                    std::process::id(),
                    NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
                ));
                let result = write_wav_16k_mono(&wav_path, &samples)
                    .and_then(|_| transcribe_via_worker(&model_dir, family, &wav_path));
                let _ = fs::remove_file(&wav_path);

                match result {
                    Ok(text) => {
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            emit_voice_error(&app, "未识别到清晰语音，请再试一次");
                        } else {
                            let _ = app.emit(
                                "voice:result",
                                VoiceResultPayload {
                                    text: trimmed.to_string(),
                                },
                            );
                        }
                    }
                    Err(err) => {
                        emit_voice_error(&app, &err);
                    }
                }
            }

            if let Ok(mut guard) = VOICE_STATE.lock() {
                if guard.session_id == session_id {
                    guard.transcribing = false;
                }
            }
            emit_voice_state(&app, "idle");
        });

        Ok(())
    }

    pub fn stop_recording(_app: AppHandle) -> Result<(), String> {
        let tx = {
            let mut guard = VOICE_STATE
                .lock()
                .map_err(|_| "语音状态锁不可用".to_string())?;
            guard.stop_tx.take()
        };
        if let Some(sender) = tx {
            let _ = sender.send(());
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub use linux_impl::{run_voice_worker_if_requested, shutdown_voice_worker};

#[cfg(target_os = "linux")]
#[tauri::command]
pub fn voice_get_status() -> Result<VoiceStatus, String> {
    linux_impl::get_status()
}

#[cfg(target_os = "linux")]
#[tauri::command]
pub fn voice_select_model(model_id: String) -> Result<VoiceStatus, String> {
    linux_impl::select_model(model_id)
}

#[cfg(target_os = "linux")]
#[tauri::command]
pub fn voice_set_custom_model_dir(dir: Option<String>) -> Result<VoiceStatus, String> {
    linux_impl::set_custom_model_dir(dir)
}

#[cfg(target_os = "linux")]
#[tauri::command]
pub async fn voice_download_model(app: AppHandle, model_id: String) -> Result<VoiceStatus, String> {
    linux_impl::download_model(app, model_id).await
}

#[cfg(target_os = "linux")]
#[tauri::command]
pub fn voice_delete_model(model_id: String) -> Result<VoiceStatus, String> {
    linux_impl::delete_model(model_id)
}

#[cfg(target_os = "linux")]
#[tauri::command]
pub fn voice_start_recording(app: AppHandle) -> Result<(), String> {
    linux_impl::start_recording(app)
}

#[cfg(target_os = "linux")]
#[tauri::command]
pub fn voice_stop_recording(app: AppHandle) -> Result<(), String> {
    linux_impl::stop_recording(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_status_serializes_with_exact_camel_case_contract() {
        let status = VoiceStatus {
            supported: true,
            active_model_id: DEFAULT_MODEL_ID.to_string(),
            custom_model_dir: None,
            ready: false,
            recording: false,
            transcribing: false,
            downloading_model_id: Some(LIGHTWEIGHT_MODEL_ID.to_string()),
            download_percent: Some(42),
            models: vec![VoiceModelInfo {
                id: DEFAULT_MODEL_ID.to_string(),
                name: "SenseVoice".to_string(),
                description: "desc".to_string(),
                size_mb: 228,
                installed: false,
            }],
        };

        let val = serde_json::to_value(&status).expect("serialize VoiceStatus");
        assert_eq!(val["supported"], true);
        assert_eq!(val["activeModelId"], DEFAULT_MODEL_ID);
        assert!(val["customModelDir"].is_null());
        assert_eq!(val["ready"], false);
        assert_eq!(val["recording"], false);
        assert_eq!(val["transcribing"], false);
        assert_eq!(val["downloadingModelId"], LIGHTWEIGHT_MODEL_ID);
        assert_eq!(val["downloadPercent"], 42);
        assert_eq!(val["models"][0]["sizeMb"], 228);
        assert_eq!(val["models"][0]["installed"], false);
    }

    #[test]
    fn voice_event_payloads_serialize_with_exact_camel_case_keys() {
        let progress = VoiceDownloadProgressPayload {
            model_id: DEFAULT_MODEL_ID.to_string(),
            downloaded_bytes: 1024,
            total_bytes: Some(2048),
            percent: 50,
            phase: "downloading".to_string(),
        };
        let v = serde_json::to_value(&progress).expect("serialize progress");
        assert_eq!(v["modelId"], DEFAULT_MODEL_ID);
        assert_eq!(v["downloadedBytes"], 1024);
        assert_eq!(v["totalBytes"], 2048);
        assert_eq!(v["percent"], 50);
        assert_eq!(v["phase"], "downloading");

        let state = serde_json::to_value(VoiceStatePayload {
            phase: "recording".into(),
        })
        .unwrap();
        assert_eq!(state["phase"], "recording");

        let result = serde_json::to_value(VoiceResultPayload {
            text: "打开客厅灯".into(),
        })
        .unwrap();
        assert_eq!(result["text"], "打开客厅灯");

        let err = serde_json::to_value(VoiceErrorPayload {
            message: "err".into(),
        })
        .unwrap();
        assert_eq!(err["message"], "err");
    }

    #[cfg(target_os = "linux")]
    mod linux_tests {
        use super::super::linux_impl::*;
        use super::*;
        use bzip2::write::BzEncoder;
        use bzip2::Compression as BzCompression;
        use flate2::write::GzEncoder;
        use flate2::Compression as GzCompression;
        use std::collections::HashMap;
        use std::fs;
        use std::io::Cursor;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::mpsc;
        use std::time::Duration;
        use tar::{EntryType, Header};

        static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

        fn make_temp_dir(label: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "menubarmijia-voice-test-{label}-{}-{}",
                std::process::id(),
                TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            dir
        }

        fn build_tar_bytes(entries: &[(&str, EntryType, &[u8])]) -> Vec<u8> {
            let mut raw = Vec::new();
            for (path, kind, data) in entries {
                let mut header = Header::new_gnu();
                header.set_entry_type(*kind);
                header.set_size(data.len() as u64);
                header.set_mode(if *kind == EntryType::Directory {
                    0o755
                } else {
                    0o644
                });
                // Write raw path bytes into header directly so `..` / `/` test cases bypass tar::Builder path validation.
                if *kind == EntryType::Symlink || *kind == EntryType::Link {
                    header.set_link_name("target.txt").unwrap();
                }
                let path_bytes = path.as_bytes();
                let header_bytes = header.as_mut_bytes();
                let len = path_bytes.len().min(100);
                header_bytes[..len].copy_from_slice(&path_bytes[..len]);
                for b in &mut header_bytes[len..100] {
                    *b = 0;
                }
                header.set_cksum();
                raw.extend_from_slice(header.as_bytes());
                raw.extend_from_slice(data);
                let pad = (512 - (data.len() % 512)) % 512;
                raw.extend(std::iter::repeat_n(0u8, pad));
            }
            // Two 512-byte zero blocks mark EOF in tar format.
            raw.extend(std::iter::repeat_n(0u8, 1024));
            raw
        }

        fn compress_bz2(raw: &[u8]) -> Vec<u8> {
            let mut enc = BzEncoder::new(Vec::new(), BzCompression::fast());
            std::io::Write::write_all(&mut enc, raw).unwrap();
            enc.finish().unwrap()
        }

        fn compress_gz(raw: &[u8]) -> Vec<u8> {
            let mut enc = GzEncoder::new(Vec::new(), GzCompression::fast());
            std::io::Write::write_all(&mut enc, raw).unwrap();
            enc.finish().unwrap()
        }

        #[test]
        fn catalog_contains_verified_official_models() {
            let sense = catalog_model(DEFAULT_MODEL_ID).expect("default model");
            assert_eq!(sense.size_mb, 228);
            assert!(validate_model_download_url(sense.url).is_ok());
            assert_eq!(sense.sha256.len(), 64);

            let para = catalog_model(LIGHTWEIGHT_MODEL_ID).expect("lightweight model");
            assert_eq!(para.size_mb, 75);
            assert!(validate_model_download_url(para.url).is_ok());
            assert_eq!(para.sha256.len(), 64);

            for bad_url in [
                "http://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/m.tar.bz2",
                "https://evil.example/k2-fsa/sherpa-onnx/releases/download/asr-models/m.tar.bz2",
                "https://github.com/other/repo/releases/download/asr-models/m.tar.bz2",
                "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/m.tar.bz2?x=1",
            ] {
                assert!(validate_model_download_url(bad_url).is_err(), "{bad_url}");
            }

            assert!(model_download_redirect_allowed(
                &reqwest::Url::parse("https://objects.githubusercontent.com/foo").unwrap()
            ));
            assert!(!model_download_redirect_allowed(
                &reqwest::Url::parse("https://evil.example/foo").unwrap()
            ));
        }

        #[test]
        fn custom_model_dir_validator_requires_onnx_and_tokens_and_detects_family() {
            let dir = make_temp_dir("validate");
            assert!(validate_model_dir(&dir, None).is_err());

            fs::write(dir.join("tokens.txt"), "a 0\n").unwrap();
            assert!(validate_model_dir(&dir, None).is_err());

            // Empty onnx file is rejected.
            fs::write(dir.join("model.int8.onnx"), b"").unwrap();
            assert!(validate_model_dir(&dir, None).is_err());

            // Valid SenseVoice layout.
            fs::write(dir.join("model.int8.onnx"), b"onnx-bytes").unwrap();
            let sv = validate_model_dir(&dir, None).expect("sense voice valid");
            assert_eq!(sv.family(), ModelFamily::SenseVoice);

            // Adding am.mvn switches auto-detection to Paraformer.
            fs::write(dir.join("am.mvn"), b"mvn").unwrap();
            let pf = validate_model_dir(&dir, None).expect("paraformer valid");
            assert_eq!(pf.family(), ModelFamily::Paraformer);

            let _ = fs::remove_dir_all(&dir);
        }

        #[test]
        fn safe_tar_extraction_supports_bz2_and_gz_and_unwraps_top_dir() {
            let tmp = make_temp_dir("extract-ok");
            let raw_tar = build_tar_bytes(&[
                ("pkg/", EntryType::Directory, b""),
                ("pkg/model.int8.onnx", EntryType::Regular, b"onnx-payload"),
                ("pkg/tokens.txt", EntryType::Regular, b"tok 0\n"),
            ]);

            let bz2_path = tmp.join("model.tar.bz2");
            fs::write(&bz2_path, compress_bz2(&raw_tar)).unwrap();
            let dest_bz2 = tmp.join("out-bz2");
            unpack_model_archive(&bz2_path, ArchiveFormat::TarBz2, &dest_bz2, None)
                .expect("unpack bz2");
            assert!(dest_bz2.join("model.int8.onnx").is_file());
            assert!(dest_bz2.join("tokens.txt").is_file());

            let gz_path = tmp.join("model.tar.gz");
            fs::write(&gz_path, compress_gz(&raw_tar)).unwrap();
            let dest_gz = tmp.join("out-gz");
            unpack_model_archive(&gz_path, ArchiveFormat::TarGz, &dest_gz, None)
                .expect("unpack gz");
            assert!(dest_gz.join("model.int8.onnx").is_file());

            let _ = fs::remove_dir_all(&tmp);
        }

        #[test]
        fn safe_tar_extraction_rejects_traversal_absolute_and_symlinks() {
            let tmp = make_temp_dir("extract-bad");
            for (label, entry) in [
                ("parent-traversal", ("../escape.txt", EntryType::Regular, b"bad" as &[u8])),
                ("nested-traversal", ("pkg/../../escape.txt", EntryType::Regular, b"bad")),
                ("absolute-path", ("/etc/passwd", EntryType::Regular, b"bad")),
                ("symlink", ("pkg/sym", EntryType::Symlink, b"")),
                ("hardlink", ("pkg/hard", EntryType::Link, b"")),
            ] {
                let raw = build_tar_bytes(&[entry]);
                let bz2 = compress_bz2(&raw);
                let dest = tmp.join(label);
                let res = safe_extract_tar(Cursor::new(bz2), ArchiveFormat::TarBz2, &dest);
                assert!(res.is_err(), "expected {label} to fail");
            }
            let _ = fs::remove_dir_all(&tmp);
        }

        #[test]
        fn voice_config_persists_and_builds_status() {
            let tmp = make_temp_dir("cfg");
            let cfg_path = tmp.join("voice.json");
            let models_root = tmp.join("models");

            let initial = read_voice_config(&cfg_path);
            assert_eq!(initial.active_model_id, DEFAULT_MODEL_ID);
            assert!(initial.custom_model_dir.is_none());

            let status0 = build_voice_status(&initial, &models_root, false, false, None, None);
            assert!(!status0.ready);
            assert_eq!(status0.models.len(), 2);

            // Simulate installing lightweight model.
            let para_dir = models_root.join(LIGHTWEIGHT_MODEL_ID);
            fs::create_dir_all(&para_dir).unwrap();
            fs::write(para_dir.join("model.int8.onnx"), b"para").unwrap();
            fs::write(para_dir.join("tokens.txt"), b"tok 0\n").unwrap();

            let updated = VoicePersistedConfig {
                active_model_id: LIGHTWEIGHT_MODEL_ID.to_string(),
                custom_model_dir: None,
            };
            write_voice_config(&cfg_path, &updated).unwrap();
            let loaded = read_voice_config(&cfg_path);
            assert_eq!(loaded, updated);

            let status1 = build_voice_status(&loaded, &models_root, false, false, None, None);
            assert!(status1.ready);
            assert!(!status1.models[0].installed);
            assert!(status1.models[1].installed);

            let _ = fs::remove_dir_all(&tmp);
        }

        #[test]
        fn energy_vad_triggers_after_trailing_silence_and_enforces_hard_cap() {
            let mut vad = EnergyVad::default_16k();
            // DC offset only must not trigger speech onset.
            let dc_only = vec![0.25f32; 3_200];
            assert_eq!(vad.push_samples(&dc_only), VadOutcome::Continue);
            assert!(!vad.speech_started());

            // Inject 200ms alternating speech-like waveform.
            let speech: Vec<f32> = (0..3_200)
                .map(|i| if i % 2 == 0 { 0.2 } else { -0.2 })
                .collect();
            assert_eq!(vad.push_samples(&speech), VadOutcome::Continue);
            assert!(vad.speech_started());

            // 1.0s silence is not enough yet.
            assert_eq!(
                vad.push_samples(&vec![0.0f32; 16_000]),
                VadOutcome::Continue
            );
            // Another 0.25s crosses 1.2s trailing silence threshold.
            assert_eq!(
                vad.push_samples(&vec![0.0f32; 4_000]),
                VadOutcome::StopTrailingSilence
            );
            let finalized = vad.finalize();
            assert!(!finalized.is_empty());

            // Hard cap at 15s (240,000 samples).
            let mut cap_vad = EnergyVad::default_16k();
            let loud_chunk: Vec<f32> = (0..32_000)
                .map(|i| if i % 2 == 0 { 0.3 } else { -0.3 })
                .collect();
            let mut outcome = VadOutcome::Continue;
            for _ in 0..8 {
                outcome = cap_vad.push_samples(&loud_chunk);
                if outcome != VadOutcome::Continue {
                    break;
                }
            }
            assert_eq!(outcome, VadOutcome::StopMaxDuration);
            assert_eq!(cap_vad.total_samples(), MAX_CAPTURE_SAMPLES);
        }

        #[test]
        fn downmix_and_wav_writer_produce_valid_16k_mono_wav() {
            let stereo = vec![0.5f32, -0.5, 0.25, 0.75];
            let mono = downmix_to_mono_f32(&stereo, 2);
            assert_eq!(mono, vec![0.0, 0.5]);

            let tmp = make_temp_dir("wav");
            let wav_path = tmp.join("test.wav");
            write_wav_16k_mono(&wav_path, &[0.0, 0.5, -0.5]).expect("write wav");
            let bytes = fs::read(&wav_path).unwrap();
            assert_eq!(&bytes[0..4], b"RIFF");
            assert_eq!(&bytes[8..12], b"WAVE");
            assert_eq!(bytes.len(), 44 + 6);
            let _ = fs::remove_dir_all(&tmp);
        }

        struct MockBackend {
            calls: usize,
            canned: HashMap<String, String>,
        }

        impl TranscribeBackend for MockBackend {
            fn transcribe(
                &mut self,
                model_dir: &str,
                _model_kind: Option<&str>,
                _wav_path: Option<&str>,
                _pcm_path: Option<&str>,
                _sample_rate: Option<u32>,
                samples: Option<&[f32]>,
            ) -> Result<String, String> {
                self.calls += 1;
                if samples.is_some_and(|s| s.is_empty()) {
                    return Ok(String::new());
                }
                Ok(self
                    .canned
                    .get(model_dir)
                    .cloned()
                    .unwrap_or_else(|| "打开客厅灯".to_string()))
            }
        }

        #[test]
        fn worker_protocol_handles_ping_transcribe_errors_and_shutdown() {
            assert!(!has_worker_arg(["MenuBarMijia"]));
            assert!(has_worker_arg(["MenuBarMijia", "--voice-worker"]));

            let (tx, rx) = mpsc::channel();
            tx.send(Some(r#"{"cmd":"ping"}"#.into())).unwrap();
            tx.send(Some("not-json".into())).unwrap();
            tx.send(Some(
                r#"{"cmd":"transcribe","model_dir":"/tmp/m","samples":[0.1,0.2]}"#.into(),
            ))
            .unwrap();
            tx.send(Some(r#"{"cmd":"shutdown"}"#.into())).unwrap();

            let mut out = Vec::new();
            let mut backend = MockBackend {
                calls: 0,
                canned: HashMap::new(),
            };
            run_worker_event_loop(rx, &mut out, &mut backend, Duration::from_secs(5));

            let lines: Vec<WorkerResponse> = String::from_utf8(out)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(lines.len(), 4);
            assert_eq!(lines[0], WorkerResponse::pong());
            assert!(!lines[1].ok);
            assert_eq!(lines[2], WorkerResponse::text("打开客厅灯".into()));
            assert_eq!(lines[3], WorkerResponse::ok_empty());
            assert_eq!(backend.calls, 1);
        }

        #[test]
        fn worker_event_loop_exits_cleanly_on_idle_timeout() {
            let (_tx, rx) = mpsc::channel::<Option<String>>();
            let mut out = Vec::new();
            let mut backend = MockBackend {
                calls: 0,
                canned: HashMap::new(),
            };
            run_worker_event_loop(rx, &mut out, &mut backend, Duration::from_millis(20));
            assert!(out.is_empty());
            assert_eq!(backend.calls, 0);
        }

        #[test]
        fn transducer_layout_and_manual_stop_vad_fallback_work() {
            assert!(is_local_voice_supported());
            let dir = make_temp_dir("transducer");
            fs::write(dir.join("tokens.txt"), "a 0\n").unwrap();
            fs::write(dir.join("encoder.int8.onnx"), b"enc").unwrap();
            fs::write(dir.join("decoder.int8.onnx"), b"dec").unwrap();
            fs::write(dir.join("joiner.int8.onnx"), b"joi").unwrap();
            let resolved = validate_model_dir(&dir, None).expect("transducer valid");
            assert_eq!(resolved.family(), ModelFamily::Transducer);
            let _ = fs::remove_dir_all(&dir);

            let mut vad = EnergyVad::default_16k();
            let quiet = vec![0.002f32; 4_000];
            assert_eq!(vad.push_samples(&quiet), VadOutcome::Continue);
            assert!(!vad.speech_started());
            assert_eq!(vad.finalize().len(), 4_000);
        }
    }
}
