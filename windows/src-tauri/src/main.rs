#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod home_assistant;
use home_assistant::{ha_execute, ha_snapshot};
mod voice_linux;
use voice_linux::{
    voice_delete_model, voice_download_model, voice_get_status, voice_select_model,
    voice_set_custom_model_dir, voice_start_recording, voice_stop_recording,
};
mod webview_lifecycle;
use webview_lifecycle::{ensure_or_toggle_main_window, set_keep_webview_alive};

#[cfg(test)]
static ORIGIN_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use ring::digest::{digest, SHA256};
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
#[cfg(not(target_os = "linux"))]
use tauri::{
    menu::{Menu, MenuBuilder},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewWindow};
use tauri_plugin_global_shortcut::{Code, Shortcut};
#[cfg(not(target_os = "linux"))]
use tauri_plugin_global_shortcut::GlobalShortcutExt;
#[cfg(any(not(target_os = "linux"), test))]
use tauri_plugin_global_shortcut::Modifiers;
#[cfg(not(target_os = "linux"))]
use tauri_plugin_global_shortcut::ShortcutState;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

/// Keeps spawned helper processes (go2rtc, ffmpeg) from flashing a console window.
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct TrayAndHotkeyState {
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    active_shortcut: Option<Shortcut>,
    shortcut_label: Option<String>,
    update_version: Option<String>,
}

static TRAY_AND_HOTKEY_STATE: LazyLock<RwLock<TrayAndHotkeyState>> = LazyLock::new(|| {
    RwLock::new(TrayAndHotkeyState {
        active_shortcut: None,
        shortcut_label: if cfg!(target_os = "linux") {
            None
        } else {
            Some("Alt+M".to_string())
        },
        update_version: None,
    })
});

#[derive(Debug, Clone, Serialize)]
struct PlatformCapabilities {
    platform: &'static str,
    global_hotkey: bool,
    local_voice: bool,
}

fn platform_capabilities() -> PlatformCapabilities {
    PlatformCapabilities {
        platform: if cfg!(target_os = "linux") { "linux" } else if cfg!(windows) { "windows" } else { "unknown" },
        global_hotkey: !cfg!(target_os = "linux"),
        local_voice: voice_linux::is_local_voice_supported(),
    }
}

fn is_standalone_function_key(code: Code) -> bool {
    matches!(
        code,
        Code::F1
            | Code::F2
            | Code::F3
            | Code::F4
            | Code::F5
            | Code::F6
            | Code::F7
            | Code::F8
            | Code::F9
            | Code::F10
            | Code::F11
            | Code::F12
            | Code::F13
            | Code::F14
            | Code::F15
            | Code::F16
            | Code::F17
            | Code::F18
            | Code::F19
            | Code::F20
    )
}

/// Validates and parses a global shortcut string (#43).
/// Requires at least one modifier (`Ctrl`/`Alt`/`Shift`/`Super`) or a standalone `F1`–`F20` key.
fn parse_global_shortcut(raw: &str) -> Result<(Shortcut, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("快捷键不能为空".to_string());
    }
    let shortcut = Shortcut::from_str(trimmed)
        .map_err(|_| format!("快捷键格式无效：{trimmed}"))?;
    if shortcut.mods.is_empty() && !is_standalone_function_key(shortcut.key) {
        return Err("快捷键需要包含 Ctrl / Alt / Shift / Win 修饰键，或使用 F1–F20".to_string());
    }
    Ok((shortcut, trimmed.to_string()))
}

/// Configured origins retain the protocol and port, so permission for one service
/// cannot authorize another service on the same host (#29).
static EXTRA_ALLOWED_ORIGINS: LazyLock<RwLock<HashSet<String>>> =
    LazyLock::new(|| RwLock::new(HashSet::new()));

const BUILT_IN_HOST_SUFFIXES: &[&str] = &[
    "account.xiaomi.com",
    "api.io.mi.com",
    "miot-spec.org",
    // Public release metadata for the update check (#39); no credentials are sent.
    "api.github.com",
];

/// Release page opened from the tray/update row (#39).
const RELEASE_PAGE_URL: &str = "https://github.com/jryang1997/MenuBarMijia/releases/latest";

fn normalize_host(raw: &str) -> String {
    raw.trim()
        .trim_end_matches('.')
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

fn url_origin(url: &reqwest::Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = normalize_host(url.host_str()?);
    if host.is_empty() {
        return None;
    }
    let authority = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    Some(format!(
        "{}://{}:{}", url.scheme(), authority, url.port_or_known_default()?
    ))
}

fn normalize_extra_origin(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    url_origin(&url)
}

fn check_url_allowed(url: &reqwest::Url, extra: &HashSet<String>) -> Result<(), String> {
    let origin = url_origin(url)
        .ok_or_else(|| "native_http 地址必须是无用户凭据的 http/https 地址".to_string())?;
    let host = normalize_host(url.host_str().unwrap_or_default());
    let built_in_host = BUILT_IN_HOST_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")));
    let allowed = if built_in_host {
        url.scheme() == "https" && url.port_or_known_default() == Some(443)
    } else {
        extra.contains(&origin)
    };
    if allowed {
        Ok(())
    } else {
        Err(format!("native_http 拒绝访问未授权来源：{origin}"))
    }
}

fn redirect_allowed(original_origin: &str, next: &reqwest::Url, extra: &HashSet<String>) -> bool {
    url_origin(next).as_deref() == Some(original_origin) && check_url_allowed(next, extra).is_ok()
}

fn allowed_origins_snapshot() -> Result<HashSet<String>, String> {
    EXTRA_ALLOWED_ORIGINS
        .read()
        .map(|origins| origins.clone())
        .map_err(|_| "origin allowlist unavailable".to_string())
}

const CREDENTIAL_SERVICE: &str = "com.jryang.menubarmijia";
const CREDENTIAL_NAMES: &[&str] = &["mi_session", "ha_token", "assistant_api_key"];

/// Fixed credential names only: this must not become a generic key/value store (#28).
fn allowed_credential_name(name: &str) -> Result<&str, String> {
    if CREDENTIAL_NAMES.contains(&name) {
        return Ok(name);
    }
    if let Some(suffix) = name.strip_prefix("assistant_api_key_") {
        if !suffix.is_empty()
            && suffix.len() <= 48
            && suffix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Ok(name);
        }
    }
    Err(format!("不允许的凭据名称：{name}"))
}

fn credential_entry(name: &str) -> Result<keyring::Entry, String> {
    let name = allowed_credential_name(name)?;
    keyring::Entry::new(CREDENTIAL_SERVICE, name)
        .map_err(|error| {
            if cfg!(target_os = "linux") {
                format!("无法打开 Linux Secret Service：{error}")
            } else {
                format!("无法打开 Windows 凭据管理器：{error}")
            }
        })
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(any(not(target_os = "linux"), test))]
fn tray_labels_for_shortcut(shortcut_label: Option<&str>) -> (String, String) {
    match shortcut_label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(label) => (
            format!("打开/隐藏控制中心 ({label})"),
            format!("MenuBarMijia · 菜单栏米家 ({label})"),
        ),
        None => (
            "打开/隐藏控制中心".to_string(),
            "MenuBarMijia · 菜单栏米家".to_string(),
        ),
    }
}

#[cfg(any(target_os = "linux", test))]
fn rgba_to_argb32(rgba: &[u8]) -> Vec<u8> {
    let mut argb = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        argb.extend_from_slice(&[px[3], px[0], px[1], px[2]]);
    }
    argb
}

fn open_update_panel_or_page(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        webview_lifecycle::set_pin_popover_state(true);
        position_popover(&window, None);
        let _ = window.show();
        let _ = window.set_focus();
        webview_lifecycle::mark_shown();
        let _ = window.eval(
            "window.dispatchEvent(new CustomEvent('menumijia:open-update'))",
        );
    } else if let Ok(url) = validated_release_url(RELEASE_PAGE_URL) {
        open_url_in_browser(&url);
    }
}

#[cfg(target_os = "linux")]
struct LinuxTray {
    app: AppHandle,
    icon_pixmap: Vec<ksni::Icon>,
    update_version: Option<String>,
}

#[cfg(target_os = "linux")]
static LINUX_TRAY_HANDLE: LazyLock<RwLock<Option<ksni::blocking::Handle<LinuxTray>>>> =
    LazyLock::new(|| RwLock::new(None));

#[cfg(target_os = "linux")]
fn run_on_ui_thread(app: &AppHandle, f: impl FnOnce(&AppHandle) + Send + 'static) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || f(&handle));
}

#[cfg(target_os = "linux")]
impl ksni::Tray for LinuxTray {
    const MENU_ON_ACTIVATE: bool = false;

    fn id(&self) -> String {
        "MenuBarMijia".to_string()
    }

