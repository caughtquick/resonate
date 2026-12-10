//! Resonate Studio: Native Linux Bluetooth Headphone GUI for AirPods and Bowers & Wilkins.
//!
//! Provides the primary desktop graphical interface for inspecting battery telemetry,
//! switching Active Noise Cancellation listening modes, tuning hardware equalizers,
//! managing multipoint connections, and supervising the background daemon.

use cquifw::theme::iced_theme::style;
use cquifw::theme::{theme_subscription, Theme};
use iced::alignment::{Horizontal, Vertical};
use iced::widget::{
    button, column, container, responsive, row, rule, scrollable, slider, text, text_input, Space,
};
use iced::{Alignment, Background, Border, Color, Element, Length, Padding, Size, Task};
use resonate::gui::dbus::{
    parse_eq_gains, BwMultipointDeviceDto, PairedDeviceDto, ResonateDbusClient, ResonateStatusDto,
};
use resonate::gui::eq_canvas::{EqCanvas, BAND_FREQUENCIES, MAX_GAIN_DB, MIN_GAIN_DB};
use resonate::gui::service;
use resonate::protocols::apple_models::AppleModel;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Page {
    #[default]
    Dashboard,
    Equalizer,
    Devices,
    Settings,
    Diagnostics,
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub time: String,
    pub message: String,
    pub is_error: bool,
}

fn current_time_str() -> String {
    let now = SystemTime::now();
    let duration = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = duration.as_secs();
    let hours = (secs / 3600) % 24;
    let minutes = (secs / 60) % 60;
    let seconds = secs % 60;
    format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
}

fn main() -> iced::Result {
    let _studio_config = resonate::gui::theme::ensure_config_file();

    iced::application(
        ResonateStudio::boot,
        ResonateStudio::update,
        ResonateStudio::view,
    )
    .title(ResonateStudio::title)
    .theme(ResonateStudio::theme)
    .subscription(ResonateStudio::subscription)
    .window(iced::window::Settings {
        size: Size::new(880.0, 640.0),
        min_size: Some(Size::new(680.0, 500.0)),
        ..Default::default()
    })
    .run()
}

/// Snapshot returned by a background D-Bus + systemd status poll.
#[derive(Debug, Clone)]
pub struct PollResult {
    pub client: Option<ResonateDbusClient>,
    pub status: Result<ResonateStatusDto, String>,
    pub devices: Option<Vec<PairedDeviceDto>>,
    pub multipoint: Option<Vec<BwMultipointDeviceDto>>,
    pub service_status: (bool, String),
}

/// Polls systemd service status, D-Bus `GetStatus`, `ListDevices`, and (when requested) multipoint slots.
pub async fn poll_snapshot(
    existing_client: Option<ResonateDbusClient>,
    fetch_multipoint: bool,
) -> PollResult {
    let service_status = service::is_service_active().await;

    let client = match existing_client {
        Some(c) => c,
        None => match ResonateDbusClient::connect().await {
            Ok(c) => c,
            Err(e) => {
                return PollResult {
                    client: None,
                    status: Err(format!("D-Bus connection error: {e}")),
                    devices: None,
                    multipoint: None,
                    service_status,
                };
            }
        },
    };

    match client.get_status().await {
        Ok(status) => {
            let devices = client
                .list_devices()
                .await
                .ok()
                .map(|list| list.into_iter().filter(|d| d.is_supported()).collect());

            let multipoint = if !status.connected || status.vendor != "Bowers & Wilkins" {
                Some(Vec::new())
            } else if fetch_multipoint {
                match client.get_multipoint().await {
                    Ok((true, json)) => {
                        serde_json::from_str::<Vec<BwMultipointDeviceDto>>(&json).ok()
                    }
                    _ => None,
                }
            } else {
                None
            };

            PollResult {
                client: Some(client),
                status: Ok(status),
                devices,
                multipoint,
                service_status,
            }
        }
        Err(e) => PollResult {
            client: None,
            status: Err(e.to_string()),
            devices: None,
            multipoint: None,
            service_status,
        },
    }
}

/// Streams real-time `StateChanged` signals from the `org.headbridge.Manager` D-Bus interface.
fn dbus_state_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        16,
        |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
            use futures_lite::stream::StreamExt as _;
            use iced::futures::SinkExt as _;

            loop {
                if let Ok(client) = ResonateDbusClient::connect().await
                    && let Ok(mut stream) = client.subscribe_state_changed().await
                {
                    while let Some(msg) = stream.next().await {
                        if let Ok((json_str,)) = msg.body().deserialize::<(String,)>()
                            && let Ok(status) = serde_json::from_str::<ResonateStatusDto>(&json_str)
                            && output.send(Message::StatusReceived(status)).await.is_err()
                        {
                            return;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        },
    )
}

const BW_ANC_MODES: &[(&str, &str)] = &[
    ("Off", "off"),
    ("Pass-Through", "transparency"),
    ("Noise Cancellation", "anc"),
];

const APPLE_ANC_MODES: &[(&str, &str)] = &[
    ("Off", "off"),
    ("Transparency", "transparency"),
    ("Noise Cancellation", "anc"),
];

const APPLE_ADAPTIVE_ANC_MODES: &[(&str, &str)] = &[
    ("Off", "off"),
    ("Transparency", "transparency"),
    ("Adaptive", "adaptive"),
    ("Noise Cancellation", "anc"),
];

/// Device-aware capability and native terminology descriptor derived from [`ResonateStatusDto`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceUiProfile {
    pub connected: bool,
    pub is_apple: bool,
    pub is_bw: bool,
    pub is_audio_only: bool,
    pub is_connecting: bool,
    pub is_over_ear: bool,
    pub is_bw_5band: bool,
    pub has_anc: bool,
    pub has_adaptive: bool,
    pub supports_auto_pause: bool,
    pub supports_ear_detection: bool,
    pub supports_conv_awareness: bool,
    pub supports_one_bud_anc: bool,
    pub supports_chime_volume: bool,
    pub supports_mic_mode: bool,
    pub supports_bw_eq: bool,
    pub supports_bw_multipoint: bool,
    pub supports_bw_controls: bool,
    pub device_name: String,
    pub model_name: String,
    pub vendor: String,
    pub apple_model: AppleModel,
    pub ear_detection: bool,
    pub in_ear: bool,
    pub in_ear_primary: String,
    pub in_ear_secondary: String,
}

impl DeviceUiProfile {
    /// Builds a [`DeviceUiProfile`] from the latest daemon status snapshot.
    pub fn from_status(st: &ResonateStatusDto) -> Self {
        let connected = st.connected;
        let is_apple = connected && st.vendor == "Apple";
        let is_bw = connected && st.vendor == "Bowers & Wilkins";
        let is_audio_only = connected
            && (st.connection_state == "connected (audio only)"
                || st.connection_state == "failed");
        let is_connecting = connected && st.connection_state == "connecting";

        let apple_model = if is_apple {
            let from_model = if !st.model_name.trim().is_empty() {
                AppleModel::from_name(&st.model_name)
            } else {
                AppleModel::Unknown
            };
            if from_model != AppleModel::Unknown {
                from_model
            } else {
                AppleModel::from_name(&st.device_name)
            }
        } else {
            AppleModel::Unknown
        };

        let (
            is_over_ear,
            has_anc,
            has_adaptive,
            supports_auto_pause,
            supports_ear_detection,
            supports_conv_awareness,
            supports_one_bud_anc,
            supports_chime_volume,
            supports_mic_mode,
        ) = if is_apple {
            // Preserve full AirPods Pro 2 controls for unrecognized Apple models (backward compat).
            let caps = if apple_model == AppleModel::Unknown {
                AppleModel::Pro2.capabilities()
            } else {
                apple_model.capabilities()
            };
            let over_ear = apple_model.is_over_ear();
            (
                over_ear,
                caps.has_anc,
                caps.has_adaptive,
                caps.has_in_ear_detection,
                caps.has_ear_detection_setting,
                caps.has_conv_awareness,
                caps.has_anc && !over_ear,
                caps.has_tone_on_press,
                caps.has_mic_selection,
            )
        } else if is_bw {
            let bw_earbuds = is_bw_earbuds_name(&st.model_name)
                || is_bw_earbuds_name(&st.device_name);
            (
                !bw_earbuds,
                true,
                false,
                false,
                true,
                false,
                false,
                false,
                false,
            )
        } else {
            (false, false, false, false, false, false, false, false, false)
        };

        Self {
            connected,
            is_apple,
            is_bw,
            is_audio_only,
            is_connecting,
            is_over_ear,
            is_bw_5band: is_bw && st.bw_eq_mode == "5band",
            has_anc,
            has_adaptive,
            supports_auto_pause,
            supports_ear_detection,
            supports_conv_awareness,
            supports_one_bud_anc,
            supports_chime_volume,
            supports_mic_mode,
            supports_bw_eq: is_bw,
            supports_bw_multipoint: is_bw,
            supports_bw_controls: is_bw,
            device_name: st.device_name.clone(),
            model_name: st.model_name.clone(),
            vendor: st.vendor.clone(),
            apple_model,
            ear_detection: st.ear_detection,
            in_ear: st.in_ear,
            in_ear_primary: st.in_ear_primary.clone(),
            in_ear_secondary: st.in_ear_secondary.clone(),
        }
    }

    /// Concise vendor and resolved hardware model subtitle without duplicating `device_name`.
    pub fn model_subtitle(&self) -> Option<String> {
        if !self.connected {
            return None;
        }
        if self.is_apple {
            let model_label = if !self.model_name.trim().is_empty() {
                self.model_name.trim()
            } else if self.apple_model != AppleModel::Unknown {
                self.apple_model.display_name()
            } else {
                ""
            };
            if model_label.is_empty()
                || model_label == "AirPods / Apple Accessory"
                || model_label.eq_ignore_ascii_case(self.device_name.trim())
            {
                Some("Apple".to_string())
            } else {
                Some(format!("Apple • {model_label}"))
            }
        } else if self.is_bw {
            let raw_model = self.model_name.trim();
            if raw_model.is_empty() || raw_model.eq_ignore_ascii_case(self.device_name.trim()) {
                Some("Bowers & Wilkins".to_string())
            } else {
                let short = extract_bw_short_model(raw_model).unwrap_or(raw_model);
                if short.eq_ignore_ascii_case(self.device_name.trim()) {
                    Some("Bowers & Wilkins".to_string())
                } else {
                    Some(format!("Bowers & Wilkins • {short}"))
                }
            }
        } else if !self.vendor.trim().is_empty() {
            Some(self.vendor.trim().to_string())
        } else {
            None
        }
    }

    /// Compact device-native wear status pill `(label, is_active)` shown when live wear telemetry is present.
    pub fn wear_status_pill(&self) -> Option<(&'static str, bool)> {
        if !self.connected || !self.is_apple {
            return None;
        }
        if !self.in_ear && self.in_ear_primary.is_empty() && self.in_ear_secondary.is_empty() {
            return None;
        }
        if self.is_over_ear {
            if self.in_ear {
                Some(("On Head", true))
            } else {
                Some(("Off Head", false))
            }
        } else if self.in_ear_primary == "in_case" && self.in_ear_secondary == "in_case" {
            Some(("In Case", false))
        } else if self.in_ear {
            Some(("In Ear", true))
        } else {
            Some(("Out of Ear", false))
        }
    }

