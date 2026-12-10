//! Central device management, background monitoring loop, and vendor session lifecycle.
//!
//! Orchestrates Bluetooth connections, vendor-specific control channels (Apple L2CAP,
//! B&W GATT), smart auto-pause transitions, persistent settings updates,
//! and periodic telemetry health checks.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, RwLock, broadcast, mpsc, watch};
use zbus::Connection;
use zbus::fdo::{ObjectManagerProxy, PropertiesProxy};

use crate::audio::{AudioMonitor, AutoPauseCoordinator};
use crate::dbus_service::ResonateState;
use crate::inventory::{BluetoothInventory, DeviceVendor, PairedDevice};
use crate::notifications::NotificationService;
use crate::protocols::aap::{
    self, BatteryKind, BatteryStatus, Frame, ListeningMode, MicSelection, Opcode, SettingId,
    SettingNotice,
};
use crate::protocols::bw::{
    BWRPC, BWRPCCommand, BWRPCMessage, BWRPCMessageKind, BWRPCatalog, BwAncMode,
    BwAncWireProfile, BwPairedDevice, decode_paired_device, format_bw_5band, format_bw_tone,
    parse_bw_action_button, parse_bw_level, parse_bw_paired_count, parse_bw_wear_sensitivity,
};
use crate::settings::SettingsStore;
use crate::transport::bluez::BluezGattClient;
use crate::transport::l2cap::AppleL2capSession;

/// Formats the current [`ResonateState`] as pretty-printed JSON.
pub fn format_state_json(s: &ResonateState) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "connected": s.connected,
        "connectionState": s.connection_state,
        "deviceName": s.device_name,
        "modelName": s.model_name,
        "vendor": s.vendor,
        "batteryPercent": if s.battery_percent >= 0 { serde_json::Value::from(s.battery_percent) } else { serde_json::Value::Null },
        "batteryLeft": if s.battery_left >= 0 { serde_json::Value::from(s.battery_left) } else { serde_json::Value::Null },
        "batteryRight": if s.battery_right >= 0 { serde_json::Value::from(s.battery_right) } else { serde_json::Value::Null },
        "batteryCase": if s.battery_case >= 0 { serde_json::Value::from(s.battery_case) } else { serde_json::Value::Null },
        "isCharging": s.is_charging,
        "noiseMode": s.noise_mode,
        "audioSink": s.audio_sink,
        "earDetection": s.ear_detection,
        "autoPause": s.auto_pause,
        "inEar": s.in_ear,
        "inEarPrimary": s.in_ear_primary,
        "inEarSecondary": s.in_ear_secondary,
        "wearSensitivity": if s.wear_sensitivity >= 0 { serde_json::Value::from(s.wear_sensitivity) } else { serde_json::Value::Null },
        "conversationAwareness": s.conv_aware,
        "micMode": s.mic_mode,
        "oneBudAnc": s.one_bud_anc,
        "chimeVolume": s.chime_volume,
        "standbyMinutes": s.standby_minutes,
        "actionButton": if s.action_button.is_empty() { "anc" } else { &s.action_button },
        "equalizerPreset": s.equalizer_preset,
        "bwEqMode": s.bw_eq_mode,
        "bwBass": s.bw_bass,
        "bwTreble": s.bw_treble,
        "bwEqBands": s.bw_eq_bands,
    })).unwrap_or_else(|_| "{}".to_string())
}

fn parse_apple_anc_mode(mode_str: &str) -> Option<(ListeningMode, &'static str)> {
    match mode_str.trim().to_lowercase().as_str() {
        "off" => Some((ListeningMode::Off, "off")),
        "anc" | "nc" | "on" | "noise_cancellation" | "noise_cancelling" => {
            Some((ListeningMode::NoiseCancellation, "anc"))
        }
        "ambient" | "transparency" | "passthrough" => {
            Some((ListeningMode::Transparency, "ambient"))
        }
        "adaptive" => Some((ListeningMode::Adaptive, "adaptive")),
        _ => None,
    }
}

fn parse_standby_minutes(val: &str) -> Option<i32> {
    let clean = val.trim().to_lowercase();
    if clean.is_empty() {
        return None;
    }
    match clean.as_str() {
        "never" | "off" | "disable" | "disabled" => Some(0),
        _ => {
            if let Some(hours_str) = clean.strip_suffix('h') {
                hours_str
                    .trim()
                    .parse::<i32>()
                    .ok()
                    .map(|h| h.saturating_mul(60).max(0))
            } else if let Some(min_str) =
                clean.strip_suffix("min").or_else(|| clean.strip_suffix('m'))
            {
                min_str.trim().parse::<i32>().ok().map(|m| m.max(0))
            } else {
                clean.parse::<i32>().ok().map(|m| m.max(0))
            }
        }
    }
}

/// Central controller managing runtime state, vendor control sessions, and event dispatch.
pub struct DeviceManager {
    /// Shared runtime state containing current battery, listening mode, and wear status.
    pub state: Arc<RwLock<ResonateState>>,
    active_apple_session: Arc<Mutex<Option<AppleL2capSession>>>,
    apple_connect_lock: Arc<Mutex<()>>,
    active_bw_client: Arc<Mutex<Option<BluezGattClient>>>,
    bw_connect_lock: Arc<Mutex<()>>,
    bw_msg_tx: broadcast::Sender<BWRPCMessage>,
    bw_anc_profile: Arc<RwLock<BwAncWireProfile>>,
    bw_bass: Arc<RwLock<Option<i32>>>,
    bw_treble: Arc<RwLock<Option<i32>>>,
    bw_eq_5band: Arc<RwLock<Option<Vec<i32>>>>,
    bw_supports_5band: Arc<RwLock<bool>>,
    bw_supports_tone: Arc<RwLock<bool>>,
    bw_paired_devices: Arc<RwLock<Vec<BwPairedDevice>>>,
    bw_multipoint_last_refresh: Arc<Mutex<Option<std::time::Instant>>>,
    bw_multipoint_refresh_lock: Arc<Mutex<()>>,
    bw_wear_sensitivity: Arc<RwLock<Option<u8>>>,
    last_reconnect_attempt: Arc<Mutex<Option<(String, std::time::Instant)>>>,
    active_address: Arc<RwLock<Option<String>>>,
    active_model_name: Arc<RwLock<Option<String>>>,
    verbose: Arc<AtomicBool>,
    /// Tokio runtime handle for spawning background tasks from synchronous contexts.
    pub handle: tokio::runtime::Handle,
    /// Persistent user settings store.
    pub settings: Arc<Mutex<SettingsStore>>,
    /// Desktop notification service.
    pub notifications: Arc<Mutex<NotificationService>>,
    dbus_conn: Arc<Mutex<Option<Connection>>>,
    /// Media player auto-pause and resume coordinator.
    pub auto_pause: Arc<Mutex<AutoPauseCoordinator>>,
}

impl DeviceManager {
    /// Creates a new `DeviceManager` with initial settings and empty state.
    pub fn new(state: Arc<RwLock<ResonateState>>, handle: tokio::runtime::Handle) -> Self {
        let store = SettingsStore::load();
        let auto_pause_enabled = store.data.auto_pause_enabled;
        let (bw_msg_tx, _) = broadcast::channel(64);
        let env_verbose = std::env::var("RESONATE_DEBUG")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

        Self {
            state,
            active_apple_session: Arc::new(Mutex::new(None)),
            apple_connect_lock: Arc::new(Mutex::new(())),
            active_bw_client: Arc::new(Mutex::new(None)),
            bw_connect_lock: Arc::new(Mutex::new(())),
            bw_msg_tx,
            bw_anc_profile: Arc::new(RwLock::new(BwAncWireProfile::Standard)),
            bw_bass: Arc::new(RwLock::new(None)),
            bw_treble: Arc::new(RwLock::new(None)),
            bw_eq_5band: Arc::new(RwLock::new(None)),
            bw_supports_5band: Arc::new(RwLock::new(false)),
            bw_supports_tone: Arc::new(RwLock::new(false)),
            bw_paired_devices: Arc::new(RwLock::new(Vec::new())),
            bw_multipoint_last_refresh: Arc::new(Mutex::new(None)),
            bw_multipoint_refresh_lock: Arc::new(Mutex::new(())),
            bw_wear_sensitivity: Arc::new(RwLock::new(None)),
            last_reconnect_attempt: Arc::new(Mutex::new(None)),
            active_address: Arc::new(RwLock::new(None)),
            active_model_name: Arc::new(RwLock::new(None)),
            verbose: Arc::new(AtomicBool::new(env_verbose)),
            handle,
            settings: Arc::new(Mutex::new(store)),
            notifications: Arc::new(Mutex::new(NotificationService::new())),
            dbus_conn: Arc::new(Mutex::new(None)),
            auto_pause: Arc::new(Mutex::new(AutoPauseCoordinator::new(auto_pause_enabled))),
        }
    }

    /// Enables or disables verbose protocol diagnostics logging at runtime.
    pub fn set_verbose(&self, verbose: bool) {
        if verbose {
            self.verbose.store(true, Ordering::Relaxed);
        }
    }

    /// Enables or disables smart auto-pause and auto-resume behavior via MPRIS when earbuds are removed or inserted.
    pub async fn set_auto_pause(&self, enabled: bool) -> bool {
        self.auto_pause.lock().await.set_enabled(enabled);
        self.settings.lock().await.set_auto_pause(enabled);
        self.state.write().await.auto_pause = enabled;
        self.notify_state_changed().await;
        true
    }

    /// Stores the active session D-Bus connection for broadcasting `StateChanged` signals.
    pub async fn set_dbus_connection(&self, conn: Connection) {
        *self.dbus_conn.lock().await = Some(conn);
    }

    /// Emits the `StateChanged(s)` D-Bus signal containing complete JSON status telemetry.
    pub async fn notify_state_changed(&self) {
        let json = self.get_status_json().await;
        if let Some(conn) = self.dbus_conn.lock().await.as_ref() {
            let _ = conn
                .emit_signal(
                    None::<()>,
                    "/org/headbridge",
                    "org.headbridge.Manager",
                    "StateChanged",
                    &(json,),
                )
                .await;
        }
    }

    /// Returns the current runtime state serialized as pretty-printed JSON.
    pub async fn get_status_json(&self) -> String {
        let s = self.state.read().await;
        format_state_json(&s)
    }

    /// Fetches all paired Bluetooth audio devices from BlueZ and serializes the list as pretty-printed JSON.
    pub async fn list_devices_json(&self) -> String {
        match BluetoothInventory::fetch_paired_devices().await {
            Ok(devices) => {
                serde_json::to_string_pretty(&devices).unwrap_or_else(|_| "[]".to_string())
            }
            Err(e) => {
                eprintln!("Error fetching paired devices: {:?}", e);
                "[]".to_string()
            }
        }
    }

    async fn clear_bw_session_if_id(&self, session_id: u64) {
        let mut guard = self.active_bw_client.lock().await;
        if guard.as_ref().is_some_and(|c| c.id() == session_id) {
            *guard = None;
        }
    }

    async fn mark_bw_audio_only_if_active(&self, expected_addr: &str) {
        if self.active_address.read().await.as_deref() != Some(expected_addr) {
            return;
        }
        let changed = {
            let mut s = self.state.write().await;
            if s.connected
                && s.vendor == "Bowers & Wilkins"
                && s.connection_state != "connected (audio only)"
            {
                s.connection_state = "connected (audio only)".to_string();
                true
            } else {
                false
            }
        };
        if changed {
            self.notify_state_changed().await;
        }
    }

    async fn ensure_bw_client(&self) -> Result<BluezGattClient, String> {
        if let Some(client) = self.active_bw_client.lock().await.clone() {
            if client.is_alive().await {
                return Ok(client);
            }
            self.clear_bw_session_if_id(client.id()).await;
        }

        let (is_bw, dev_name, addr_opt, model_opt) = {
            let s = self.state.read().await;
            let addr = self.active_address.read().await.clone();
            let model = self.active_model_name.read().await.clone();
            (
                s.connected && s.vendor == "Bowers & Wilkins",
                s.device_name.clone(),
                addr,
                model,
            )
        };

        let Some(addr) = addr_opt.filter(|_| is_bw) else {
            return Err("No active Bowers & Wilkins headphone connected".to_string());
        };

        let (ok, msg) = self
            .start_bw_session(&addr, &dev_name, model_opt.as_deref(), None, false)
            .await;
        if !ok {
            return Err(msg);
        }

        self.active_bw_client
            .lock()
            .await
            .clone()
            .ok_or_else(|| "B&W GATT session unavailable after reconnect".to_string())
    }