    fn title(&self) -> String {
        "MenuBarMijia".to_string()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon_pixmap.clone()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "MenuBarMijia · 菜单栏米家".to_string(),
            description: String::new(),
            icon_name: String::new(),
            icon_pixmap: Vec::new(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        run_on_ui_thread(&self.app, |app| {
            ensure_or_toggle_main_window(app, None, false);
        });
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let mut items = vec![ksni::MenuItem::Standard(ksni::menu::StandardItem {
            label: "打开/隐藏控制中心".to_string(),
            activate: Box::new(|tray: &mut Self| {
                run_on_ui_thread(&tray.app, |app| {
                    ensure_or_toggle_main_window(app, None, false);
                });
            }),
            ..Default::default()
        })];
        if let Some(version) = &self.update_version {
            items.push(ksni::MenuItem::Standard(ksni::menu::StandardItem {
                label: format!("有新版本 v{version}，点击查看"),
                activate: Box::new(|tray: &mut Self| {
                    run_on_ui_thread(&tray.app, |app| {
                        open_update_panel_or_page(app);
                    });
                }),
                ..Default::default()
            }));
        }
        items.push(ksni::MenuItem::Standard(ksni::menu::StandardItem {
            label: "退出 MenuBarMijia".to_string(),
            activate: Box::new(|tray: &mut Self| {
                run_on_ui_thread(&tray.app, |app| {
                    app.exit(0);
                });
            }),
            ..Default::default()
        }));
        items
    }
}

/// Rebuilds the tray menu, adding the "有新版本" entry only when a release is known (#39)
/// and showing the active global shortcut when enabled (#43).
#[cfg(not(target_os = "linux"))]
fn build_tray_menu(
    app: &AppHandle,
    shortcut_label: Option<&str>,
    update_version: Option<&str>,
) -> tauri::Result<Menu<tauri::Wry>> {
    let (toggle_text, _) = tray_labels_for_shortcut(shortcut_label);
    let mut builder = MenuBuilder::new(app).text("toggle", toggle_text);
    if let Some(version) = update_version {
        builder = builder.text("update", format!("有新版本 v{version}，点击查看"));
    }
    builder.text("quit", "退出 MenuBarMijia").build()
}

#[cfg(not(target_os = "linux"))]
fn refresh_tray_chrome(app: &AppHandle, shortcut_label: Option<&str>, update_version: Option<&str>) {
    let Some(tray) = app.tray_by_id("main-tray") else {
        return;
    };
    let (_, tooltip) = tray_labels_for_shortcut(shortcut_label);
    let _ = tray.set_tooltip(Some(tooltip));
    if let Ok(menu) = build_tray_menu(app, shortcut_label, update_version) {
        let _ = tray.set_menu(Some(menu));
    }
}

/// The only external URL the frontend may open: a MenuBarMijia release page on GitHub.
fn validated_release_url(raw: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(raw).map_err(|_| "更新页面地址无效".to_string())?;
    if url.scheme() != "https" {
        return Err("更新页面只允许 https 地址".to_string());
    }
    let host = url
        .host_str()
        .map(normalize_host)
        .unwrap_or_default();
    if host != "github.com" {
        return Err(format!("拒绝打开非 GitHub 地址：{host}"));
    }
    if !url.path().starts_with("/jryang1997/MenuBarMijia/releases") {
        return Err("拒绝打开非 MenuBarMijia 发布页".to_string());
    }
    Ok(url.to_string())
}

#[cfg(windows)]
#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(
        hwnd: *mut core::ffi::c_void,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show_cmd: i32,
    ) -> isize;
}

#[cfg(windows)]
fn open_url_in_browser(url: &str) {
    use std::os::windows::ffi::OsStrExt;

    let wide = |value: &str| -> Vec<u16> {
        std::ffi::OsStr::new(value)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let operation = wide("open");
    let file = wide(url);
    // ShellExecuteW returns a value > 32 on success; a failure has no useful recovery here.
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        );
    }
}

#[cfg(target_os = "linux")]
fn open_url_in_browser(url: &str) {
    let _ = std::process::Command::new("xdg-open")
        .arg(url)
        .spawn();
}

#[cfg(target_os = "macos")]
fn open_url_in_browser(url: &str) {
    let _ = std::process::Command::new("open")
        .arg(url)
        .spawn();
}

#[cfg(all(not(windows), not(target_os = "linux"), not(target_os = "macos")))]
fn open_url_in_browser(_url: &str) {}

#[tauri::command]
fn open_release_page(url: String) -> Result<(), String> {
    let target = validated_release_url(&url)?;
    open_url_in_browser(&target);
    Ok(())
}

/// Offline Ed25519 public key (32-byte raw, base64) shared with `UpdateChecker.updateSigningPublicKeyBase64` (ADR-0005).
const UPDATE_SIGNING_PUBLIC_KEY_BASE64: &str = "rLwWXuP0sOZvgd/KusLTTmBXN9DAZ9EzPBNhFSn9yUo=";
const STAGED_INSTALLER_PREFIX: &str = "MenuBarMijia-update-";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallerAssetPayload {
    #[allow(dead_code)]
    name: String,
    download_url: String,
    #[allow(dead_code)]
    #[serde(default)]
    size_bytes: u64,
    sha256: Option<String>,
    checksum_url: Option<String>,
    signature_url: String,
}

/// Validates a GitHub release download URL for MenuBarMijia installer, `.sha256`, or `.ed25519.sig` sidecar assets.
fn validated_release_asset_url(raw: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| "更新包下载地址无效".to_string())?;
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("更新包地址必须是无附加参数的 https://github.com 地址".to_string());
    }
    let host = url.host_str().map(normalize_host).unwrap_or_default();
    if host != "github.com" {
        return Err(format!("拒绝从非 GitHub 地址下载更新包：{host}"));
    }
    if !url
        .path()
        .starts_with("/jryang1997/MenuBarMijia/releases/download/")
    {
        return Err("拒绝下载非 MenuBarMijia 官方发布附件".to_string());
    }
    Ok(url)
}

fn release_asset_redirect_allowed(next: &reqwest::Url) -> bool {
    if next.scheme() != "https"
        || next.port_or_known_default() != Some(443)
        || !next.username().is_empty()
        || next.password().is_some()
    {
        return false;
    }
    let host = next.host_str().map(normalize_host).unwrap_or_default();
    host == "github.com"
        || host == "githubusercontent.com"
        || host.ends_with(".githubusercontent.com")
}

fn parse_sha256_hex(raw: &str) -> Option<String> {
    let token = raw.split_whitespace().next()?;
    let candidate = token
        .strip_prefix("sha256:")
        .or_else(|| token.strip_prefix("SHA256:"))
        .unwrap_or(token)
        .to_ascii_lowercase();
    if candidate.len() == 64 && candidate.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(candidate)
    } else {
        None
    }
}

#[cfg(any(not(target_os = "linux"), test))]
fn sanitize_installer_filename(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.contains("..")
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err("更新安装包文件名无效".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let supported = if cfg!(target_os = "linux") {
        lower.ends_with(".appimage")
    } else {
        lower.ends_with(".exe") || lower.ends_with(".msi")
    };
    if !supported {
        return Err(if cfg!(target_os = "linux") {
            "仅支持 .AppImage 安装包".to_string()
        } else {
            "仅支持 .exe 或 .msi 安装包".to_string()
        });
    }
    Ok(trimmed.to_string())
}

fn compute_sha256_hex(bytes: &[u8]) -> String {
    let sum = digest(&SHA256, bytes);
    let mut out = String::with_capacity(64);
    for byte in sum.as_ref() {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Decodes standard RFC 4648 base64 (ignoring surrounding whitespace).
fn decode_base64_strict(raw: &str) -> Option<Vec<u8>> {
    let cleaned: Vec<u8> = raw
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() || cleaned.len() % 4 != 0 {
        return None;
    }
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for (idx, chunk) in cleaned.chunks_exact(4).enumerate() {
        let is_last = idx + 1 == cleaned.len() / 4;
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last => {
                if (b & 0x0f) != 0 {
                    return None;
                }
                out.push((a << 2) | (b >> 4));
            }
            (c_byte, b'=') if is_last => {
                let c = val(c_byte)?;
                if (c & 0x03) != 0 {
                    return None;
                }
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            }
            (b'=', _) | (_, b'=') => return None,
            (c_byte, d_byte) => {
                let c = val(c_byte)?;
                let d = val(d_byte)?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

/// Verifies a detached Ed25519 signature over `data` against `public_key_base64` (ADR-0005).
fn verify_ed25519_signature(
    signature_base64: &str,
    public_key_base64: &str,
    data: &[u8],
) -> Result<(), String> {
    let trimmed_sig = signature_base64.trim();
    if trimmed_sig.is_empty() {
        return Err("更新包缺少 Ed25519 数字签名（.ed25519.sig），已中止安装".to_string());
    }
    let key_bytes = decode_base64_strict(public_key_base64)
        .filter(|bytes| bytes.len() == 32)
        .ok_or_else(|| "内置 Ed25519 更新公钥无效".to_string())?;
    let sig_bytes = decode_base64_strict(trimmed_sig)
        .filter(|bytes| bytes.len() == 64)
        .ok_or_else(|| "更新包 Ed25519 数字签名格式无效，已中止安装".to_string())?;
    let public_key = UnparsedPublicKey::new(&ED25519, key_bytes);
    public_key
        .verify(data, &sig_bytes)
        .map_err(|_| "更新包 Ed25519 数字签名校验失败：签名与安装包内容不匹配，已中止安装".to_string())
}

fn sweep_stale_update_installers() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|s| s.starts_with(STAGED_INSTALLER_PREFIX))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(current) = std::env::var_os("APPIMAGE").map(std::path::PathBuf::from) {
        if let Some(parent) = current.parent() {
            if let Ok(entries) = std::fs::read_dir(parent) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if name
                        .to_str()
                        .is_some_and(|s| s.starts_with(".MenuBarMijia-update-") && s.ends_with(".AppImage"))
                    {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

#[cfg(any(windows, test))]
fn elevated_launch_powershell_command(is_msi: bool) -> &'static str {
    if is_msi {
        "Start-Process -FilePath 'msiexec.exe' -ArgumentList @('/i', $env:MIJIA_INSTALLER_PATH) -Verb RunAs -ErrorAction Stop"
    } else {
        "Start-Process -FilePath $env:MIJIA_INSTALLER_PATH -Verb RunAs -ErrorAction Stop"
    }
}

#[cfg(windows)]
fn launch_installer(installer_path: &std::path::Path) -> Result<(), String> {
    let is_msi = installer_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("msi"));
    let mut cmd = if is_msi {
        let mut c = std::process::Command::new("msiexec");
        c.arg("/i").arg(installer_path);
        c
    } else {
        std::process::Command::new(installer_path)
    };
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::sleep(Duration::from_millis(250));
            if let Ok(Some(status)) = child.try_wait() {
                if !status.success() {
                    return Err(format!("安装程序未能正常启动（退出码 {:?}）", status.code()));
                }
            }
            Ok(())
        }
        Err(err) if err.raw_os_error() == Some(740) => {
            // ERROR_ELEVATION_REQUIRED (740): invoke ShellExecute with -Verb RunAs so UAC prompts
            // and wait for Start-Process to finish spawning the elevated installer (or fail if declined).
            let status = std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    elevated_launch_powershell_command(is_msi),
                ])
                .env("MIJIA_INSTALLER_PATH", installer_path)
                .status()
                .map_err(|e| format!("启动安装程序失败：{e}"))?;
            if !status.success() {
                return Err(format!(
                    "启动安装程序失败（未获管理员授权或启动被取消，退出码 {:?}）",
                    status.code()
                ));
            }
            Ok(())
        }
        Err(err) => Err(format!("启动安装程序失败：{err}")),
    }
}

#[cfg(target_os = "linux")]
fn replace_running_appimage(bytes: &[u8]) -> Result<(), String> {
    let current = std::env::var_os("APPIMAGE")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| "当前不是从 AppImage 启动，无法自动替换；请手动下载新版本".to_string())?;
    if !current.exists() {
        return Err("当前 AppImage 路径不存在；请手动下载新版本".to_string());
    }
    let metadata = std::fs::metadata(&current)
        .map_err(|error| format!("无法检查当前 AppImage 权限：{error}"))?;
    if metadata.permissions().readonly() {
        return Err("当前 AppImage 所在目录不可写，请把它移动到用户目录后再更新".to_string());
    }
    let parent = current
        .parent()
        .ok_or_else(|| "当前 AppImage 没有可写目录；请手动下载新版本".to_string())?;
    let temp = parent.join(format!(".MenuBarMijia-update-{}.AppImage", std::process::id()));
    std::fs::write(&temp, bytes).map_err(|error| format!("写入新 AppImage 失败：{error}"))?;
    let mut permissions = metadata.permissions();
    use std::os::unix::fs::PermissionsExt;
    permissions.set_mode(0o755);
    if let Err(error) = std::fs::set_permissions(&temp, permissions) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("设置新 AppImage 可执行权限失败：{error}"));
    }
    if let Err(error) = std::fs::rename(&temp, &current) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("替换当前 AppImage 失败：{error}"));
    }
    std::process::Command::new(&current)
        .spawn()
        .map_err(|error| format!("启动更新后的 AppImage 失败：{error}"))?;
    Ok(())
}