    /// Supported ANC `(display_label, dbus_arg)` pairs ordered from Off → Ambient → Adaptive → ANC.
    pub fn anc_modes(&self) -> &'static [(&'static str, &'static str)] {
        if !self.connected || !self.has_anc {
            return &[];
        }
        if self.is_bw {
            BW_ANC_MODES
        } else if self.is_apple {
            if self.has_adaptive {
                APPLE_ADAPTIVE_ANC_MODES
            } else {
                APPLE_ANC_MODES
            }
        } else {
            &[]
        }
    }

    fn canonical_anc_key(mode: &str) -> &'static str {
        match mode.trim().to_lowercase().as_str() {
            "off" => "off",
            "transparency" | "ambient" | "passthrough" | "pass-through" | "pass_through" => {
                "transparency"
            }
            "adaptive" => "adaptive",
            "anc" | "noise_cancelling" | "noise_cancellation" | "on" => "anc",
            _ => "",
        }
    }

    /// Maps an ANC mode string to its index within [`Self::anc_modes`].
    pub fn anc_mode_index(&self, mode: &str) -> usize {
        let key = Self::canonical_anc_key(mode);
        self.anc_modes()
            .iter()
            .position(|(_, k)| *k == key)
            .unwrap_or(0)
    }

    /// Formats a raw ANC mode string into the device's native display label.
    pub fn anc_mode_display(&self, mode: &str) -> String {
        let key = Self::canonical_anc_key(mode);
        if let Some((label, _)) = self.anc_modes().iter().find(|(_, k)| *k == key) {
            return (*label).to_string();
        }
        match key {
            "off" => "Off".to_string(),
            "transparency" => {
                if self.is_bw {
                    "Pass-Through".to_string()
                } else {
                    "Transparency".to_string()
                }
            }
            "adaptive" => "Adaptive".to_string(),
            "anc" => "Noise Cancellation".to_string(),
            _ if mode.trim().is_empty() => "—".to_string(),
            _ => mode.trim().to_string(),
        }
    }

    pub fn ear_detection_title(&self) -> &'static str {
        if self.is_bw {
            "Wear Sensor"
        } else {
            "Automatic Ear Detection"
        }
    }

    pub fn ear_detection_subtitle(&self) -> &'static str {
        if self.is_bw {
            "Automatically pauses and resumes playback when headphones are taken off or put on"
        } else if self.is_over_ear {
            "Detects when headphones are on or off your head"
        } else {
            "Detects when earbuds are in your ears"
        }
    }

    pub fn auto_pause_subtitle(&self) -> &'static str {
        if self.is_over_ear {
            "Pauses and resumes media when headphones are taken off"
        } else {
            "Pauses and resumes media when earbuds are removed"
        }
    }

    pub fn rename_subtitle(&self) -> &'static str {
        if self.is_apple {
            "Saved to AirPods and Bluetooth"
        } else if self.is_bw {
            "Saved as your local Bluetooth alias"
        } else {
            "Connect headphones to rename"
        }
    }
}

fn is_bw_earbuds_name(name: &str) -> bool {
    let norm: String = name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase();
    norm.contains("pi5") || norm.contains("pi6") || norm.contains("pi7") || norm.contains("pi8")
}

fn extract_bw_short_model(name: &str) -> Option<&'static str> {
    let norm: String = name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase();
    if norm.contains("px7s2e") {
        Some("Px7 S2e")
    } else if norm.contains("px7s2") {
        Some("Px7 S2")
    } else if norm.contains("px7s3") {
        Some("Px7 S3")
    } else if norm.contains("px8s2") {
        Some("Px8 S2")
    } else if norm.contains("px8") {
        Some("Px8")
    } else if norm.contains("px7") {
        Some("Px7")
    } else if norm.contains("pi8") {
        Some("Pi8")
    } else if norm.contains("pi7s2") {
        Some("Pi7 S2")
    } else if norm.contains("pi7") {
        Some("Pi7")
    } else if norm.contains("pi6") {
        Some("Pi6")
    } else if norm.contains("pi5s2") {
        Some("Pi5 S2")
    } else if norm.contains("pi5") {
        Some("Pi5")
    } else {
        None
    }
}

fn action_button_to_index(action: &str) -> usize {
    match action.to_lowercase().as_str() {
        "voice" | "assistant" => 1,
        _ => 0,
    }
}

fn action_button_index_to_arg(idx: usize) -> &'static str {
    match idx {
        1 => "voice",
        _ => "anc",
    }
}

fn standby_minutes_to_index(minutes: i32) -> usize {
    match minutes {
        ..=0 => 0,
        1..=12 => 1,
        13..=22 => 2,
        23..=45 => 3,
        _ => 4,
    }
}

fn standby_index_to_arg(idx: usize) -> &'static str {
    match idx {
        0 => "0",
        1 => "10",
        2 => "15",
        3 => "30",
        4 => "60",
        _ => "0",
    }
}

fn wear_sensitivity_to_index(val: Option<i32>) -> usize {
    match val {
        Some(1) => 0,
        Some(2) => 1,
        Some(3) => 2,
        _ => usize::MAX,
    }
}

fn wear_sensitivity_index_to_arg(idx: usize) -> &'static str {
    match idx {
        0 => "low",
        1 => "medium",
        2 => "high",
        _ => "medium",
    }
}

fn mic_mode_to_index(mode: &str) -> usize {
    match mode.to_lowercase().as_str() {
        "left" => 1,
        "right" => 2,
        _ => 0,
    }
}

fn format_db_readout(db: f32) -> String {
    if db.abs() < 0.05 {
        "0.0 dB".to_string()
    } else if db > 0.0 {
        format!("+{:.1} dB", db)
    } else {
        format!("{:.1} dB", db)
    }
}

fn tuple_action_result(
    res: Result<(bool, String), zbus::Error>,
    action_label: &str,
    clear_pending_anc: bool,
    fetch_multipoint: bool,
) -> Message {
    match res {
        Ok((true, msg)) => Message::ActionCompleted {
            message: if msg.is_empty() {
                action_label.to_string()
            } else {
                msg
            },
            is_error: false,
            refresh: true,
            clear_pending_anc,
            fetch_multipoint,
        },
        Ok((false, msg)) => Message::ActionCompleted {
            message: if msg.is_empty() {
                format!("{action_label} failed")
            } else {
                msg
            },
            is_error: true,
            refresh: true,
            clear_pending_anc,
            fetch_multipoint,
        },
        Err(e) => Message::ActionCompleted {
            message: format!("{action_label} D-Bus error: {e}"),
            is_error: true,
            refresh: true,
            clear_pending_anc,
            fetch_multipoint,
        },
    }
}

fn bool_action_result(res: Result<bool, zbus::Error>, action_label: &str) -> Message {
    match res {
        Ok(true) => Message::ActionCompleted {
            message: action_label.to_string(),
            is_error: false,
            refresh: true,
            clear_pending_anc: false,
            fetch_multipoint: false,
        },
        Ok(false) => Message::ActionCompleted {
            message: format!("{action_label} failed (unsupported or no active device)"),
            is_error: true,
            refresh: true,
            clear_pending_anc: false,
            fetch_multipoint: false,
        },
        Err(e) => Message::ActionCompleted {
            message: format!("{action_label} D-Bus error: {e}"),
            is_error: true,
            refresh: true,
            clear_pending_anc: false,
            fetch_multipoint: false,
        },
    }
}

struct ResonateStudio {
    theme: Theme,
    current_page: Page,
    client: Option<ResonateDbusClient>,
    status: ResonateStatusDto,
    paired_devices: cquifw::LoadState<Vec<PairedDeviceDto>>,
    multipoint_devices: Vec<BwMultipointDeviceDto>,
    bass_db: f32,
    treble_db: f32,
    eq_gains: [f32; 5],
    eq_dragging: bool,
    active_eq_preset: Option<&'static str>,
    chime_volume_draft: u8,
    chime_dragging: bool,
    service_active: bool,
    service_status_str: String,
    logs: Vec<LogEntry>,
    rename_draft: Option<String>,
    rename_error: Option<String>,
    rename_in_progress: bool,
    state_revision: u64,
    pending_actions: usize,
    pending_anc: Option<String>,
    toast: Option<(String, cquifw::ToastKind, Instant)>,
}

#[derive(Debug, Clone)]
pub enum Message {
    SelectPage(Page),
    PollCompleted {
        revision: u64,
        poll: PollResult,
    },
    StatusReceived(ResonateStatusDto),
    DaemonActionCompleted {
        action: &'static str,
        result: Result<(), String>,
        poll: PollResult,
    },
    ActionCompleted {
        message: String,
        is_error: bool,
        refresh: bool,
        clear_pending_anc: bool,
        fetch_multipoint: bool,
    },
    DismissToast,
    SetAnc(String),
    SetAutoPause(bool),
    SetConversationAwareness(bool),
    SetOneBudAnc(bool),
    SetWearSensor(bool),
    SetWearSensitivity(String),
    ToneBassChanged(f32),
    ToneTrebleChanged(f32),
    CommitToneEq,
    EqBandChanged(usize, f32),
    Commit5BandEq,
    ApplyEqPreset(&'static str),
    SetMicrophoneMode(String),
    ChimeVolumeChanged(u8),
    CommitChimeVolume,
    SetStandby(String),
    SetActionButton(String),
    StartRename,
    RenameDraftChanged(String),
    SubmitRename,
    CancelRename,
    RenameCompleted(Result<(bool, String), String>),
    ReconnectControls,
    ConnectDevice(String),
    DisconnectDevice,
    RefreshDevices,
    ConnectMultipoint(String),
    DisconnectMultipoint(String),
    StartDaemon,
    StopDaemon,
    RestartDaemon,
    PollTick {
        fetch_multipoint: bool,
    },
    ThemeChanged(Box<Theme>),
    NoOp,
}

impl ResonateStudio {
    fn boot() -> (Self, Task<Message>) {
        let theme = Theme::new("resonate-studio");
        let initial_logs = vec![LogEntry {
            time: current_time_str(),
            message: "Resonate Studio initialized. Connecting to D-Bus...".to_string(),
            is_error: false,
        }];

        let state = Self {
            theme,
            current_page: Page::Dashboard,
            client: None,
            status: ResonateStatusDto::default(),
            paired_devices: cquifw::LoadState::Loading,
            multipoint_devices: Vec::new(),
            bass_db: 0.0,
            treble_db: 0.0,
            eq_gains: [0.0; 5],
            eq_dragging: false,
            active_eq_preset: None,
            chime_volume_draft: 0,
            chime_dragging: false,
            service_active: false,
            service_status_str: "Checking...".to_string(),
            logs: initial_logs,
            rename_draft: None,
            rename_error: None,
            rename_in_progress: false,
            state_revision: 0,
            pending_actions: 0,
            pending_anc: None,
            toast: None,
        };

        let init_task = Task::perform(poll_snapshot(None, true), |poll| Message::PollCompleted {
            revision: 0,
            poll,
        });

        (state, init_task)
    }

    fn title(&self) -> String {
        "Resonate Studio — Headphone Control".to_string()
    }

    fn theme(&self) -> iced::Theme {
        self.theme.as_iced_theme()
    }

    fn add_log(&mut self, msg: impl Into<String>, is_error: bool) {
        let text_msg = msg.into();
        if is_error {
            self.toast = Some((text_msg.clone(), cquifw::ToastKind::Danger, Instant::now()));
        }
        self.logs.push(LogEntry {
            time: current_time_str(),
            message: text_msg,
            is_error,
        });
        if self.logs.len() > 100 {
            self.logs.remove(0);
        }
    }

    fn sync_eq_from_status(&mut self, status: &ResonateStatusDto) {
        if !status.connected {
            self.bass_db = 0.0;
            self.treble_db = 0.0;
            self.eq_gains = [0.0; 5];
            self.eq_dragging = false;
            self.active_eq_preset = None;
            return;
        }
        if self.eq_dragging {
            return;
        }
        if status.bw_eq_mode == "5band"
            && let Some(ref bands) = status.bw_eq_bands
            && bands.len() >= 5
        {
            for (i, val) in bands.iter().take(5).enumerate() {
                self.eq_gains[i] = (*val as f32 / 10.0).clamp(MIN_GAIN_DB, MAX_GAIN_DB);
            }
        } else if status.bw_bass.is_some() || status.bw_treble.is_some() {
            let b = (status.bw_bass.unwrap_or(0) as f32 / 10.0).clamp(MIN_GAIN_DB, MAX_GAIN_DB);
            let t = (status.bw_treble.unwrap_or(0) as f32 / 10.0).clamp(MIN_GAIN_DB, MAX_GAIN_DB);
            self.bass_db = b;
            self.treble_db = t;
            self.eq_gains = [b, b * 0.5, 0.0, t * 0.5, t];
        } else if !status.equalizer_preset.is_empty() {
            let (b, t) = parse_eq_gains(&status.equalizer_preset);
            self.bass_db = b.clamp(MIN_GAIN_DB, MAX_GAIN_DB);
            self.treble_db = t.clamp(MIN_GAIN_DB, MAX_GAIN_DB);
            self.eq_gains = [
                self.bass_db,
                self.bass_db * 0.5,
                0.0,
                self.treble_db * 0.5,
                self.treble_db,
            ];
        }
    }

    fn apply_status(&mut self, status: ResonateStatusDto) {
        self.sync_eq_from_status(&status);
        if !status.connected {
            self.rename_draft = None;
            self.rename_error = None;
            self.rename_in_progress = false;
            self.chime_volume_draft = 0;
            self.chime_dragging = false;
            self.multipoint_devices.clear();
        } else if !self.chime_dragging {
            self.chime_volume_draft = status.chime_volume.clamp(0, 100) as u8;
        }
        self.status = status;
    }

