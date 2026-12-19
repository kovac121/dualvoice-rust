//! Shared UI/runtime state snapshots, commands, and events for `va-app`.
//!
//! Keeps Win32 Tray, Direct2D Dynamic Island, Slint 4-page lazy Dashboard,
//! and the multi-threaded Runtime decoupled via bounded `crossbeam_channel`s.

use serde::{Deserialize, Serialize};
use va_core::app_names::CandidateChoice;
use va_core::contracts::AppEntry;

/// Dashboard page index (4-page Material Design 3 console).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DashboardPage {
    #[default]
    Console = 0,
    AppsAndAliases = 1,
    History = 2,
    SettingsAndDiagnostics = 3,
}

impl DashboardPage {
    pub fn from_index(idx: i32) -> Self {
        match idx {
            1 => Self::AppsAndAliases,
            2 => Self::History,
            3 => Self::SettingsAndDiagnostics,
            _ => Self::Console,
        }
    }
}

/// Visual/operational mode of the voice assistant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AssistantMode {
    #[default]
    Booting,
    Idle,
    WakeListening,
    Recording,
    Processing,
    Playing,
    Confirm,
    Error,
}

impl AssistantMode {
    pub fn badge_zh(self) -> &'static str {
        match self {
            Self::Booting => "初始化",
            Self::Idle => "就绪",
            Self::WakeListening => "唤醒监听",
            Self::Recording => "聆听中",
            Self::Processing => "处理中",
            Self::Playing => "语音回执",
            Self::Confirm => "待确认",
            Self::Error => "异常",
        }
    }

    pub fn accent_rgb(self) -> u32 {
        match self {
            Self::Booting => 0x8A_B4_F8,
            Self::Idle => 0x1A_73_E8,
            Self::WakeListening => 0x34_A8_53,
            Self::Recording => 0xEA_43_35,
            Self::Processing => 0xFB_BC_04,
            Self::Playing => 0xA1_42_F4,
            Self::Confirm => 0xFA_7B_17,
            Self::Error => 0xD9_30_25,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Recording | Self::Processing | Self::Playing | Self::Confirm
        )
    }
}

/// Position preference for the Dynamic Island HUD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum IslandPosition {
    #[default]
    Center,
    Top,
}

impl IslandPosition {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "top" | "top_center" | "top-center" => Self::Top,
            _ => Self::Center,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Center => "center",
            Self::Top => "top",
        }
    }
}

/// Immutable view state rendered by the native Direct2D Dynamic Island HUD.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct IslandViewState {
    pub visible: bool,
    pub mode: AssistantMode,
    pub badge: String,
    pub accent_rgb: u32,
    pub primary_text: String,
    pub secondary_text: String,
    pub level: f32,
    pub choices: Vec<CandidateChoice>,
    pub choice_token: Option<String>,
    pub confirm_prompt: String,
    pub confirm_token: Option<String>,
    pub interruptible: bool,
    pub selected_index: usize,
    pub gamepad_connected: bool,
    pub position: IslandPosition,
}

/// Status pushed to the Win32 system tray icon & context menu.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TrayStatus {
    pub mode: AssistantMode,
    pub tooltip: String,
    pub window_visible: bool,
    pub recording: bool,
    pub wake_available: bool,
    pub wake_enabled: bool,
    pub island_enabled: bool,
}

/// Bounded request history row read from `pipeline.jsonl` (max 2 MB / 100 entries).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct HistoryRecord {
    pub request_id: String,
    pub timestamp_display: String,
    pub text: String,
    pub status: String,
    pub status_label: String,
    pub message: String,
    pub elapsed_ms: f64,
    pub raw_json: String,
}

/// Latency breakdown displayed on the Console page.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct LatencyBreakdown {
    pub cold_start_ms: f64,
    pub asr_ms: f64,
    pub route_ms: f64,
    pub exec_ms: f64,
    pub tts_ms: f64,
    pub total_ms: f64,
    pub memory_mb: f64,
}