    async fn bw_send_and_wait_on_client<T: serde::Serialize>(
        &self,
        client: &BluezGattClient,
        command: BWRPCCommand,
        payload: Option<&T>,
        timeout: Duration,
    ) -> Result<BWRPCMessage, String> {
        let mut rx = self.bw_msg_tx.subscribe();
        if self.verbose.load(Ordering::Relaxed)
            && let Ok(raw) = BWRPC::build_request(command, payload)
        {
            eprintln!("[B&W TX] {} [{}] {:02X?}", command.name, command.key(), raw);
        }

        if let Err(e) = client.send_command(command, payload).await {
            if e.is_transport_disconnect() {
                self.clear_bw_session_if_id(client.id()).await;
            }
            return Err(e.to_string());
        }

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "Timed out waiting for B&W response to {}",
                    command.name
                ));
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(msg)) => {
                    if msg.kind == BWRPCMessageKind::Response
                        && msg.command.namespace == command.namespace
                        && msg.command.id == command.id
                    {
                        return Ok(msg);
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err("B&W message channel closed".to_string());
                }
                Err(_) => {
                    return Err(format!(
                        "Timed out waiting for B&W response to {}",
                        command.name
                    ));
                }
            }
        }
    }

    async fn bw_send_and_wait<T: serde::Serialize>(
        &self,
        command: BWRPCCommand,
        payload: Option<&T>,
        timeout: Duration,
    ) -> Result<BWRPCMessage, String> {
        for attempt in 0..2 {
            let client = self.ensure_bw_client().await?;
            match self
                .bw_send_and_wait_on_client(&client, command, payload, timeout)
                .await
            {
                Ok(msg) => return Ok(msg),
                Err(err) => {
                    let is_alive = client.is_alive().await;
                    if !is_alive {
                        self.clear_bw_session_if_id(client.id()).await;
                        if let Some(addr) = self.active_address.read().await.clone() {
                            self.mark_bw_audio_only_if_active(&addr).await;
                        }
                    }
                    let should_retry = attempt == 0
                        && (!is_alive
                            || err.to_lowercase().contains("unknownobject")
                            || err.to_lowercase().contains("notconnected")
                            || err.to_lowercase().contains("disconnected")
                            || err.to_lowercase().contains("timed out"));
                    if should_retry {
                        if self.verbose.load(Ordering::Relaxed) {
                            eprintln!(
                                "[B&W] {} failed ({}) — reconnecting GATT session and retrying...",
                                command.name, err
                            );
                        }
                        self.clear_bw_session_if_id(client.id()).await;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
        Err(format!("Failed to send B&W command {}", command.name))
    }

    async fn bw_set_and_confirm<T: serde::Serialize>(
        &self,
        set_cmd: BWRPCCommand,
        payload: &T,
        get_cmd: BWRPCCommand,
    ) -> Result<BWRPCMessage, String> {
        let set_resp = self
            .bw_send_and_wait(set_cmd, Some(payload), Duration::from_millis(1800))
            .await?;
        if !set_resp.succeeded() {
            return Err(format!(
                "Headphone rejected {} (device error {})",
                set_cmd.name, set_resp.error_code
            ));
        }

        tokio::time::sleep(Duration::from_millis(250)).await;
        let mut get_resp = self
            .bw_send_and_wait(get_cmd, None::<&()>, Duration::from_millis(1500))
            .await?;

        for _retry in 0..2 {
            if get_resp.error_code != 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            get_resp = self
                .bw_send_and_wait(get_cmd, None::<&()>, Duration::from_millis(1500))
                .await?;
        }

        if !get_resp.succeeded() {
            return Err(format!(
                "Headphone failed read-back {} (device error {})",
                get_cmd.name, get_resp.error_code
            ));
        }

        Ok(get_resp)
    }

    async fn refresh_bw_multipoint(&self, force: bool) -> Result<Vec<BwPairedDevice>, String> {
        let _mp_guard = self.bw_multipoint_refresh_lock.lock().await;

        if !force {
            let cached = self.bw_paired_devices.read().await;
            let recent = self
                .bw_multipoint_last_refresh
                .lock()
                .await
                .is_some_and(|t| t.elapsed() < Duration::from_secs(15));
            if !cached.is_empty() && recent {
                return Ok(cached.clone());
            }
        }

        let count_msg = self
            .bw_send_and_wait::<()>(
                BWRPCatalog::PAIRED_DEVICE_COUNT_GET,
                None,
                Duration::from_millis(1800),
            )
            .await?;
        if !count_msg.succeeded() {
            return Err(format!(
                "Paired device count query rejected (device error {})",
                count_msg.error_code
            ));
        }

        let count = parse_bw_paired_count(&count_msg).unwrap_or(0).min(16);
        let mut fresh_list = Vec::with_capacity(count);
        for i in 0..count {
            let idx = i as u8;
            match self
                .bw_send_and_wait(
                    BWRPCatalog::PAIRED_DEVICE_GET,
                    Some(&idx),
                    Duration::from_millis(1500),
                )
                .await
            {
                Ok(msg) if msg.succeeded() => {
                    if let Some(ref payload) = msg.payload_bytes
                        && let Some(dev) = decode_paired_device(i, payload)
                    {
                        fresh_list.push(dev);
                    }
                }
                Ok(_) | Err(_) => {}
            }
        }

        fresh_list.sort_by_key(|d| d.id);
        *self.bw_paired_devices.write().await = fresh_list.clone();
        *self.bw_multipoint_last_refresh.lock().await = Some(std::time::Instant::now());
        Ok(fresh_list)
    }

    /// Queries the multipoint paired device list from the active Bowers & Wilkins headphone over BLE GATT.
    ///
    /// Returns `(true, json)` with the device list on success, or `(false, error_message)` on failure.
    pub async fn get_multipoint(&self) -> (bool, String) {
        let is_bw = {
            let s = self.state.read().await;
            s.connected && s.vendor == "Bowers & Wilkins"
        };
        if !is_bw && self.active_bw_client.lock().await.is_none() {
            return (
                false,
                "No active device supporting multipoint is connected".to_string(),
            );
        }

        match self.refresh_bw_multipoint(false).await {
            Ok(list) => match serde_json::to_string(&list) {
                Ok(json) => (true, json),
                Err(e) => (
                    false,
                    format!("Failed to serialize multipoint devices: {}", e),
                ),
            },
            Err(e) => (false, e),
        }
    }

    /// Requests the active Bowers & Wilkins headphone to connect to a paired multipoint device by index, name, or MAC address.
    pub async fn connect_multipoint(&self, target: &str) -> (bool, String) {
        let target_trim = target.trim();
        if target_trim.is_empty() {
            return (
                false,
                "Target device (index, name, or MAC address) must be specified.".to_string(),
            );
        }

        if let Err(e) = self.ensure_bw_client().await {
            return (
                false,
                format!("No Bowers & Wilkins headphone actively connected ({}).", e),
            );
        }

        if self.bw_paired_devices.read().await.is_empty() {
            let _ = self.refresh_bw_multipoint(true).await;
        }

        let devices = self.bw_paired_devices.read().await.clone();
        let matched = devices.iter().find(|d| {
            d.id.to_string() == target_trim
                || d.address.eq_ignore_ascii_case(target_trim)
                || d.name.to_lowercase().contains(&target_trim.to_lowercase())
        });

        let Some(dev) = matched else {
            return (
                false,
                format!(
                    "Device '{}' not found in paired multipoint list. Run 'resonate multipoint' to view devices.",
                    target_trim
                ),
            );
        };

        let idx = dev.id as u8;
        match self
            .bw_send_and_wait(
                BWRPCatalog::PAIRED_DEVICE_CONNECT,
                Some(&idx),
                Duration::from_millis(2000),
            )
            .await
        {
            Ok(resp) if resp.succeeded() => {}
            Ok(resp) => {
                return (
                    false,
                    format!(
                        "Headphone rejected multipoint connect for {} (device error {})",
                        dev.name, resp.error_code
                    ),
                );
            }
            Err(e) => {
                return (
                    false,
                    format!("Failed to send connect command for {}: {}", dev.name, e),
                );
            }
        }

        *self.bw_multipoint_last_refresh.lock().await = None;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = self.refresh_bw_multipoint(true).await;

        (
            true,
            format!(
                "Requested connection to multipoint device [{}]: {} ({})",
                dev.id, dev.name, dev.address
            ),
        )
    }

    /// Requests the active Bowers & Wilkins headphone to disconnect from a paired multipoint device by index, name, or MAC address.
    pub async fn disconnect_multipoint(&self, target: &str) -> (bool, String) {
        let target_trim = target.trim();
        if target_trim.is_empty() {
            return (
                false,
                "Target device (index, name, or MAC address) must be specified.".to_string(),
            );
        }

        if let Err(e) = self.ensure_bw_client().await {
            return (
                false,
                format!("No Bowers & Wilkins headphone actively connected ({}).", e),
            );
        }

        if self.bw_paired_devices.read().await.is_empty() {
            let _ = self.refresh_bw_multipoint(true).await;
        }

        let devices = self.bw_paired_devices.read().await.clone();
        let matched = devices.iter().find(|d| {
            d.id.to_string() == target_trim
                || d.address.eq_ignore_ascii_case(target_trim)
                || d.name.to_lowercase().contains(&target_trim.to_lowercase())
        });

        let Some(dev) = matched else {
            return (
                false,
                format!(
                    "Device '{}' not found in paired multipoint list. Run 'resonate multipoint' to view devices.",
                    target_trim
                ),
            );
        };

        let idx = dev.id as u8;
        match self
            .bw_send_and_wait(
                BWRPCatalog::PAIRED_DEVICE_DISCONNECT,
                Some(&idx),
                Duration::from_millis(2000),
            )
            .await
        {
            Ok(resp) if resp.succeeded() => {}
            Ok(resp) => {
                return (
                    false,
                    format!(
                        "Headphone rejected multipoint disconnect for {} (device error {})",
                        dev.name, resp.error_code
                    ),
                );
            }
            Err(e) => {
                return (
                    false,
                    format!("Failed to send disconnect command for {}: {}", dev.name, e),
                );
            }
        }

        *self.bw_multipoint_last_refresh.lock().await = None;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = self.refresh_bw_multipoint(true).await;

        (
            true,
            format!(
                "Requested disconnection from multipoint device [{}]: {} ({})",
                dev.id, dev.name, dev.address
            ),
        )
    }

    /// Connects to a headphone by name substring or Bluetooth MAC address.
    ///
    /// Ensures connection in BlueZ first if not already connected, then establishes
    /// the vendor-specific control session (L2CAP for Apple, BLE GATT for B&W).
    pub async fn connect_device(&self, target: &str) -> (bool, String) {
        let devices = match BluetoothInventory::fetch_paired_devices().await {
            Ok(d) => d,
            Err(e) => return (false, format!("Failed to read devices: {}", e)),
        };

        let target_upper = target.to_uppercase();
        let target_lower = target.to_lowercase();

        let matched = devices
            .into_iter()
            .find(|d| d.address == target_upper || d.name.to_lowercase().contains(&target_lower));

        let device = match matched {
            Some(d) => d,
            None => {
                return (
                    false,
                    format!("Device '{}' not found in paired devices", target),
                );
            }
        };

        if !device.is_supported() {
            return (
                false,
                format!(
                    "Device '{}' ({}) is not a supported headphone",
                    device.name, device.address
                ),
            );
        }

        if let Some(current) = self.active_address.read().await.as_deref()
            && current == device.address
            && self.state.read().await.connected
        {
            let vendor_alive = match device.vendor {
                DeviceVendor::Apple => self.active_apple_session.lock().await.is_some(),
                DeviceVendor::BowersWilkins => match self.active_bw_client.lock().await.clone() {
                    Some(c) => c.is_alive().await,
                    None => false,
                },
                DeviceVendor::Unknown => false,
            };
            if vendor_alive {
                return (
                    true,
                    format!("Already connected to {} ({})", device.name, device.address),
                );
            }
        }

        // 1. Ensure connected in BlueZ
        if !device.connected {
            if let Err(e) = Self::bluez_connect(&device.address).await {
                return (false, format!("BlueZ connect failed: {}", e));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        // 2. Connect vendor session
        self.connect_vendor_session(&device).await
    }

    /// Disconnects the active vendor session, clears cached state, and notifies clients via D-Bus.
    pub async fn disconnect_device(&self) -> bool {
        let old_addr = self.active_address.write().await.take();
        *self.active_model_name.write().await = None;
        *self.active_apple_session.lock().await = None;
        *self.active_bw_client.lock().await = None;
        *self.bw_bass.write().await = None;
        *self.bw_treble.write().await = None;
        *self.bw_eq_5band.write().await = None;
        *self.bw_supports_5band.write().await = false;
        *self.bw_supports_tone.write().await = false;
        self.bw_paired_devices.write().await.clear();
        *self.bw_multipoint_last_refresh.lock().await = None;
        *self.bw_wear_sensitivity.write().await = None;
        *self.last_reconnect_attempt.lock().await = None;

        let dbus_conn = self.dbus_conn.lock().await.clone();
        if let Some(conn) = dbus_conn.as_ref() {
            self.auto_pause.lock().await.on_disconnect(conn).await;
        } else {
            self.auto_pause.lock().await.reset();
        }

        let name = {
            let mut s = self.state.write().await;
            let n = s.device_name.clone();
            s.connected = false;
            s.connection_state = "idle".to_string();
            s.device_name = String::new();
            s.model_name = String::new();
            s.vendor = String::new();
            s.battery_percent = -1;
            s.battery_left = -1;
            s.battery_right = -1;
            s.battery_case = -1;
            s.is_charging = false;
            s.noise_mode = "off".to_string();
            s.ear_detection = false;
            s.in_ear = false;
            s.in_ear_primary = String::new();
            s.in_ear_secondary = String::new();
            s.wear_sensitivity = -1;
            s.conv_aware = false;
            s.mic_mode = String::new();
            s.one_bud_anc = false;
            s.chime_volume = 0;
            s.standby_minutes = 0;
            s.action_button = String::new();
            s.equalizer_preset = String::new();
            s.bw_eq_mode = String::new();
            s.bw_bass = None;
            s.bw_treble = None;
            s.bw_eq_bands = None;
            n
        };

        if old_addr.is_some() && !name.is_empty() {
            self.notifications
                .lock()
                .await
                .notify_disconnected(&name)
                .await;
        }

        self.notify_state_changed().await;
        true
    }

    async fn clear_apple_session_if_id(&self, session_id: u64) {
        let mut guard = self.active_apple_session.lock().await;
        if guard.as_ref().is_some_and(|s| s.id() == session_id) {
            *guard = None;
        }
    }

    async fn await_apple_anc_confirmation(&self, canonical_mode: &str, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if self.state.read().await.noise_mode == canonical_mode {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        self.state.read().await.noise_mode == canonical_mode
    }

    async fn finalize_apple_anc_mode(&self, canonical_mode: &str) -> (bool, String) {
        if self.state.read().await.noise_mode != canonical_mode {
            self.state.write().await.noise_mode = canonical_mode.to_string();
            self.notify_state_changed().await;
        }
        if let Some(addr) = self.active_address.read().await.as_deref() {
            self.settings
                .lock()
                .await
                .set_preferred_noise_mode(addr, canonical_mode);
        }
        (true, format!("ANC mode set to {}", canonical_mode))
    }

    /// Sets the Active Noise Cancellation / Listening mode (`"off"`, `"anc"`, `"ambient"` / `"transparency"`, `"adaptive"`, `"wind"`).
    pub async fn set_anc(&self, mode_str: &str) -> (bool, String) {
        let mode_norm = mode_str.to_lowercase();

        // 1. Apple
        let mut apple_session = self.active_apple_session.lock().await.clone();
        if apple_session.is_none() {
            let (is_apple_vendor, dev_name) = {
                let s = self.state.read().await;
                (s.vendor == "Apple", s.device_name.clone())
            };
            if is_apple_vendor
                && let Some(addr) = self.active_address.read().await.clone()
            {
                let (reconnected, _) = self
                    .start_apple_session(&addr, &dev_name, None, None, false, false)
                    .await;
                if reconnected {
                    apple_session = self.active_apple_session.lock().await.clone();
                }
            }
        }

        if let Some(session) = apple_session {
            let Some((mode, canonical_mode)) = parse_apple_anc_mode(&mode_norm) else {
                return (
                    false,
                    format!(
                        "Unsupported Apple ANC mode: '{}'. Use off, anc, ambient, or adaptive.",
                        mode_norm
                    ),
                );
            };

            let (is_worn, ear_detect_enabled, already_in_mode) = {
                let s = self.state.read().await;
                (s.in_ear, s.ear_detection, s.noise_mode == canonical_mode)
            };
            if mode == ListeningMode::NoiseCancellation && ear_detect_enabled && !is_worn {
                // If buds are out of the ear, record as preferred mode so when they are put on, ANC is enabled automatically.
                if let Some(addr) = self.active_address.read().await.as_deref() {
                    self.settings
                        .lock()
                        .await
                        .set_preferred_noise_mode(addr, canonical_mode);
                }
                return (
                    false,
                    "AirPods are not in your ears. Put them in to use Noise Cancellation."
                        .to_string(),
                );
            }

            match session.set_noise_mode(mode).await {
                Ok(()) => {
                    if !already_in_mode {
                        let _ = self
                            .await_apple_anc_confirmation(
                                canonical_mode,
                                Duration::from_millis(150),
                            )
                            .await;
                    }
                    return self.finalize_apple_anc_mode(canonical_mode).await;
                }
                Err(send_err) => {
                    eprintln!(
                        "Apple ANC send to '{}' failed ({}) — reconnecting AAP L2CAP session and retrying...",
                        canonical_mode, send_err
                    );
                    self.clear_apple_session_if_id(session.id()).await;
                    let addr = self.active_address.read().await.clone();
                    let dev_name = self.state.read().await.device_name.clone();
                    if let Some(addr) = addr {
                        let (reconnected, _) = self
                            .start_apple_session(&addr, &dev_name, None, None, false, false)
                            .await;
                        if reconnected {
                            let new_session = self.active_apple_session.lock().await.clone();
                            if let Some(new_session) = new_session {
                                tokio::time::sleep(Duration::from_millis(150)).await;
                                if new_session.set_noise_mode(mode).await.is_ok() {
                                    let _ = self
                                        .await_apple_anc_confirmation(
                                            canonical_mode,
                                            Duration::from_millis(150),
                                        )
                                        .await;
                                    return self.finalize_apple_anc_mode(canonical_mode).await;
                                }
                            }
                        }
                    }
                    return (false, format!("Failed to send ANC command: {}", send_err));
                }
            }
        }

        // 2. Bowers & Wilkins
        let is_bw = self.active_bw_client.lock().await.is_some()
            || {
                let s = self.state.read().await;
                s.connected && s.vendor == "Bowers & Wilkins"
            };
        if is_bw {
            let Some(target_mode) = BwAncMode::parse(&mode_norm) else {
                return (
                    false,
                    format!(
                        "Unsupported Bowers & Wilkins ANC mode: '{}'. Use off, anc, or transparency.",
                        mode_norm
                    ),
                );
            };

            let mut profile = *self.bw_anc_profile.read().await;
            let mut wire_val = profile.to_wire_value(target_mode);
            let mut set_resp = match self
                .bw_send_and_wait(
                    BWRPCatalog::ANC_SET,
                    Some(&wire_val),
                    Duration::from_millis(1800),
                )
                .await
            {
                Ok(m) => m,
                Err(e) => return (false, format!("Failed to send B&W ANC command: {}", e)),
            };

            // Dynamic profile fallback if the headphone rejects our wire enum with device error 6
            if set_resp.error_code == 6 {
                let flipped = match profile {
                    BwAncWireProfile::Standard => BwAncWireProfile::OriginalPx8,
                    BwAncWireProfile::OriginalPx8 => BwAncWireProfile::Standard,
                };
                eprintln!(
                    "[B&W] ANC_SET wire={} returned error 6; switching profile {:?} -> {:?} and retrying",
                    wire_val, profile, flipped
                );
                *self.bw_anc_profile.write().await = flipped;
                profile = flipped;
                wire_val = profile.to_wire_value(target_mode);
                set_resp = match self
                    .bw_send_and_wait(
                        BWRPCatalog::ANC_SET,
                        Some(&wire_val),
                        Duration::from_millis(1800),
                    )
                    .await
                {
                    Ok(m) => m,
                    Err(e) => return (false, format!("Failed to send B&W ANC command: {}", e)),
                };
            }

            if !set_resp.succeeded() {
                return (
                    false,
                    format!(
                        "Bowers & Wilkins rejected ANC mode '{}' (device error {})",
                        target_mode.as_canonical_str(),
                        set_resp.error_code
                    ),
                );
            }

            tokio::time::sleep(Duration::from_millis(200)).await;
            let get_resp = match self
                .bw_send_and_wait(
                    BWRPCatalog::ANC_GET,
                    None::<&()>,
                    Duration::from_millis(1500),
                )
                .await
            {
                Ok(m) => m,
                Err(e) => {
                    return (
                        false,
                        format!("Failed to verify B&W ANC mode after setting: {}", e),
                    );
                }
            };

            if !get_resp.succeeded() {
                return (
                    false,
                    format!(
                        "B&W ANC read-back failed (device error {})",
                        get_resp.error_code
                    ),
                );
            }

            if let Some(val) = get_resp.decode_u8() {
                let mut current_prof = *self.bw_anc_profile.read().await;
                if let Some(corrected) = current_prof.detect_profile_correction(val) {
                    *self.bw_anc_profile.write().await = corrected;
                    current_prof = corrected;
                }
                if let Some(confirmed) = current_prof.from_wire_value(val) {
                    let canonical = confirmed.as_canonical_str();
                    let changed = {
                        let mut s = self.state.write().await;
                        if s.noise_mode != canonical {
                            s.noise_mode = canonical.to_string();
                            true
                        } else {
                            false
                        }
                    };
                    if changed {
                        self.notify_state_changed().await;
                    }
                    if confirmed == target_mode {
                        return (
                            true,
                            format!("Bowers & Wilkins ANC mode set to {}", canonical),
                        );
                    }
                    return (
                        false,
                        format!(
                            "Bowers & Wilkins reported ANC mode '{}' instead of '{}'",
                            canonical,
                            target_mode.as_canonical_str()
                        ),
                    );
                }
                return (
                    false,
                    format!(
                        "Bowers & Wilkins returned unrecognized ANC wire value {}",
                        val
                    ),
                );
            }

            return (
                false,
                "Bowers & Wilkins returned empty ANC read-back payload".to_string(),
            );
        }

        (false, "No active headphone session connected".to_string())
    }

    /// Configures tone controls or equalizers, or queries current settings if `args` is empty.
    ///
    /// Supports Bowers & Wilkins 2-band Bass / Treble tone controls (-6 to +6 dB, e.g. `"bass 2 treble -1"`, `"3 -1"`, `"flat"`)
    /// and 5-band parametric equalizers (e.g. `"0 1 2 1 0"`).
    pub async fn set_equalizer(&self, args: &str) -> (bool, String) {
        let args_trim = args.trim();
        if args_trim.is_empty() {
            let preset = self.state.read().await.equalizer_preset.clone();
            if preset.is_empty() {
                return (true, "Equalizer: default / flat".to_string());
            } else {
                return (true, format!("Equalizer: {}", preset));
            }
        }

        // B&W: Equalizer & Tone Controls
        let is_bw = self.active_bw_client.lock().await.is_some()
            || {
                let s = self.state.read().await;
                s.connected && s.vendor == "Bowers & Wilkins"
            };
        if is_bw {
            if let Err(e) = self.ensure_bw_client().await {
                return (false, format!("Failed to connect B&W GATT controls: {}", e));
            }

            let lower = args_trim.to_lowercase();
            let is_reset = lower == "flat" || lower == "reset" || lower == "off";

            let tokens: Vec<&str> = args_trim
                .split(|c: char| c.is_whitespace() || c == ',' || c == ':' || c == '=')
                .filter(|s| !s.is_empty())
                .collect();

            let has_labeled = tokens.iter().any(|&t| {
                let l = t.to_lowercase();
                l == "bass" || l == "treble"
            });

            let mut bass: Option<i32> = None;
            let mut treble: Option<i32> = None;
            let mut five_bands: Option<Vec<i32>> = None;

            if is_reset {
                bass = Some(0);
                treble = Some(0);
                five_bands = Some(vec![0, 0, 0, 0, 0]);
            } else if has_labeled {
                let mut i = 0;
                while i < tokens.len() {
                    let tok = tokens[i].to_lowercase();
                    if tok == "bass" && i + 1 < tokens.len() {
                        if let Some(val) = parse_bw_level(tokens[i + 1]) {
                            bass = Some(val);
                        }
                        i += 2;
                    } else if tok == "treble" && i + 1 < tokens.len() {
                        if let Some(val) = parse_bw_level(tokens[i + 1]) {
                            treble = Some(val);
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            } else {
                let nums: Vec<i32> = tokens.iter().filter_map(|t| parse_bw_level(t)).collect();
                if nums.len() >= 5 {
                    five_bands = Some(nums[..5].to_vec());
                } else if nums.len() == 2 {
                    bass = Some(nums[0]);
                    treble = Some(nums[1]);
                } else if nums.len() == 1 {
                    if nums[0] == 0 {
                        bass = Some(0);
                        treble = Some(0);
                        five_bands = Some(vec![0, 0, 0, 0, 0]);
                    } else {
                        bass = Some(nums[0]);
                    }
                }
            }

            if bass.is_none() && treble.is_none() && five_bands.is_none() {
                return (
                    false,
                    format!(
                        "Invalid equalizer arguments '{}'. Use e.g. 'bass 2 treble -1', 'flat', or 5 band gains.",
                        args_trim
                    ),
                );
            }

            let supports_5band = *self.bw_supports_5band.read().await;
            let supports_tone = *self.bw_supports_tone.read().await;
            let profile = *self.bw_anc_profile.read().await;

            // 5-band EQ path (only when 5-band is supported, or explicitly passed 5 bands when tone is not supported)
            let use_5band = if supports_5band && !supports_tone {
                true
            } else if supports_tone && !supports_5band {
                if five_bands.is_some() && !is_reset && bass.is_none() && treble.is_none() {
                    return (
                        false,
                        "Connected B&W headphone supports 2-band Bass/Treble tone controls, not 5-band EQ."
                            .to_string(),
                    );
                }
                false
            } else {
                five_bands.is_some()
                    && !is_reset
                    && bass.is_none()
                    && treble.is_none()
                    && profile != BwAncWireProfile::OriginalPx8
            };

            if use_5band {
                let bands = if let Some(b5) = five_bands {
                    b5
                } else {
                    let mut current = self
                        .bw_eq_5band
                        .read()
                        .await
                        .clone()
                        .unwrap_or_else(|| vec![0, 0, 0, 0, 0]);
                    if let Some(b) = bass {
                        current[0] = b;
                    }
                    if let Some(t) = treble {
                        current[4] = t;
                    }
                    current
                };

                let resp = match self
                    .bw_set_and_confirm(BWRPCatalog::EQ_SET, &bands, BWRPCatalog::EQ_GET)
                    .await
                {
                    Ok(r) => r,
                    Err(e) => return (false, format!("Failed to set B&W 5-band EQ: {}", e)),
                };

                let confirmed_bands = resp
                    .deserialize_payload::<Vec<i32>>()
                    .and_then(|r| r.ok())
                    .filter(|v| v.len() >= 5)
                    .map(|v| v[..5].to_vec())
                    .unwrap_or(bands);

                *self.bw_supports_5band.write().await = true;
                *self.bw_eq_5band.write().await = Some(confirmed_bands.clone());
                let status_str = format!("5-band EQ: {}", format_bw_5band(&confirmed_bands));
                {
                    let mut s = self.state.write().await;
                    s.bw_eq_mode = "5band".to_string();
                    s.bw_eq_bands = Some(confirmed_bands);
                    s.equalizer_preset = status_str.clone();
                }
                self.notify_state_changed().await;
                return (true, format!("B&W equalizer updated: {}", status_str));
            }

            // 2-band Bass/Treble tone controls path (Px7 S2, Px7 S2e, Px8)
            if bass.is_some() || treble.is_some() {
                if let Some(b) = bass {
                    match self
                        .bw_set_and_confirm(BWRPCatalog::BASS_SET, &b, BWRPCatalog::BASS_GET)
                        .await
                    {
                        Ok(resp) => {
                            let conf = resp.decode_i32().unwrap_or(b).clamp(-60, 60);
                            *self.bw_supports_tone.write().await = true;
                            *self.bw_bass.write().await = Some(conf);
                            self.state.write().await.bw_bass = Some(conf);
                        }
                        Err(e) => return (false, format!("Failed to set B&W bass: {}", e)),
                    }
                }
                if let Some(t) = treble {
                    match self
                        .bw_set_and_confirm(BWRPCatalog::TREBLE_SET, &t, BWRPCatalog::TREBLE_GET)
                        .await
                    {
                        Ok(resp) => {
                            let conf = resp.decode_i32().unwrap_or(t).clamp(-60, 60);
                            *self.bw_supports_tone.write().await = true;
                            *self.bw_treble.write().await = Some(conf);
                            self.state.write().await.bw_treble = Some(conf);
                        }
                        Err(e) => return (false, format!("Failed to set B&W treble: {}", e)),
                    }
                }
                let final_bass = *self.bw_bass.read().await;
                let final_treble = *self.bw_treble.read().await;
                let status_str = format_bw_tone(final_bass, final_treble);
                {
                    let mut s = self.state.write().await;
                    s.bw_eq_mode = "tone".to_string();
                    s.bw_bass = final_bass;
                    s.bw_treble = final_treble;
                    s.equalizer_preset = status_str.clone();
                }
                self.notify_state_changed().await;
                return (true, format!("B&W tone controls updated: {}", status_str));
            }
        }

        (
            false,
            "Failed to apply equalizer / tone controls".to_string(),
        )
    }

    /// Configures the auto-standby / auto-power-off timer in minutes for Bowers & Wilkins headphones.
    pub async fn set_standby(&self, val: &str) -> bool {
        let Some(minutes) = parse_standby_minutes(val) else {
            return false;
        };

        let is_bw = self.active_bw_client.lock().await.is_some()
            || {
                let s = self.state.read().await;
                s.connected && s.vendor == "Bowers & Wilkins"
            };
        if !is_bw {
            return false;
        }

        match self
            .bw_set_and_confirm(BWRPCatalog::SLEEP_SET, &minutes, BWRPCatalog::SLEEP_GET)
            .await
        {
            Ok(resp) => {
                let confirmed = resp.decode_i32().unwrap_or(minutes).max(0);
                self.state.write().await.standby_minutes = confirmed;
                self.notify_state_changed().await;
                true
            }
            Err(_) => false,
        }
    }

    /// Remaps the physical quick action button (`"anc"` or `"voice"`) on Bowers & Wilkins headphones.
    pub async fn set_action_button(&self, action: &str) -> (bool, String) {
        let is_bw = self.active_bw_client.lock().await.is_some()
            || {
                let s = self.state.read().await;
                s.connected && s.vendor == "Bowers & Wilkins"
            };
        if !is_bw {
            return (
                false,
                "Action button only supported on Bowers & Wilkins headphones".to_string(),
            );
        }

        let Some((mode, _canonical)) = parse_bw_action_button(action) else {
            return (
                false,
                format!(
                    "Invalid action button mode '{}'. Use 'anc' or 'voice'.",
                    action
                ),
            );
        };

        match self
            .bw_set_and_confirm(BWRPCatalog::BUTTON_SET, &mode, BWRPCatalog::BUTTON_GET)
            .await
        {
            Ok(resp) => {
                let confirmed_mode = resp.decode_button_mode().unwrap_or(mode);
                let chosen = if confirmed_mode == 1 { "voice" } else { "anc" };
                self.state.write().await.action_button = chosen.to_string();
                self.notify_state_changed().await;
                (true, format!("Action button configured to {}", chosen))
            }
            Err(e) => (false, format!("Failed to configure action button: {}", e)),
        }
    }

    async fn send_apple_rename_with_retry(
        &self,
        name: &str,
        initial_session: &AppleL2capSession,
        active_addr: Option<&str>,
        dev_name: &str,
    ) -> Result<(), String> {
        match initial_session.rename(name).await {
            Ok(()) => Ok(()),
            Err(send_err) => {
                eprintln!(
                    "Apple rename to '{}' failed ({}) — reconnecting AAP L2CAP session and retrying...",
                    name, send_err
                );
                self.clear_apple_session_if_id(initial_session.id()).await;
                if let Some(addr) = active_addr {
                    let (reconnected, _) = self
                        .start_apple_session(addr, dev_name, None, None, false, false)
                        .await;
                    if reconnected {
                        let new_session = self.active_apple_session.lock().await.clone();
                        if let Some(new_session) = new_session {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            if new_session.rename(name).await.is_ok() {
                                return Ok(());
                            }
                        }
                    }
                }
                Err(format!("Failed to send rename command: {}", send_err))
            }
        }
    }

    /// Renames the currently connected headphone.
    ///
    /// For Apple devices, writes the new UTF-8 name over AAP opcode `0x1A` and best-effort updates
    /// the local BlueZ `Alias` property. For Bowers & Wilkins devices, updates the local BlueZ
    /// `Alias` property.
    pub async fn rename_device(&self, name: &str) -> (bool, String) {
        let trimmed = match aap::validate_device_name(name) {
            Ok(n) => n.to_string(),
            Err(e) => return (false, e),
        };

        let (connected, vendor, dev_name) = {
            let s = self.state.read().await;
            (s.connected, s.vendor.clone(), s.device_name.clone())
        };
        let active_addr = self.active_address.read().await.clone();

        // 1. Apple
        let mut apple_session = self.active_apple_session.lock().await.clone();
        let is_apple_vendor = vendor == "Apple";
        if is_apple_vendor
            && apple_session.is_none()
            && let Some(ref addr) = active_addr
        {
            let (reconnected, _) = self
                .start_apple_session(addr, &dev_name, None, None, false, false)
                .await;
            if reconnected {
                apple_session = self.active_apple_session.lock().await.clone();
            }
        }

        if is_apple_vendor || apple_session.is_some() {
            let Some(session) = apple_session else {
                return (
                    false,
                    "No active Apple L2CAP session connected to rename.".to_string(),
                );
            };

            if let Err(err_msg) = self
                .send_apple_rename_with_retry(&trimmed, &session, active_addr.as_deref(), &dev_name)
                .await
            {
                return (false, err_msg);
            }

            let alias_err = if let Some(addr) = active_addr.as_deref() {
                Self::bluez_set_alias(addr, &trimmed)
                    .await
                    .err()
                    .map(|e| e.to_string())
            } else {
                None
            };

            self.state.write().await.device_name = trimmed.clone();
            self.notify_state_changed().await;

            return match alias_err {
                None => (true, format!("Renamed device to '{}'", trimmed)),
                Some(e) => (
                    true,
                    format!(
                        "Renamed AirPods firmware to '{}' (BlueZ alias sync failed: {})",
                        trimmed, e
                    ),
                ),
            };
        }

        // 2. Bowers & Wilkins (BlueZ local alias only; BWRPC has no hardware rename)
        if connected
            && vendor == "Bowers & Wilkins"
            && let Some(addr) = active_addr
        {
            match Self::bluez_set_alias(&addr, &trimmed).await {
                Ok(()) => {
                    self.state.write().await.device_name = trimmed.clone();
                    self.notify_state_changed().await;
                    return (
                        true,
                        format!(
                            "Updated BlueZ alias to '{}' (B&W firmware does not support hardware rename)",
                            trimmed
                        ),
                    );
                }
                Err(e) => {
                    return (false, format!("Failed to update BlueZ alias: {}", e));
                }
            }
        }

        (false, "No active headphone session connected".to_string())
    }

    /// Enables or disables Conversation Awareness on AirPods Pro 2 / AirPods 4 ANC.
    pub async fn set_conversation_awareness(&self, enabled: bool) -> bool {
        let apple_session = self.active_apple_session.lock().await.clone();
        if let Some(session) = apple_session {
            match session.set_conversation_awareness(enabled).await {
                Ok(()) => {
                    self.state.write().await.conv_aware = enabled;
                    self.notify_state_changed().await;
                    return true;
                }
                Err(_) => {
                    self.clear_apple_session_if_id(session.id()).await;
                    return false;
                }
            }
        }
        false
    }

    /// Enables or disables hardware in-ear wear sensors (Apple, Bowers & Wilkins).
    pub async fn set_ear_detection(&self, enabled: bool) -> bool {
        // Apple
        let mut apple_session = self.active_apple_session.lock().await.clone();
        if apple_session.is_none() {
            let (is_apple_vendor, dev_name) = {
                let s = self.state.read().await;
                (s.connected && s.vendor == "Apple", s.device_name.clone())
            };
            if is_apple_vendor
                && let Some(addr) = self.active_address.read().await.clone()
            {
                let (reconnected, _) = self
                    .start_apple_session(&addr, &dev_name, None, None, false, false)
                    .await;
                if reconnected {
                    apple_session = self.active_apple_session.lock().await.clone();
                }
            }
        }
        if let Some(session) = apple_session {
            match session.set_ear_detection(enabled).await {
                Ok(()) => {
                    self.state.write().await.ear_detection = enabled;
                    self.notify_state_changed().await;
                    return true;
                }
                Err(_) => {
                    self.clear_apple_session_if_id(session.id()).await;
                    return false;
                }
            }
        }

        // B&W
        let is_bw = self.active_bw_client.lock().await.is_some()
            || {
                let s = self.state.read().await;
                s.connected && s.vendor == "Bowers & Wilkins"
            };
        if is_bw
            && let Ok(resp) = self
                .bw_set_and_confirm(BWRPCatalog::WEAR_SET, &enabled, BWRPCatalog::WEAR_GET)
                .await
        {
            let mut confirmed = resp.decode_bool();
            if confirmed != Some(enabled) {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Ok(retry_resp) = self
                    .bw_send_and_wait(BWRPCatalog::WEAR_GET, None::<&()>, Duration::from_millis(1500))
                    .await
                    && retry_resp.succeeded()
                {
                    confirmed = retry_resp.decode_bool();
                }
            }
            if let Some(val) = confirmed {
                self.state.write().await.ear_detection = val;
                self.notify_state_changed().await;
            }
            return confirmed == Some(enabled);
        }

        false
    }

    /// Sets the wear sensor sensitivity for Bowers & Wilkins headphones (1 = Low, 2 = Normal, 3 = High).
    pub async fn set_wear_sensor_sensitivity(&self, level: u8) -> bool {
        if !(1..=3).contains(&level) {
            return false;
        }
        let is_bw = self.active_bw_client.lock().await.is_some()
            || {
                let s = self.state.read().await;
                s.connected && s.vendor == "Bowers & Wilkins"
            };
        if !is_bw {
            return false;
        }

        if let Ok(resp) = self
            .bw_set_and_confirm(
                BWRPCatalog::WEAR_SENSITIVITY_SET,
                &level,
                BWRPCatalog::WEAR_SENSITIVITY_GET,
            )
            .await
        {
            let mut confirmed = resp.decode_u8().filter(|v| (1..=3).contains(v));
            if confirmed != Some(level) {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Ok(retry_resp) = self
                    .bw_send_and_wait(
                        BWRPCatalog::WEAR_SENSITIVITY_GET,
                        None::<&()>,
                        Duration::from_millis(1500),
                    )
                    .await
                    && retry_resp.succeeded()
                {
                    confirmed = retry_resp.decode_u8().filter(|v| (1..=3).contains(v));
                }
            }
            if let Some(val) = confirmed {
                *self.bw_wear_sensitivity.write().await = Some(val);
                self.state.write().await.wear_sensitivity = val as i32;
                self.notify_state_changed().await;
            }
            return confirmed == Some(level);
        }
        false
    }

    /// Returns the current wear sensor sensitivity for Bowers & Wilkins headphones, if known.
    pub async fn get_wear_sensor_sensitivity(&self) -> Option<u8> {
        *self.bw_wear_sensitivity.read().await
    }

    /// Configures wear sensor state or sensitivity via action string (`"on"`, `"off"`, `"low"`, `"medium"`, `"high"`).
    pub async fn set_wear_sensor_string(&self, action: &str) -> (bool, String) {
        let action_clean = action.trim().to_lowercase();
        match action_clean.as_str() {
            "on" | "enable" | "true" | "1" => {
                let ok = self.set_ear_detection(true).await;
                (
                    ok,
                    if ok {
                        "Wear sensor enabled.".to_string()
                    } else {
                        "Failed to enable wear sensor.".to_string()
                    },
                )
            }
            "off" | "disable" | "false" | "0" => {
                let ok = self.set_ear_detection(false).await;
                (
                    ok,
                    if ok {
                        "Wear sensor disabled.".to_string()
                    } else {
                        "Failed to disable wear sensor.".to_string()
                    },
                )
            }
            "low" | "medium" | "normal" | "high" => {
                let Some(level) = parse_bw_wear_sensitivity(&action_clean) else {
                    return (false, "Invalid wear sensor sensitivity.".to_string());
                };
                let label = match level {
                    1 => "Low",
                    2 => "Normal",
                    3 => "High",
                    _ => "Normal",
                };
                let ok = self.set_wear_sensor_sensitivity(level).await;
                (
                    ok,
                    if ok {
                        format!("Bowers & Wilkins wear sensor sensitivity set to: {}", label)
                    } else {
                        "Failed to set wear sensor sensitivity.".to_string()
                    },
                )
            }
            other => (
                false,
                format!(
                    "Unknown wear sensor action '{}'. Use on, off, low, normal/medium, or high.",
                    other
                ),
            ),
        }
    }

    /// Configures active microphone selection (`"auto"`, `"left"`, `"right"`) for Apple accessories.
    pub async fn set_mic_mode(&self, mode_str: &str) -> bool {
        let mode = match mode_str.to_lowercase().as_str() {
            "auto" => MicSelection::Auto,
            "right" => MicSelection::AlwaysRight,
            "left" => MicSelection::AlwaysLeft,
            _ => return false,
        };

        let apple_session = self.active_apple_session.lock().await.clone();
        if let Some(session) = apple_session {
            match session.set_mic_mode(mode).await {
                Ok(()) => {
                    self.state.write().await.mic_mode = mode_str.to_string();
                    self.notify_state_changed().await;
                    return true;
                }
                Err(_) => {
                    self.clear_apple_session_if_id(session.id()).await;
                    return false;
                }
            }
        }
        false
    }

    /// Enables or disables single-bud active noise cancellation permission on Apple accessories.
    pub async fn set_one_bud_anc(&self, enabled: bool) -> bool {
        let apple_session = self.active_apple_session.lock().await.clone();
        if let Some(session) = apple_session {
            match session.set_one_bud_anc(enabled).await {
                Ok(()) => {
                    self.state.write().await.one_bud_anc = enabled;
                    self.notify_state_changed().await;
                    return true;
                }
                Err(_) => {
                    self.clear_apple_session_if_id(session.id()).await;
                    return false;
                }
            }
        }
        false
    }

    /// Configures case speaker and bud alert chime volume (`0..=100`) on AirPods Pro 2.
    pub async fn set_chime_volume(&self, vol: u8) -> bool {
        let apple_session = self.active_apple_session.lock().await.clone();
        if let Some(session) = apple_session {
            match session.set_chime_volume(vol).await {
                Ok(()) => {
                    self.state.write().await.chime_volume = vol as i32;
                    self.notify_state_changed().await;
                    return true;
                }
                Err(_) => {
                    self.clear_apple_session_if_id(session.id()).await;
                    return false;
                }
            }
        }
        false
    }

    async fn start_apple_session(
        &self,
        address: &str,
        name: &str,
        model_name: Option<&str>,
        battery_hint: Option<u8>,
        restore_preferred: bool,
        send_notification: bool,
    ) -> (bool, String) {
        let _connect_guard = self.apple_connect_lock.lock().await;
        *self.last_reconnect_attempt.lock().await =
            Some((address.to_string(), std::time::Instant::now()));

        if self.active_apple_session.lock().await.take().is_some() {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }

        let (tx, mut rx) = mpsc::channel::<Frame>(64);
        let address_owned = address.to_string();
        let name_owned = name.to_string();
        let resolved_model = if let Some(m) = model_name {
            *self.active_model_name.write().await = Some(m.to_string());
            m.to_string()
        } else {
            self.active_model_name
                .read()
                .await
                .clone()
                .unwrap_or_default()
        };

        {
            let mut s = self.state.write().await;
            s.connection_state = "connecting".to_string();
            s.device_name = name_owned.clone();
            s.model_name = resolved_model.clone();
            s.vendor = "Apple".to_string();
        }

        match AppleL2capSession::start(&address_owned, tx).await {
            Ok(session) => {
                let session_id = session.id();
                *self.active_apple_session.lock().await = Some(session.clone());
                *self.active_address.write().await = Some(address_owned.clone());

                // Check cached case battery and preferred noise mode from settings
                let cached_case = self
                    .settings
                    .lock()
                    .await
                    .get_cached_case_battery(&address_owned);
                let preferred_mode = if restore_preferred {
                    self.settings
                        .lock()
                        .await
                        .get_preferred_noise_mode(&address_owned)
                } else {
                    None
                };

                {
                    let mut s = self.state.write().await;
                    s.connected = true;
                    s.connection_state = "connected".to_string();
                    s.device_name = name_owned.clone();
                    s.model_name = resolved_model;
                    s.vendor = "Apple".to_string();
                    s.one_bud_anc = true;
                    if let Some(p) = battery_hint {
                        s.battery_percent = p as i32;
                    }
                    if let Some(c) = cached_case {
                        s.battery_case = c as i32;
                    }
                }

                // Spawn frame handling loop first so initial settings and restored ANC echo are captured
                let state_clone = self.state.clone();
                let active_addr_clone = self.active_address.clone();
                let settings_clone = self.settings.clone();
                let notif_clone = self.notifications.clone();
                let dbus_conn_clone = self.dbus_conn.clone();
                let auto_pause_clone = self.auto_pause.clone();
                let active_apple_session_clone = self.active_apple_session.clone();
                let expected_addr = address_owned.clone();

                tokio::spawn(async move {
                    while let Some(frame) = rx.recv().await {
                        if active_addr_clone.read().await.as_deref() != Some(&expected_addr) {
                            break;
                        }

                        let mut changed = false;

                        match Opcode::from_u8(frame.opcode) {
                            Some(Opcode::Battery) => {
                                let comps = aap::parse_battery(&frame.payload);
                                let mut s = state_clone.write().await;
                                s.is_charging = comps
                                    .iter()
                                    .any(|c| c.status == BatteryStatus::Charging);
                                for c in comps {
                                    match c.kind {
                                        BatteryKind::Right => {
                                            if c.status != BatteryStatus::Disconnected {
                                                s.battery_right = c.level as i32;
                                            }
                                        }
                                        BatteryKind::Left => {
                                            if c.status != BatteryStatus::Disconnected {
                                                s.battery_left = c.level as i32;
                                            }
                                        }
                                        BatteryKind::Case => {
                                            if c.status != BatteryStatus::Disconnected
                                                && c.level > 0
                                            {
                                                s.battery_case = c.level as i32;
                                                settings_clone
                                                    .lock()
                                                    .await
                                                    .set_cached_case_battery(
                                                        &expected_addr,
                                                        c.level,
                                                    );
                                            }
                                        }
                                        BatteryKind::Single => {
                                            s.battery_percent = c.level as i32;
                                        }
                                    }
                                }

                                if s.battery_percent < 0 {
                                    if s.battery_right >= 0 && s.battery_left >= 0 {
                                        s.battery_percent = s.battery_right.min(s.battery_left);
                                    } else if s.battery_right >= 0 {
                                        s.battery_percent = s.battery_right;
                                    } else if s.battery_left >= 0 {
                                        s.battery_percent = s.battery_left;
                                    }
                                }

                                let current_pct = s.battery_percent;
                                let current_name = s.device_name.clone();
                                let json = format_state_json(&s);
                                drop(s);
                                notif_clone
                                    .lock()
                                    .await
                                    .check_battery(&current_name, current_pct)
                                    .await;

                                if let Some(conn) = dbus_conn_clone.lock().await.as_ref() {
                                    let _ = conn
                                        .emit_signal(
                                            None::<()>,
                                            "/org/headbridge",
                                            "org.headbridge.Manager",
                                            "StateChanged",
                                            &(json,),
                                        )
                                        .await;
                                }
                            }

                            Some(Opcode::Settings) => {
                                if let Some(notice) = SettingNotice::parse(&frame)
                                    && let (Some(setting_id), Some(&val)) =
                                        (SettingId::from_u8(notice.id), notice.data.first())
                                {
                                    let mut synced_noise_mode: Option<String> = None;
                                    let mut s = state_clone.write().await;
                                    match setting_id {
                                        SettingId::NoiseControl => {
                                            let mapped = match val {
                                                1 => Some("off"),
                                                2 => Some("anc"),
                                                3 => Some("ambient"),
                                                4 => Some("adaptive"),
                                                _ => None,
                                            };
                                            if let Some(m) = mapped {
                                                s.noise_mode = m.to_string();
                                                if s.in_ear {
                                                    synced_noise_mode = Some(s.noise_mode.clone());
                                                }
                                                changed = true;
                                            }
                                        }
                                        SettingId::ConvAware => {
                                            s.conv_aware = val == 1;
                                            changed = true;
                                        }
                                        SettingId::OneBudAnc => {
                                            s.one_bud_anc = val == 1;
                                            changed = true;
                                        }
                                        SettingId::ChimeVolume => {
                                            s.chime_volume = val as i32;
                                            changed = true;
                                        }
                                        SettingId::MicMode => {
                                            s.mic_mode = match val {
                                                0 => "auto".to_string(),
                                                1 => "right".to_string(),
                                                2 => "left".to_string(),
                                                _ => "auto".to_string(),
                                            };
                                            changed = true;
                                        }
                                        SettingId::EarDetection => {
                                            s.ear_detection = val == 1;
                                            changed = true;
                                        }
                                        _ => {}
                                    }
                                    let json = format_state_json(&s);
                                    drop(s);

                                    if let Some(mode_to_save) = synced_noise_mode {
                                        settings_clone
                                            .lock()
                                            .await
                                            .set_preferred_noise_mode(&expected_addr, &mode_to_save);
                                    }

                                    if changed
                                        && let Some(conn) = dbus_conn_clone.lock().await.as_ref()
                                    {
                                        let _ = conn
                                            .emit_signal(
                                                None::<()>,
                                                "/org/headbridge",
                                                "org.headbridge.Manager",
                                                "StateChanged",
                                                &(json,),
                                            )
                                            .await;
                                    }
                                }
                            }

                            Some(Opcode::EarDetection) => {
                                if let Some(in_ear) = aap::parse_in_ear(&frame.payload) {
                                    let is_wearing = in_ear.is_worn();
                                    let was_wearing = {
                                        let s = state_clone.read().await;
                                        s.in_ear
                                    };
                                    {
                                        let mut s = state_clone.write().await;
                                        s.in_ear = is_wearing;
                                        s.in_ear_primary = in_ear.primary.as_str().to_string();
                                        s.in_ear_secondary = in_ear.secondary.as_str().to_string();
                                    }

                                    let dbus_conn = dbus_conn_clone.lock().await.clone();
                                    if let Some(conn) = dbus_conn.as_ref() {
                                        crate::audio::AutoPauseCoordinator::on_ear_status_update(
                                            auto_pause_clone.clone(),
                                            in_ear,
                                            conn,
                                        )
                                        .await;
                                    }

                                    // Auto-restore preferred ANC / listening mode when putting earbuds in
                                    let current_noise_mode =
                                        state_clone.read().await.noise_mode.clone();
                                    if !was_wearing
                                        && is_wearing
                                        && let Some(pref) = settings_clone
                                            .lock()
                                            .await
                                            .get_preferred_noise_mode(&expected_addr)
                                        && let Some((target_mode, expected_mode)) =
                                            parse_apple_anc_mode(&pref)
                                        && current_noise_mode != expected_mode
                                    {
                                        let session_opt =
                                            active_apple_session_clone.lock().await.clone();
                                        if let Some(session) = session_opt {
                                            let _ = session.set_noise_mode(target_mode).await;
                                        }
                                    }

                                    let s = state_clone.read().await;
                                    let json = format_state_json(&s);
                                    drop(s);
                                    if let Some(conn) = dbus_conn_clone.lock().await.as_ref() {
                                        let _ = conn
                                            .emit_signal(
                                                None::<()>,
                                                "/org/headbridge",
                                                "org.headbridge.Manager",
                                                "StateChanged",
                                                &(json,),
                                            )
                                            .await;
                                    }
                                }
                            }

                            _ => {}
                        }
                    }

                    println!("Apple AAP L2CAP session ended for {}", expected_addr);
                    let mut guard = active_apple_session_clone.lock().await;
                    if guard.as_ref().is_some_and(|s| s.id() == session_id) {
                        *guard = None;
                    }
                });

                // Restore preferred noise mode if configured
                if restore_preferred
                    && let Some(pref) = preferred_mode
                    && let Some((target_mode, _)) = parse_apple_anc_mode(&pref)
                {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let _ = session.set_noise_mode(target_mode).await;
                }

                // Send connection desktop notification
                if send_notification {
                    self.notifications
                        .lock()
                        .await
                        .notify_connected(
                            &name_owned,
                            "Apple",
                            battery_hint.map(|b| b as i32),
                        )
                        .await;
                }

                self.notify_state_changed().await;

                (
                    true,
                    format!("Successfully connected to {} ({})", name_owned, address_owned),
                )
            }
            Err(e) => {
                let mut s = self.state.write().await;
                s.connected = false;
                s.connection_state = "failed".to_string();
                drop(s);
                self.notify_state_changed().await;
                (
                    false,
                    format!("L2CAP connect to {} failed: {}", address_owned, e),
                )
            }
        }
    }

    async fn connect_vendor_session(&self, device: &PairedDevice) -> (bool, String) {
        let is_same_device = self.active_address.read().await.as_deref() == Some(&device.address);
        if !is_same_device {
            self.disconnect_device().await;
        }

        match device.vendor {
            DeviceVendor::Apple => {
                self.start_apple_session(
                    &device.address,
                    &device.name,
                    device.model_name.as_deref(),
                    device.battery_percent,
                    true,
                    !is_same_device,
                )
                .await
            }

            DeviceVendor::BowersWilkins => {
                self.start_bw_session(
                    &device.address,
                    &device.name,
                    device.model_name.as_deref(),
                    device.battery_percent,
                    !is_same_device,
                )
                .await
            }

            DeviceVendor::Unknown => (
                false,
                format!("Device {} is not supported by Resonate", device.name),
            ),
        }
    }

    async fn start_bw_session(
        &self,
        address: &str,
        name: &str,
        model_name: Option<&str>,
        battery_hint: Option<u8>,
        send_notification: bool,
    ) -> (bool, String) {
        let _connect_guard = self.bw_connect_lock.lock().await;

        if self.active_address.read().await.as_deref() == Some(address)
            && let Some(existing) = self.active_bw_client.lock().await.clone()
        {
            if existing.is_alive().await {
                return (
                    true,
                    format!("Connected to Bowers & Wilkins {} ({})", name, address),
                );
            }
            self.clear_bw_session_if_id(existing.id()).await;
        }

        *self.last_reconnect_attempt.lock().await =
            Some((address.to_string(), std::time::Instant::now()));

        let prev_addr = self.active_address.read().await.clone();
        *self.active_address.write().await = Some(address.to_string());
        *self.active_model_name.write().await = model_name.map(str::to_string);

        let profile_seed = model_name.unwrap_or(name);
        let detected_profile = BwAncWireProfile::for_device_name(profile_seed);
        *self.bw_anc_profile.write().await = detected_profile;

        {
            let mut s = self.state.write().await;
            s.connected = true;
            s.connection_state = "connecting".to_string();
            s.device_name = name.to_string();
            s.model_name = profile_seed.to_string();
            s.vendor = "Bowers & Wilkins".to_string();
            if let Some(p) = battery_hint {
                s.battery_percent = p as i32;
            }
        }
        self.notify_state_changed().await;

        let mut gatt_ready = false;
        let mut failure_reason = "GATT resolving".to_string();

        match Connection::system().await {
            Ok(conn) => match BluezGattClient::resolve_paths(&conn, address).await {
                Ok(Some(paths)) => match BluezGattClient::new(conn.clone(), &paths).await {
                    Ok(client) => {
                        let session_id = client.id();
                        let (pkt_tx, mut pkt_rx) = mpsc::channel::<Vec<u8>>(128);
                        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

                        // 1. Subscribe via PropertiesChanged BEFORE sending any initial commands
                        let mut sub_ok = true;
                        match BluezGattClient::subscribe_value_packets(
                            &conn,
                            client.response_path(),
                            pkt_tx.clone(),
                        )
                        .await
                        {
                            Ok(h) => client.add_task(h).await,
                            Err(e) => {
                                failure_reason = format!("PropertiesChanged subscribe failed: {e}");
                                sub_ok = false;
                            }
                        }

                        if sub_ok && let Some(notif_path) = client.notification_path() {
                            match BluezGattClient::subscribe_value_packets(
                                &conn,
                                notif_path,
                                pkt_tx.clone(),
                            )
                            .await
                            {
                                Ok(h) => client.add_task(h).await,
                                Err(e) => {
                                    if self.verbose.load(Ordering::Relaxed) {
                                        eprintln!(
                                            "[B&W] Optional notification subscribe error: {e}"
                                        );
                                    }
                                }
                            }
                        }

                        if sub_ok {
                            // 2. Spawn BlueZ lifecycle disconnect watcher (InterfacesRemoved + Device1.Connected)
                            let watch_conn = conn.clone();
                            let watch_dev_path = client.device_path().to_string();
                            let watch_req_path = client.request_path().to_string();
                            let watch_resp_path = client.response_path().to_string();
                            let shutdown_tx_watch = shutdown_tx.clone();
                            let mut shutdown_rx_watch = shutdown_rx.clone();
                            let verbose_watch = self.verbose.clone();

                            let lifecycle_handle = tokio::spawn(async move {
                                use futures_lite::StreamExt;
                                let obj_mgr_stream = match ObjectManagerProxy::builder(&watch_conn)
                                    .destination("org.bluez")
                                {
                                    Ok(b) => match b.path("/") {
                                        Ok(b2) => match b2.build().await {
                                            Ok(p) => p.receive_interfaces_removed().await.ok(),
                                            Err(_) => None,
                                        },
                                        Err(_) => None,
                                    },
                                    Err(_) => None,
                                };
                                let dev_props_stream = match PropertiesProxy::builder(&watch_conn)
                                    .destination("org.bluez")
                                {
                                    Ok(b) => match b.path(watch_dev_path.clone()) {
                                        Ok(b2) => match b2
                                            .cache_properties(zbus::proxy::CacheProperties::No)
                                            .build()
                                            .await
                                        {
                                            Ok(p) => p.receive_properties_changed().await.ok(),
                                            Err(_) => None,
                                        },
                                        Err(_) => None,
                                    },
                                    Err(_) => None,
                                };

                                if !BluezGattClient::is_device_connected(&watch_conn, &watch_dev_path)
                                    .await
                                {
                                    let _ = shutdown_tx_watch.send(true);
                                    return;
                                }

                                let mut rem_opt = obj_mgr_stream;
                                let mut prop_opt = dev_props_stream;
                                loop {
                                    tokio::select! {
                                        res = shutdown_rx_watch.changed() => {
                                            if res.is_err() || *shutdown_rx_watch.borrow() {
                                                break;
                                            }
                                        }
                                        rem = async {
                                            match rem_opt.as_mut() {
                                                Some(s) => s.next().await,
                                                None => std::future::pending().await,
                                            }
                                        } => {
                                            let Some(sig) = rem else { break; };
                                            if let Ok(args) = sig.args() {
                                                let p = args.object_path().as_str();
                                                if p == watch_dev_path
                                                    || p == watch_req_path
                                                    || p == watch_resp_path
                                                {
                                                    if verbose_watch.load(Ordering::Relaxed) {
                                                        eprintln!("[B&W] BlueZ InterfacesRemoved on {}", p);
                                                    }
                                                    break;
                                                }
                                            }
                                        }
                                        prop = async {
                                            match prop_opt.as_mut() {
                                                Some(s) => s.next().await,
                                                None => std::future::pending().await,
                                            }
                                        } => {
                                            let Some(sig) = prop else { break; };
                                            if let Ok(args) = sig.args()
                                                && args.interface_name().as_str() == "org.bluez.Device1"
                                                && let Some(val) = args.changed_properties().get("Connected")
                                                && matches!(bool::try_from(val), Ok(false))
                                            {
                                                if verbose_watch.load(Ordering::Relaxed) {
                                                    eprintln!("[B&W] BlueZ Device1 Connected=false on {}", watch_dev_path);
                                                }
                                                break;
                                            }
                                        }
                                    }
                                }
                                let _ = shutdown_tx_watch.send(true);
                            });
                            client.add_task(lifecycle_handle).await;

                            // 3. Spawn BWRPC packet ingestion and state synchronization loop
                            let state_clone = self.state.clone();
                            let active_addr_clone = self.active_address.clone();
                            let notif_clone = self.notifications.clone();
                            let dbus_conn_clone = self.dbus_conn.clone();
                            let active_bw_client_clone = self.active_bw_client.clone();
                            let bw_msg_tx_clone = self.bw_msg_tx.clone();
                            let bw_anc_profile_clone = self.bw_anc_profile.clone();
                            let bw_bass_clone = self.bw_bass.clone();
                            let bw_treble_clone = self.bw_treble.clone();
                            let bw_eq_5band_clone = self.bw_eq_5band.clone();
                            let bw_supports_5band_clone = self.bw_supports_5band.clone();
                            let bw_supports_tone_clone = self.bw_supports_tone.clone();
                            let bw_wear_sensitivity_clone = self.bw_wear_sensitivity.clone();
                            let verbose_reader = self.verbose.clone();
                            let exp_addr_main = address.to_string();

                            // Drop local pkt_tx so channel closes cleanly once subscriber tasks end
                            drop(pkt_tx);

                            tokio::spawn(async move {
                                loop {
                                    let raw = tokio::select! {
                                        res = shutdown_rx.changed() => {
                                            if res.is_err() || *shutdown_rx.borrow() {
                                                break;
                                            }
                                            continue;
                                        }
                                        pkt = pkt_rx.recv() => {
                                            match pkt {
                                                Some(p) => p,
                                                None => break,
                                            }
                                        }
                                    };

                                    if active_addr_clone.read().await.as_deref()
                                        != Some(&exp_addr_main)
                                    {
                                        break;
                                    }

                                    let msg = match BWRPC::decode(&raw) {
                                        Ok(m) => m,
                                        Err(e) => {
                                            if verbose_reader.load(Ordering::Relaxed) {
                                                eprintln!(
                                                    "[B&W RX] Decode error ({e}) raw={:02X?}",
                                                    raw
                                                );
                                            }
                                            continue;
                                        }
                                    };

                                    if verbose_reader.load(Ordering::Relaxed) {
                                        eprintln!(
                                            "[B&W RX] {:?} {} [{}] err={} payload={:02X?} raw={:02X?}",
                                            msg.kind,
                                            msg.command.name,
                                            msg.command.key(),
                                            msg.error_code,
                                            msg.payload_bytes.as_deref().unwrap_or(&[]),
                                            raw
                                        );
                                    }

                                    let mut state_changed = false;

                                    // Dynamic profile fallback on error 6
                                    if msg.command.namespace == 0x03
                                        && msg.command.id == 0x02
                                        && msg.error_code == 6
                                    {
                                        let mut prof = bw_anc_profile_clone.write().await;
                                        if *prof != BwAncWireProfile::OriginalPx8 {
                                            eprintln!(
                                                "[B&W] ANC command returned error 6; switching to OriginalPx8 profile"
                                            );
                                            *prof = BwAncWireProfile::OriginalPx8;
                                        }
                                    }

                                    match (msg.command.namespace, msg.command.id) {
                                        (0x03, 0x01) if msg.succeeded() => {
                                            if let Some(val) = msg.decode_u8() {
                                                let mut prof = *bw_anc_profile_clone.read().await;
                                                if let Some(corrected) =
                                                    prof.detect_profile_correction(val)
                                                {
                                                    *bw_anc_profile_clone.write().await = corrected;
                                                    prof = corrected;
                                                }
                                                if let Some(mode) = prof.from_wire_value(val) {
                                                    let canonical = mode.as_canonical_str();
                                                    let mut s = state_clone.write().await;
                                                    if s.noise_mode != canonical {
                                                        s.noise_mode = canonical.to_string();
                                                        state_changed = true;
                                                    }
                                                }
                                            }
                                        }
                                        (0x08, 0x0C) if msg.succeeded() => {
                                            if let Some(val) = msg.decode_i32()
                                                && (0..=100).contains(&val)
                                            {
                                                let mut s = state_clone.write().await;
                                                if s.battery_percent != val {
                                                    s.battery_percent = val;
                                                    state_changed = true;
                                                }
                                                let current_name = s.device_name.clone();
                                                drop(s);
                                                notif_clone
                                                    .lock()
                                                    .await
                                                    .check_battery(&current_name, val)
                                                    .await;
                                            }
                                        }
                                        (0x08, 0x0B) if msg.succeeded() => {
                                            if let Some(charging) = msg.decode_bool() {
                                                let mut s = state_clone.write().await;
                                                if s.is_charging != charging {
                                                    s.is_charging = charging;
                                                    state_changed = true;
                                                }
                                            }
                                        }
                                        (0x0A, 0x01) if msg.succeeded() => {
                                            if let Some(wear_val) = msg.decode_bool() {
                                                let mut s = state_clone.write().await;
                                                if s.ear_detection != wear_val {
                                                    s.ear_detection = wear_val;
                                                    state_changed = true;
                                                }
                                            }
                                        }
                                        (0x0A, 0x03) if msg.succeeded() => {
                                            if let Some(sens) = msg.decode_u8()
                                                && (1..=3).contains(&sens)
                                            {
                                                *bw_wear_sensitivity_clone.write().await =
                                                    Some(sens);
                                                let mut s = state_clone.write().await;
                                                if s.wear_sensitivity != sens as i32 {
                                                    s.wear_sensitivity = sens as i32;
                                                    state_changed = true;
                                                }
                                            }
                                        }
                                        (0x04, 0x18) if msg.succeeded() => {
                                            if let Some(val) = msg.decode_i32()
                                                && (-60..=60).contains(&val)
                                            {
                                                *bw_supports_tone_clone.write().await = true;
                                                *bw_bass_clone.write().await = Some(val);
                                                let treble_val = *bw_treble_clone.read().await;
                                                let has_5band = *bw_supports_5band_clone.read().await;
                                                let mut s = state_clone.write().await;
                                                if s.bw_bass != Some(val) {
                                                    s.bw_bass = Some(val);
                                                    state_changed = true;
                                                }
                                                if !has_5band {
                                                    if s.bw_eq_mode != "tone" {
                                                        s.bw_eq_mode = "tone".to_string();
                                                        state_changed = true;
                                                    }
                                                    let preset =
                                                        format_bw_tone(Some(val), treble_val);
                                                    if s.equalizer_preset != preset {
                                                        s.equalizer_preset = preset;
                                                        state_changed = true;
                                                    }
                                                }
                                            }
                                        }
                                        (0x04, 0x1A) if msg.succeeded() => {
                                            if let Some(val) = msg.decode_i32()
                                                && (-60..=60).contains(&val)
                                            {
                                                *bw_supports_tone_clone.write().await = true;
                                                *bw_treble_clone.write().await = Some(val);
                                                let bass_val = *bw_bass_clone.read().await;
                                                let has_5band = *bw_supports_5band_clone.read().await;
                                                let mut s = state_clone.write().await;
                                                if s.bw_treble != Some(val) {
                                                    s.bw_treble = Some(val);
                                                    state_changed = true;
                                                }
                                                if !has_5band {
                                                    if s.bw_eq_mode != "tone" {
                                                        s.bw_eq_mode = "tone".to_string();
                                                        state_changed = true;
                                                    }
                                                    let preset =
                                                        format_bw_tone(bass_val, Some(val));
                                                    if s.equalizer_preset != preset {
                                                        s.equalizer_preset = preset;
                                                        state_changed = true;
                                                    }
                                                }
                                            }
                                        }
                                        (0x04, 0x2A) if msg.succeeded() => {
                                            if let Some(bands) = msg
                                                .deserialize_payload::<Vec<i32>>()
                                                .and_then(|r| r.ok())
                                                && bands.len() >= 5
                                            {
                                                *bw_supports_5band_clone.write().await = true;
                                                let bands5 = bands[..5].to_vec();
                                                *bw_eq_5band_clone.write().await =
                                                    Some(bands5.clone());
                                                let preset = format!(
                                                    "5-band EQ: {}",
                                                    format_bw_5band(&bands5)
                                                );
                                                let mut s = state_clone.write().await;
                                                if s.bw_eq_mode != "5band"
                                                    || s.bw_eq_bands.as_ref() != Some(&bands5)
                                                    || s.equalizer_preset != preset
                                                {
                                                    s.bw_eq_mode = "5band".to_string();
                                                    s.bw_eq_bands = Some(bands5);
                                                    s.equalizer_preset = preset;
                                                    state_changed = true;
                                                }
                                            }
                                        }
                                        (0x02, 0x06) if msg.succeeded() => {
                                            if let Some(minutes) = msg.decode_i32() {
                                                let mins_clamped = minutes.max(0);
                                                let mut s = state_clone.write().await;
                                                if s.standby_minutes != mins_clamped {
                                                    s.standby_minutes = mins_clamped;
                                                    state_changed = true;
                                                }
                                            }
                                        }
                                        (0x08, 0x2B) if msg.succeeded() => {
                                            if let Some(mode_val) = msg.decode_button_mode() {
                                                let mapped =
                                                    if mode_val == 1 { "voice" } else { "anc" };
                                                let mut s = state_clone.write().await;
                                                if s.action_button != mapped {
                                                    s.action_button = mapped.to_string();
                                                    state_changed = true;
                                                }
                                            }
                                        }
                                        _ => {}
                                    }

                                    if state_changed {
                                        let s = state_clone.read().await;
                                        let json = format_state_json(&s);
                                        drop(s);
                                        if let Some(conn) = dbus_conn_clone.lock().await.as_ref() {
                                            let _ = conn
                                                .emit_signal(
                                                    None::<()>,
                                                    "/org/headbridge",
                                                    "org.headbridge.Manager",
                                                    "StateChanged",
                                                    &(json,),
                                                )
                                                .await;
                                        }
                                    }

                                    let _ = bw_msg_tx_clone.send(msg);
                                }

                                println!("B&W GATT session ended for {}", exp_addr_main);
                                {
                                    let mut guard = active_bw_client_clone.lock().await;
                                    if guard.as_ref().is_some_and(|c| c.id() == session_id) {
                                        *guard = None;
                                    }
                                }

                                if active_addr_clone.read().await.as_deref() == Some(&exp_addr_main)
                                {
                                    let changed_json = {
                                        let mut s = state_clone.write().await;
                                        if s.connected
                                            && s.vendor == "Bowers & Wilkins"
                                            && s.connection_state != "connected (audio only)"
                                        {
                                            s.connection_state = "connected (audio only)".to_string();
                                            Some(format_state_json(&s))
                                        } else {
                                            None
                                        }
                                    };
                                    if let Some(json) = changed_json
                                        && let Some(conn) = dbus_conn_clone.lock().await.as_ref()
                                    {
                                        let _ = conn
                                            .emit_signal(
                                                None::<()>,
                                                "/org/headbridge",
                                                "org.headbridge.Manager",
                                                "StateChanged",
                                                &(json,),
                                            )
                                            .await;
                                    }
                                }
                            });

                            *self.active_bw_client.lock().await = Some(client.clone());

                            // 4. Query initial hardware state sequentially (after subscriptions are live)
                            let _ = self
                                .bw_send_and_wait_on_client(
                                    &client,
                                    BWRPCatalog::ANC_GET,
                                    None::<&()>,
                                    Duration::from_millis(600),
                                )
                                .await;

                            let initial_queries = [
                                BWRPCatalog::BATTERY_PERCENTAGE_GET,
                                BWRPCatalog::CHARGING_STATUS_GET,
                                BWRPCatalog::WEAR_GET,
                                BWRPCatalog::WEAR_SENSITIVITY_GET,
                                BWRPCatalog::BASS_GET,
                                BWRPCatalog::TREBLE_GET,
                                BWRPCatalog::EQ_GET,
                                BWRPCatalog::SLEEP_GET,
                                BWRPCatalog::BUTTON_GET,
                            ];

                            let mut write_ok = true;
                            for cmd in initial_queries {
                                if let Err(e) = client.send_command::<()>(cmd, None).await
                                    && e.is_transport_disconnect()
                                {
                                    self.clear_bw_session_if_id(session_id).await;
                                    failure_reason = e.to_string();
                                    write_ok = false;
                                    break;
                                }
                            }

                            if write_ok {
                                // Brief settle for replies to arrive, then check session stayed alive
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                gatt_ready = self
                                    .active_bw_client
                                    .lock()
                                    .await
                                    .as_ref()
                                    .is_some_and(|c| c.id() == session_id);
                            }

                            if gatt_ready {
                                // Background one-shot multipoint list pre-warm
                                let mp_client = client.clone();
                                let mp_active = self.active_bw_client.clone();
                                let mp_tx = self.bw_msg_tx.clone();
                                let mp_devices = self.bw_paired_devices.clone();
                                let mp_last = self.bw_multipoint_last_refresh.clone();
                                let mp_lock = self.bw_multipoint_refresh_lock.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(300)).await;
                                    if !mp_active
                                        .lock()
                                        .await
                                        .as_ref()
                                        .is_some_and(|c| c.id() == session_id)
                                    {
                                        return;
                                    }
                                    let _guard = mp_lock.lock().await;
                                    let mut rx = mp_tx.subscribe();
                                    if mp_client
                                        .send_command::<()>(
                                            BWRPCatalog::PAIRED_DEVICE_COUNT_GET,
                                            None,
                                        )
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                    let count = wait_bw_reply(
                                        &mut rx,
                                        BWRPCatalog::PAIRED_DEVICE_COUNT_GET,
                                        Duration::from_millis(1500),
                                    )
                                    .await
                                    .filter(|m| m.succeeded())
                                    .and_then(|m| parse_bw_paired_count(&m))
                                    .unwrap_or(0)
                                    .min(16);

                                    let mut list = Vec::with_capacity(count);
                                    for i in 0..count {
                                        let mut slot_rx = mp_tx.subscribe();
                                        let idx = i as u8;
                                        if mp_client
                                            .send_command(
                                                BWRPCatalog::PAIRED_DEVICE_GET,
                                                Some(&idx),
                                            )
                                            .await
                                            .is_err()
                                        {
                                            break;
                                        }
                                        if let Some(msg) = wait_bw_reply(
                                            &mut slot_rx,
                                            BWRPCatalog::PAIRED_DEVICE_GET,
                                            Duration::from_millis(1200),
                                        )
                                        .await
                                            && msg.succeeded()
                                            && let Some(ref payload) = msg.payload_bytes
                                            && let Some(dev) = decode_paired_device(i, payload)
                                        {
                                            list.push(dev);
                                        }
                                    }
                                    if !list.is_empty() || count == 0 {
                                        list.sort_by_key(|d| d.id);
                                        *mp_devices.write().await = list;
                                        *mp_last.lock().await = Some(std::time::Instant::now());
                                    }
                                });
                            }
                        } else {
                            drop(pkt_tx);
                            let _ = shutdown_tx.send(true);
                        }
                    }
                    Err(e) => {
                        failure_reason = format!("BlueZ GATT client init error: {e}");
                        eprintln!("[B&W] BluezGattClient::new error: {}", e);
                    }
                },
                Ok(None) => {
                    failure_reason = "BLE GATT companion device not resolved".to_string();
                    eprintln!("[B&W] GATT paths not yet resolved for {}", address);
                }
                Err(e) => {
                    failure_reason = format!("BlueZ GATT discovery error: {e}");
                    eprintln!("[B&W] Error resolving GATT paths: {}", e);
                }
            },
            Err(e) => {
                failure_reason = format!("System D-Bus error: {e}");
            }
        }

        {
            let mut s = self.state.write().await;
            s.connected = true;
            s.connection_state = if gatt_ready {
                "connected".to_string()
            } else {
                "connected (audio only)".to_string()
            };
            s.device_name = name.to_string();
            s.vendor = "Bowers & Wilkins".to_string();
            if let Some(p) = battery_hint {
                s.battery_percent = p as i32;
            }
        }

        // Only send notification if newly connected
        if send_notification && prev_addr.as_deref() != Some(address) {
            self.notifications
                .lock()
                .await
                .notify_connected(name, "Bowers & Wilkins", battery_hint.map(|b| b as i32))
                .await;
        }
        self.notify_state_changed().await;

        (
            gatt_ready,
            if gatt_ready {
                format!("Connected to Bowers & Wilkins {} ({})", name, address)
            } else {
                format!(
                    "Connected to Bowers & Wilkins {} ({}) [Audio only: {}]",
                    name, address, failure_reason
                )
            },
        )
    }

    /// Runs the continuous background device management and monitoring loop.
    ///
    /// Periodically queries PipeWire / PulseAudio default sink, tracks BlueZ connection events,
    /// establishes vendor control sessions for newly connected devices, and cleans up disconnected sessions.
    pub async fn run_monitoring_loop(self: Arc<Self>) {
        let mut interval = tokio::time::interval(Duration::from_millis(2500));
        loop {
            interval.tick().await;

            // 1. Sync default PipeWire audio sink
            if let Some(sink) = AudioMonitor::get_default_sink().await {
                let mut sink_changed = false;
                {
                    let mut s = self.state.write().await;
                    if s.audio_sink != sink {
                        s.audio_sink = sink;
                        sink_changed = true;
                    }
                }
                if sink_changed {
                    self.notify_state_changed().await;
                }
            }

            // 2. Discover devices
            let devices = match BluetoothInventory::fetch_paired_devices().await {
                Ok(d) => d,
                Err(_) => continue,
            };

            let current_addr = self.active_address.read().await.clone();
            let connected_device = if let Some(ref addr) = current_addr {
                // If our active session device is still connected, maintain it to avoid bouncing
                devices
                    .iter()
                    .find(|d| d.connected && d.is_supported() && &d.address == addr)
                    .or_else(|| devices.iter().find(|d| d.connected && d.is_supported()))
            } else {
                devices.iter().find(|d| d.connected && d.is_supported())
            };

            match (current_addr, connected_device) {
                (None, Some(dev)) => {
                    println!(
                        "Detected connected supported headphone: {} ({}) - Initiating session...",
                        dev.name, dev.address
                    );
                    self.connect_vendor_session(dev).await;
                }
                (Some(addr), Some(dev)) if dev.address != addr => {
                    println!("Headphone switched to: {} ({})", dev.name, dev.address);
                    self.disconnect_device().await;
                    self.connect_vendor_session(dev).await;
                }
                (Some(addr), Some(dev)) if dev.address == addr => {
                    // Check if the vendor control session has dropped while BlueZ link is still connected
                    let session_alive = match dev.vendor {
                        DeviceVendor::Apple => self.active_apple_session.lock().await.is_some(),
                        DeviceVendor::BowersWilkins => {
                            let client_opt = self.active_bw_client.lock().await.clone();
                            match client_opt {
                                Some(ref client) => {
                                    if client.is_alive().await {
                                        true
                                    } else {
                                        self.clear_bw_session_if_id(client.id()).await;
                                        self.mark_bw_audio_only_if_active(&dev.address).await;
                                        false
                                    }
                                }
                                None => false,
                            }
                        }
                        _ => true,
                    };
                    let apple_connect_busy = dev.vendor == DeviceVendor::Apple
                        && self.apple_connect_lock.try_lock().is_err();
                    let bw_connect_busy = dev.vendor == DeviceVendor::BowersWilkins
                        && self.bw_connect_lock.try_lock().is_err();
                    if !session_alive && !apple_connect_busy && !bw_connect_busy {
                        let mut last_attempt = self.last_reconnect_attempt.lock().await;
                        let now = std::time::Instant::now();
                        let should_attempt = match *last_attempt {
                            Some((ref a, ref t)) if a == &dev.address => {
                                now.duration_since(*t) >= Duration::from_secs(15)
                            }
                            _ => true,
                        };
                        if should_attempt {
                            *last_attempt = Some((dev.address.clone(), now));
                            drop(last_attempt);
                            println!(
                                "Vendor control session for {} ({}) not active while Bluetooth connected — attempting connection...",
                                dev.name, dev.address
                            );
                            self.connect_vendor_session(dev).await;
                        }
                    }
                }
                (Some(addr), None) => {
                    println!("Headphone ({}) disconnected from Bluetooth.", addr);
                    self.disconnect_device().await;
                }
                _ => {}
            }
        }
    }

    async fn find_bluez_device_path(conn: &Connection, address: &str) -> String {
        let mac_segment = address.replace(':', "_").to_uppercase();
        let dev_suffix = format!("dev_{}", mac_segment);
        if let Some(obj_mgr) = ObjectManagerProxy::builder(conn)
            .destination("org.bluez")
            .ok()
            .map(|b| b.path("/"))
            .transpose()
            .ok()
            .flatten()
            && let Ok(proxy) = obj_mgr.build().await
            && let Ok(objects) = proxy.get_managed_objects().await
        {
            for (path, ifaces) in objects {
                let path_str = path.as_str();
                if path_str.ends_with(&dev_suffix)
                    && ifaces.keys().any(|k| k.as_str() == "org.bluez.Device1")
                {
                    return path_str.to_string();
                }
            }
        }
        format!("/org/bluez/hci0/{}", dev_suffix)
    }

    async fn bluez_connect(address: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let conn = Connection::system().await?;
        let path = Self::find_bluez_device_path(&conn, address).await;
        let proxy = zbus::Proxy::new(&conn, "org.bluez", path, "org.bluez.Device1").await?;
        let () = proxy.call("Connect", &()).await?;
        Ok(())
    }

    async fn bluez_set_alias(
        address: &str,
        alias: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let conn = Connection::system().await?;
        let target_path = Self::find_bluez_device_path(&conn, address).await;
        let proxy = crate::transport::bluez::Device1Proxy::builder(&conn)
            .path(target_path)?
            .build()
            .await?;
        proxy.set_alias(alias).await?;
        Ok(())
    }
}

async fn wait_bw_reply(
    rx: &mut broadcast::Receiver<BWRPCMessage>,
    command: BWRPCCommand,
    timeout: Duration,
) -> Option<BWRPCMessage> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(msg)) => {
                if msg.kind == BWRPCMessageKind::Response
                    && msg.command.namespace == command.namespace
                    && msg.command.id == command.id
                {
                    return Some(msg);
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_set_equalizer_empty_args_queries_current() {
        let state = Arc::new(RwLock::new(ResonateState::default()));
        state.write().await.equalizer_preset = "Bass: +2 dB, Treble: -1 dB".to_string();
        let handle = tokio::runtime::Handle::current();
        let mgr = DeviceManager::new(state, handle);

        let (ok, msg) = mgr.set_equalizer("").await;
        assert!(ok);
        assert_eq!(msg, "Equalizer: Bass: +2 dB, Treble: -1 dB");

        let (ok_spaces, msg_spaces) = mgr.set_equalizer("   ").await;
        assert!(ok_spaces);
        assert_eq!(msg_spaces, "Equalizer: Bass: +2 dB, Treble: -1 dB");
    }

    #[test]
    fn test_parse_apple_anc_mode() {
        assert_eq!(parse_apple_anc_mode("off"), Some((ListeningMode::Off, "off")));
        assert_eq!(
            parse_apple_anc_mode("ANC"),
            Some((ListeningMode::NoiseCancellation, "anc"))
        );
        assert_eq!(
            parse_apple_anc_mode("noise_cancellation"),
            Some((ListeningMode::NoiseCancellation, "anc"))
        );
        assert_eq!(
            parse_apple_anc_mode("ambient"),
            Some((ListeningMode::Transparency, "ambient"))
        );
        assert_eq!(
            parse_apple_anc_mode("transparency"),
            Some((ListeningMode::Transparency, "ambient"))
        );
        assert_eq!(
            parse_apple_anc_mode("adaptive"),
            Some((ListeningMode::Adaptive, "adaptive"))
        );
        assert_eq!(parse_apple_anc_mode("wind"), None);
        assert_eq!(parse_apple_anc_mode(""), None);
    }

    #[tokio::test]
    async fn test_set_anc_without_session_does_not_mutate_state() {
        let state = Arc::new(RwLock::new(ResonateState {
            noise_mode: "anc".to_string(),
            ..Default::default()
        }));
        let handle = tokio::runtime::Handle::current();
        let mgr = DeviceManager::new(state.clone(), handle);

        let (ok, msg) = mgr.set_anc("ambient").await;
        assert!(!ok);
        assert!(msg.contains("No active headphone session"));
        assert_eq!(state.read().await.noise_mode, "anc");
    }

    #[test]
    fn test_parse_standby_minutes() {
        assert_eq!(parse_standby_minutes("never"), Some(0));
        assert_eq!(parse_standby_minutes("off"), Some(0));
        assert_eq!(parse_standby_minutes("0"), Some(0));
        assert_eq!(parse_standby_minutes("5m"), Some(5));
        assert_eq!(parse_standby_minutes("15"), Some(15));
        assert_eq!(parse_standby_minutes("30min"), Some(30));
        assert_eq!(parse_standby_minutes("1h"), Some(60));
        assert_eq!(parse_standby_minutes("60"), Some(60));
        assert_eq!(parse_standby_minutes(""), None);
        assert_eq!(parse_standby_minutes("invalid"), None);
    }

    #[tokio::test]
    async fn test_rename_device_validation_and_disconnected_state() {
        let state = Arc::new(RwLock::new(ResonateState {
            device_name: "Original Name".to_string(),
            ..Default::default()
        }));
        let handle = tokio::runtime::Handle::current();
        let mgr = DeviceManager::new(state.clone(), handle);

        let (ok_empty, msg_empty) = mgr.rename_device("   ").await;
        assert!(!ok_empty);
        assert!(msg_empty.contains("empty"));
        assert_eq!(state.read().await.device_name, "Original Name");

        let (ok_ctrl, msg_ctrl) = mgr.rename_device("Bad\nName").await;
        assert!(!ok_ctrl);
        assert!(msg_ctrl.contains("control"));
        assert_eq!(state.read().await.device_name, "Original Name");

        let too_long = "x".repeat(aap::MAX_RENAME_BYTES + 1);
        let (ok_long, msg_long) = mgr.rename_device(&too_long).await;
        assert!(!ok_long);
        assert!(msg_long.contains("maximum length"));
        assert_eq!(state.read().await.device_name, "Original Name");

        let (ok_disc, msg_disc) = mgr.rename_device("Studio Pods").await;
        assert!(!ok_disc);
        assert!(msg_disc.contains("No active headphone session"));
        assert_eq!(state.read().await.device_name, "Original Name");
    }

    #[tokio::test]
    async fn test_disconnect_device_clears_all_vendor_fields_and_preserves_auto_pause() {
        let state = Arc::new(RwLock::new(ResonateState {
            connected: true,
            connection_state: "connected".to_string(),
            device_name: "AirPods Pro".to_string(),
            model_name: "AirPods Pro (2nd gen, USB-C)".to_string(),
            vendor: "Apple".to_string(),
            battery_percent: 80,
            battery_left: 80,
            battery_right: 85,
            battery_case: 90,
            is_charging: true,
            noise_mode: "anc".to_string(),
            ear_detection: true,
            auto_pause: true,
            in_ear: true,
            in_ear_primary: "in_ear".to_string(),
            in_ear_secondary: "in_ear".to_string(),
            conv_aware: true,
            mic_mode: "left".to_string(),
            one_bud_anc: true,
            chime_volume: 42,
            standby_minutes: 15,
            equalizer_preset: "Bass: +2 dB, Treble: -1 dB".to_string(),
            audio_sink: "bluez_output.test".to_string(),
            wear_sensitivity: 2,
            action_button: "voice".to_string(),
            bw_eq_mode: "tone".to_string(),
            bw_bass: Some(20),
            bw_treble: Some(-10),
            bw_eq_bands: Some(vec![10, 0, 0, 0, 10]),
        }));
        let handle = tokio::runtime::Handle::current();
        let mgr = DeviceManager::new(state.clone(), handle);

        assert!(mgr.disconnect_device().await);

        let s = state.read().await;
        assert!(!s.connected);
        assert_eq!(s.connection_state, "idle");
        assert!(s.device_name.is_empty());
        assert!(s.model_name.is_empty());
        assert!(s.vendor.is_empty());
        assert_eq!(s.battery_percent, -1);
        assert_eq!(s.battery_left, -1);
        assert_eq!(s.battery_right, -1);
        assert_eq!(s.battery_case, -1);
        assert!(!s.is_charging);
        assert_eq!(s.noise_mode, "off");
        assert!(!s.ear_detection);
        assert!(s.auto_pause);
        assert!(!s.in_ear);
        assert!(s.in_ear_primary.is_empty());
        assert!(s.in_ear_secondary.is_empty());
        assert!(!s.conv_aware);
        assert!(s.mic_mode.is_empty());
        assert!(!s.one_bud_anc);
        assert_eq!(s.chime_volume, 0);
        assert_eq!(s.standby_minutes, 0);
        assert!(s.equalizer_preset.is_empty());
        assert_eq!(s.wear_sensitivity, -1);
        assert!(s.action_button.is_empty());
        assert!(s.bw_eq_mode.is_empty());
        assert_eq!(s.bw_bass, None);
        assert_eq!(s.bw_treble, None);
        assert_eq!(s.bw_eq_bands, None);
    }

    #[tokio::test]
    async fn test_bw_validation_rejects_unsupported_modes_and_values() {
        let state = Arc::new(RwLock::new(ResonateState {
            connected: true,
            connection_state: "connected".to_string(),
            device_name: "Abhijit’s Px7 S2e".to_string(),
            vendor: "Bowers & Wilkins".to_string(),
            noise_mode: "anc".to_string(),
            ..Default::default()
        }));
        let handle = tokio::runtime::Handle::current();
        let mgr = DeviceManager::new(state.clone(), handle);

        let (ok_wind, msg_wind) = mgr.set_anc("wind").await;
        assert!(!ok_wind);
        assert!(msg_wind.contains("Unsupported Bowers & Wilkins ANC mode"));
        assert_eq!(state.read().await.noise_mode, "anc");

        let (ok_btn, msg_btn) = mgr.set_action_button("bogus").await;
        assert!(!ok_btn);
        assert!(msg_btn.contains("Invalid action button mode"));

        assert!(!mgr.set_wear_sensor_sensitivity(0).await);
        assert!(!mgr.set_wear_sensor_sensitivity(4).await);
    }
}