    fn apply_poll_result(&mut self, revision: u64, poll: PollResult) {
        self.service_active = poll.service_status.0;
        self.service_status_str = poll.service_status.1;
        let was_connected_to_daemon = self.client.is_some();

        match poll.status {
            Ok(status) => {
                if !was_connected_to_daemon {
                    self.add_log(
                        "Connected to Resonate Daemon (org.headbridge.Manager)",
                        false,
                    );
                }
                self.client = poll.client;
                if let Some(devs) = poll.devices {
                    self.paired_devices = cquifw::LoadState::Ready(devs);
                }
                if !status.connected || status.vendor != "Bowers & Wilkins" {
                    self.multipoint_devices.clear();
                } else if let Some(mp) = poll.multipoint {
                    self.multipoint_devices = mp;
                }
                if revision == self.state_revision && self.pending_actions == 0 {
                    self.apply_status(status);
                }
            }
            Err(err) => {
                if was_connected_to_daemon || self.paired_devices.is_loading() {
                    self.add_log(
                        format!("Could not connect to Resonate D-Bus daemon: {err}"),
                        true,
                    );
                }
                self.client = None;
                self.status = ResonateStatusDto::default();
                self.bass_db = 0.0;
                self.treble_db = 0.0;
                self.eq_gains = [0.0; 5];
                self.eq_dragging = false;
                self.active_eq_preset = None;
                self.chime_volume_draft = 0;
                self.chime_dragging = false;
                self.rename_draft = None;
                self.rename_error = None;
                self.rename_in_progress = false;
                self.pending_actions = 0;
                self.pending_anc = None;
                self.multipoint_devices.clear();
                self.paired_devices = cquifw::LoadState::Error(
                    "Could not connect to Resonate D-Bus daemon".to_string(),
                );
            }
        }
    }

    fn require_client(&mut self) -> Option<ResonateDbusClient> {
        if let Some(client) = &self.client {
            Some(client.clone())
        } else {
            self.add_log(
                "Cannot perform action: not connected to Resonate Daemon",
                true,
            );
            None
        }
    }

    fn begin_mutation(&mut self) {
        self.pending_actions += 1;
        self.state_revision = self.state_revision.wrapping_add(1);
    }