/// Settings snapshot shared between Runtime and the Slint Settings page.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RuntimeSettingsSnapshot {
    pub input_mode: String, // "system_default" or device name
    pub available_inputs: Vec<String>,
    pub tts_enabled: bool,
    pub tts_voice: String,
    pub available_voices: Vec<String>,
    pub wake_available: bool,
    pub wake_enabled: bool,
    pub island_enabled: bool,
    pub island_position: IslandPosition,
    pub gamepad_enabled: bool,
    pub gamepad_mode: String, // "readonly_hid" or "bt_mic_bridge"
    pub gamepad_binding: String,
    pub gamepad_active_binding: String,
    pub gamepad_connected: bool,
    pub gamepad_product: String,
    pub untethered_detected: bool,
    pub diagnostics_save_wav: bool,
    pub last_diagnostic_wav: String,
}

/// Full dashboard state pushed from Runtime -> lazy Slint UI (when open).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct DashboardSnapshot {
    pub mode: AssistantMode,
    pub status_line: String,
    pub partial_text: String,
    pub final_text: String,
    pub last_result_status: String,
    pub last_result_message: String,
    pub audio_level: f32,
    pub choice_token: Option<String>,
    pub choices: Vec<CandidateChoice>,
    pub selected_choice: usize,
    pub confirm_token: Option<String>,
    pub confirm_prompt: String,
    pub latency: LatencyBreakdown,
    pub apps: Vec<AppEntry>,
    pub history: Vec<HistoryRecord>,
    pub settings: RuntimeSettingsSnapshot,
}

/// Commands sent from Tray / Island / Slint Dashboard -> Runtime thread.
#[derive(Debug, Clone, PartialEq)]
pub enum AppCommand {
    StartVoice,
    StopVoice,
    ToggleVoice,
    CancelVoice,
    InterruptTts,
    SubmitText(String),
    ChooseCandidate {
        token: String,
        index: usize,
        remember: bool,
    },
    ConfirmAction {
        token: String,
        approved: bool,
    },
    AddAlias {
        app_key: String,
        alias: String,
    },
    RemoveAlias {
        alias: String,
    },
    RescanApps,
    RefreshHistory,
    ExportHistory(String),
    SetInputRoute(String),
    SetTtsEnabled(bool),
    SetTtsVoice(String),
    SetWakeEnabled(bool),
    SetIslandEnabled(bool),
    SetIslandPosition(IslandPosition),
    SetGamepadEnabled(bool),
    SetGamepadMode(String),
    SetGamepadBinding(String),
    SetDiagnosticsSaveWav(bool),
    ReplayDiagnosticWav(String),
    OpenDashboard(DashboardPage),
    HideDashboard,
    ToggleDashboard,
    Quit,
}

/// Events sent from Runtime -> UI Main Thread (Win32 Tray + Direct2D Island + lazy Slint Dashboard).
#[derive(Debug, Clone, PartialEq)]
pub enum UiUpdate {
    Tray(TrayStatus),
    Island(IslandViewState),
    Dashboard(Box<DashboardSnapshot>),
    OpenDashboard(DashboardPage),
    HideDashboard,
    ToggleDashboard,
    Quit,
}

/// Map internal status codes to concise Chinese labels (matching `gui/desktop.py`).
pub fn status_label_zh(status: &str) -> &'static str {
    match status {
        "ok" => "已确认完成",
        "degraded" => "已执行，未确认",
        "error" => "操作失败",
        "needs_choice" => "需选择应用",
        "needs_confirm" => "待语音确认",
        "clarify" => "需要说明",
        "not_found" => "未找到应用",
        "cancelled" => "已取消",
        "timeout" => "执行超时",
        "blocked" => "已拦截",
        "empty" => "未识别到内容",
        _ => "未完成",
    }
}

/// Map discovery source identifiers to Chinese labels.
pub fn source_label_zh(source: &str) -> &'static str {
    match source {
        "start_menu" => "开始菜单",
        "registry" => "应用注册",
        "uwp" => "系统应用",
        "base" => "内置应用",
        "default_browser" => "系统默认",
        "steam" => "Steam",
        _ => "本机应用",
    }
}