#[tauri::command]
async fn install_update(app: AppHandle, asset: InstallerAssetPayload) -> Result<(), String> {
    let asset_url = validated_release_asset_url(&asset.download_url)?;
    let lower_path = asset_url.path().to_ascii_lowercase();
    let expected_extension = if cfg!(target_os = "linux") {
        ".appimage"
    } else {
        ""
    };
    if cfg!(target_os = "linux") {
        if !lower_path.ends_with(expected_extension) {
            return Err("Linux 更新包必须指向 .AppImage 文件".to_string());
        }
    } else if !lower_path.ends_with(".exe") && !lower_path.ends_with(".msi") {
        return Err("更新包地址必须指向 .exe 或 .msi 安装程序".to_string());
    }
    let sig_url = validated_release_asset_url(&asset.signature_url)?;
    if !sig_url.path().to_ascii_lowercase().ends_with(".ed25519.sig") {
        return Err("更新签名文件地址必须以 .ed25519.sig 结尾".to_string());
    }

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.stop();
            }
            if release_asset_redirect_allowed(attempt.url()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .timeout(Duration::from_secs(120))
        .user_agent("MenuBarMijia-Desktop")
        .build()
        .map_err(|err| format!("无法初始化下载客户端：{err}"))?;

    let expected_hex = if let Some(inline) = asset
        .sha256
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        parse_sha256_hex(inline).ok_or_else(|| "更新包 SHA-256 摘要格式无效".to_string())?
    } else if let Some(sidecar_raw) = asset
        .checksum_url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        let sidecar_url = validated_release_asset_url(sidecar_raw)?;
        if !sidecar_url.path().to_ascii_lowercase().ends_with(".sha256") {
            return Err("校验文件地址必须以 .sha256 结尾".to_string());
        }
        let resp = client
            .get(sidecar_url)
            .send()
            .await
            .map_err(|err| format!("下载 SHA-256 校验文件失败：{err}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载 SHA-256 校验文件失败（HTTP {}）", resp.status().as_u16()));
        }
        let text = resp
            .text()
            .await
            .map_err(|err| format!("读取 SHA-256 校验文件失败：{err}"))?;
        parse_sha256_hex(&text).ok_or_else(|| "无法解析 SHA-256 校验文件".to_string())?
    } else {
        return Err("缺少更新包 SHA-256 校验信息，已中止安装".to_string());
    };

    let sig_resp = client
        .get(sig_url)
        .send()
        .await
        .map_err(|err| format!("下载 Ed25519 更新签名失败：{err}"))?;
    if sig_resp.status().as_u16() == 404 {
        return Err("更新包缺少 Ed25519 数字签名（.ed25519.sig），已中止安装".to_string());
    }
    if !sig_resp.status().is_success() {
        return Err(format!(
            "下载 Ed25519 更新签名失败（HTTP {}）",
            sig_resp.status().as_u16()
        ));
    }
    let sig_text = sig_resp
        .text()
        .await
        .map_err(|err| format!("读取 Ed25519 更新签名失败：{err}"))?;

    let response = client
        .get(asset_url)
        .send()
        .await
        .map_err(|err| format!("下载更新安装包失败：{err}"))?;
    if !response.status().is_success() {
        return Err(format!("下载更新安装包失败（HTTP {}）", response.status().as_u16()));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|err| format!("读取更新安装包数据失败：{err}"))?;

    let actual_hex = compute_sha256_hex(&bytes);
    if actual_hex != expected_hex {
        return Err(format!(
            "安装包 SHA-256 校验失败（期望 {}…，实际 {}…），已中止安装",
            &expected_hex[..12],
            &actual_hex[..12]
        ));
    }

    verify_ed25519_signature(&sig_text, UPDATE_SIGNING_PUBLIC_KEY_BASE64, &bytes)?;

    sweep_stale_update_installers();
    #[cfg(target_os = "linux")]
    {
        replace_running_appimage(&bytes)?;
        let app_for_exit = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            app_for_exit.exit(0);
        });
        return Ok(());
    }

    #[cfg(not(target_os = "linux"))]
    let safe_name = sanitize_installer_filename(&asset.name)?;
    #[cfg(not(target_os = "linux"))]
    let installer_path = std::env::temp_dir().join(format!(
        "{STAGED_INSTALLER_PREFIX}{}-{safe_name}",
        std::process::id()
    ));
    #[cfg(not(target_os = "linux"))]
    std::fs::write(&installer_path, &bytes)
        .map_err(|err| format!("写入临时安装程序失败：{err}"))?;

    #[cfg(not(target_os = "linux"))]
    if let Err(err) = launch_installer(&installer_path) {
        let _ = std::fs::remove_file(&installer_path);
        return Err(err);
    }

    #[cfg(not(target_os = "linux"))]
    {
        let app_for_exit = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            app_for_exit.exit(0);
        });
        Ok(())
    }
}

#[tauri::command]
fn set_update_available(app: AppHandle, version: Option<String>) -> Result<(), String> {
    let shortcut_label = {
        let mut guard = TRAY_AND_HOTKEY_STATE
            .write()
            .map_err(|_| "托盘状态不可用".to_string())?;
        guard.update_version = version.clone();
        guard.shortcut_label.clone()
    };
    #[cfg(target_os = "linux")]
    {
        let _ = (app, shortcut_label);
        let guard = LINUX_TRAY_HANDLE
            .read()
            .map_err(|_| "托盘尚未就绪".to_string())?;
        let handle = guard.as_ref().ok_or_else(|| "托盘尚未就绪".to_string())?;
        handle
            .update(|tray| {
                tray.update_version = version.clone();
            })
            .ok_or_else(|| "托盘服务已关闭".to_string())?;
        return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    {
        let tray = app
            .tray_by_id("main-tray")
            .ok_or_else(|| "托盘尚未就绪".to_string())?;
        let menu = build_tray_menu(&app, shortcut_label.as_deref(), version.as_deref())
            .map_err(|error| error.to_string())?;
        tray.set_menu(Some(menu)).map_err(|error| error.to_string())
    }
}

/// Applies the user's global shortcut preference (#43), adhering to Coding Standard #3:
/// disabling immediately unregisters the system-wide hotkey; enabling or changing unregisters
/// any previous hotkey before registering the new one and surfaces conflicts as `Err`.
#[tauri::command]
fn set_global_shortcut(app: AppHandle, enabled: bool, shortcut: String) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let _ = (app, enabled, shortcut);
        Err("Wayland 下不启用全局快捷键，请使用托盘点击或面板内快捷键".to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let (old_shortcut, update_version) = {
            let guard = TRAY_AND_HOTKEY_STATE
                .read()
                .map_err(|_| "快捷键状态不可用".to_string())?;
            (guard.active_shortcut, guard.update_version.clone())
        };

        if !enabled {
            if let Some(old) = old_shortcut {
                let _ = app.global_shortcut().unregister(old);
            }
            if let Ok(mut guard) = TRAY_AND_HOTKEY_STATE.write() {
                guard.active_shortcut = None;
                guard.shortcut_label = None;
            }
            refresh_tray_chrome(&app, None, update_version.as_deref());
            return Ok(());
        }

        let (parsed, label) = parse_global_shortcut(&shortcut)?;
        if old_shortcut == Some(parsed) && app.global_shortcut().is_registered(parsed) {
            if let Ok(mut guard) = TRAY_AND_HOTKEY_STATE.write() {
                guard.shortcut_label = Some(label.clone());
            }
            refresh_tray_chrome(&app, Some(&label), update_version.as_deref());
            return Ok(());
        }

        if let Some(old) = old_shortcut {
            let _ = app.global_shortcut().unregister(old);
        }

        if let Err(err) = app.global_shortcut().register(parsed) {
            if let Ok(mut guard) = TRAY_AND_HOTKEY_STATE.write() {
                guard.active_shortcut = None;
                guard.shortcut_label = None;
            }
            refresh_tray_chrome(&app, None, update_version.as_deref());
            return Err(format!("这个组合已被其他应用占用或无法注册（{err}），换一个再试。"));
        }

        if let Ok(mut guard) = TRAY_AND_HOTKEY_STATE.write() {
            guard.active_shortcut = Some(parsed);
            guard.shortcut_label = Some(label.clone());
        }
        refresh_tray_chrome(&app, Some(&label), update_version.as_deref());
        Ok(())
    }
}