    fn active_device_target(&self) -> Option<String> {
        if let cquifw::LoadState::Ready(ref devs) = self.paired_devices
            && let Some(d) = devs.iter().find(|d| d.connected)
        {
            return Some(d.address.clone());
        }
        if !self.status.device_name.is_empty() {
            return Some(self.status.device_name.clone());
        }
        None
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::SelectPage(page) => {
                self.current_page = page;
                if page == Page::Devices {
                    Task::done(Message::PollTick {
                        fetch_multipoint: self.status.connected
                            && self.status.vendor == "Bowers & Wilkins",
                    })
                } else {
                    Task::none()
                }
            }
            Message::PollCompleted { revision, poll } => {
                self.apply_poll_result(revision, poll);
                Task::none()
            }
            Message::StatusReceived(status) => {
                let device_changed = self.status.connected != status.connected
                    || self.status.device_name != status.device_name;
                if !device_changed && self.pending_actions > 0 {
                    return Task::none();
                }
                let fetch_mp = device_changed
                    && self.current_page == Page::Devices
                    && status.connected
                    && status.vendor == "Bowers & Wilkins";
                self.apply_status(status);
                if device_changed {
                    Task::done(Message::PollTick {
                        fetch_multipoint: fetch_mp,
                    })
                } else {
                    Task::none()
                }
            }
            Message::DaemonActionCompleted {
                action,
                result,
                poll,
            } => {
                if let Err(e) = result {
                    self.add_log(format!("Failed to {action} resonate.service: {e}"), true);
                }
                let rev = self.state_revision;
                self.apply_poll_result(rev, poll);
                Task::none()
            }
            Message::ActionCompleted {
                message,
                is_error,
                refresh,
                clear_pending_anc,
                fetch_multipoint,
            } => {
                self.pending_actions = self.pending_actions.saturating_sub(1);
                if clear_pending_anc {
                    self.pending_anc = None;
                }
                self.state_revision = self.state_revision.wrapping_add(1);
                if !message.is_empty() {
                    self.add_log(message, is_error);
                }
                if refresh {
                    Task::done(Message::PollTick { fetch_multipoint })
                } else {
                    Task::none()
                }
            }
            Message::DismissToast => {
                self.toast = None;
                Task::none()
            }
            Message::SetAnc(mode) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.pending_anc = Some(mode.clone());
                self.begin_mutation();
                let label = format!("Set ANC mode to {mode}");
                Task::perform(
                    async move { client.set_anc(&mode).await },
                    move |res| tuple_action_result(res, &label, true, false),
                )
            }
            Message::SetAutoPause(enable) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.status.auto_pause = enable;
                self.begin_mutation();
                let label = format!("Set auto-pause: {enable}");
                Task::perform(
                    async move { client.set_auto_pause(enable).await },
                    move |res| bool_action_result(res, &label),
                )
            }
            Message::SetConversationAwareness(enable) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.status.conversation_awareness = enable;
                self.begin_mutation();
                let label = format!("Set conversation awareness: {enable}");
                Task::perform(
                    async move { client.set_conversation_awareness(enable).await },
                    move |res| bool_action_result(res, &label),
                )
            }
            Message::SetOneBudAnc(enable) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.status.one_bud_anc = enable;
                self.begin_mutation();
                let label = format!("Set one-bud ANC: {enable}");
                Task::perform(
                    async move { client.set_one_bud_anc(enable).await },
                    move |res| bool_action_result(res, &label),
                )
            }
            Message::SetWearSensor(enable) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.status.ear_detection = enable;
                self.begin_mutation();
                let label = format!("Set wear sensor: {enable}");
                Task::perform(
                    async move { client.set_wear_sensor(enable).await },
                    move |res| bool_action_result(res, &label),
                )
            }
            Message::SetWearSensitivity(level) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.status.wear_sensitivity = match level.as_str() {
                    "low" => Some(1),
                    "medium" => Some(2),
                    "high" => Some(3),
                    _ => self.status.wear_sensitivity,
                };
                self.begin_mutation();
                let label = format!("Set wear sensor sensitivity: {level}");
                Task::perform(
                    async move { client.set_wear_sensor_string(&level).await },
                    move |res| tuple_action_result(res, &label, false, false),
                )
            }
            Message::ToneBassChanged(val) => {
                let snapped = (val * 2.0).round() / 2.0;
                self.eq_dragging = true;
                self.active_eq_preset = None;
                self.bass_db = snapped.clamp(MIN_GAIN_DB, MAX_GAIN_DB);
                Task::none()
            }
            Message::ToneTrebleChanged(val) => {
                let snapped = (val * 2.0).round() / 2.0;
                self.eq_dragging = true;
                self.active_eq_preset = None;
                self.treble_db = snapped.clamp(MIN_GAIN_DB, MAX_GAIN_DB);
                Task::none()
            }
            Message::CommitToneEq => {
                self.eq_dragging = false;
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                let bass = self.bass_db;
                let treble = self.treble_db;
                let arg = format!("bass:{bass:.1},treble:{treble:.1}");
                self.begin_mutation();
                let label = format!("Updated tone controls ({arg})");
                Task::perform(
                    async move { client.set_equalizer(&arg).await },
                    move |res| tuple_action_result(res, &label, false, false),
                )
            }
            Message::EqBandChanged(idx, gain) => {
                if idx < 5 {
                    let snapped = (gain * 2.0).round() / 2.0;
                    self.eq_dragging = true;
                    self.active_eq_preset = None;
                    self.eq_gains[idx] = snapped.clamp(MIN_GAIN_DB, MAX_GAIN_DB);
                }
                Task::none()
            }
            Message::Commit5BandEq => {
                self.eq_dragging = false;
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                let g = self.eq_gains;
                let arg = format!(
                    "{:.1} {:.1} {:.1} {:.1} {:.1}",
                    g[0], g[1], g[2], g[3], g[4]
                );
                self.begin_mutation();
                let label = "Updated 5-band EQ";
                Task::perform(
                    async move { client.set_equalizer(&arg).await },
                    move |res| tuple_action_result(res, label, false, false),
                )
            }
            Message::ApplyEqPreset(preset) => {
                self.eq_dragging = false;
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                let is_5band = self.status.bw_eq_mode == "5band";
                self.active_eq_preset = Some(preset);
                let arg = if is_5band {
                    match preset {
                        "Flat" => self.eq_gains = [0.0; 5],
                        "Bass Boost" => self.eq_gains = [4.5, 2.5, 0.0, -1.0, 0.5],
                        "Vocal" => self.eq_gains = [-1.5, 0.0, 3.0, 2.5, 0.0],
                        "Treble Boost" => self.eq_gains = [0.0, -0.5, 0.5, 2.5, 4.5],
                        "Acoustic" => self.eq_gains = [2.0, 1.0, -0.5, 2.0, 3.0],
                        _ => {}
                    }
                    let g = self.eq_gains;
                    format!(
                        "{:.1} {:.1} {:.1} {:.1} {:.1}",
                        g[0], g[1], g[2], g[3], g[4]
                    )
                } else {
                    match preset {
                        "Flat" => {
                            self.bass_db = 0.0;
                            self.treble_db = 0.0;
                        }
                        "Bass Boost" => {
                            self.bass_db = 4.0;
                            self.treble_db = 0.0;
                        }
                        "Warm" => {
                            self.bass_db = 2.5;
                            self.treble_db = -1.5;
                        }
                        "Bright" => {
                            self.bass_db = -1.0;
                            self.treble_db = 3.5;
                        }
                        "V-Shape" => {
                            self.bass_db = 3.5;
                            self.treble_db = 3.0;
                        }
                        _ => {}
                    }
                    format!("bass:{:.1},treble:{:.1}", self.bass_db, self.treble_db)
                };

                self.begin_mutation();
                let label = format!("Applied equalizer preset: {preset}");
                Task::perform(
                    async move { client.set_equalizer(&arg).await },
                    move |res| tuple_action_result(res, &label, false, false),
                )
            }
            Message::SetMicrophoneMode(mode) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.status.mic_mode = mode.clone();
                self.begin_mutation();
                let label = format!("Set microphone mode: {mode}");
                Task::perform(
                    async move { client.set_microphone_mode(&mode).await },
                    move |res| bool_action_result(res, &label),
                )
            }
            Message::ChimeVolumeChanged(vol) => {
                self.chime_dragging = true;
                self.chime_volume_draft = vol.min(100);
                Task::none()
            }
            Message::CommitChimeVolume => {
                self.chime_dragging = false;
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                let vol = self.chime_volume_draft;
                self.status.chime_volume = vol as i32;
                self.begin_mutation();
                let label = format!("Set tone volume: {vol}%");
                Task::perform(
                    async move { client.set_chime_volume(vol).await },
                    move |res| bool_action_result(res, &label),
                )
            }
            Message::SetStandby(val) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.status.standby_minutes = val.parse().unwrap_or(0);
                self.begin_mutation();
                let label = format!("Set auto-standby: {val}m");
                Task::perform(
                    async move { client.set_standby(&val).await },
                    move |res| bool_action_result(res, &label),
                )
            }
            Message::SetActionButton(val) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.status.action_button = val.clone();
                self.begin_mutation();
                let label = format!("Set action button: {val}");
                Task::perform(
                    async move { client.set_action_button(&val).await },
                    move |res| tuple_action_result(res, &label, false, false),
                )
            }
            Message::StartRename => {
                if self.status.connected {
                    self.rename_draft = Some(self.status.device_name.clone());
                    self.rename_error = None;
                }
                Task::none()
            }
            Message::RenameDraftChanged(draft) => {
                self.rename_draft = Some(draft);
                self.rename_error = None;
                Task::none()
            }
            Message::CancelRename => {
                if !self.rename_in_progress {
                    self.rename_draft = None;
                    self.rename_error = None;
                }
                Task::none()
            }
            Message::SubmitRename => {
                if self.rename_in_progress {
                    return Task::none();
                }
                let draft = self.rename_draft.clone().unwrap_or_default();
                match resonate::protocols::aap::validate_device_name(&draft) {
                    Err(msg) => {
                        self.rename_error = Some(msg);
                        Task::none()
                    }
                    Ok(trimmed) => {
                        if trimmed == self.status.device_name.trim() {
                            self.rename_draft = None;
                            self.rename_error = None;
                            return Task::none();
                        }
                        let Some(client) = self.require_client() else {
                            return Task::done(Message::PollTick {
                                fetch_multipoint: false,
                            });
                        };
                        let target = trimmed.to_string();
                        self.rename_in_progress = true;
                        self.rename_error = None;
                        Task::perform(
                            async move {
                                client
                                    .rename_device(&target)
                                    .await
                                    .map_err(|e| e.to_string())
                            },
                            Message::RenameCompleted,
                        )
                    }
                }
            }
            Message::RenameCompleted(res) => {
                self.rename_in_progress = false;
                match res {
                    Ok((true, msg)) => {
                        self.rename_draft = None;
                        self.rename_error = None;
                        self.add_log(msg, false);
                        Task::done(Message::PollTick {
                            fetch_multipoint: false,
                        })
                    }
                    Ok((false, msg)) => {
                        self.rename_error = Some(msg.clone());
                        self.add_log(msg, true);
                        Task::none()
                    }
                    Err(e) => {
                        let msg = format!("Rename D-Bus error: {e}");
                        self.rename_error = Some(msg.clone());
                        self.add_log(msg, true);
                        Task::none()
                    }
                }
            }
            Message::ReconnectControls => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                let Some(target) = self.active_device_target() else {
                    self.add_log("No active device target to reconnect", true);
                    return Task::none();
                };
                self.add_log(format!("Reconnecting controls for {target}..."), false);
                self.begin_mutation();
                let label = format!("Reconnect {target}");
                Task::perform(
                    async move { client.connect_device(&target).await },
                    move |res| tuple_action_result(res, &label, false, true),
                )
            }
            Message::ConnectDevice(addr) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.add_log(format!("Connecting to {addr}..."), false);
                self.begin_mutation();
                let label = format!("Connect {addr}");
                Task::perform(
                    async move { client.connect_device(&addr).await },
                    move |res| tuple_action_result(res, &label, false, true),
                )
            }
            Message::DisconnectDevice => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.add_log("Disconnecting active device...", false);
                self.begin_mutation();
                Task::perform(
                    async move { client.disconnect_device().await },
                    |res| bool_action_result(res, "Disconnected active device"),
                )
            }
            Message::RefreshDevices => Task::done(Message::PollTick {
                fetch_multipoint: self.status.connected
                    && self.status.vendor == "Bowers & Wilkins",
            }),
            Message::ConnectMultipoint(addr) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.add_log(format!("Connecting multipoint {addr}..."), false);
                self.begin_mutation();
                let label = format!("Connect multipoint {addr}");
                Task::perform(
                    async move { client.connect_multipoint(&addr).await },
                    move |res| tuple_action_result(res, &label, false, true),
                )
            }
            Message::DisconnectMultipoint(addr) => {
                let Some(client) = self.require_client() else {
                    return Task::done(Message::PollTick {
                        fetch_multipoint: false,
                    });
                };
                self.add_log(format!("Disconnecting multipoint {addr}..."), false);
                self.begin_mutation();
                let label = format!("Disconnect multipoint {addr}");
                Task::perform(
                    async move { client.disconnect_multipoint(&addr).await },
                    move |res| tuple_action_result(res, &label, false, true),
                )
            }
            Message::StartDaemon => {
                self.add_log("Starting resonate.service...", false);
                Task::perform(
                    async {
                        let result = service::start_service().await;
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        let poll = poll_snapshot(None, true).await;
                        ("start", result, poll)
                    },
                    |(action, result, poll)| Message::DaemonActionCompleted {
                        action,
                        result,
                        poll,
                    },
                )
            }
            Message::StopDaemon => {
                self.add_log("Stopping resonate.service...", false);
                Task::perform(
                    async {
                        let result = service::stop_service().await;
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        let poll = poll_snapshot(None, false).await;
                        ("stop", result, poll)
                    },
                    |(action, result, poll)| Message::DaemonActionCompleted {
                        action,
                        result,
                        poll,
                    },
                )
            }
            Message::RestartDaemon => {
                self.add_log("Restarting resonate.service...", false);
                Task::perform(
                    async {
                        let result = service::restart_service().await;
                        tokio::time::sleep(Duration::from_millis(800)).await;
                        let poll = poll_snapshot(None, true).await;
                        ("restart", result, poll)
                    },
                    |(action, result, poll)| Message::DaemonActionCompleted {
                        action,
                        result,
                        poll,
                    },
                )
            }
            Message::PollTick { fetch_multipoint } => {
                if let Some((_, _, shown_at)) = self.toast
                    && shown_at.elapsed() >= Duration::from_secs(6)
                {
                    self.toast = None;
                }
                if self.pending_actions > 0 && !fetch_multipoint {
                    return Task::none();
                }
                let revision = self.state_revision;
                let client = self.client.clone();
                Task::perform(
                    poll_snapshot(client, fetch_multipoint),
                    move |poll| Message::PollCompleted { revision, poll },
                )
            }
            Message::ThemeChanged(new_theme) => {
                self.theme = *new_theme;
                Task::none()
            }
            Message::NoOp => Task::none(),
        }
    }

    fn subscription(&self) -> iced::Subscription<Message> {
        let theme_sub = theme_subscription("resonate-studio")
            .map(|t| Message::ThemeChanged(Box::new(t)));
        let timer_sub = iced::time::every(Duration::from_millis(2500))
            .map(|_| Message::PollTick {
                fetch_multipoint: false,
            });
        let dbus_sub = iced::Subscription::run(dbus_state_stream);

        iced::Subscription::batch(vec![theme_sub, timer_sub, dbus_sub])
    }

    fn view(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;

        responsive(move |size| {
            let compact = size.width < 720.0;
            let sidebar = self.view_sidebar(compact);

            let page_content: Element<'_, Message> = match self.current_page {
                Page::Dashboard => self.view_dashboard(compact),
                Page::Equalizer => self.view_equalizer(),
                Page::Devices => self.view_devices(),
                Page::Settings => self.view_settings(),
                Page::Diagnostics => self.view_diagnostics(),
            };

            let body: Element<'_, Message> = if let Some((ref msg, kind, _)) = self.toast {
                column![
                    cquifw::toast_banner(&self.theme, msg, kind, Message::DismissToast),
                    container(page_content)
                        .width(Length::Fill)
                        .height(Length::Fill),
                ]
                .spacing(cquifw::SPACE_MD)
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
            } else {
                page_content
            };

            let content_container = container(body)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding(if compact {
                    cquifw::SPACE_LG
                } else {
                    cquifw::SPACE_XL
                })
                .style(move |_| container::Style {
                    background: Some(Background::Color(p.bg_main)),
                    text_color: Some(p.text_primary),
                    ..Default::default()
                });

            let sidebar_divider = rule::vertical(1).style(move |_| style::divider(&self.theme));

            row![sidebar, sidebar_divider, content_container].into()
        })
        .into()
    }

    fn view_sidebar(&self, compact: bool) -> Element<'_, Message> {
        let p = &self.theme.palette;

        let logo_icon = text("󰋋")
            .size(cquifw::ControlSize::Large.icon_size())
            .font(self.theme.icon_font())
            .color(p.accent);

        let brand_header: Element<'_, Message> = if compact {
            container(logo_icon)
                .width(Length::Fill)
                .align_x(Horizontal::Center)
                .padding(Padding::from([14, 8]))
                .into()
        } else {
            let app_title = column![
                text("Resonate")
                    .size(15.0)
                    .font(self.theme.font_semibold())
                    .color(p.text_primary),
                text("Studio")
                    .size(11.5)
                    .font(self.theme.font())
                    .color(p.accent),
            ]
            .spacing(1);

            row![logo_icon, app_title]
                .spacing(10)
                .align_y(Alignment::Center)
                .padding(Padding::from([14, 16]))
                .into()
        };

        let tabs = [
            (Page::Dashboard, "󰕾", "Dashboard"),
            (Page::Equalizer, "󰓃", "Equalizer"),
            (Page::Devices, "󰂯", "Devices"),
            (Page::Settings, "󰒓", "Settings"),
            (Page::Diagnostics, "󰚌", "Diagnostics"),
        ];

        let mut nav_col = column!()
            .spacing(4)
            .padding(Padding::from([8, if compact { 8 } else { 12 }]));
        for (page, icon, name) in tabs {
            let is_selected = self.current_page == page;
            let bg = if is_selected {
                p.accent
            } else {
                Color::TRANSPARENT
            };
            let text_color = if is_selected {
                p.text_on_accent
            } else {
                p.text_secondary
            };

            let label_widget: Element<'_, Message> = if compact {
                container(
                    text(icon)
                        .size(cquifw::ControlSize::Large.icon_size())
                        .font(self.theme.icon_font())
                        .color(text_color),
                )
                .width(Length::Fill)
                .align_x(Horizontal::Center)
                .into()
            } else {
                row![
                    text(icon)
                        .size(cquifw::ControlSize::Default.icon_size())
                        .font(self.theme.icon_font())
                        .color(text_color),
                    text(name)
                        .size(cquifw::TYPE_BODY)
                        .font(self.theme.font())
                        .color(text_color),
                ]
                .spacing(cquifw::SPACE_SM)
                .align_y(Alignment::Center)
                .into()
            };

            let theme_clone = self.theme.clone();
            let btn = button(label_widget)
                .width(Length::Fill)
                .height(Length::Fixed(cquifw::HEIGHT_DEFAULT))
                .padding(Padding::from([6, if compact { 8 } else { 12 }]))
                .style(move |_theme, status| {
                    let pal = &theme_clone.palette;
                    let hover_bg = cquifw::derive_hover(pal.bg_tile, theme_clone.is_dark);
                    let pressed_bg = cquifw::derive_pressed(pal.bg_tile);
                    button::Style {
                        background: Some(Background::Color(if is_selected {
                            bg
                        } else {
                            match status {
                                button::Status::Hovered => hover_bg,
                                button::Status::Pressed => pressed_bg,
                                _ => Color::TRANSPARENT,
                            }
                        })),
                        text_color,
                        border: Border {
                            radius: cquifw::RADIUS_SM.into(),
                            ..Default::default()
                        },
                        shadow: iced::Shadow::default(),
                        snap: true,
                    }
                })
                .on_press(Message::SelectPage(page));

            nav_col = nav_col.push(btn);
        }

        let service_status_badge: Element<'_, Message> = if compact {
            let dot_color = if self.service_active {
                p.accent_green
            } else {
                p.text_disabled
            };
            container(
                container(Space::new())
                    .width(Length::Fixed(8.0))
                    .height(Length::Fixed(8.0))
                    .style(move |_| container::Style {
                        background: Some(Background::Color(dot_color)),
                        border: Border {
                            radius: 4.0.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
            )
            .width(Length::Fill)
            .align_x(Horizontal::Center)
            .padding(Padding::from([12, 8]))
            .into()
        } else {
            container(cquifw::status_pill(
                &self.theme,
                if self.service_active {
                    "Daemon Running"
                } else {
                    "Daemon Stopped"
                },
                self.service_active,
            ))
            .padding(Padding::from([12, 16]))
            .into()
        };

        container(column![
            brand_header,
            rule::horizontal(1).style(move |_| style::divider(&self.theme)),
            nav_col,
            Space::new().height(Length::Fill),
            service_status_badge,
        ])
        .width(Length::Fixed(if compact { 64.0 } else { 210.0 }))
        .height(Length::Fill)
        .style(move |_| container::Style {
            background: Some(Background::Color(p.bg_sidebar)),
            border: Border {
                color: p.border_subtle,
                width: 1.0,
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
    }

    fn view_page_header<'a>(
        &'a self,
        title: impl Into<String>,
        subtitle: Option<String>,
        trailing: Option<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let p = &self.theme.palette;
        let mut title_col = column![
            text(title.into())
                .size(cquifw::TYPE_TITLE)
                .font(self.theme.font_semibold())
                .color(p.text_primary),
        ]
        .spacing(cquifw::GAP_TEXT_STACK);

        if let Some(sub) = subtitle {
            title_col = title_col.push(
                text(sub)
                    .size(cquifw::TYPE_CAPTION)
                    .font(self.theme.font())
                    .color(p.text_muted),
            );
        }

        let mut r = row![title_col, Space::new().width(Length::Fill)]
            .spacing(cquifw::SPACE_MD)
            .align_y(Alignment::Center);
        if let Some(t) = trailing {
            r = r.push(t);
        }
        r.into()
    }

    fn view_section_label<'a>(&'a self, title: &'a str) -> Element<'a, Message> {
        let p = &self.theme.palette;
        container(
            text(title)
                .size(cquifw::TYPE_HEADLINE)
                .font(self.theme.font_semibold())
                .color(p.text_secondary),
        )
        .padding(Padding::from([0, 4]))
        .into()
    }

    fn view_battery_card<'a>(
        &'a self,
        label: &'a str,
        percent: i32,
        is_charging: bool,
        is_case: bool,
        show_charging_caption: bool,
    ) -> Element<'a, Message> {
        let p = &self.theme.palette;
        let pct = percent.clamp(0, 100) as u8;
        let mut header = row![
            text(label)
                .size(cquifw::TYPE_CAPTION)
                .font(self.theme.font())
                .color(p.text_muted),
            Space::new().width(Length::Fill),
        ]
        .align_y(Alignment::Center);

        if show_charging_caption && is_charging {
            header = header.push(
                text("Charging")
                    .size(cquifw::TYPE_CAPTION)
                    .font(self.theme.font())
                    .color(p.accent_green),
            );
        }

        cquifw::card(
            &self.theme,
            column![
                header,
                row![
                    text(format!("{pct}%"))
                        .size(20.0)
                        .font(self.theme.font_semibold())
                        .color(p.text_primary),
                    Space::new().width(Length::Fill),
                    cquifw::battery_badge(&self.theme, pct, is_charging, is_case),
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(6),
        )
    }

    fn view_dashboard(&self, compact: bool) -> Element<'_, Message> {
        let p = &self.theme.palette;
        let st = &self.status;
        let profile = DeviceUiProfile::from_status(st);

        // Hero card
        let hero_icon = container(
            text(if profile.connected { "󰋋" } else { "󰟎" })
                .size(28.0)
                .font(self.theme.icon_font())
                .color(if profile.connected && !profile.is_audio_only {
                    p.accent
                } else {
                    p.text_muted
                }),
        )
        .width(Length::Fixed(48.0))
        .height(Length::Fixed(48.0))
        .align_x(Horizontal::Center)
        .align_y(Vertical::Center)
        .style(move |_| style::tile(&self.theme));

        let (conn_label, conn_active) = if !profile.connected {
            ("Disconnected", false)
        } else if profile.is_audio_only {
            ("Audio Only", false)
        } else if profile.is_connecting {
            ("Connecting…", false)
        } else {
            ("Connected", true)
        };

        let mut pills_row = row![cquifw::status_pill(&self.theme, conn_label, conn_active)]
            .spacing(cquifw::SPACE_SM)
            .align_y(Alignment::Center);
        if let Some((wear_label, wear_active)) = profile.wear_status_pill() {
            pills_row = pills_row.push(cquifw::status_pill(&self.theme, wear_label, wear_active));
        }

        let mut hero_title = column![
            text(if !st.device_name.is_empty() {
                &st.device_name
            } else {
                "No Headphones Connected"
            })
            .size(17.0)
            .font(self.theme.font_semibold())
            .color(p.text_primary),
        ]
        .spacing(4);

        if let Some(subtitle) = profile.model_subtitle() {
            hero_title = hero_title.push(
                text(subtitle)
                    .size(cquifw::TYPE_CAPTION)
                    .font(self.theme.font())
                    .color(p.text_muted),
            );
        }
        hero_title = hero_title.push(pills_row);

        let hero_actions: Element<'_, Message> = if profile.is_audio_only {
            row![
                cquifw::primary_button(&self.theme, "Reconnect", Message::ReconnectControls),
                cquifw::subtle_button(&self.theme, "Disconnect", Message::DisconnectDevice),
            ]
            .spacing(8)
            .into()
        } else if profile.connected {
            cquifw::subtle_button(&self.theme, "Disconnect", Message::DisconnectDevice)
        } else {
            cquifw::primary_button(
                &self.theme,
                "Devices",
                Message::SelectPage(Page::Devices),
            )
        };

        let hero_card = cquifw::card(
            &self.theme,
            row![
                hero_icon,
                hero_title,
                Space::new().width(Length::Fill),
                hero_actions
            ]
            .spacing(16)
            .align_y(Alignment::Center),
        );

        let mut main_col = column![hero_card].spacing(16);

        if !profile.connected {
            main_col = main_col.push(cquifw::card(
                &self.theme,
                cquifw::empty_state(
                    &self.theme,
                    "󰋋",
                    "Connect AirPods or Bowers & Wilkins headphones to view battery telemetry, noise control, and listening settings.",
                ),
            ));
            return cquifw::scroll_pane(&self.theme, main_col);
        }

        // Battery telemetry cards
        let mut battery_items: Vec<Element<'_, Message>> = Vec::new();
        if st.battery_left.is_some() || st.battery_right.is_some() {
            if let Some(left) = st.battery_left {
                battery_items.push(self.view_battery_card(
                    "Left",
                    left,
                    st.is_charging,
                    false,
                    false,
                ));
            }
            if let Some(right) = st.battery_right {
                battery_items.push(self.view_battery_card(
                    "Right",
                    right,
                    st.is_charging,
                    false,
                    false,
                ));
            }
            if let Some(case) = st.battery_case {
                battery_items.push(self.view_battery_card("Case", case, false, true, false));
            }
        } else if let Some(pct) = st.battery_percent {
            battery_items.push(self.view_battery_card(
                "Battery",
                pct,
                st.is_charging,
                false,
                true,
            ));
        }

        if !battery_items.is_empty() {
            let battery_group: Element<'_, Message> = if compact {
                column(battery_items).spacing(12).into()
            } else {
                row(battery_items).spacing(12).into()
            };
            main_col = main_col.push(battery_group);
        }

        // Noise Control selector
        let anc_modes = profile.anc_modes();
        if !anc_modes.is_empty() {
            let effective_anc = self.pending_anc.as_deref().unwrap_or(&st.noise_mode);
            let current_anc_idx = profile.anc_mode_index(effective_anc);
            let anc_readout = if self.pending_anc.is_some() {
                "Switching…".to_string()
            } else {
                profile.anc_mode_display(&st.noise_mode)
            };
            let labels: Vec<&str> = anc_modes.iter().map(|(label, _)| *label).collect();
            let anc_segmented = cquifw::segmented_bar(
                &self.theme,
                &labels,
                current_anc_idx,
                move |idx| {
                    let arg = anc_modes.get(idx).map(|(_, a)| *a).unwrap_or("off");
                    Message::SetAnc(arg.to_string())
                },
            );

            let anc_card = cquifw::card(
                &self.theme,
                column![
                    row![
                        text("Noise Control")
                            .size(14.5)
                            .font(self.theme.font_semibold())
                            .color(p.text_primary),
                        Space::new().width(Length::Fill),
                        text(anc_readout)
                            .size(12.0)
                            .font(self.theme.font())
                            .color(p.accent),
                    ]
                    .align_y(Alignment::Center),
                    anc_segmented,
                ]
                .spacing(12),
            );
            main_col = main_col.push(anc_card);
        }

        // Unified Controls section
        let mut control_rows: Vec<Element<'_, Message>> = Vec::new();
        if profile.supports_auto_pause {
            control_rows.push(cquifw::grouped_row(
                &self.theme,
                "Smart Auto-Pause",
                Some(profile.auto_pause_subtitle()),
                cquifw::toggle_switch(&self.theme, st.auto_pause, Message::SetAutoPause),
            ));
        }

        if profile.supports_ear_detection {
            control_rows.push(cquifw::grouped_row(
                &self.theme,
                profile.ear_detection_title(),
                Some(profile.ear_detection_subtitle()),
                cquifw::toggle_switch(&self.theme, st.ear_detection, Message::SetWearSensor),
            ));
        }

        if profile.supports_conv_awareness {
            control_rows.push(cquifw::grouped_row(
                &self.theme,
                "Conversation Awareness",
                Some("Lowers media volume and enhances voices when you speak"),
                cquifw::toggle_switch(
                    &self.theme,
                    st.conversation_awareness,
                    Message::SetConversationAwareness,
                ),
            ));
        }

        if profile.supports_one_bud_anc {
            control_rows.push(cquifw::grouped_row(
                &self.theme,
                "One-AirPod ANC",
                Some("Allow noise control while wearing only one earbud"),
                cquifw::toggle_switch(&self.theme, st.one_bud_anc, Message::SetOneBudAnc),
            ));
        }

        if !control_rows.is_empty() {
            main_col = main_col
                .push(self.view_section_label("Controls"))
                .push(cquifw::grouped_section(&self.theme, control_rows));
        }

        cquifw::scroll_pane(&self.theme, main_col)
    }

    fn view_equalizer(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;
        let profile = DeviceUiProfile::from_status(&self.status);

        let subtitle = if profile.is_bw_5band {
            "5-band hardware parametric equalizer (60 Hz – 12 kHz)"
        } else if profile.supports_bw_eq {
            "2-band hardware Bass & Treble tone controls"
        } else if profile.is_apple {
            "Apple headphones do not expose hardware EQ over Bluetooth"
        } else {
            "Hardware equalizer and tone controls"
        };

        let header = self.view_page_header("Equalizer", Some(subtitle.to_string()), None);

        if !profile.connected {
            let page_col = column![
                header,
                cquifw::card(
                    &self.theme,
                    column![
                        cquifw::empty_state(
                            &self.theme,
                            "󰓃",
                            "Connect Bowers & Wilkins headphones to tune equalizer and tone presets.",
                        ),
                        container(cquifw::primary_button(
                            &self.theme,
                            "View Devices",
                            Message::SelectPage(Page::Devices),
                        ))
                        .width(Length::Fill)
                        .align_x(Horizontal::Center),
                    ]
                    .spacing(cquifw::SPACE_MD),
                ),
            ]
            .spacing(16);
            return cquifw::scroll_pane(&self.theme, page_col);
        }

        if !profile.supports_bw_eq {
            let page_col = column![
                header,
                cquifw::card(
                    &self.theme,
                    cquifw::empty_state(
                        &self.theme,
                        "󰓃",
                        "Hardware equalizer controls are not supported on Apple AirPods & Beats over AAP.",
                    ),
                ),
            ]
            .spacing(16);
            return cquifw::scroll_pane(&self.theme, page_col);
        }

        let is_5band = profile.is_bw_5band;
        let curve_gains = if is_5band {
            self.eq_gains
        } else {
            [
                self.bass_db,
                self.bass_db * 0.5,
                0.0,
                self.treble_db * 0.5,
                self.treble_db,
            ]
        };

        let canvas_widget = iced::widget::canvas(EqCanvas {
            gains: curve_gains,
            theme: self.theme.clone(),
            interactive: is_5band,
            on_change: Message::EqBandChanged,
            on_release: || Message::Commit5BandEq,
        })
        .width(Length::Fill)
        .height(Length::Fixed(220.0));

        let canvas_card = cquifw::card(&self.theme, canvas_widget);

        let controls_card = if is_5band {
            let mut sliders_row = row!().spacing(16).width(Length::Fill);
            for (idx, &freq) in BAND_FREQUENCIES.iter().enumerate() {
                let gain = self.eq_gains[idx];
                let gain_str = format_db_readout(gain);

                let s = slider(MIN_GAIN_DB..=MAX_GAIN_DB, gain, move |val| {
                    Message::EqBandChanged(idx, val)
                })
                .step(0.5_f32)
                .on_release(Message::Commit5BandEq);

                let col = column![
                    text(freq)
                        .size(12.0)
                        .font(self.theme.font())
                        .color(p.text_secondary),
                    s,
                    text(gain_str)
                        .size(11.5)
                        .font(self.theme.font())
                        .color(p.accent),
                ]
                .spacing(8)
                .align_x(Alignment::Center)
                .width(Length::Fill);

                sliders_row = sliders_row.push(col);
            }
            cquifw::card(&self.theme, sliders_row)
        } else {
            let bass_col = column![
                row![
                    text("Bass")
                        .size(13.0)
                        .font(self.theme.font())
                        .color(p.text_primary),
                    Space::new().width(Length::Fill),
                    text(format_db_readout(self.bass_db))
                        .size(12.0)
                        .font(self.theme.font())
                        .color(p.accent),
                ]
                .align_y(Alignment::Center),
                slider(
                    MIN_GAIN_DB..=MAX_GAIN_DB,
                    self.bass_db,
                    Message::ToneBassChanged,
                )
                .step(0.5_f32)
                .on_release(Message::CommitToneEq),
            ]
            .spacing(8)
            .width(Length::Fill);

            let treble_col = column![
                row![
                    text("Treble")
                        .size(13.0)
                        .font(self.theme.font())
                        .color(p.text_primary),
                    Space::new().width(Length::Fill),
                    text(format_db_readout(self.treble_db))
                        .size(12.0)
                        .font(self.theme.font())
                        .color(p.accent),
                ]
                .align_y(Alignment::Center),
                slider(
                    MIN_GAIN_DB..=MAX_GAIN_DB,
                    self.treble_db,
                    Message::ToneTrebleChanged,
                )
                .step(0.5_f32)
                .on_release(Message::CommitToneEq),
            ]
            .spacing(8)
            .width(Length::Fill);

            let hw_label = if self.status.equalizer_preset.is_empty() {
                "Hardware: Flat (0 dB)".to_string()
            } else {
                format!("Hardware: {}", self.status.equalizer_preset)
            };

            cquifw::card(
                &self.theme,
                column![
                    row![bass_col, treble_col].spacing(24).width(Length::Fill),
                    text(hw_label)
                        .size(cquifw::TYPE_CAPTION)
                        .font(self.theme.font())
                        .color(p.text_muted),
                ]
                .spacing(12),
            )
        };

        let presets = if is_5band {
            vec!["Flat", "Bass Boost", "Vocal", "Treble Boost", "Acoustic"]
        } else {
            vec!["Flat", "Bass Boost", "Warm", "Bright", "V-Shape"]
        };

        let selected_preset = self
            .active_eq_preset
            .filter(|pr| presets.contains(pr))
            .or_else(|| {
                presets
                    .iter()
                    .find(|&&pr| pr == self.status.equalizer_preset)
                    .copied()
            });

        let presets_row = row![
            cquifw::dropdown(&self.theme, presets, selected_preset, Message::ApplyEqPreset),
            Space::new().width(Length::Fill),
            cquifw::ghost_button(
                &self.theme,
                text("Reset")
                    .size(cquifw::TYPE_CAPTION)
                    .font(self.theme.font())
                    .color(p.danger),
                Message::ApplyEqPreset("Flat"),
            ),
        ]
        .spacing(cquifw::SPACE_SM)
        .align_y(Alignment::Center);

        let presets_card = cquifw::card(
            &self.theme,
            column![
                text(if is_5band {
                    "5-Band Equalizer Presets"
                } else {
                    "Tone Control Presets"
                })
                .size(13.5)
                .font(self.theme.font_semibold())
                .color(p.text_primary),
                presets_row,
            ]
            .spacing(10),
        );

        let mut page_col = column![header].spacing(16);
        if profile.is_audio_only {
            page_col = page_col.push(cquifw::card(
                &self.theme,
                row![
                    text("󰌙")
                        .size(16.0)
                        .font(self.theme.icon_font())
                        .color(p.warning),
                    text("BLE controls are currently offline (Audio Only). Reconnect controls to sync hardware EQ.")
                        .size(cquifw::TYPE_CAPTION)
                        .font(self.theme.font())
                        .color(p.text_secondary),
                    Space::new().width(Length::Fill),
                    cquifw::primary_button(
                        &self.theme,
                        "Reconnect",
                        Message::ReconnectControls,
                    ),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            ));
        }

        page_col = page_col
            .push(canvas_card)
            .push(controls_card)
            .push(presets_card);

        cquifw::scroll_pane(&self.theme, page_col)
    }

    fn view_devices(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;
        let profile = DeviceUiProfile::from_status(&self.status);

        let header = self.view_page_header(
            "Devices",
            Some("Switch paired headphones and manage Bluetooth connections".to_string()),
            Some(cquifw::subtle_button(
                &self.theme,
                "Refresh",
                Message::RefreshDevices,
            )),
        );

        let paired_section_label = self.view_section_label("Paired Headphones");
        let active_target = self.active_device_target();

        let devices_view = cquifw::load_state_view(
            &self.theme,
            &self.paired_devices,
            "No paired Bluetooth headphones found",
            "Loading paired devices...",
            |devs| {
                if devs.is_empty() {
                    return cquifw::card(
                        &self.theme,
                        cquifw::empty_state(
                            &self.theme,
                            "󰂲",
                            "No paired Bluetooth headphones found",
                        ),
                    );
                }

                let mut devices_col = column!().spacing(10);
                for dev in devs {
                    let addr = dev.address.clone();
                    let is_conn = dev.connected;
                    let is_active_audio_only = is_conn
                        && profile.is_audio_only
                        && (active_target.as_deref() == Some(dev.address.as_str())
                            || dev.name == self.status.device_name);

                    let pill = if is_active_audio_only {
                        cquifw::status_pill(&self.theme, "Audio Only", false)
                    } else {
                        cquifw::status_pill(
                            &self.theme,
                            if is_conn { "Connected" } else { "Paired" },
                            is_conn,
                        )
                    };

                    let action_controls: Element<'_, Message> = if is_active_audio_only {
                        row![
                            cquifw::primary_button(
                                &self.theme,
                                "Reconnect",
                                Message::ReconnectControls,
                            ),
                            cquifw::subtle_button(
                                &self.theme,
                                "Disconnect",
                                Message::DisconnectDevice,
                            ),
                        ]
                        .spacing(8)
                        .into()
                    } else if is_conn {
                        cquifw::subtle_button(
                            &self.theme,
                            "Disconnect",
                            Message::DisconnectDevice,
                        )
                    } else {
                        cquifw::primary_button(
                            &self.theme,
                            "Connect",
                            Message::ConnectDevice(addr),
                        )
                    };

                    let row_item = row![
                        container(
                            text("󰋋")
                                .size(20.0)
                                .font(self.theme.icon_font())
                                .color(if is_conn { p.accent } else { p.text_muted }),
                        )
                        .width(Length::Fixed(36.0))
                        .height(Length::Fixed(36.0))
                        .align_x(Horizontal::Center)
                        .align_y(Vertical::Center)
                        .style(move |_| style::tile(&self.theme)),
                        column![
                            text(&dev.name)
                                .size(14.0)
                                .font(self.theme.font_semibold())
                                .color(p.text_primary),
                            row![
                                text(&dev.address)
                                    .size(11.0)
                                    .font(self.theme.font())
                                    .color(p.text_muted),
                                text(format!("• {}", dev.vendor_display()))
                                    .size(11.0)
                                    .font(self.theme.font())
                                    .color(p.text_muted),
                            ]
                            .spacing(8),
                        ]
                        .spacing(2),
                        Space::new().width(Length::Fill),
                        pill,
                        action_controls,
                    ]
                    .spacing(12)
                    .align_y(Alignment::Center);

                    devices_col = devices_col.push(cquifw::card(&self.theme, row_item));
                }
                devices_col.into()
            },
        );

        let mut page_col = column![header, paired_section_label, devices_view].spacing(14);

        if profile.supports_bw_multipoint {
            page_col = page_col.push(self.view_section_label("Headphone Multipoint"));

            if !self.multipoint_devices.is_empty() {
                let mut mp_col = column!().spacing(10);
                for slot in &self.multipoint_devices {
                    let target = if !slot.address.is_empty() {
                        slot.address.clone()
                    } else {
                        slot.id.to_string()
                    };
                    let is_conn = slot.connected;

                    let slot_row = row![
                        container(
                            text("󰂱")
                                .size(20.0)
                                .font(self.theme.icon_font())
                                .color(if is_conn { p.accent } else { p.text_muted }),
                        )
                        .width(Length::Fixed(36.0))
                        .height(Length::Fixed(36.0))
                        .align_x(Horizontal::Center)
                        .align_y(Vertical::Center)
                        .style(move |_| style::tile(&self.theme)),
                        column![
                            text(&slot.name)
                                .size(14.0)
                                .font(self.theme.font_semibold())
                                .color(p.text_primary),
                            text(if slot.address.is_empty() {
                                format!("Slot {}", slot.id)
                            } else {
                                format!("Slot {} • {}", slot.id, slot.address)
                            })
                            .size(11.0)
                            .font(self.theme.font())
                            .color(p.text_muted),
                        ]
                        .spacing(2),
                        Space::new().width(Length::Fill),
                        cquifw::status_pill(
                            &self.theme,
                            if is_conn { "Connected" } else { "Paired" },
                            is_conn,
                        ),
                        if is_conn {
                            cquifw::subtle_button(
                                &self.theme,
                                "Disconnect",
                                Message::DisconnectMultipoint(target),
                            )
                        } else {
                            cquifw::primary_button(
                                &self.theme,
                                "Connect",
                                Message::ConnectMultipoint(target),
                            )
                        },
                    ]
                    .spacing(12)
                    .align_y(Alignment::Center);

                    mp_col = mp_col.push(cquifw::card(&self.theme, slot_row));
                }
                page_col = page_col.push(mp_col);
            } else {
                let mp_msg = if profile.is_audio_only {
                    "BLE controls offline — reconnect controls to manage headphone multipoint slots."
                } else {
                    "No saved multipoint slots reported yet. Press Refresh to query headphones."
                };
                page_col = page_col.push(cquifw::card(
                    &self.theme,
                    cquifw::empty_state(&self.theme, "󰂱", mp_msg),
                ));
            }
        }

        cquifw::scroll_pane(&self.theme, page_col)
    }

    fn view_settings(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;
        let st = &self.status;
        let profile = DeviceUiProfile::from_status(st);

        let subtitle = if profile.connected {
            profile
                .model_subtitle()
                .unwrap_or_else(|| profile.vendor.clone())
        } else {
            "Connect a device to configure hardware settings".to_string()
        };

        let header = self.view_page_header("Settings", Some(subtitle), None);

        if !profile.connected {
            let page_col = column![
                header,
                cquifw::card(
                    &self.theme,
                    column![
                        cquifw::empty_state(
                            &self.theme,
                            "󰒓",
                            "Connect a supported headphone to edit its device name and hardware settings.",
                        ),
                        container(cquifw::primary_button(
                            &self.theme,
                            "Browse Devices",
                            Message::SelectPage(Page::Devices),
                        ))
                        .width(Length::Fill)
                        .align_x(Horizontal::Center),
                    ]
                    .spacing(cquifw::SPACE_MD),
                ),
            ]
            .spacing(cquifw::SPACE_LG);
            return cquifw::scroll_pane(&self.theme, page_col);
        }

        let rename_subtitle = profile.rename_subtitle();
        let device_name_row: Element<'_, Message> = if let Some(ref draft) = self.rename_draft {
            let mut input = text_input("New device name...", draft)
                .padding(cquifw::PAD_INPUT)
                .size(cquifw::TYPE_BODY)
                .font(self.theme.font())
                .style(move |_, status| style::standard_input(&self.theme, status))
                .width(Length::Fill);
            if !self.rename_in_progress {
                input = input
                    .on_input(Message::RenameDraftChanged)
                    .on_submit(Message::SubmitRename);
            }

            let mut edit_col = column![
                column![
                    text("Device Name")
                        .size(cquifw::TYPE_HEADLINE)
                        .font(self.theme.font())
                        .color(p.text_primary),
                    text(rename_subtitle)
                        .size(cquifw::TYPE_CAPTION)
                        .font(self.theme.font())
                        .color(p.text_muted),
                ]
                .spacing(cquifw::GAP_TEXT_STACK),
                row![
                    input,
                    cquifw::primary_button_opt(
                        &self.theme,
                        if self.rename_in_progress {
                            "Saving..."
                        } else {
                            "Save"
                        },
                        (!self.rename_in_progress).then_some(Message::SubmitRename),
                    ),
                    cquifw::subtle_button_opt(
                        &self.theme,
                        "Cancel",
                        (!self.rename_in_progress).then_some(Message::CancelRename),
                    ),
                ]
                .spacing(cquifw::SPACE_SM)
                .align_y(Alignment::Center),
            ]
            .spacing(cquifw::SPACE_SM);

            if let Some(ref err) = self.rename_error {
                edit_col = edit_col.push(
                    text(err)
                        .size(cquifw::TYPE_CAPTION)
                        .font(self.theme.font())
                        .color(p.danger),
                );
            }

            container(edit_col)
                .padding(cquifw::PAD_CARD_COMFORTABLE)
                .width(Length::Fill)
                .into()
        } else {
            let display_name = if !st.device_name.is_empty() {
                st.device_name.as_str()
            } else {
                "—"
            };
            let control = row![
                text(display_name)
                    .size(cquifw::TYPE_BODY)
                    .font(self.theme.font())
                    .color(p.text_primary),
                cquifw::subtle_button(&self.theme, "Rename", Message::StartRename),
            ]
            .spacing(cquifw::SPACE_SM)
            .align_y(Alignment::Center);

            cquifw::grouped_row(
                &self.theme,
                "Device Name",
                Some(rename_subtitle),
                control,
            )
        };

        let mut page_col = column![
            header,
            self.view_section_label("General"),
            cquifw::grouped_section(&self.theme, vec![device_name_row]),
        ]
        .spacing(cquifw::SPACE_MD);

        let mut hw_rows: Vec<Element<'_, Message>> = Vec::new();

        if profile.supports_bw_controls {
            let current_action_idx = action_button_to_index(&st.action_button);
            let action_segmented = cquifw::segmented_bar(
                &self.theme,
                &["Noise Control", "Voice Assistant"],
                current_action_idx,
                |idx| Message::SetActionButton(action_button_index_to_arg(idx).to_string()),
            );
            hw_rows.push(cquifw::grouped_row(
                &self.theme,
                "Quick Action Button",
                Some("Behavior of the physical button on your headphones"),
                action_segmented,
            ));

            let standby_options = ["Never", "10m", "15m", "30m", "1h"];
            let current_standby_idx = standby_minutes_to_index(st.standby_minutes);
            let standby_segmented = cquifw::segmented_bar(
                &self.theme,
                &standby_options,
                current_standby_idx,
                |idx| Message::SetStandby(standby_index_to_arg(idx).to_string()),
            );
            hw_rows.push(cquifw::grouped_row(
                &self.theme,
                "Auto-Standby",
                Some("Powers off headphones after inactivity"),
                standby_segmented,
            ));

            let sens_idx = wear_sensitivity_to_index(st.wear_sensitivity);
            let sens_segmented = cquifw::segmented_bar(
                &self.theme,
                &["Low", "Normal", "High"],
                sens_idx,
                |idx| Message::SetWearSensitivity(wear_sensitivity_index_to_arg(idx).to_string()),
            );
            hw_rows.push(cquifw::grouped_row(
                &self.theme,
                "Wear Sensor Sensitivity",
                Some("Threshold for automatic wear detection"),
                sens_segmented,
            ));
        }

        if profile.supports_chime_volume {
            let chime_vol = self.chime_volume_draft;
            let chime_slider = row![
                slider(0..=100, chime_vol, Message::ChimeVolumeChanged)
                    .width(Length::Fixed(140.0))
                    .on_release(Message::CommitChimeVolume),
                text(format!("{chime_vol}%"))
                    .size(cquifw::TYPE_CAPTION)
                    .font(self.theme.font())
                    .color(p.accent),
            ]
            .spacing(10)
            .align_y(Alignment::Center);
            hw_rows.push(cquifw::grouped_row(
                &self.theme,
                "Tone Volume",
                Some("Volume of sound cues and confirmation chimes"),
                chime_slider,
            ));
        }

        if profile.supports_mic_mode {
            let mic_options = ["Auto", "Always Left", "Always Right"];
            let current_mic_idx = mic_mode_to_index(&st.mic_mode);
            let mic_segmented = cquifw::segmented_bar(
                &self.theme,
                &mic_options,
                current_mic_idx,
                |idx| {
                    let m = match idx {
                        0 => "auto",
                        1 => "left",
                        2 => "right",
                        _ => "auto",
                    };
                    Message::SetMicrophoneMode(m.to_string())
                },
            );
            hw_rows.push(cquifw::grouped_row(
                &self.theme,
                "Microphone",
                Some("Choose which earbud microphone is active"),
                mic_segmented,
            ));
        }

        if !hw_rows.is_empty() {
            page_col = page_col
                .push(self.view_section_label("Hardware Controls"))
                .push(cquifw::grouped_section(&self.theme, hw_rows));
        }

        cquifw::scroll_pane(&self.theme, page_col)
    }

    fn view_diagnostics(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;

        let header = self.view_page_header(
            "Diagnostics",
            Some("Background daemon status and live event log".to_string()),
            None,
        );

        let service_badge_color = if self.service_active {
            p.accent_green
        } else {
            p.danger
        };
        let service_card = cquifw::card(
            &self.theme,
            column![row![
                container(
                    text("󰚌")
                        .size(22.0)
                        .font(self.theme.icon_font())
                        .color(p.accent),
                )
                .width(Length::Fixed(40.0))
                .height(Length::Fixed(40.0))
                .align_x(Horizontal::Center)
                .align_y(Vertical::Center)
                .style(move |_| style::tile(&self.theme)),
                column![
                    text("resonate.service (systemd unit)")
                        .size(14.5)
                        .font(self.theme.font_semibold())
                        .color(p.text_primary),
                    text(&self.service_status_str)
                        .size(12.0)
                        .font(self.theme.font())
                        .color(service_badge_color),
                ]
                .spacing(2),
                Space::new().width(Length::Fill),
                if self.service_active {
                    row![
                        cquifw::subtle_button(&self.theme, "Restart", Message::RestartDaemon),
                        cquifw::subtle_button(&self.theme, "Stop", Message::StopDaemon),
                    ]
                    .spacing(8)
                } else {
                    row![cquifw::primary_button(
                        &self.theme,
                        "Start Service",
                        Message::StartDaemon
                    ),]
                },
            ]
            .align_y(Alignment::Center)]
            .spacing(12),
        );

        let mut logs_col = column!().spacing(6);
        for entry in self.logs.iter().rev() {
            let log_color = if entry.is_error {
                p.danger
            } else {
                p.text_secondary
            };
            let log_item = row![
                text(&entry.time)
                    .size(11.0)
                    .font(self.theme.font())
                    .color(p.text_muted),
                text(&entry.message)
                    .size(12.0)
                    .font(self.theme.font())
                    .color(log_color),
            ]
            .spacing(12);
            logs_col = logs_col.push(log_item);
        }

        let logs_container = container(scrollable(logs_col).height(Length::Fixed(280.0)))
            .padding(12)
            .width(Length::Fill)
            .style(move |_| style::tile(&self.theme));

        let logs_card = cquifw::card(
            &self.theme,
            column![
                text("Live Diagnostic Event Logs")
                    .size(14.0)
                    .font(self.theme.font_semibold())
                    .color(p.text_primary),
                logs_container,
            ]
            .spacing(10),
        );

        let page_col = column![header, service_card, logs_card].spacing(16);
        cquifw::scroll_pane(&self.theme, page_col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_device_ui_profile_and_mapping_helpers() {
        // 1. Disconnected state
        let disc = DeviceUiProfile::from_status(&ResonateStatusDto::default());
        assert!(!disc.connected);
        assert!(disc.anc_modes().is_empty());
        assert!(disc.wear_status_pill().is_none());
        assert!(disc.model_subtitle().is_none());

        // 2. Apple AirPods Pro 2 USB-C (renamed / personalized)
        let pro2 = DeviceUiProfile::from_status(&ResonateStatusDto {
            connected: true,
            connection_state: "connected".to_string(),
            device_name: "Abhijit’s AirPods Pro".to_string(),
            model_name: "AirPods Pro (2nd gen, USB-C)".to_string(),
            vendor: "Apple".to_string(),
            ear_detection: true,
            in_ear: true,
            in_ear_primary: "in_ear".to_string(),
            in_ear_secondary: "in_ear".to_string(),
            ..Default::default()
        });
        assert!(!pro2.is_over_ear);
        assert!(pro2.has_anc);
        assert!(pro2.has_adaptive);
        assert!(pro2.supports_conv_awareness);
        assert!(pro2.supports_one_bud_anc);
        assert!(pro2.supports_chime_volume);
        assert!(pro2.supports_mic_mode);
        assert!(pro2.supports_auto_pause);
        assert!(pro2.supports_ear_detection);
        assert!(!pro2.supports_bw_eq);
        assert_eq!(
            pro2.model_subtitle().as_deref(),
            Some("Apple • AirPods Pro (2nd gen, USB-C)")
        );
        assert_eq!(pro2.wear_status_pill(), Some(("In Ear", true)));
        assert_eq!(pro2.anc_modes().len(), 4);
        assert_eq!(pro2.anc_mode_index("off"), 0);
        assert_eq!(pro2.anc_mode_index("ambient"), 1);
        assert_eq!(pro2.anc_mode_index("transparency"), 1);
        assert_eq!(pro2.anc_mode_index("adaptive"), 2);
        assert_eq!(pro2.anc_mode_index("anc"), 3);
        assert_eq!(pro2.anc_mode_display("transparency"), "Transparency");
        assert_eq!(pro2.anc_mode_display("anc"), "Noise Cancellation");
        assert_eq!(pro2.ear_detection_title(), "Automatic Ear Detection");

        // Earbuds in case vs out of ear
        let pro2_case = DeviceUiProfile::from_status(&ResonateStatusDto {
            connected: true,
            vendor: "Apple".to_string(),
            model_name: "AirPods Pro (2nd gen)".to_string(),
            ear_detection: true,
            in_ear: false,
            in_ear_primary: "in_case".to_string(),
            in_ear_secondary: "in_case".to_string(),
            ..Default::default()
        });
        assert_eq!(pro2_case.wear_status_pill(), Some(("In Case", false)));

        let pro2_out = DeviceUiProfile::from_status(&ResonateStatusDto {
            connected: true,
            vendor: "Apple".to_string(),
            model_name: "AirPods Pro (2nd gen)".to_string(),
            ear_detection: true,
            in_ear: false,
            in_ear_primary: "out_of_ear".to_string(),
            in_ear_secondary: "in_case".to_string(),
            ..Default::default()
        });
        assert_eq!(pro2_out.wear_status_pill(), Some(("Out of Ear", false)));

        // 3. Apple AirPods Pro 1st gen (ANC without Adaptive / Conv Aware)
        let pro1 = DeviceUiProfile::from_status(&ResonateStatusDto {
            connected: true,
            vendor: "Apple".to_string(),
            model_name: "AirPods Pro".to_string(),
            ..Default::default()
        });
        assert_eq!(pro1.anc_modes().len(), 3);
        assert!(!pro1.has_adaptive);
        assert!(!pro1.supports_conv_awareness);
        assert!(pro1.supports_one_bud_anc);

        // 4. Apple AirPods Max (over-ear)
        let max = DeviceUiProfile::from_status(&ResonateStatusDto {
            connected: true,
            vendor: "Apple".to_string(),
            device_name: "Studio Max".to_string(),
            model_name: "AirPods Max".to_string(),
            in_ear: true,
            ..Default::default()
        });
        assert!(max.is_over_ear);
        assert_eq!(max.anc_modes().len(), 3);
        assert!(!max.supports_one_bud_anc);
        assert!(!max.supports_chime_volume);
        assert!(!max.supports_mic_mode);
        assert!(!max.supports_ear_detection);
        assert_eq!(max.wear_status_pill(), Some(("On Head", true)));

        // 5. Apple AirPods Gen 3 (no ANC)
        let gen3 = DeviceUiProfile::from_status(&ResonateStatusDto {
            connected: true,
            vendor: "Apple".to_string(),
            model_name: "AirPods (3rd gen)".to_string(),
            ..Default::default()
        });
        assert!(gen3.anc_modes().is_empty());
        assert!(!gen3.supports_one_bud_anc);
        assert!(gen3.supports_mic_mode);
        assert!(gen3.supports_ear_detection);

        // 6. Apple Unknown fallback preserves Pro 2 controls for older daemons
        let unknown_apple = DeviceUiProfile::from_status(&ResonateStatusDto {
            connected: true,
            vendor: "Apple".to_string(),
            device_name: "My Headphones".to_string(),
            ..Default::default()
        });
        assert_eq!(unknown_apple.anc_modes().len(), 4);
        assert!(unknown_apple.supports_conv_awareness);
        assert!(unknown_apple.supports_chime_volume);

        // 7. B&W Px7 S2e (over-ear, 2-band tone)
        let px7_s2e = DeviceUiProfile::from_status(&ResonateStatusDto {
            connected: true,
            connection_state: "connected".to_string(),
            device_name: "Abhijit’s Px7 S2e".to_string(),
            model_name: "Abhijit’s Px7 S2e".to_string(),
            vendor: "Bowers & Wilkins".to_string(),
            bw_eq_mode: "tone".to_string(),
            ear_detection: true,
            in_ear: false,
            ..Default::default()
        });
        assert!(px7_s2e.is_over_ear);
        assert!(px7_s2e.supports_bw_eq);
        assert!(!px7_s2e.is_bw_5band);
        assert!(px7_s2e.supports_bw_multipoint);
        assert!(px7_s2e.supports_bw_controls);
        assert!(!px7_s2e.supports_auto_pause);
        assert!(!px7_s2e.supports_conv_awareness);
        assert_eq!(px7_s2e.model_subtitle().as_deref(), Some("Bowers & Wilkins"));
        assert_eq!(px7_s2e.wear_status_pill(), None);
        assert_eq!(px7_s2e.ear_detection_title(), "Wear Sensor");
        assert_eq!(px7_s2e.anc_modes().len(), 3);
        assert_eq!(px7_s2e.anc_mode_index("off"), 0);
        assert_eq!(px7_s2e.anc_mode_index("transparency"), 1);
        assert_eq!(px7_s2e.anc_mode_index("ambient"), 1);
        assert_eq!(px7_s2e.anc_mode_index("anc"), 2);
        assert_eq!(px7_s2e.anc_mode_display("transparency"), "Pass-Through");
        assert_eq!(px7_s2e.anc_mode_display("anc"), "Noise Cancellation");

        // Renamed B&W Px7 S2e shows model cleanly without duplicating custom alias
        let px7_renamed = DeviceUiProfile::from_status(&ResonateStatusDto {
            connected: true,
            device_name: "Desk Cans".to_string(),
            model_name: "Abhijit’s Px7 S2e".to_string(),
            vendor: "Bowers & Wilkins".to_string(),
            ..Default::default()
        });
        assert_eq!(
            px7_renamed.model_subtitle().as_deref(),
            Some("Bowers & Wilkins • Px7 S2e")
        );

        // 8. B&W Px7 S3 (5-band EQ)
        let px7_s3 = DeviceUiProfile::from_status(&ResonateStatusDto {
            connected: true,
            device_name: "Px7 S3".to_string(),
            vendor: "Bowers & Wilkins".to_string(),
            bw_eq_mode: "5band".to_string(),
            ..Default::default()
        });
        assert!(px7_s3.supports_bw_eq);
        assert!(px7_s3.is_bw_5band);

        // 9. B&W Pi8 earbuds
        let pi8 = DeviceUiProfile::from_status(&ResonateStatusDto {
            connected: true,
            device_name: "Bowers & Wilkins Pi8".to_string(),
            vendor: "Bowers & Wilkins".to_string(),
            ear_detection: true,
            in_ear: true,
            ..Default::default()
        });
        assert!(!pi8.is_over_ear);
        assert_eq!(pi8.wear_status_pill(), None);

        // Existing control mapping helpers
        assert_eq!(action_button_to_index("anc"), 0);
        assert_eq!(action_button_to_index("voice"), 1);
        assert_eq!(action_button_to_index("assistant"), 1);
        assert_eq!(action_button_index_to_arg(0), "anc");
        assert_eq!(action_button_index_to_arg(1), "voice");

        assert_eq!(standby_minutes_to_index(0), 0);
        assert_eq!(standby_minutes_to_index(10), 1);
        assert_eq!(standby_minutes_to_index(15), 2);
        assert_eq!(standby_minutes_to_index(30), 3);
        assert_eq!(standby_minutes_to_index(60), 4);
        assert_eq!(standby_index_to_arg(0), "0");
        assert_eq!(standby_index_to_arg(1), "10");
        assert_eq!(standby_index_to_arg(2), "15");
        assert_eq!(standby_index_to_arg(3), "30");
        assert_eq!(standby_index_to_arg(4), "60");

        assert_eq!(wear_sensitivity_to_index(Some(1)), 0);
        assert_eq!(wear_sensitivity_to_index(Some(2)), 1);
        assert_eq!(wear_sensitivity_to_index(Some(3)), 2);
        assert_eq!(wear_sensitivity_to_index(None), usize::MAX);
        assert_eq!(wear_sensitivity_index_to_arg(0), "low");
        assert_eq!(wear_sensitivity_index_to_arg(1), "medium");
        assert_eq!(wear_sensitivity_index_to_arg(2), "high");

        assert_eq!(mic_mode_to_index("auto"), 0);
        assert_eq!(mic_mode_to_index(""), 0);
        assert_eq!(mic_mode_to_index("left"), 1);
        assert_eq!(mic_mode_to_index("right"), 2);
    }

    #[tokio::test]
    async fn test_chime_volume_drag_guard_and_commit() {
        let (mut app, _) = ResonateStudio::boot();
        let connected = ResonateStatusDto {
            connected: true,
            connection_state: "connected".to_string(),
            device_name: "Abhijit’s AirPods Pro".to_string(),
            model_name: "AirPods Pro (2nd gen, USB-C)".to_string(),
            vendor: "Apple".to_string(),
            chime_volume: 80,
            ..Default::default()
        };
        let _ = app.update(Message::StatusReceived(connected.clone()));
        assert_eq!(app.chime_volume_draft, 80);
        assert!(!app.chime_dragging);

        // User starts dragging slider -> chime_dragging blocks incoming status overwrite
        let _ = app.update(Message::ChimeVolumeChanged(65));
        assert!(app.chime_dragging);
        assert_eq!(app.chime_volume_draft, 65);

        let _ = app.update(Message::StatusReceived(ResonateStatusDto {
            chime_volume: 30,
            ..connected.clone()
        }));
        assert_eq!(app.chime_volume_draft, 65);

        // Releasing clears drag guard cleanly (with or without live daemon client)
        let _ = app.update(Message::CommitChimeVolume);
        assert!(!app.chime_dragging);

        // Disconnect resets draft cleanly
        let _ = app.update(Message::ChimeVolumeChanged(45));
        assert!(app.chime_dragging);
        let _ = app.update(Message::StatusReceived(ResonateStatusDto::default()));
        assert!(!app.chime_dragging);
        assert_eq!(app.chime_volume_draft, 0);
    }

    #[tokio::test]
    async fn test_status_received_ignored_while_mutation_pending() {
        let (mut app, _) = ResonateStudio::boot();
        let initial = ResonateStatusDto {
            connected: true,
            connection_state: "connected".to_string(),
            device_name: "Abhijit’s Px7 S2e".to_string(),
            model_name: "Abhijit’s Px7 S2e".to_string(),
            vendor: "Bowers & Wilkins".to_string(),
            ear_detection: false,
            wear_sensitivity: Some(1),
            ..Default::default()
        };
        let _ = app.update(Message::StatusReceived(initial.clone()));
        assert!(!app.status.ear_detection);
        assert_eq!(app.status.wear_sensitivity, Some(1));

        // Simulate in-flight mutation from the UI
        app.begin_mutation();
        assert_eq!(app.pending_actions, 1);

        // Stale D-Bus signal from the daemon must NOT overwrite the pending UI values
        let _ = app.update(Message::StatusReceived(ResonateStatusDto {
            ear_detection: true,
            wear_sensitivity: Some(3),
            ..initial.clone()
        }));
        assert!(!app.status.ear_detection);
        assert_eq!(app.status.wear_sensitivity, Some(1));

        // Same signal applies cleanly once pending_actions returns to 0
        let _ = app.update(Message::ActionCompleted {
            message: "Wear sensor disabled.".to_string(),
            is_error: false,
            refresh: false,
            clear_pending_anc: false,
            fetch_multipoint: false,
        });
        assert_eq!(app.pending_actions, 0);
        let _ = app.update(Message::StatusReceived(ResonateStatusDto {
            ear_detection: true,
            wear_sensitivity: Some(3),
            ..initial
        }));
        assert!(app.status.ear_detection);
        assert_eq!(app.status.wear_sensitivity, Some(3));
    }

    #[tokio::test]
    async fn test_poll_completed_updates_and_resets_state() {
        let (mut app, _) = ResonateStudio::boot();
        assert!(!app.status.connected);
        assert!(app.paired_devices.is_loading());

        let live_client = ResonateDbusClient::connect().await.ok();
        let connected_status = ResonateStatusDto {
            connected: true,
            connection_state: "connected".to_string(),
            device_name: "Abhijit’s AirPods Pro".to_string(),
            vendor: "Apple".to_string(),
            battery_left: Some(86),
            battery_right: Some(87),
            battery_case: Some(55),
            noise_mode: "anc".to_string(),
            auto_pause: true,
            ..Default::default()
        };

        let paired = vec![PairedDeviceDto {
            name: "Abhijit’s AirPods Pro".to_string(),
            address: "6C:12:70:3F:8E:AE".to_string(),
            vendor: Some(serde_json::Value::String("Apple".to_string())),
            connected: true,
        }];

        let _ = app.update(Message::PollCompleted {
            revision: 0,
            poll: PollResult {
                client: live_client,
                status: Ok(connected_status),
                devices: Some(paired),
                multipoint: Some(Vec::new()),
                service_status: (true, "Active (Running)".to_string()),
            },
        });

        assert!(app.status.connected);
        assert_eq!(app.status.device_name, "Abhijit’s AirPods Pro");
        assert_eq!(app.status.battery_left, Some(86));
        assert!(app.service_active);
        match &app.paired_devices {
            cquifw::LoadState::Ready(devs) => assert_eq!(devs.len(), 1),
            other => panic!("Expected Ready paired_devices, got {other:?}"),
        }

        let log_count_before_err = app.logs.len();
        let _ = app.update(Message::PollCompleted {
            revision: app.state_revision,
            poll: PollResult {
                client: None,
                status: Err("disconnected".to_string()),
                devices: None,
                multipoint: None,
                service_status: (false, "Inactive (Stopped)".to_string()),
            },
        });

        assert!(!app.status.connected);
        assert!(app.client.is_none());
        assert!(!app.service_active);
        assert!(matches!(app.paired_devices, cquifw::LoadState::Error(_)));
        assert_eq!(app.logs.len(), log_count_before_err + 1);

        // Repeated error polls should not spam the diagnostic log
        let _ = app.update(Message::PollCompleted {
            revision: app.state_revision,
            poll: PollResult {
                client: None,
                status: Err("disconnected".to_string()),
                devices: None,
                multipoint: None,
                service_status: (false, "Inactive (Stopped)".to_string()),
            },
        });
        assert_eq!(app.logs.len(), log_count_before_err + 1);
    }

    #[tokio::test]
    async fn test_stale_poll_discard_and_pending_anc_anti_flicker() {
        let (mut app, _) = ResonateStudio::boot();
        app.status = ResonateStatusDto {
            connected: true,
            connection_state: "connected".to_string(),
            device_name: "Abhijit’s Px7 S2e".to_string(),
            vendor: "Bowers & Wilkins".to_string(),
            noise_mode: "anc".to_string(),
            ..Default::default()
        };

        // Simulate user starting an ANC change (pending_actions = 1, state_revision = 1)
        app.pending_anc = Some("transparency".to_string());
        app.begin_mutation();
        assert_eq!(app.pending_actions, 1);
        assert_eq!(app.state_revision, 1);

        // A stale poll snapshot captured at revision 0 ("anc") must NOT overwrite or clear pending_anc
        let stale_status = ResonateStatusDto {
            connected: true,
            connection_state: "connected".to_string(),
            device_name: "Abhijit’s Px7 S2e".to_string(),
            vendor: "Bowers & Wilkins".to_string(),
            noise_mode: "off".to_string(),
            ..Default::default()
        };
        let _ = app.update(Message::PollCompleted {
            revision: 0,
            poll: PollResult {
                client: None,
                status: Ok(stale_status),
                devices: None,
                multipoint: None,
                service_status: (true, "Active (Running)".to_string()),
            },
        });
        assert_eq!(app.status.noise_mode, "anc");
        assert_eq!(app.pending_anc.as_deref(), Some("transparency"));

        // ActionCompleted on failure clears pending_anc, decrements pending_actions, and shows toast
        let _ = app.update(Message::ActionCompleted {
            message: "Headphone rejected ANC".to_string(),
            is_error: true,
            refresh: false,
            clear_pending_anc: true,
            fetch_multipoint: false,
        });
        assert_eq!(app.pending_actions, 0);
        assert!(app.pending_anc.is_none());
        assert!(matches!(
            app.toast,
            Some((_, cquifw::ToastKind::Danger, _))
        ));
    }

    #[tokio::test]
    async fn test_poll_snapshot_live_daemon_if_running() {
        let svc = service::is_service_active().await;
        if svc.0 {
            let poll = poll_snapshot(None, false).await;
            assert!(poll.service_status.0);
            assert!(
                poll.client.is_some(),
                "Expected live D-Bus client when daemon is active"
            );
            assert!(
                poll.status.is_ok(),
                "Expected GetStatus to succeed: {:?}",
                poll.status
            );
            assert!(poll.devices.is_some(), "Expected ListDevices to succeed");
        }
    }

    #[tokio::test]
    async fn test_rename_state_transitions() {
        let (mut app, _) = ResonateStudio::boot();

        // When disconnected, StartRename is ignored
        let _ = app.update(Message::StartRename);
        assert!(app.rename_draft.is_none());

        app.status = ResonateStatusDto {
            connected: true,
            device_name: "Abhijit’s AirPods Pro".to_string(),
            vendor: "Apple".to_string(),
            ..Default::default()
        };

        // StartRename opens draft seeded with current name
        let _ = app.update(Message::StartRename);
        assert_eq!(app.rename_draft.as_deref(), Some("Abhijit’s AirPods Pro"));
        assert!(app.rename_error.is_none());

        // Validation failure keeps draft open and sets rename_error
        let _ = app.update(Message::RenameDraftChanged("   ".to_string()));
        let _ = app.update(Message::SubmitRename);
        assert!(app.rename_draft.is_some());
        assert!(app.rename_error.is_some());
        assert!(!app.rename_in_progress);

        // Editing clears prior error; daemon failure keeps draft open with error
        let _ = app.update(Message::RenameDraftChanged("Studio Pods".to_string()));
        assert!(app.rename_error.is_none());
        let _ = app.update(Message::RenameCompleted(Ok((
            false,
            "L2CAP write failed".to_string(),
        ))));
        assert_eq!(app.rename_draft.as_deref(), Some("Studio Pods"));
        assert_eq!(app.rename_error.as_deref(), Some("L2CAP write failed"));
        assert!(!app.rename_in_progress);

        // Successful completion closes draft and clears error
        let _ = app.update(Message::RenameCompleted(Ok((
            true,
            "Renamed device to 'Studio Pods'".to_string(),
        ))));
        assert!(app.rename_draft.is_none());
        assert!(app.rename_error.is_none());
        assert!(!app.rename_in_progress);

        // CancelRename closes draft when not submitting
        let _ = app.update(Message::StartRename);
        assert!(app.rename_draft.is_some());
        let _ = app.update(Message::CancelRename);
        assert!(app.rename_draft.is_none());
        assert!(app.rename_error.is_none());
    }
}
