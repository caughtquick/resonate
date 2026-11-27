//! Resonate Studio: Native Linux Bluetooth Headphone GUI for AirPods and Bowers & Wilkins.
//!
//! Provides the primary desktop graphical interface for inspecting battery telemetry,
//! switching Active Noise Cancellation listening modes, tuning hardware equalizers,
//! managing multipoint connections, and supervising the background daemon.

use cquifw::theme::iced_theme::{DEFAULT_FONT, style};
use cquifw::theme::{theme_subscription, Theme};
use iced::alignment::{Horizontal, Vertical};
use iced::widget::{
    button, column, container, row, rule, scrollable, slider, text, Space,
};
use iced::{
    Alignment, Background, Border, Color, Element, Length, Padding, Size, Task,
};
use resonate::gui::dbus::{
    parse_eq_gains, BwMultipointDeviceDto, PairedDeviceDto, ResonateDbusClient, ResonateStatusDto,
};
use resonate::gui::eq_canvas::{EqCanvas, BAND_FREQUENCIES, MAX_GAIN_DB, MIN_GAIN_DB};
use resonate::gui::service;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Page {
    #[default]
    Dashboard,
    Equalizer,
    Multipoint,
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

    iced::application(ResonateStudio::boot, ResonateStudio::update, ResonateStudio::view)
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

struct ResonateStudio {
    theme: Theme,
    current_page: Page,
    client: Option<ResonateDbusClient>,
    status: ResonateStatusDto,
    paired_devices: Vec<PairedDeviceDto>,
    multipoint_devices: Vec<BwMultipointDeviceDto>,
    eq_gains: [f32; 5],
    service_active: bool,
    service_status_str: String,
    logs: Vec<LogEntry>,
}

#[derive(Debug, Clone)]
pub enum Message {
    SelectPage(Page),
    DbusConnected(Option<ResonateDbusClient>),
    StatusReceived(ResonateStatusDto),
    DevicesReceived(Vec<PairedDeviceDto>),
    MultipointReceived(Vec<BwMultipointDeviceDto>),
    ServiceStatusReceived((bool, String)),
    SetAnc(String),
    SetAutoPause(bool),
    SetConversationAwareness(bool),
    SetOneBudAnc(bool),
    SetWearSensor(bool),
    EqBandChanged(usize, f32),
    ApplyEqPreset(&'static str),
    SetMicrophoneMode(String),
    SetChimeVolume(u8),
    SetStandby(String),
    SetActionButton(String),
    ConnectDevice(String),
    DisconnectDevice,
    ConnectMultipoint(String),
    DisconnectMultipoint(String),
    StartDaemon,
    StopDaemon,
    RestartDaemon,
    AddLog(String, bool),
    PollTick,
    ThemeChanged(Theme),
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
            paired_devices: Vec::new(),
            multipoint_devices: Vec::new(),
            eq_gains: [0.0; 5],
            service_active: false,
            service_status_str: "Checking...".to_string(),
            logs: initial_logs,
        };

        let init_task = Task::perform(
            async move {
                let dbus_client = ResonateDbusClient::connect().await.ok();
                let svc_status = service::is_service_active().await;
                (dbus_client, svc_status)
            },
            |(client, svc_status)| {
                Task::batch(vec![
                    Task::done(Message::DbusConnected(client)),
                    Task::done(Message::ServiceStatusReceived(svc_status)),
                    Task::done(Message::PollTick),
                ])
            },
        )
        .discard();

        (state, init_task)
    }

    fn title(&self) -> String {
        "Resonate Studio — Headphone Control".to_string()
    }

    fn theme(&self) -> iced::Theme {
        self.theme.as_iced_theme()
    }

    fn add_log(&mut self, msg: impl Into<String>, is_error: bool) {
        self.logs.push(LogEntry {
            time: current_time_str(),
            message: msg.into(),
            is_error,
        });
        if self.logs.len() > 100 {
            self.logs.remove(0);
        }
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::SelectPage(page) => {
                self.current_page = page;
                Task::none()
            }
            Message::DbusConnected(client_opt) => {
                if client_opt.is_some() {
                    self.add_log("Connected to Resonate Daemon (org.headbridge.Manager)", false);
                    self.client = client_opt;
                } else {
                    self.add_log("Could not connect to D-Bus daemon. Is resonate.service running?", true);
                    self.client = None;
                }
                Task::none()
            }
            Message::StatusReceived(status) => {
                let (bass, treble) = parse_eq_gains(&status.equalizer_preset);
                // Map bass & treble into 5-band array if flat
                if self.eq_gains == [0.0; 5] && (bass != 0.0 || treble != 0.0) {
                    self.eq_gains[0] = bass;
                    self.eq_gains[1] = bass * 0.5;
                    self.eq_gains[2] = 0.0;
                    self.eq_gains[3] = treble * 0.5;
                    self.eq_gains[4] = treble;
                }
                self.status = status;
                Task::none()
            }
            Message::DevicesReceived(devs) => {
                self.paired_devices = devs;
                Task::none()
            }
            Message::MultipointReceived(devs) => {
                self.multipoint_devices = devs;
                Task::none()
            }
            Message::ServiceStatusReceived((active, status_str)) => {
                self.service_active = active;
                self.service_status_str = status_str;
                Task::none()
            }
            Message::SetAnc(mode) => {
                self.status.noise_mode = mode.clone();
                let client = self.client.clone();
                let log_msg = format!("Set ANC mode to: {mode}");
                self.add_log(&log_msg, false);

                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.set_anc(&mode).await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::SetAutoPause(enable) => {
                self.status.auto_pause = enable;
                let client = self.client.clone();
                self.add_log(format!("Set auto-pause: {enable}"), false);
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.set_auto_pause(enable).await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::SetConversationAwareness(enable) => {
                self.status.conversation_awareness = enable;
                let client = self.client.clone();
                self.add_log(format!("Set conversation awareness: {enable}"), false);
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.set_conversation_awareness(enable).await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::SetOneBudAnc(enable) => {
                self.status.one_bud_anc = enable;
                let client = self.client.clone();
                self.add_log(format!("Set one-bud ANC: {enable}"), false);
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.set_one_bud_anc(enable).await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::SetWearSensor(enable) => {
                self.status.ear_detection = enable;
                let client = self.client.clone();
                self.add_log(format!("Set wear sensor: {enable}"), false);
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.set_wear_sensor(enable).await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::EqBandChanged(idx, gain) => {
                if idx < 5 {
                    self.eq_gains[idx] = gain;
                    let client = self.client.clone();
                    let bass = self.eq_gains[0];
                    let treble = self.eq_gains[4];
                    let arg = format!("bass:{bass:.1},treble:{treble:.1}");
                    Task::perform(
                        async move {
                            if let Some(c) = client {
                                let _ = c.set_equalizer(&arg).await;
                            }
                        },
                        |_| Message::NoOp,
                    )
                } else {
                    Task::none()
                }
            }
            Message::ApplyEqPreset(preset) => {
                match preset {
                    "Flat" => self.eq_gains = [0.0; 5],
                    "Bass Boost" => self.eq_gains = [4.5, 2.5, 0.0, -1.0, 0.5],
                    "Vocal" => self.eq_gains = [-1.5, 0.0, 3.0, 2.5, 0.0],
                    "Treble Boost" => self.eq_gains = [0.0, -0.5, 0.5, 2.5, 4.5],
                    "Acoustic" => self.eq_gains = [2.0, 1.0, -0.5, 2.0, 3.0],
                    _ => {}
                }
                self.status.equalizer_preset = preset.to_string();
                self.add_log(format!("Applied equalizer preset: {preset}"), false);
                let client = self.client.clone();
                let bass = self.eq_gains[0];
                let treble = self.eq_gains[4];
                let arg = format!("bass:{bass:.1},treble:{treble:.1}");
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.set_equalizer(&arg).await;
                        }
                    },
                    |_| Message::NoOp,
                )
            }
            Message::SetMicrophoneMode(mode) => {
                self.status.mic_mode = mode.clone();
                let client = self.client.clone();
                self.add_log(format!("Set microphone mode: {mode}"), false);
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.set_microphone_mode(&mode).await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::SetChimeVolume(vol) => {
                self.status.chime_volume = vol as i32;
                let client = self.client.clone();
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.set_chime_volume(vol).await;
                        }
                    },
                    |_| Message::NoOp,
                )
            }
            Message::SetStandby(val) => {
                self.add_log(format!("Set auto-standby: {val}"), false);
                let client = self.client.clone();
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.set_standby(&val).await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::SetActionButton(val) => {
                self.status.action_button = val.clone();
                self.add_log(format!("Set action button: {val}"), false);
                let client = self.client.clone();
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.set_action_button(&val).await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::ConnectDevice(addr) => {
                self.add_log(format!("Connecting to {addr}..."), false);
                let client = self.client.clone();
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.connect_device(&addr).await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::DisconnectDevice => {
                self.add_log("Disconnecting active device...", false);
                let client = self.client.clone();
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.disconnect_device().await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::ConnectMultipoint(addr) => {
                self.add_log(format!("Connecting multipoint {addr}..."), false);
                let client = self.client.clone();
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.connect_multipoint(&addr).await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::DisconnectMultipoint(addr) => {
                self.add_log(format!("Disconnecting multipoint {addr}..."), false);
                let client = self.client.clone();
                Task::perform(
                    async move {
                        if let Some(c) = client {
                            let _ = c.disconnect_multipoint(&addr).await;
                        }
                    },
                    |_| Message::PollTick,
                )
            }
            Message::StartDaemon => {
                self.add_log("Starting resonate.service...", false);
                Task::perform(
                    async {
                        let _ = service::start_service().await;
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        let s = service::is_service_active().await;
                        let c = ResonateDbusClient::connect().await.ok();
                        (c, s)
                    },
                    |(c, s)| {
                        Task::batch(vec![
                            Task::done(Message::DbusConnected(c)),
                            Task::done(Message::ServiceStatusReceived(s)),
                            Task::done(Message::PollTick),
                        ])
                    },
                )
                .discard()
            }
            Message::StopDaemon => {
                self.add_log("Stopping resonate.service...", false);
                Task::perform(
                    async {
                        let _ = service::stop_service().await;
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        service::is_service_active().await
                    },
                    Message::ServiceStatusReceived,
                )
            }
            Message::RestartDaemon => {
                self.add_log("Restarting resonate.service...", false);
                Task::perform(
                    async {
                        let _ = service::restart_service().await;
                        tokio::time::sleep(Duration::from_millis(800)).await;
                        let s = service::is_service_active().await;
                        let c = ResonateDbusClient::connect().await.ok();
                        (c, s)
                    },
                    |(c, s)| {
                        Task::batch(vec![
                            Task::done(Message::DbusConnected(c)),
                            Task::done(Message::ServiceStatusReceived(s)),
                            Task::done(Message::PollTick),
                        ])
                    },
                )
                .discard()
            }
            Message::PollTick => {
                let client = self.client.clone();
                Task::perform(
                    async move {
                        let svc = service::is_service_active().await;
                        if let Some(c) = client {
                            let status = c.get_status().await.ok();
                            let devices = c.list_devices().await.ok();
                            (status, devices, svc)
                        } else {
                            let c_new = ResonateDbusClient::connect().await.ok();
                            if let Some(c) = c_new {
                                let status = c.get_status().await.ok();
                                let devices = c.list_devices().await.ok();
                                (status, devices, svc)
                            } else {
                                (None, None, svc)
                            }
                        }
                    },
                    |(status_opt, devs_opt, svc)| {
                        let mut tasks = vec![Task::done(Message::ServiceStatusReceived(svc))];
                        if let Some(st) = status_opt {
                            tasks.push(Task::done(Message::StatusReceived(st)));
                        }
                        if let Some(devs) = devs_opt {
                            tasks.push(Task::done(Message::DevicesReceived(devs)));
                        }
                        Task::batch(tasks)
                    },
                )
                .discard()
            }
            Message::AddLog(msg, is_error) => {
                self.add_log(msg, is_error);
                Task::none()
            }
            Message::ThemeChanged(new_theme) => {
                self.theme = new_theme;
                Task::none()
            }
            Message::NoOp => Task::none(),
        }
    }

    fn subscription(&self) -> iced::Subscription<Message> {
        let theme_sub = theme_subscription("resonate-studio").map(Message::ThemeChanged);
        let timer_sub = iced::time::every(Duration::from_millis(2500)).map(|_| Message::PollTick);

        iced::Subscription::batch(vec![theme_sub, timer_sub])
    }

    fn view(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;

        // 1. Sidebar on the left
        let sidebar = self.view_sidebar();

        // 2. Page Content on the right
        let page_content: Element<'_, Message> = match self.current_page {
            Page::Dashboard => self.view_dashboard(),
            Page::Equalizer => self.view_equalizer(),
            Page::Multipoint => self.view_multipoint(),
            Page::Settings => self.view_settings(),
            Page::Diagnostics => self.view_diagnostics(),
        };

        let content_container = container(page_content)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(20)
            .style(move |_| container::Style {
                background: Some(Background::Color(p.bg_main)),
                text_color: Some(p.text_primary),
                ..Default::default()
            });

        row![sidebar, content_container].into()
    }

    fn view_sidebar(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;

        // Header logo
        let logo_icon = text("󰋋")
            .size(24.0)
            .font(DEFAULT_FONT)
            .color(p.accent);

        let app_title = column![
            text("Resonate")
                .size(15.0)
                .font(DEFAULT_FONT)
                .color(p.text_primary),
            text("Studio")
                .size(11.5)
                .font(DEFAULT_FONT)
                .color(p.accent),
        ]
        .spacing(1);

        let brand_header = row![logo_icon, app_title]
            .spacing(10)
            .align_y(Alignment::Center)
            .padding(Padding::from([14, 16]));

        // Nav items
        let tabs = [
            (Page::Dashboard, "󰕾 Dashboard"),
            (Page::Equalizer, "󰓃 Equalizer"),
            (Page::Multipoint, "󰂯 Multipoint"),
            (Page::Settings, "󰒓 Settings"),
            (Page::Diagnostics, "󰚌 Diagnostics"),
        ];

        let mut nav_col = column!().spacing(4).padding(Padding::from([8, 12]));
        for (page, label) in tabs {
            let is_selected = self.current_page == page;
            let bg = if is_selected { p.accent } else { Color::TRANSPARENT };
            let text_color = if is_selected { p.text_on_accent } else { p.text_secondary };

            let btn = button(
                text(label)
                    .size(13.0)
                    .font(DEFAULT_FONT)
                    .color(text_color),
            )
            .width(Length::Fill)
            .padding(Padding::from([8, 12]))
            .style(move |_theme, status| button::Style {
                background: Some(Background::Color(if is_selected {
                    bg
                } else if status == button::Status::Hovered {
                    p.bg_card_hover
                } else {
                    Color::TRANSPARENT
                })),
                text_color,
                border: Border {
                    radius: 8.0.into(),
                    ..Default::default()
                },
                shadow: iced::Shadow::default(),
                snap: true,
            })
            .on_press(Message::SelectPage(page));

            nav_col = nav_col.push(btn);
        }

        // Service indicator at bottom
        let status_dot_color = if self.service_active { p.accent_green } else { p.danger };
        let service_status_badge = container(
            row![
                container(Space::new())
                    .width(Length::Fixed(6.0))
                    .height(Length::Fixed(6.0))
                    .style(move |_| container::Style {
                        background: Some(Background::Color(status_dot_color)),
                        border: Border {
                            radius: 3.0.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                text(if self.service_active { "Daemon Running" } else { "Daemon Stopped" })
                    .size(11.0)
                    .font(DEFAULT_FONT)
                    .color(p.text_muted),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .padding(Padding::from([12, 16]));

        container(
            column![
                brand_header,
                rule::horizontal(1).style(move |_| style::divider(&self.theme)),
                nav_col,
                Space::new().height(Length::Fill),
                service_status_badge,
            ],
        )
        .width(Length::Fixed(210.0))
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

    fn view_dashboard(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;

        let st = &self.status;
        let is_connected = st.connected;

        // Hero card
        let hero_icon = container(
            text(if is_connected { "󰋋" } else { "󰟎" })
                .size(28.0)
                .font(DEFAULT_FONT)
                .color(if is_connected { p.accent } else { p.text_muted }),
        )
        .width(Length::Fixed(48.0))
        .height(Length::Fixed(48.0))
        .align_x(Horizontal::Center)
        .align_y(Vertical::Center)
        .style(move |_| style::tile(&self.theme));

        let hero_title = column![
            text(if !st.device_name.is_empty() {
                &st.device_name
            } else {
                "No Headphones Connected"
            })
            .size(17.0)
            .font(DEFAULT_FONT)
            .color(p.text_primary),
            {
                let mut r = row![
                    cquifw::status_pill(&self.theme, if is_connected { "Active Session" } else { "Disconnected" }, is_connected),
                ]
                .spacing(8)
                .align_y(Alignment::Center);

                if !st.vendor.is_empty() {
                    r = r.push(text(format!("• {}", st.vendor)).size(12.0).font(DEFAULT_FONT).color(p.text_muted));
                }
                r
            },
        ]
        .spacing(4);

        let disconnect_btn = if is_connected {
            cquifw::subtle_button(&self.theme, "Disconnect", Message::DisconnectDevice)
        } else {
            cquifw::primary_button(&self.theme, "Diagnostics", Message::SelectPage(Page::Diagnostics))
        };

        let hero_card = cquifw::card(
            &self.theme,
            row![hero_icon, hero_title, Space::new().width(Length::Fill), disconnect_btn]
                .spacing(16)
                .align_y(Alignment::Center),
        );

        // Battery telemetry cards
        let mut battery_cards = row!().spacing(12);

        if let Some(left) = st.battery_left {
            let left_card = cquifw::card(
                &self.theme,
                column![
                    text("Left Bud").size(12.0).font(DEFAULT_FONT).color(p.text_muted),
                    row![
                        text(format!("{left}%")).size(20.0).font(DEFAULT_FONT).color(p.text_primary),
                        Space::new().width(Length::Fill),
                        cquifw::battery_badge(&self.theme, left as u8, st.is_charging, false),
                    ]
                    .align_y(Alignment::Center),
                ]
                .spacing(6),
            );
            battery_cards = battery_cards.push(left_card);
        }

        if let Some(right) = st.battery_right {
            let right_card = cquifw::card(
                &self.theme,
                column![
                    text("Right Bud").size(12.0).font(DEFAULT_FONT).color(p.text_muted),
                    row![
                        text(format!("{right}%")).size(20.0).font(DEFAULT_FONT).color(p.text_primary),
                        Space::new().width(Length::Fill),
                        cquifw::battery_badge(&self.theme, right as u8, st.is_charging, false),
                    ]
                    .align_y(Alignment::Center),
                ]
                .spacing(6),
            );
            battery_cards = battery_cards.push(right_card);
        }

        if let Some(case) = st.battery_case {
            let case_card = cquifw::card(
                &self.theme,
                column![
                    text("Charging Case").size(12.0).font(DEFAULT_FONT).color(p.text_muted),
                    row![
                        text(format!("{case}%")).size(20.0).font(DEFAULT_FONT).color(p.text_primary),
                        Space::new().width(Length::Fill),
                        cquifw::battery_badge(&self.theme, case as u8, false, true),
                    ]
                    .align_y(Alignment::Center),
                ]
                .spacing(6),
            );
            battery_cards = battery_cards.push(case_card);
        }

        if st.battery_left.is_none() && st.battery_right.is_none() {
            if let Some(pct) = st.battery_percent {
                let main_bat = cquifw::card(
                    &self.theme,
                    column![
                        text("Battery Telemetry").size(12.0).font(DEFAULT_FONT).color(p.text_muted),
                        row![
                            text(format!("{pct}%")).size(20.0).font(DEFAULT_FONT).color(p.text_primary),
                            Space::new().width(Length::Fill),
                            cquifw::battery_badge(&self.theme, pct as u8, st.is_charging, false),
                        ]
                        .align_y(Alignment::Center),
                    ]
                    .spacing(6),
                );
                battery_cards = battery_cards.push(main_bat);
            }
        }

        // Active Noise Control selector
        let current_anc_idx = match st.noise_mode.to_lowercase().as_str() {
            "off" => 0,
            "transparency" | "ambient" => 1,
            "adaptive" => 2,
            "anc" | "noise_cancelling" => 3,
            _ => 0,
        };

        let anc_modes = ["Off", "Transparency", "Adaptive", "ANC"];
        let anc_segmented = cquifw::segmented_bar(&self.theme, &anc_modes, current_anc_idx, |idx| {
            let m = match idx {
                0 => "off",
                1 => "transparency",
                2 => "adaptive",
                3 => "anc",
                _ => "off",
            };
            Message::SetAnc(m.to_string())
        });

        let anc_card = cquifw::card(
            &self.theme,
            column![
                row![
                    text("Active Noise Control")
                        .size(14.5)
                        .font(DEFAULT_FONT)
                        .color(p.text_primary),
                    Space::new().width(Length::Fill),
                    text(&st.noise_mode).size(12.0).font(DEFAULT_FONT).color(p.accent),
                ]
                .align_y(Alignment::Center),
                anc_segmented,
            ]
            .spacing(12),
        );

        // Smart Toggles section
        let auto_pause_toggle = cquifw::setting_tile(
            &self.theme,
            "Smart Auto-Pause",
            Some("Pauses playback when earbuds are removed"),
            Some("󰏤"),
            cquifw::toggle_switch(&self.theme, st.auto_pause, Message::SetAutoPause),
        );

        let conv_aware_toggle = cquifw::setting_tile(
            &self.theme,
            "Conversation Awareness",
            Some("Lowers volume and enhances voices when speaking"),
            Some("󰭹"),
            cquifw::toggle_switch(&self.theme, st.conversation_awareness, Message::SetConversationAwareness),
        );

        let one_bud_toggle = cquifw::setting_tile(
            &self.theme,
            "Single-Bud ANC",
            Some("Maintains noise cancellation when wearing one earbud"),
            Some("󰋋"),
            cquifw::toggle_switch(&self.theme, st.one_bud_anc, Message::SetOneBudAnc),
        );

        let wear_sensor_toggle = cquifw::setting_tile(
            &self.theme,
            "In-Ear Wear Detection",
            Some("Uses capacitive sensors to detect on-head state"),
            Some("󰈈"),
            cquifw::toggle_switch(&self.theme, st.ear_detection, Message::SetWearSensor),
        );

        let main_col = column![
            hero_card,
            battery_cards,
            anc_card,
            auto_pause_toggle,
            conv_aware_toggle,
            one_bud_toggle,
            wear_sensor_toggle,
        ]
        .spacing(16);

        scrollable(main_col).into()
    }

    fn view_equalizer(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;

        let canvas_widget = iced::widget::canvas(EqCanvas {
            gains: self.eq_gains,
            theme: self.theme.clone(),
            on_change: Message::EqBandChanged,
        })
        .width(Length::Fill)
        .height(Length::Fixed(220.0));

        let canvas_card = cquifw::card(&self.theme, canvas_widget);

        // Sliders row below canvas
        let mut sliders_row = row!().spacing(16).width(Length::Fill);
        for (idx, &freq) in BAND_FREQUENCIES.iter().enumerate() {
            let gain = self.eq_gains[idx];
            let gain_str = if gain > 0.0 {
                format!("+{:.1}", gain)
            } else {
                format!("{:.1}", gain)
            };

            let s = slider(MIN_GAIN_DB..=MAX_GAIN_DB, gain, move |val| {
                let rounded = (val * 2.0).round() / 2.0;
                Message::EqBandChanged(idx, rounded)
            })
            .step(0.5_f32);

            let col = column![
                text(freq).size(12.0).font(DEFAULT_FONT).color(p.text_secondary),
                s,
                text(format!("{gain_str} dB"))
                    .size(11.5)
                    .font(DEFAULT_FONT)
                    .color(p.accent),
            ]
            .spacing(8)
            .align_x(Alignment::Center)
            .width(Length::Fill);

            sliders_row = sliders_row.push(col);
        }

        let sliders_card = cquifw::card(&self.theme, sliders_row);

        // Presets buttons row
        let presets = ["Flat", "Bass Boost", "Vocal", "Treble Boost", "Acoustic"];
        let mut presets_row = row!().spacing(8).align_y(Alignment::Center);
        for preset in presets {
            let is_active = self.status.equalizer_preset == preset;
            let btn = if is_active {
                cquifw::primary_button(&self.theme, preset, Message::ApplyEqPreset(preset))
            } else {
                cquifw::subtle_button(&self.theme, preset, Message::ApplyEqPreset(preset))
            };
            presets_row = presets_row.push(btn);
        }

        presets_row = presets_row.push(Space::new().width(Length::Fill));
        presets_row = presets_row.push(cquifw::ghost_button(
            &self.theme,
            text("Reset").size(12.5).color(p.danger),
            Message::ApplyEqPreset("Flat"),
        ));

        let presets_card = cquifw::card(
            &self.theme,
            column![
                text("Equalizer Presets")
                    .size(13.5)
                    .font(DEFAULT_FONT)
                    .color(p.text_primary),
                presets_row,
            ]
            .spacing(10),
        );

        let page_col = column![
            canvas_card,
            sliders_card,
            presets_card,
        ]
        .spacing(16);

        scrollable(page_col).into()
    }

    fn view_multipoint(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;

        let info_card = cquifw::card(
            &self.theme,
            row![
                text("󰂯").size(24.0).font(DEFAULT_FONT).color(p.accent),
                column![
                    text("Multipoint & Paired Devices")
                        .size(14.5)
                        .font(DEFAULT_FONT)
                        .color(p.text_primary),
                    text("Manage active connections across phones, laptops, and tablets")
                        .size(12.0)
                        .font(DEFAULT_FONT)
                        .color(p.text_muted),
                ]
                .spacing(2),
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        );

        let mut devices_col = column!().spacing(10);

        if self.paired_devices.is_empty() {
            devices_col = devices_col.push(cquifw::empty_state(
                &self.theme,
                "󰂲",
                "No paired Bluetooth headphones found",
            ));
        } else {
            for dev in &self.paired_devices {
                let addr = dev.address.clone();
                let is_conn = dev.connected;

                let row_item = row![
                    container(
                        text("󰋋").size(20.0).font(DEFAULT_FONT).color(if is_conn { p.accent } else { p.text_muted }),
                    )
                    .width(Length::Fixed(36.0))
                    .height(Length::Fixed(36.0))
                    .align_x(Horizontal::Center)
                    .align_y(Vertical::Center)
                    .style(move |_| style::tile(&self.theme)),
                    column![
                        text(&dev.name).size(14.0).font(DEFAULT_FONT).color(p.text_primary),
                        row![
                            text(&dev.address).size(11.0).font(DEFAULT_FONT).color(p.text_muted),
                            text(format!("• {}", dev.vendor_display())).size(11.0).font(DEFAULT_FONT).color(p.text_muted),
                        ]
                        .spacing(8),
                    ]
                    .spacing(2),
                    Space::new().width(Length::Fill),
                    cquifw::status_pill(&self.theme, if is_conn { "Connected" } else { "Paired" }, is_conn),
                    if is_conn {
                        cquifw::subtle_button(&self.theme, "Disconnect", Message::DisconnectDevice)
                    } else {
                        cquifw::primary_button(&self.theme, "Connect", Message::ConnectDevice(addr))
                    },
                ]
                .spacing(12)
                .align_y(Alignment::Center);

                devices_col = devices_col.push(cquifw::card(&self.theme, row_item));
            }
        }

        let page_col = column![info_card, devices_col].spacing(16);
        scrollable(page_col).into()
    }

    fn view_settings(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;
        let st = &self.status;

        // Action button mapping selector
        let current_action_idx = match st.action_button.as_str() {
            "anc" => 0,
            "assistant" => 1,
            _ => 0,
        };
        let action_segmented = cquifw::segmented_bar(
            &self.theme,
            &["Cycle ANC Modes", "Voice Assistant"],
            current_action_idx,
            |idx| {
                let a = match idx {
                    0 => "anc",
                    1 => "assistant",
                    _ => "anc",
                };
                Message::SetActionButton(a.to_string())
            },
        );
        let action_btn_tile = cquifw::setting_tile(
            &self.theme,
            "Custom Action Button",
            Some("Behavior of the physical hardware button on your headphones"),
            Some("󰍜"),
            action_segmented,
        );

        // Chime Volume slider
        let chime_vol = st.chime_volume.clamp(0, 100) as u8;
        let chime_slider = row![
            slider(0..=100, chime_vol, Message::SetChimeVolume).width(Length::Fixed(140.0)),
            text(format!("{chime_vol}%")).size(12.0).font(DEFAULT_FONT).color(p.accent),
        ]
        .spacing(10)
        .align_y(Alignment::Center);

        let chime_tile = cquifw::setting_tile(
            &self.theme,
            "Feedback Chime Volume",
            Some("Volume of sound cues when toggling ANC or power"),
            Some("󰕿"),
            chime_slider,
        );

        // Standby Sleep Timer
        let standby_options = ["Never", "5m", "15m", "30m", "1h"];
        let standby_segmented = cquifw::segmented_bar(
            &self.theme,
            &standby_options,
            0,
            |idx| {
                let val = match idx {
                    0 => "never",
                    1 => "5m",
                    2 => "15m",
                    3 => "30m",
                    4 => "1h",
                    _ => "never",
                };
                Message::SetStandby(val.to_string())
            },
        );
        let standby_tile = cquifw::setting_tile(
            &self.theme,
            "Auto-Standby Sleep Timer",
            Some("Powers down headphones when no audio is played"),
            Some("󰒲"),
            standby_segmented,
        );

        // Microphone Mode
        let mic_options = ["Auto", "Left Earbud", "Right Earbud"];
        let mic_segmented = cquifw::segmented_bar(
            &self.theme,
            &mic_options,
            0,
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
        let mic_tile = cquifw::setting_tile(
            &self.theme,
            "Microphone Earbud Selection",
            Some("Selects which earbud's microphone handles calls and voice"),
            Some("󰍬"),
            mic_segmented,
        );

        let page_col = column![
            action_btn_tile,
            chime_tile,
            standby_tile,
            mic_tile,
        ]
        .spacing(14);

        scrollable(page_col).into()
    }

    fn view_diagnostics(&self) -> Element<'_, Message> {
        let p = &self.theme.palette;

        // Daemon supervisor card
        let service_badge_color = if self.service_active { p.accent_green } else { p.danger };
        let service_card = cquifw::card(
            &self.theme,
            column![
                row![
                    container(
                        text("󰚌").size(22.0).font(DEFAULT_FONT).color(p.accent),
                    )
                    .width(Length::Fixed(40.0))
                    .height(Length::Fixed(40.0))
                    .align_x(Horizontal::Center)
                    .align_y(Vertical::Center)
                    .style(move |_| style::tile(&self.theme)),
                    column![
                        text("resonate.service (systemd unit)")
                            .size(14.5)
                            .font(DEFAULT_FONT)
                            .color(p.text_primary),
                        text(&self.service_status_str)
                            .size(12.0)
                            .font(DEFAULT_FONT)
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
                        row![
                            cquifw::primary_button(&self.theme, "Start Service", Message::StartDaemon),
                        ]
                    },
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(12),
        );

        // Event log card
        let mut logs_col = column!().spacing(6);
        for entry in self.logs.iter().rev() {
            let log_color = if entry.is_error { p.danger } else { p.text_secondary };
            let log_item = row![
                text(&entry.time)
                    .size(11.0)
                    .font(DEFAULT_FONT)
                    .color(p.text_muted),
                text(&entry.message)
                    .size(12.0)
                    .font(DEFAULT_FONT)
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
                    .font(DEFAULT_FONT)
                    .color(p.text_primary),
                logs_container,
            ]
            .spacing(10),
        );

        let page_col = column![service_card, logs_card].spacing(16);
        scrollable(page_col).into()
    }
}