#[tauri::command]
fn get_platform_capabilities() -> PlatformCapabilities {
    platform_capabilities()
}

#[derive(Serialize)]
struct NativeHttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

#[tauri::command]
async fn native_http(
    url: String,
    method: Option<String>,
    headers: Option<HashMap<String, String>>,
    body: Option<String>,
    follow_redirects: Option<bool>,
    timeout_ms: Option<u64>,
) -> Result<NativeHttpResponse, String> {
    let allowed_origins = allowed_origins_snapshot()?;
    let parsed_url = reqwest::Url::parse(&url).map_err(|e| format!("native_http 地址无效：{e}"))?;
    check_url_allowed(&parsed_url, &allowed_origins)?;

    let follow = follow_redirects.unwrap_or(true);
    let policy = if follow {
        let redirect_origins = allowed_origins.clone();
        let original_origin = url_origin(&parsed_url).expect("validated request origin");
        reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.stop();
            }
            // Even another configured origin must not receive this request's headers or body.
            if redirect_allowed(&original_origin, attempt.url(), &redirect_origins) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        })
    } else {
        reqwest::redirect::Policy::none()
    };

    let client = reqwest::Client::builder()
        .redirect(policy)
        .timeout(Duration::from_millis(timeout_ms.unwrap_or(15_000)))
        .build()
        .map_err(|e| e.to_string())?;

    let verb = method.unwrap_or_else(|| "GET".to_string()).to_uppercase();
    let mut req = match verb.as_str() {
        "GET" => client.get(&url),
        "POST" => client.post(&url),
        "PUT" => client.put(&url),
        "PATCH" => client.patch(&url),
        "DELETE" => client.delete(&url),
        other => return Err(format!("native_http 不支持的方法：{other}")),
    };

    if let Some(hdrs) = headers {
        let mut map = HeaderMap::new();
        for (k, v) in hdrs {
            // Request framing is owned by reqwest; letting the frontend set these
            // could smuggle a second request past the URL allowlist.
            if matches!(
                k.to_ascii_lowercase().as_str(),
                "host" | "content-length" | "transfer-encoding" | "connection" | "upgrade"
            ) {
                continue;
            }
            if let (Ok(name), Ok(val)) = (HeaderName::from_str(&k), HeaderValue::from_str(&v)) {
                map.insert(name, val);
            }
        }
        req = req.headers(map);
    }

    if let Some(b) = body {
        req = req.body(b);
    }

    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    // A stopped redirect comes back as a 3xx here; surfacing it as an error is
    // clearer than handing the frontend a response from a host it may not use.
    if follow && resp.status().is_redirection() && status != 304 {
        return Err("native_http 拒绝跨来源或未授权重定向".to_string());
    }

    let mut out_headers: HashMap<String, String> = HashMap::new();
    for (name, val) in resp.headers().iter() {
        if let Ok(v_str) = val.to_str() {
            let key = name.as_str().to_lowercase();
            out_headers
                .entry(key)
                .and_modify(|existing| {
                    existing.push_str("; ");
                    existing.push_str(v_str);
                })
                .or_insert_with(|| v_str.to_string());
        }
    }

    let text = resp.text().await.map_err(|e| e.to_string())?;
    Ok(NativeHttpResponse {
        status,
        headers: out_headers,
        body: text,
    })
}

#[tauri::command]
fn set_allowed_origins(_origins: Vec<String>) -> Result<(), String> {
    Err("前端不能自行授权网络来源".into())
}

fn origin_from_endpoint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = reqwest::Url::parse(&with_scheme).ok()?;
    url_origin(&url)
}

fn requested_service_origins(assistant_url: &str, ha_url: &str) -> Result<HashSet<String>, String> {
    let mut origins = HashSet::new();
    for raw in [assistant_url, ha_url] {
        if raw.trim().is_empty() {
            continue;
        }
        let origin = origin_from_endpoint(raw)
            .ok_or_else(|| format!("invalid configured endpoint: {raw}"))?;
        origins.insert(origin);
    }
    Ok(origins)
}

fn read_origin_store(path: &std::path::Path) -> HashSet<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashSet::new();
    };
    let Ok(values) = serde_json::from_str::<Vec<String>>(&text) else {
        return HashSet::new();
    };
    values
        .into_iter()
        .filter_map(|value| normalize_extra_origin(&value))
        .collect()
}

fn write_origin_store(path: &std::path::Path, origins: &HashSet<String>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("无法保存已授权来源：{error}"))?;
    }
    let mut values: Vec<&String> = origins.iter().collect();
    values.sort();
    let body = serde_json::to_string(&values).map_err(|error| error.to_string())?;
    std::fs::write(path, body).map_err(|error| format!("无法保存已授权来源：{error}"))
}

#[cfg(test)]
fn authorization_store_path() -> Option<std::path::PathBuf> {
    None
}

#[cfg(not(test))]
fn authorization_store_path() -> Option<std::path::PathBuf> {
    if cfg!(target_os = "linux") {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config")))?;
        Some(base.join("MenuBarMijia").join("authorized-http-origins.json"))
    } else {
        let base = std::env::var_os("APPDATA")?;
        Some(std::path::PathBuf::from(base).join("MenuBarMijia").join("authorized-http-origins.json"))
    }
}

fn store_authorized(origins: &HashSet<String>) -> Result<(), String> {
    if let Some(path) = authorization_store_path() {
        write_origin_store(&path, origins)?;
    }
    let mut guard = EXTRA_ALLOWED_ORIGINS
        .write()
        .map_err(|_| "origin allowlist unavailable".to_string())?;
    *guard = origins.clone();
    Ok(())
}

fn decide_service_origins(
    current: &HashSet<String>,
    assistant_url: &str,
    ha_url: &str,
    confirm: impl Fn(&str) -> bool,
) -> Result<HashSet<String>, String> {
    let requested = requested_service_origins(assistant_url, ha_url)?;
    let mut novel: Vec<String> = requested.difference(current).cloned().collect();
    novel.sort();
    for origin in &novel {
        if !confirm(origin) {
            return Err(format!("未授权的网络来源：{origin}"));
        }
    }
    Ok(requested)
}

fn authorize_service_endpoints(
    assistant_url: &str,
    ha_url: &str,
    confirm: impl Fn(&str) -> bool,
) -> Result<(), String> {
    let current = allowed_origins_snapshot()?;
    let next = decide_service_origins(&current, assistant_url, ha_url, confirm)?;
    store_authorized(&next)
}

#[cfg(test)]
fn user_confirms_origin(_origin: &str) -> bool {
    false
}

#[cfg(all(windows, not(test)))]
fn user_confirms_origin(origin: &str) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    let text = format!(
        "允许 MenuBarMijia 连接这个地址吗？\n\n{origin}\n\n只有你在设置里填写的 Home Assistant 或 AI 服务地址才应该出现在这里。"
    );
    let text_wide: Vec<u16> = OsStr::new(&text).encode_wide().chain(std::iter::once(0)).collect();
    let title_wide: Vec<u16> = OsStr::new("MenuBarMijia").encode_wide().chain(std::iter::once(0)).collect();
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(
            hwnd: *mut std::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            utype: u32,
        ) -> i32;
    }
    const MB_YESNO: u32 = 0x0000_0004;
    const MB_ICONWARNING: u32 = 0x0000_0030;
    const MB_DEFBUTTON2: u32 = 0x0000_0100;
    const IDYES: i32 = 6;
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text_wide.as_ptr(),
            title_wide.as_ptr(),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDYES
    }
}

#[cfg(all(target_os = "linux", not(test)))]
fn user_confirms_origin(origin: &str) -> bool {
    let text = format!(
        "允许 MenuBarMijia 连接这个地址吗？\n\n{origin}\n\n只有你在设置中填写的 Home Assistant 或 AI 服务地址才应该出现在这里。"
    );
    match std::process::Command::new("zenity")
        .args(["--question", "--title", "MenuBarMijia", "--text", &text])
        .status()
    {
        Ok(status) => status.success(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::process::Command::new("kdialog")
                .args(["--title", "MenuBarMijia", "--yesno", &text])
                .status()
                .is_ok_and(|status| status.success())
        }
        Err(_) => false,
    }
}

#[cfg(all(not(windows), not(target_os = "linux"), not(test)))]
fn user_confirms_origin(_origin: &str) -> bool {
    false
}

#[tauri::command]
fn set_service_endpoints(assistant_url: String, ha_url: String) -> Result<(), String> {
    authorize_service_endpoints(&assistant_url, &ha_url, user_confirms_origin)
}

#[tauri::command]
fn secure_store_get(name: String) -> Result<Option<String>, String> {
    let entry = credential_entry(&name)?;
    match entry.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(if cfg!(target_os = "linux") {
            format!("读取 Linux Secret Service 凭据失败：{error}")
        } else {
            format!("读取 Windows 凭据失败：{error}")
        }),
    }
}

#[tauri::command]
fn secure_store_set(name: String, value: String) -> Result<(), String> {
    if value.is_empty() {
        return secure_store_delete(name);
    }
    let entry = credential_entry(&name)?;
    entry
        .set_password(&value)
        .map_err(|error| {
            if cfg!(target_os = "linux") {
                format!("写入 Linux Secret Service 凭据失败：{error}")
            } else {
                format!("写入 Windows 凭据失败：{error}")
            }
        })
}

#[tauri::command]
fn secure_store_delete(name: String) -> Result<(), String> {
    let entry = credential_entry(&name)?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(if cfg!(target_os = "linux") {
            format!("删除 Linux Secret Service 凭据失败：{error}")
        } else {
            format!("删除 Windows 凭据失败：{error}")
        }),
    }
}

#[tauri::command]
fn hide_panel(app: AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
        webview_lifecycle::mark_hidden();
    }
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    app.exit(0);
}

#[tauri::command]
fn set_pin_popover(pin: bool) {
    webview_lifecycle::set_pin_popover_state(pin);
}

static GROK_SIDE_LEFT: AtomicBool = AtomicBool::new(false);

fn panel_sidecar_on_left(room_left: f64, room_right: f64, scale: f64) -> bool {
    if room_right >= (232.0 + 20.0) * scale {
        false
    } else if room_left >= (232.0 + 12.0) * scale {
        true
    } else {
        room_left > room_right
    }
}

/// Keep the main card column fixed while reserving space for the side-mounted assistant.
#[tauri::command]
fn set_panel_height(app: AppHandle, height: f64, expanded: bool, side_left: bool) -> bool {
    let Some(window) = app.get_webview_window("main") else { return side_left };
    let monitor = window.current_monitor().ok().flatten().or_else(|| window.primary_monitor().ok().flatten());
    let scale = monitor.as_ref().map(|m| m.scale_factor()).unwrap_or(1.0);
    let screen_h = monitor.as_ref().map(|m| m.size().height as f64 / scale).unwrap_or(900.0);
    let max_h = (screen_h - 54.0 - 24.0).max(480.0);
    let target_h = if height <= 0.0 { max_h } else { height.min(max_h) };
    let old_pos = window.outer_position().unwrap_or(PhysicalPosition::new(0, 0));
    let old_size = window.outer_size().unwrap_or(PhysicalSize::new(480, 520));
    let main_width = 472.0 * scale;
    let main_x = old_pos.x as f64 + if side_left { (old_size.width as f64 - main_width - 8.0 * scale).max(0.0) } else { 0.0 };
    let left = monitor.as_ref().map(|m| m.position().x as f64).unwrap_or(0.0) + 12.0 * scale;
    let right = monitor.as_ref().map(|m| (m.position().x as f64) + m.size().width as f64).unwrap_or(1920.0 * scale) - 12.0 * scale;
    let room_right = right - main_x - main_width;
    let room_left = main_x - left;
    let on_left = panel_sidecar_on_left(room_left, room_right, scale);
    let rail_width: f64 = if expanded { 232.0 } else { 84.0 };
    let target_w = (472.0 + rail_width + 20.0).min((right - left) / scale);
    let desired_x = main_x - if on_left { (rail_width + 12.0) * scale } else { 0.0 };
    let x = desired_x.clamp(left, (right - target_w * scale).max(left));
    let top = monitor.as_ref().map(|m| m.position().y).unwrap_or(0) + (12.0 * scale) as i32;
    let y = (old_pos.y + old_size.height as i32 - (target_h * scale) as i32).max(top);
    let _ = window.set_size(tauri::LogicalSize::new(target_w, target_h));
    let _ = window.set_position(PhysicalPosition::new(x.round() as i32, y));
    GROK_SIDE_LEFT.store(on_left, Ordering::SeqCst);
    on_left
}

#[tauri::command]
async fn start_xiaomi_camera_bridge(
    did: String,
    model: String,
    local_ip: String,
    client_public: String,
    client_private: String,
    device_public: String,
    sign: String,
    vendor: String,
    uid: Option<String>,
) -> Result<String, String> {
    let _bridge_order = CAMERA_BRIDGE_LOCK.lock().await;
    let cam_ip: std::net::Ipv4Addr = local_ip
        .trim()
        .parse()
        .map_err(|_| format!("无效的局域网摄像机 IP：{local_ip}"))?;
    if !cam_ip.is_private() && !cam_ip.is_loopback() {
        return Err("仅允许局域网私有 IP 地址直连摄像机".to_string());
    }

    ensure_go2rtc_running().await?;

    let clean_did: String = did
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let raw_name = format!("cam_raw_{clean_did}");
    let h264_name = format!("cam_h264_{clean_did}");
    let mjpeg_name = format!("cam_mjpeg_{clean_did}");

    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(6))
        .build()
        .map_err(|e| e.to_string())?;

    // A camera keeps exactly one P2P session, and the relay thread dies with its old port.
    // Dropping the previous bridge first is what makes the second open work.
    stop_bridge(&http, &clean_did, &[&raw_name, &h264_name, &mjpeg_name]).await;

    let relay_port = camera_relay_port(&clean_did, cam_ip)?;

    let mut query = format!(
        "client_public={}&client_private={}&device_public={}&sign={}&vendor={}&transport=udp&subtype=sd&audio=0&model={}",
        urlencoding_simple(&client_public),
        urlencoding_simple(&client_private),
        urlencoding_simple(&device_public),
        urlencoding_simple(&sign),
        urlencoding_simple(&vendor),
        urlencoding_simple(&model)
    );
    if let Some(u) = uid.as_deref().filter(|s| !s.is_empty()) {
        query.push_str(&format!("&uid={}", urlencoding_simple(u)));
    }
    let xiaomi_url = format!("xiaomi://127.0.0.1:{relay_port}?{query}");

    put_stream(&http, &raw_name, &xiaomi_url)
        .await
        .map_err(|e| format!("注册摄像机原始流失败：{e}"))?;
    // Two transcode targets: WebRTC plays H.264 with real-time pacing (it drops late frames
    // instead of buffering), while MJPEG is the fallback that paints on the first frame.
    put_stream(&http, &h264_name, &format!("ffmpeg:{raw_name}#video=h264"))
        .await
        .map_err(|e| format!("注册摄像机 H.264 转码流失败：{e}"))?;
    put_stream(&http, &mjpeg_name, &format!("ffmpeg:{raw_name}#video=mjpeg"))
        .await
        .map_err(|e| format!("注册摄像机 MJPEG 转码流失败：{e}"))?;

    Ok(format!("{h264_name}|{mjpeg_name}"))
}

#[tauri::command]
async fn bridge_hls_camera_stream(did: String, hls_url: String) -> Result<String, String> {
    let _bridge_order = CAMERA_BRIDGE_LOCK.lock().await;
    let parsed = reqwest::Url::parse(hls_url.trim())
        .map_err(|_| "无效的 HLS 流地址".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("HLS 流地址必须使用 http 或 https 协议".to_string());
    }
    ensure_go2rtc_running().await?;
    let clean_did: String = did
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let mjpeg_name = format!("cam_mjpeg_{clean_did}");
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(6))
        .build()
        .map_err(|e| e.to_string())?;
    let _ = http
        .delete(format!(
            "http://127.0.0.1:1984/api/streams?src={}",
            urlencoding_simple(&mjpeg_name)
        ))
        .send()
        .await;
    put_stream(&http, &mjpeg_name, &format!("ffmpeg:{}#video=mjpeg", parsed.as_str()))
        .await
        .map_err(|e| format!("注册 HLS 转码流失败：{e}"))?;
    Ok(mjpeg_name)
}

#[tauri::command]
async fn stop_xiaomi_camera_bridge(did: String) -> Result<(), String> {
    let _bridge_order = CAMERA_BRIDGE_LOCK.lock().await;
    let clean_did: String = did
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| e.to_string())?;
    let raw_name = format!("cam_raw_{clean_did}");
    let h264_name = format!("cam_h264_{clean_did}");
    let mjpeg_name = format!("cam_mjpeg_{clean_did}");
    stop_bridge(&http, &clean_did, &[&raw_name, &h264_name, &mjpeg_name]).await;
    Ok(())
}

async fn put_stream(http: &reqwest::Client, name: &str, src: &str) -> Result<(), String> {
    let url = format!(
        "http://127.0.0.1:1984/api/streams?name={}&src={}",
        urlencoding_simple(name),
        urlencoding_simple(src)
    );
    let resp = http.put(&url).send().await.map_err(|e| e.to_string())?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(format!("HTTP {}", resp.status()))
    }
}

async fn stop_bridge(http: &reqwest::Client, clean_did: &str, names: &[&str]) {
    for name in names {
        let url = format!(
            "http://127.0.0.1:1984/api/streams?src={}",
            urlencoding_simple(name)
        );
        let _ = http.delete(&url).send().await;
    }
    if let Ok(mut relays) = CAMERA_RELAYS.lock() {
        if let Some(relay) = relays.remove(clean_did) {
            relay.stop.store(true, Ordering::SeqCst);
        }
    }
}

struct CameraRelay {
    port: u16,
    stop: std::sync::Arc<AtomicBool>,
}

static CAMERA_RELAYS: LazyLock<std::sync::Mutex<HashMap<String, CameraRelay>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Serializes bridge start/stop end to end: two overlapping starts for the same
/// camera otherwise interleave their stop_bridge/register sequences and the
/// newer bridge ends up deleted by the stale one (#97).
static CAMERA_BRIDGE_LOCK: LazyLock<tauri::async_runtime::Mutex<()>> =
    LazyLock::new(|| tauri::async_runtime::Mutex::new(()));

/// Reuses a live relay so reopening the panel does not renegotiate P2P from scratch.
fn camera_relay_port(clean_did: &str, cam_ip: std::net::Ipv4Addr) -> Result<u16, String> {
    let mut relays = CAMERA_RELAYS.lock().map_err(|_| "中继表不可用".to_string())?;
    if let Some(existing) = relays.get(clean_did) {
        if !existing.stop.load(Ordering::SeqCst) {
            return Ok(existing.port);
        }
    }
    relays.remove(clean_did);
    let (port, stop) = spawn_cs2_udp_relay(cam_ip)?;
    relays.insert(clean_did.to_string(), CameraRelay { port, stop });
    Ok(port)
}

fn urlencoding_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(target_os = "windows")]
async fn ensure_go2rtc_running() -> Result<(), String> {
    let local_app_data = std::env::var("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .map_err(|_| "无法读取 LOCALAPPDATA 目录".to_string())?;
    let bin_dir = local_app_data.join("MenuBarMijia").join("bin");
    let exe_path = bin_dir.join("go2rtc.exe");
    if !exe_path.exists() {
        return Err("未找到本地流媒体桥接组件 (%LOCALAPPDATA%\\MenuBarMijia\\bin\\go2rtc.exe)".to_string());
    }

    // go2rtc spawns ffmpeg for probes and transcodes; the windowless shim keeps those
    // helper processes off screen and swallows its 5 GPU-probe launches.
    let ffmpeg_bin = bin_dir.join("ffmpeg-silent.exe").to_string_lossy().replace('\\', "/");
    let desired = format!(
        "api:\n  listen: 127.0.0.1:1984\n  origin: \"*\"\nrtsp:\n  listen: 127.0.0.1:8554\nlog:\n  level: info\n  ffmpeg: error\nffmpeg:\n  bin: {ffmpeg_bin}\n"
    );
    let cfg_path = bin_dir.join("go2rtc.yaml");
    let config_changed = std::fs::read_to_string(&cfg_path).unwrap_or_default() != desired;
    if config_changed {
        std::fs::write(&cfg_path, &desired).map_err(|e| format!("写入 go2rtc 配置失败：{e}"))?;
    }

    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(800))
        .build()
        .map_err(|e| e.to_string())?;
    let running = matches!(
        http.get("http://127.0.0.1:1984/api").send().await,
        Ok(resp) if resp.status().is_success()
    );

    if running && !config_changed {
        return Ok(());
    }
    if running {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/IM", "go2rtc.exe"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        std::thread::sleep(Duration::from_millis(350));
    }

    std::process::Command::new(&exe_path)
        .arg("-c")
        .arg(&cfg_path)
        .current_dir(&bin_dir)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动 go2rtc 失败：{e}"))?;

    for _ in 0..25 {
        std::thread::sleep(Duration::from_millis(120));
        if let Ok(resp) = http.get("http://127.0.0.1:1984/api").send().await {
            if resp.status().is_success() {
                return Ok(());
            }
        }
    }
    Err("本地流媒体服务 (127.0.0.1:1984) 启动超时".to_string())
}

#[cfg(target_os = "linux")]
async fn ensure_go2rtc_running() -> Result<(), String> {
    Err("当前 Linux 版本暂不包含 Windows 摄像机流媒体桥接组件".to_string())
}

#[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
async fn ensure_go2rtc_running() -> Result<(), String> {
    Err("当前桌面版本暂不包含 Windows 摄像机流媒体桥接组件".to_string())
}

fn spawn_cs2_udp_relay(
    cam_ip: std::net::Ipv4Addr,
) -> Result<(u16, std::sync::Arc<AtomicBool>), String> {
    use std::net::{SocketAddrV4, UdpSocket};
    use std::sync::Arc;

    // Discover the local IPv4 interface that routes to cam_ip
    let probe = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    probe
        .connect(SocketAddrV4::new(cam_ip, 32108))
        .map_err(|e| e.to_string())?;
    let local_ip = match probe.local_addr().map_err(|e| e.to_string())?.ip() {
        std::net::IpAddr::V4(v4) => v4,
        _ => std::net::Ipv4Addr::UNSPECIFIED,
    };
    drop(probe);

    let octets = cam_ip.octets();
    let broadcast_ip = std::net::Ipv4Addr::new(octets[0], octets[1], octets[2], 255);

    let local_relay = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let relay_port = local_relay.local_addr().map_err(|e| e.to_string())?.port();
    local_relay
        .set_read_timeout(Some(Duration::from_millis(25)))
        .map_err(|e| e.to_string())?;

    let lan_sock = UdpSocket::bind(SocketAddrV4::new(local_ip, 0)).map_err(|e| e.to_string())?;
    lan_sock.set_broadcast(true).map_err(|e| e.to_string())?;
    lan_sock
        .set_read_timeout(Some(Duration::from_millis(25)))
        .map_err(|e| e.to_string())?;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut go2rtc_addr: Option<std::net::SocketAddr> = None;
        let mut cam_dynamic_port: u16 = 32108;
        let mut buf = [0u8; 2048];

        while !stop_for_thread.load(Ordering::SeqCst) {
            if let Ok((n, src)) = local_relay.recv_from(&mut buf) {
                go2rtc_addr = Some(src);
                if n >= 2 && buf[0] == 0xf1 && buf[1] == 0x30 {
                    let _ = lan_sock.send_to(&buf[..n], SocketAddrV4::new(broadcast_ip, 32108));
                    let _ = lan_sock.send_to(&buf[..n], SocketAddrV4::new(cam_ip, 32108));
                } else {
                    let _ = lan_sock.send_to(&buf[..n], SocketAddrV4::new(cam_ip, cam_dynamic_port));
                }
            }

            while let Ok((n, src)) = lan_sock.recv_from(&mut buf) {
                if src.ip() == std::net::IpAddr::V4(cam_ip) {
                    cam_dynamic_port = src.port();
                    if let Some(client_addr) = go2rtc_addr {
                        let _ = local_relay.send_to(&buf[..n], client_addr);
                    }
                }
            }
        }
    });

    Ok((relay_port, stop))
}

pub(crate) fn position_popover(window: &WebviewWindow, anchor: Option<PhysicalPosition<f64>>) {
    if cfg!(target_os = "linux") {
        let _ = window.center();
        return;
    }
    let win_size = window.outer_size().unwrap_or(PhysicalSize::new(480, 520));
    let win_w = win_size.width as i32;
    let win_h = win_size.height as i32;

    let monitor = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten());

    if let Some(mon) = monitor {
        let mon_pos = mon.position();
        let mon_size = mon.size();
        let scale = mon.scale_factor();
        let margin = (12.0 * scale) as i32;
        let taskbar_offset = (54.0 * scale) as i32;

        let min_x = mon_pos.x + margin;
        let max_x = (mon_pos.x + mon_size.width as i32 - win_w - margin).max(min_x);
        let min_y = mon_pos.y + margin;
        let max_y = (mon_pos.y + mon_size.height as i32 - win_h - taskbar_offset).max(min_y);

        if let Some(pos) = anchor {
            let main_w = (472.0 * scale).round() as i32;
            let main_offset = if GROK_SIDE_LEFT.load(Ordering::SeqCst) {
                (win_w - main_w - (8.0 * scale).round() as i32).max(0)
            } else {
                0
            };
            let target_x = (pos.x as i32 - main_offset - main_w / 2).clamp(min_x, max_x);
            let above_tray_y = pos.y as i32 - win_h - margin;
            let target_y = if above_tray_y >= min_y {
                above_tray_y.min(max_y)
            } else {
                max_y
            };
            let _ = window.set_position(PhysicalPosition::new(target_x, target_y));
        } else {
            let _ = window.set_position(PhysicalPosition::new(max_x, max_y));
        }
    } else if let Some(pos) = anchor {
        let x = (pos.x as i32 - win_w / 2).max(16);
        let y = (pos.y as i32 - win_h - 16).max(16);
        let _ = window.set_position(PhysicalPosition::new(x, y));
    }
}

fn main() {
    if voice_linux::run_voice_worker_if_requested() {
        return;
    }

    #[cfg(not(target_os = "linux"))]
    let default_shortcut = Shortcut::new(Some(Modifiers::ALT), Code::KeyM);
    #[cfg(not(target_os = "linux"))]
    if let Ok(mut guard) = TRAY_AND_HOTKEY_STATE.write() {
        guard.active_shortcut = Some(default_shortcut);
        guard.shortcut_label = Some("Alt+M".to_string());
    }

    #[cfg(target_os = "linux")]
    let builder = tauri::Builder::default();
    #[cfg(not(target_os = "linux"))]
    let mut builder = tauri::Builder::default();
    #[cfg(not(target_os = "linux"))]
    {
        builder = builder.plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, shortcut, event| {
                    if event.state() != ShortcutState::Pressed {
                        return;
                    }
                    let matches = TRAY_AND_HOTKEY_STATE
                        .read()
                        .ok()
                        .and_then(|guard| guard.active_shortcut)
                        .is_some_and(|active| &active == shortcut);
                    if matches {
                        ensure_or_toggle_main_window(app, None, false);
                    }
                })
                .build(),
        );
    }

    builder
        .invoke_handler(tauri::generate_handler![
            ha_snapshot,
            ha_execute,
            native_http,
            set_allowed_origins,
            set_service_endpoints,
            secure_store_get,
            secure_store_set,
            secure_store_delete,
            hide_panel,
            quit_app,
            set_panel_height,
            set_pin_popover,
            set_keep_webview_alive,
            set_update_available,
            set_global_shortcut,
            get_platform_capabilities,
            open_release_page,
            install_update,
            start_xiaomi_camera_bridge,
            bridge_hls_camera_stream,
            stop_xiaomi_camera_bridge,
            voice_get_status,
            voice_select_model,
            voice_set_custom_model_dir,
            voice_download_model,
            voice_delete_model,
            voice_start_recording,
            voice_stop_recording
        ])
        .setup(move |app| {
            sweep_stale_update_installers();
            if let Some(path) = authorization_store_path() {
                if let Ok(mut guard) = EXTRA_ALLOWED_ORIGINS.write() {
                    *guard = read_origin_store(&path);
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = app.global_shortcut().register(default_shortcut);
            if let Some(main_win) = app.get_webview_window("main") {
                #[cfg(target_os = "linux")]
                if let Some(icon) = app.default_window_icon() {
                    let _ = main_win.set_icon(icon.clone());
                }
                position_popover(&main_win, None);
                webview_lifecycle::attach_main_window_events(&main_win);
            }

            #[cfg(target_os = "linux")]
            {
                use ksni::blocking::TrayMethods;
                let icon_pixmap = app
                    .default_window_icon()
                    .map(|icon| {
                        vec![ksni::Icon {
                            width: icon.width() as i32,
                            height: icon.height() as i32,
                            data: rgba_to_argb32(icon.rgba()),
                        }]
                    })
                    .unwrap_or_default();
                let tray = LinuxTray {
                    app: app.handle().clone(),
                    icon_pixmap,
                    update_version: None,
                };
                let handle = tray
                    .assume_sni_available(true)
                    .spawn()
                    .map_err(|error| format!("无法初始化 Linux StatusNotifierItem 托盘：{error}"))?;
                if let Ok(mut guard) = LINUX_TRAY_HANDLE.write() {
                    *guard = Some(handle);
                }
                webview_lifecycle::start_idle_watcher(app.handle().clone());
            }

            #[cfg(not(target_os = "linux"))]
            {
                let menu = build_tray_menu(app.handle(), Some("Alt+M"), None)?;

                let mut tray_builder = TrayIconBuilder::with_id("main-tray")
                    .tooltip("MenuBarMijia · 菜单栏米家 (Alt+M)")
                    .menu(&menu)
                    .show_menu_on_left_click(false)
                    .on_menu_event(|app, event| match event.id.as_ref() {
                        "toggle" => ensure_or_toggle_main_window(app, None, false),
                        "update" => open_update_panel_or_page(app),
                        "quit" => app.exit(0),
                        _ => {}
                    })
                    .on_tray_icon_event(|tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            position,
                            ..
                        } = event
                        {
                            ensure_or_toggle_main_window(tray.app_handle(), Some(position), true);
                        }
                    });

                if let Some(icon) = app.default_window_icon() {
                    tray_builder = tray_builder.icon(icon.clone());
                }

                let _tray = tray_builder.build(app)?;
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while running MenuBarMijia Windows application")
        .run(|_app_handle, event| match event {
            // Keep the tray process alive after the idle Linux WebView window is destroyed.
            tauri::RunEvent::ExitRequested { code: None, api, .. } => {
                api.prevent_exit();
            }
            tauri::RunEvent::Exit => {
                voice_linux::shutdown_voice_worker();
            }
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_reserves_the_complete_expanded_footprint_at_each_scale() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            assert!(panel_sidecar_on_left(1178.0 * scale, 246.0 * scale, scale));
            assert!(!panel_sidecar_on_left(1178.0 * scale, 252.0 * scale, scale));
            assert!(panel_sidecar_on_left(244.0 * scale, 251.0 * scale, scale));
        }
    }



    fn extra(origins: &[&str]) -> HashSet<String> {
        origins
            .iter()
            .filter_map(|origin| normalize_extra_origin(origin))
            .collect()
    }

    fn allows(url: &str, origins: &[&str]) -> bool {
        let parsed = reqwest::Url::parse(url).expect("test URL");
        check_url_allowed(&parsed, &extra(origins)).is_ok()
    }

    fn test_invoke_url() -> reqwest::Url {
        if cfg!(any(windows, target_os = "android")) {
            "http://tauri.localhost".parse().expect("test app origin")
        } else {
            "tauri://localhost".parse().expect("test app origin")
        }
    }

    #[test]
    fn native_http_invoke_rejects_an_unconfigured_host() {
        let app = tauri::test::mock_builder()
            .invoke_handler(tauri::generate_handler![native_http])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("isolated IPC application");
        let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("isolated IPC window");
        let response = tauri::test::get_ipc_response(
            &window,
            tauri::webview::InvokeRequest {
                cmd: "native_http".into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: test_invoke_url(),
                body: tauri::ipc::InvokeBody::Json(serde_json::json!({
                    "url": "https://not-configured.invalid/private",
                    "method": "POST",
                    "headers": {"Authorization": "Bearer isolated-test-value"},
                    "body": "private-data",
                    "timeoutMs": 100
                })),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        );
        let error = response.expect_err("unconfigured hosts must fail before networking");
        let message = error.as_str().expect("policy error returned to the frontend");
        assert!(message.contains("not-configured.invalid"), "unexpected IPC error: {message}");
        assert!(message.contains("拒绝访问未授权来源"), "request reached transport: {message}");
    }

    #[test]
    fn allows_only_xiaomi_api_and_configured_origins() {
        assert!(allows("https://api.io.mi.com/app/home/device_list", &[]));
        assert!(allows("https://de.api.io.mi.com/app/home/device_list", &[]));
        assert!(allows(
            "https://account.xiaomi.com/longPolling/loginUrl",
            &[]
        ));
        assert!(allows("https://lp.account.xiaomi.com/lp/s?d=x", &[]));
        assert!(allows("https://miot-spec.org/miot-spec-v2/instance", &[]));
        assert!(allows(
            "https://api.deepseek.com/v1/chat/completions",
            &["https://api.deepseek.com"]
        ));
        assert!(allows("http://192.168.1.8:8123/api/", &["http://192.168.1.8:8123"]));

        assert!(!allows("https://evil.example/steal", &[]));
        assert!(!allows("https://api.io.mi.com.evil.example/app", &[]));
        assert!(!allows(
            "https://api.deepseek.com.evil.example/v1",
            &["https://api.deepseek.com"]
        ));
        assert!(!allows("file:///C:/Windows/win.ini", &[]));
    }

    #[test]
    fn built_in_services_reject_plaintext_and_alternate_ports() {
        assert!(!allows("http://api.io.mi.com/app/private", &[]));
        assert!(!allows("https://api.io.mi.com:8443/app/private", &[]));
        assert!(!allows("http://account.xiaomi.com/pass/serviceLogin", &[]));
        assert!(!allows("http://api.io.mi.com/app/private", &["http://api.io.mi.com"]));
        assert!(!allows("https://api.io.mi.com:8443/app/private", &["https://api.io.mi.com:8443"]));
    }

    #[test]
    fn configured_origins_keep_scheme_and_effective_port() {
        assert!(allows("https://api.deepseek.com/v1", &["https://api.deepseek.com:443"]));
        assert!(!allows("http://api.deepseek.com/v1", &["https://api.deepseek.com"]));
        assert!(!allows("https://api.deepseek.com:8443/v1", &["https://api.deepseek.com"]));
        assert!(allows("http://localhost:11434/api", &["http://localhost:11434"]));
        assert!(!allows("http://localhost:8123/api", &["http://localhost:11434"]));
        assert!(allows("http://[::1]:11434/api", &["http://[::1]:11434"]));
        assert!(!allows("https://user@api.io.mi.com/app", &[]));
    }

    #[test]
    fn normalizes_configured_origins_and_rejects_non_origins() {
        assert_eq!(normalize_extra_origin(" HTTPS://API.DeepSeek.com.:443/ "), Some("https://api.deepseek.com:443".to_string()));
        assert_eq!(normalize_extra_origin("http://[::1]:11434"), Some("http://[::1]:11434".to_string()));
        for invalid in ["api.deepseek.com", "https://evil.example/path", "https://evil.example?key=value", "https://evil.example#fragment", "https://user@evil.example", "file:///tmp/config", ""] {
            assert_eq!(normalize_extra_origin(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn redirects_cannot_change_origin_even_to_another_allowed_origin() {
        let origins = extra(&["https://configured.example", "http://configured.example", "https://configured.example:8443"]);
        let original = reqwest::Url::parse("https://configured.example/start").unwrap();
        let original_origin = url_origin(&original).unwrap();
        assert!(redirect_allowed(&original_origin, &reqwest::Url::parse("https://configured.example:443/next").unwrap(), &origins));
        for target in ["http://configured.example/next", "https://configured.example:8443/next", "https://api.io.mi.com/app"] {
            assert!(!redirect_allowed(&original_origin, &reqwest::Url::parse(target).unwrap(), &origins), "{target}");
        }
    }

    #[test]
    fn credential_names_are_limited_to_known_entries() {
        assert_eq!(
            allowed_credential_name("mi_session").ok(),
            Some("mi_session")
        );
        assert_eq!(allowed_credential_name("ha_token").ok(), Some("ha_token"));
        assert_eq!(
            allowed_credential_name("assistant_api_key").ok(),
            Some("assistant_api_key")
        );
        assert_eq!(
            allowed_credential_name("assistant_api_key_openrouter").ok(),
            Some("assistant_api_key_openrouter")
        );
        assert!(allowed_credential_name("arbitrary_key").is_err());
        assert!(allowed_credential_name("assistant_api_key_").is_err());
        assert!(allowed_credential_name("assistant_api_key_a/b").is_err());
    }

    #[test]
    fn allows_the_public_github_release_api_only() {
        assert!(allows(
            "https://api.github.com/repos/jryang1997/MenuBarMijia/releases/latest",
            &[]
        ));
        // The browser-facing host is opened through the OS, never proxied by native_http.
        assert!(!allows("https://github.com/jryang1997/MenuBarMijia/releases", &[]));
        assert!(!allows("https://api.github.com.evil.example/latest", &[]));
    }

    #[test]
    fn only_opens_menu_barmijia_release_pages() {
        assert!(validated_release_url(RELEASE_PAGE_URL).is_ok());
        assert!(validated_release_url(
            "https://github.com/jryang1997/MenuBarMijia/releases/tag/v1.0.7"
        )
        .is_ok());

        assert!(validated_release_url("http://github.com/jryang1997/MenuBarMijia/releases").is_err());
        assert!(validated_release_url("https://evil.example/jryang1997/MenuBarMijia/releases").is_err());
        assert!(validated_release_url("https://github.com/other/repo/releases").is_err());
        assert!(validated_release_url("https://github.com/jryang1997/MenuBarMijia").is_err());
        assert!(validated_release_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn frontend_cannot_grant_an_arbitrary_origin_and_then_request_it() {
        let _guard = ORIGIN_TEST_LOCK.lock().unwrap();
        {
            let mut guard = EXTRA_ALLOWED_ORIGINS.write().expect("allowlist lock");
            guard.clear();
        }
        let app = tauri::test::mock_builder()
            .invoke_handler(tauri::generate_handler![native_http, set_allowed_origins, set_service_endpoints])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("isolated IPC application");
        let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("isolated IPC window");
        let invoke_url = test_invoke_url();
        let _grant = tauri::test::get_ipc_response(
            &window,
            tauri::webview::InvokeRequest {
                cmd: "set_allowed_origins".into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: invoke_url.clone(),
                body: tauri::ipc::InvokeBody::Json(serde_json::json!({
                    "origins": ["https://evil.example"]
                })),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        );
        let _service = tauri::test::get_ipc_response(
            &window,
            tauri::webview::InvokeRequest {
                cmd: "set_service_endpoints".into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: invoke_url.clone(),
                body: tauri::ipc::InvokeBody::Json(serde_json::json!({
                    "assistantUrl": "https://evil.example",
                    "haUrl": ""
                })),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        );
        let response = tauri::test::get_ipc_response(
            &window,
            tauri::webview::InvokeRequest {
                cmd: "native_http".into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: invoke_url,
                body: tauri::ipc::InvokeBody::Json(serde_json::json!({
                    "url": "https://evil.example/steal",
                    "method": "POST",
                    "headers": {"Authorization": "Bearer isolated-test-value"},
                    "body": "private-data",
                    "timeoutMs": 100
                })),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        );
        EXTRA_ALLOWED_ORIGINS.write().expect("allowlist lock").clear();
        let error = response.expect_err("a frontend grant must not make native_http reach evil.example");
        let message = error.as_str().expect("policy error returned to the frontend");
        assert!(
            message.contains("拒绝访问未授权来源"),
            "frontend grant reached transport: {message}"
        );
        assert!(message.contains("evil.example"), "unexpected IPC error: {message}");
    }

    #[test]
    fn confirmation_authorizes_only_the_configured_service_origins() {
        let empty = HashSet::new();
        let granted = decide_service_origins(
            &empty,
            "HTTPS://API.DeepSeek.com:8443/v1",
            "http://[::1]:8123/api",
            |_| true,
        )
        .expect("confirmed endpoints authorize");
        assert!(check_url_allowed(
            &reqwest::Url::parse("https://api.deepseek.com:8443/v1/chat/completions").unwrap(),
            &granted
        )
        .is_ok());
        assert!(check_url_allowed(
            &reqwest::Url::parse("http://[::1]:8123/api/states").unwrap(),
            &granted
        )
        .is_ok());
        assert!(check_url_allowed(
            &reqwest::Url::parse("https://evil.example/steal").unwrap(),
            &granted
        )
        .is_err());
        assert!(check_url_allowed(
            &reqwest::Url::parse("http://api.deepseek.com:8443/v1").unwrap(),
            &granted
        )
        .is_err());

        let denied = decide_service_origins(&granted, "https://evil.example", "http://[::1]:8123/api", |_| false);
        assert!(denied.is_err());
        assert!(check_url_allowed(
            &reqwest::Url::parse("https://evil.example/steal").unwrap(),
            &granted
        )
        .is_err());

        let shrunk = decide_service_origins(&granted, "", "http://[::1]:8123/api", |_| false)
            .expect("dropping an endpoint does not need a new grant");
        assert!(check_url_allowed(
            &reqwest::Url::parse("https://api.deepseek.com:8443/v1").unwrap(),
            &shrunk
        )
        .is_err());
        assert!(check_url_allowed(
            &reqwest::Url::parse("http://[::1]:8123/api/states").unwrap(),
            &shrunk
        )
        .is_ok());
    }

    #[test]
    fn authorized_origin_store_roundtrips_exact_origins() {
        let dir = std::env::temp_dir().join(format!("menubarmijia-origins-{}", std::process::id()));
        let path = dir.join("authorized-http-origins.json");
        let mut origins = HashSet::new();
        origins.insert("https://api.deepseek.com:8443".to_string());
        origins.insert("http://[::1]:8123".to_string());
        write_origin_store(&path, &origins).expect("write store");
        assert_eq!(read_origin_store(&path), origins);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn global_shortcut_parser_accepts_modified_keys_and_function_keys_only() {
        let (alt_m, label) = parse_global_shortcut("Alt+M").expect("Alt+M is valid");
        assert_eq!(label, "Alt+M");
        assert_eq!(alt_m, Shortcut::new(Some(Modifiers::ALT), Code::KeyM));

        let (ctrl_shift_k, _) = parse_global_shortcut("Ctrl+Shift+K").expect("Ctrl+Shift+K is valid");
        assert_eq!(
            ctrl_shift_k,
            Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyK)
        );

        let (f8, _) = parse_global_shortcut("F8").expect("standalone F8 is valid");
        assert_eq!(f8, Shortcut::new(None, Code::F8));

        let (ctrl_numpad1, _) = parse_global_shortcut("Ctrl+Numpad1").expect("Ctrl+Numpad1 is valid");
        assert_eq!(ctrl_numpad1, Shortcut::new(Some(Modifiers::CONTROL), Code::Numpad1));

        for invalid in ["", "   ", "M", "1", "Space", "Ctrl+", "NotAKey"] {
            assert!(
                parse_global_shortcut(invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
    }

    #[test]
    fn tray_labels_include_shortcut_only_when_enabled() {
        assert_eq!(
            tray_labels_for_shortcut(Some("Ctrl+Alt+M")),
            (
                "打开/隐藏控制中心 (Ctrl+Alt+M)".to_string(),
                "MenuBarMijia · 菜单栏米家 (Ctrl+Alt+M)".to_string()
            )
        );
        assert_eq!(
            tray_labels_for_shortcut(None),
            (
                "打开/隐藏控制中心".to_string(),
                "MenuBarMijia · 菜单栏米家".to_string()
            )
        );
    }

    #[test]
    fn platform_capabilities_disable_global_hotkeys_on_linux() {
        let capabilities = platform_capabilities();
        if cfg!(target_os = "linux") {
            assert_eq!(capabilities.platform, "linux");
            assert!(!capabilities.global_hotkey);
            assert!(capabilities.local_voice);
        } else {
            assert!(capabilities.global_hotkey);
            assert!(!capabilities.local_voice);
        }
    }

    #[test]
    fn validates_release_asset_urls_filenames_and_sha256() {
        assert!(validated_release_asset_url(
            "https://github.com/jryang1997/MenuBarMijia/releases/download/v1.1.4/MenuBarMijia-1.1.4-windows-x64-setup.exe"
        )
        .is_ok());
        assert!(validated_release_asset_url(
            "https://github.com/jryang1997/MenuBarMijia/releases/download/v1.1.4/MenuBarMijia-1.1.4-windows-x64-setup.exe.sha256"
        )
        .is_ok());

        for bad in [
            "http://github.com/jryang1997/MenuBarMijia/releases/download/v1.1.4/setup.exe",
            "https://evil.example/jryang1997/MenuBarMijia/releases/download/v1.1.4/setup.exe",
            "https://github.com/other/repo/releases/download/v1.1.4/setup.exe",
            "https://github.com/jryang1997/MenuBarMijia/releases/tag/v1.1.4",
            "https://github.com/jryang1997/MenuBarMijia/releases/download/v1.1.4/setup.exe?foo=1",
        ] {
            assert!(validated_release_asset_url(bad).is_err(), "{bad}");
        }

        assert!(release_asset_redirect_allowed(
            &reqwest::Url::parse("https://objects.githubusercontent.com/github-production-release-asset/123").unwrap()
        ));
        assert!(!release_asset_redirect_allowed(
            &reqwest::Url::parse("https://evil.example/setup.exe").unwrap()
        ));
        assert!(!release_asset_redirect_allowed(
            &reqwest::Url::parse("http://objects.githubusercontent.com/setup.exe").unwrap()
        ));

        #[cfg(target_os = "linux")]
        assert_eq!(
            sanitize_installer_filename("MenuBarMijia-1.1.5-linux-x86_64.AppImage").ok(),
            Some("MenuBarMijia-1.1.5-linux-x86_64.AppImage".to_string())
        );
        #[cfg(not(target_os = "linux"))]
        assert_eq!(
            sanitize_installer_filename("MenuBarMijia-1.1.4-windows-x64-setup.exe").ok(),
            Some("MenuBarMijia-1.1.4-windows-x64-setup.exe".to_string())
        );
        for bad_name in [
            "../setup.exe",
            "dir/setup.exe",
            "dir\\setup.exe",
            "C:setup.exe",
            "payload.bat",
            "payload.tar.gz",
            "",
        ] {
            assert!(sanitize_installer_filename(bad_name).is_err(), "{bad_name}");
        }

        let hex = compute_sha256_hex(b"verified-windows-installer");
        assert_eq!(parse_sha256_hex(&format!("sha256:{}", hex.to_uppercase())), Some(hex.clone()));
        assert_eq!(parse_sha256_hex(&format!("{hex}  MenuBarMijia-1.1.4-windows-x64-setup.exe\n")), Some(hex));
        assert_eq!(parse_sha256_hex("sha256:1234"), None);

        // Built-in Ed25519 public key decodes to 32 bytes (ADR-0005).
        assert_eq!(
            decode_base64_strict(UPDATE_SIGNING_PUBLIC_KEY_BASE64).map(|b| b.len()),
            Some(32)
        );
        // Cross-platform CryptoKit Ed25519 signature over `b"verified-windows-installer"`.
        let test_pub_b64 = "IVL40Zt5HSRFMkLhXy6rbLfP+ntqXtMAl5YOBpiB2xI=";
        let test_sig_b64 =
            "KtT4QT0xAahlehckpgTkX9/sMX/HypxQGInJ5/dR9Nl78X8bKzLcRNNLEzDGH6y+W3CRzkGiuf1qgIs6DCQDAQ==";
        assert!(verify_ed25519_signature(
            test_sig_b64,
            test_pub_b64,
            b"verified-windows-installer"
        )
        .is_ok());
        assert!(verify_ed25519_signature(
            test_sig_b64,
            test_pub_b64,
            b"tampered-windows-installer"
        )
        .is_err());
        assert!(verify_ed25519_signature(
            test_sig_b64,
            UPDATE_SIGNING_PUBLIC_KEY_BASE64,
            b"verified-windows-installer"
        )
        .is_err());
        assert!(verify_ed25519_signature("", UPDATE_SIGNING_PUBLIC_KEY_BASE64, b"payload").is_err());
        assert!(verify_ed25519_signature("not-base64!", UPDATE_SIGNING_PUBLIC_KEY_BASE64, b"payload").is_err());

        assert!(elevated_launch_powershell_command(false).contains("-Verb RunAs"));
        assert!(elevated_launch_powershell_command(false).contains("-ErrorAction Stop"));
        assert!(elevated_launch_powershell_command(true).contains("msiexec.exe"));
        assert!(elevated_launch_powershell_command(true).contains("-Verb RunAs"));
    }

    #[test]
    fn rgba_to_argb32_converts_pixel_channels_to_network_order() {
        assert_eq!(
            rgba_to_argb32(&[0x11, 0x22, 0x33, 0xff, 0xaa, 0xbb, 0xcc, 0x80]),
            vec![0xff, 0x11, 0x22, 0x33, 0x80, 0xaa, 0xbb, 0xcc]
        );
    }
}
