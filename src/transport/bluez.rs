//! BlueZ D-Bus GATT client integration for Bowers & Wilkins headphones.
//!
//! Bowers & Wilkins headphones (Px7 S2, Px7 S2e, Px7 S3, Px8, etc.) communicate via custom BLE
//! GATT services. This module resolves the GATT object paths registered in BlueZ for the device
//! (including ephemeral `LE_BWHP` companion BLE peripherals with rotating RPAs) and exposes
//! [`BluezGattClient`] for serialized writes, lossless `PropertiesChanged` packet ingestion, and
//! connection-liveness monitoring.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};
use zbus::Connection;
use zbus::fdo::{ObjectManagerProxy, PropertiesProxy};
use zbus::proxy;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::protocols::bw::{self, BWRPC, BWRPCCommand, BWRPCatalog};

static NEXT_BW_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// RAII wrapper that aborts a spawned Tokio background task when dropped.
#[derive(Debug)]
pub struct AbortOnDrop(pub tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// D-Bus proxy trait for the standard BlueZ `org.bluez.GattCharacteristic1` interface.
#[proxy(
    default_service = "org.bluez",
    interface = "org.bluez.GattCharacteristic1"
)]
pub trait GattCharacteristic1 {
    /// Writes a value to the characteristic.
    fn write_value(&self, value: Vec<u8>, options: HashMap<String, Value<'_>>) -> zbus::Result<()>;
    /// Starts notification or indication delivery for this characteristic.
    fn start_notify(&self) -> zbus::Result<()>;
    /// Stops notification or indication delivery for this characteristic.
    fn stop_notify(&self) -> zbus::Result<()>;

    /// Reads the current value of the characteristic.
    #[zbus(property)]
    fn value(&self) -> zbus::Result<Vec<u8>>;
    /// Whether notifications or indications are currently active.
    #[zbus(property)]
    fn notifying(&self) -> zbus::Result<bool>;
    /// Supported characteristic property flags (e.g. `"write"`, `"write-without-response"`, `"notify"`).
    #[zbus(property)]
    fn flags(&self) -> zbus::Result<Vec<String>>;
}

/// D-Bus proxy trait for the standard BlueZ `org.bluez.Adapter1` interface.
#[proxy(default_service = "org.bluez", interface = "org.bluez.Adapter1")]
pub trait Adapter1 {
    /// Starts Bluetooth device discovery.
    fn start_discovery(&self) -> zbus::Result<()>;
    /// Stops Bluetooth device discovery.
    fn stop_discovery(&self) -> zbus::Result<()>;
    /// Sets Bluetooth device discovery filter.
    fn set_discovery_filter(&self, properties: HashMap<String, Value<'_>>) -> zbus::Result<()>;
    /// Removes a device object from the BlueZ adapter cache.
    fn remove_device(&self, device: OwnedObjectPath) -> zbus::Result<()>;

    /// Whether the adapter is currently scanning for Bluetooth devices.
    #[zbus(property)]
    fn discovering(&self) -> zbus::Result<bool>;
}

/// D-Bus proxy trait for the standard BlueZ `org.bluez.Device1` interface.
#[proxy(default_service = "org.bluez", interface = "org.bluez.Device1")]
pub trait Device1 {
    /// Connects to the remote Bluetooth device.
    fn connect(&self) -> zbus::Result<()>;
    /// Disconnects from the remote device.
    fn disconnect(&self) -> zbus::Result<()>;
    /// Whether GATT services have finished discovery on this device.
    #[zbus(property)]
    fn services_resolved(&self) -> zbus::Result<bool>;
    /// Whether the device is currently connected.
    #[zbus(property)]
    fn connected(&self) -> zbus::Result<bool>;
    /// Sets the trusted state of the device.
    #[zbus(property)]
    fn set_trusted(&self, value: bool) -> zbus::Result<()>;
    /// Sets the local BlueZ alias for this device.
    #[zbus(property)]
    fn set_alias(&self, value: &str) -> zbus::Result<()>;
}

/// Errors originating from BlueZ D-Bus GATT operations.
#[derive(Debug, thiserror::Error)]
pub enum BluezError {
    /// A zbus D-Bus communication error occurred.
    #[error("D-Bus error: {0}")]
    Dbus(#[from] zbus::Error),
    /// The required GATT characteristic path was not found in BlueZ's object tree.
    #[error("Characteristic not found: {0}")]
    CharacteristicNotFound(String),
    /// A GATT D-Bus operation timed out.
    #[error("Bluetooth GATT operation timed out")]
    Timeout,
}

impl BluezError {
    /// Returns true when the error indicates the BLE GATT link or D-Bus object is stale/disconnected.
    pub fn is_transport_disconnect(&self) -> bool {
        match self {
            Self::Timeout | Self::CharacteristicNotFound(_) => true,
            Self::Dbus(err) => {
                let lower = err.to_string().to_lowercase();
                lower.contains("unknownobject")
                    || lower.contains("unknowninterface")
                    || lower.contains("unknownmethod")
                    || lower.contains("notconnected")
                    || lower.contains("notready")
                    || lower.contains("org.bluez.error.failed")
                    || lower.contains("noreply")
                    || lower.contains("serviceunknown")
                    || lower.contains("disconnected")
                    || lower.contains("inprogress")
                    || lower.contains("doesnotexist")
                    || lower.contains("methoderror")
            }
        }
    }
}

/// D-Bus object paths and write metadata for Bowers & Wilkins GATT characteristics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBwPaths {
    /// Adapter object path hosting the BLE peripheral (e.g. `"/org/bluez/hci0"`).
    pub adapter_path: String,
    /// Peripheral device object path owning the GATT characteristics.
    pub device_path: String,
    /// Object path of the request/write characteristic (`BW_REQUEST_UUID`).
    pub request_path: String,
    /// Object path of the response/read characteristic (`BW_RESPONSE_UUID`).
    pub response_path: String,
    /// Optional object path of the asynchronous notification characteristic (`BW_NOTIFICATION_UUID`).
    pub notification_path: Option<String>,
    /// Whether the request characteristic supports GATT Write With Response (`"write"` flag).
    pub write_with_response: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CandidatePriority {
    Generic = 1,
    ModelNamed = 2,
}

type ManagedObjectsMap = HashMap<
    OwnedObjectPath,
    HashMap<zbus::names::OwnedInterfaceName, HashMap<String, OwnedValue>>,
>;

/// Extracts the parent BlueZ `Device1` object path from a characteristic object path.
pub fn extract_device_path(char_path: &str) -> Option<String> {
    if let Some(idx) = char_path.find("/service") {
        let prefix = &char_path[..idx];
        if prefix.starts_with("/org/bluez/") && prefix.contains("/dev_") {
            return Some(prefix.to_string());
        }
    }
    let parts: Vec<&str> = char_path.split('/').collect();
    if parts.len() >= 5 && parts[1] == "org" && parts[2] == "bluez" && parts[4].starts_with("dev_")
    {
        return Some(format!("/{}/{}/{}/{}", parts[1], parts[2], parts[3], parts[4]));
    }
    None
}

fn extract_adapter_path(device_path: &str) -> String {
    device_path
        .rfind("/dev_")
        .map(|i| device_path[..i].to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/org/bluez/hci0".to_string())
}

fn device_prop_bool(
    ifaces: &HashMap<zbus::names::OwnedInterfaceName, HashMap<String, OwnedValue>>,
    prop: &str,
) -> bool {
    ifaces
        .iter()
        .find(|(k, _)| k.as_str() == "org.bluez.Device1")
        .and_then(|(_, props)| props.get(prop))
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

fn device_prop_rssi(
    props: &HashMap<String, OwnedValue>,
) -> Option<i16> {
    props
        .get("RSSI")
        .and_then(|v| i16::try_from(v).ok())
}

fn is_device_connected_and_resolved(objs: &ManagedObjectsMap, device_path: &str) -> bool {
    let Ok(obj_path) = OwnedObjectPath::try_from(device_path) else {
        return false;
    };
    let Some(ifaces) = objs.get(&obj_path) else {
        return false;
    };
    device_prop_bool(ifaces, "Connected") && device_prop_bool(ifaces, "ServicesResolved")
}

fn find_chars_for_device(objs: &ManagedObjectsMap, device_path: &str) -> Option<ResolvedBwPaths> {
    let req_uuid = bw::BW_REQUEST_UUID.to_lowercase();
    let resp_uuid = bw::BW_RESPONSE_UUID.to_lowercase();
    let notif_uuid = bw::BW_NOTIFICATION_UUID.to_lowercase();

    let prefix = format!("{}/", device_path.trim_end_matches('/'));
    let mut req: Option<String> = None;
    let mut resp: Option<String> = None;
    let mut notif: Option<String> = None;
    let mut write_with_response = true;

    for (path, ifaces) in objs {
        let path_str = path.as_str();
        if !path_str.starts_with(&prefix) {
            continue;
        }
        if let Some((_, gatt_props)) = ifaces
            .iter()
            .find(|(k, _)| k.as_str() == "org.bluez.GattCharacteristic1")
            && let Some(uuid_val) = gatt_props.get("UUID")
            && let Ok(u) = <&str>::try_from(uuid_val)
        {
            let u_low = u.to_lowercase();
            if u_low == req_uuid {
                req = Some(path_str.to_string());
                if let Some(flags_val) = gatt_props.get("Flags")
                    && let Ok(flags) = <Vec<String>>::try_from(flags_val.clone())
                {
                    write_with_response = flags.iter().any(|f| f == "write");
                }
            } else if u_low == resp_uuid {
                resp = Some(path_str.to_string());
            } else if u_low == notif_uuid {
                notif = Some(path_str.to_string());
            }
        }
    }

    match (req, resp) {
        (Some(r), Some(s)) => Some(ResolvedBwPaths {
            adapter_path: extract_adapter_path(device_path),
            device_path: device_path.to_string(),
            request_path: r,
            response_path: s,
            notification_path: notif,
            write_with_response,
        }),
        _ => None,
    }
}

fn find_connected_chars(objs: &ManagedObjectsMap, mac_segment: &str) -> Option<ResolvedBwPaths> {
    let mac_marker = format!("dev_{}", mac_segment);

    // Pass 1: Exact MAC match whose device is connected and has resolved GATT services.
    for (path, ifaces) in objs {
        let path_str = path.as_str();
        if path_str.contains(&mac_marker)
            && ifaces.keys().any(|k| k.as_str() == "org.bluez.Device1")
            && is_device_connected_and_resolved(objs, path_str)
            && let Some(paths) = find_chars_for_device(objs, path_str)
        {
            return Some(paths);
        }
    }

    // Pass 2: Any connected, service-resolved BLE companion device exposing BWRPC UUIDs.
    let mut connected_candidates: Vec<(CandidatePriority, String)> = Vec::new();
    for (path, ifaces) in objs {
        let path_str = path.as_str();
        if !ifaces.keys().any(|k| k.as_str() == "org.bluez.Device1") {
            continue;
        }
        if !is_device_connected_and_resolved(objs, path_str) {
            continue;
        }
        let prio = classify_bw_le_candidate(ifaces)
            .map(|(p, _)| p)
            .unwrap_or(CandidatePriority::Generic);
        connected_candidates.push((prio, path_str.to_string()));
    }
    connected_candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    for (_, dev_path) in connected_candidates {
        if let Some(paths) = find_chars_for_device(objs, &dev_path) {
            return Some(paths);
        }
    }

    None
}

fn normalize_alnum(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase()
}

fn classify_bw_le_candidate(
    ifaces: &HashMap<zbus::names::OwnedInterfaceName, HashMap<String, OwnedValue>>,
) -> Option<(CandidatePriority, Option<i16>)> {
    let (_, dev) = ifaces
        .iter()
        .find(|(k, _)| k.as_str() == "org.bluez.Device1")?;

    let name = dev
        .get("Name")
        .and_then(|v| <&str>::try_from(v).ok())
        .unwrap_or("");
    let alias = dev
        .get("Alias")
        .and_then(|v| <&str>::try_from(v).ok())
        .unwrap_or("");
    let modalias = dev
        .get("Modalias")
        .and_then(|v| <&str>::try_from(v).ok())
        .unwrap_or("")
        .to_lowercase();
    let uuids = dev
        .get("UUIDs")
        .and_then(|v| <Vec<String>>::try_from(v.clone()).ok())
        .unwrap_or_default();

    let norm_name = normalize_alnum(name);
    let norm_alias = normalize_alnum(alias);
    let rssi = device_prop_rssi(dev);

    let has_model_name = [
        "px7", "px8", "pi5", "pi6", "pi7", "pi8", "bowers",
    ]
    .iter()
    .any(|kw| norm_name.contains(kw) || norm_alias.contains(kw));

    let has_bw_uuid = uuids.iter().any(|u| {
        let low = u.to_lowercase();
        low.contains(bw::BW_REQUEST_UUID) || low.contains("00000001-0002-")
    });

    if has_model_name || modalias.contains("v19b5") || has_bw_uuid {
        return Some((CandidatePriority::ModelNamed, rssi));
    }

    if norm_name == "lebwhp"
        || norm_alias == "lebwhp"
        || norm_name.contains("bwhp")
        || norm_alias.contains("bwhp")
    {
        return Some((CandidatePriority::Generic, rssi));
    }

    None
}

async fn try_remove_ephemeral_device(
    adapter_proxy: &Option<Adapter1Proxy<'_>>,
    device_path: &str,
    paired: bool,
) {
    if paired {
        return;
    }
    if let Some(adapter) = adapter_proxy
        && let Ok(obj_path) = OwnedObjectPath::try_from(device_path)
    {
        let _ = adapter.remove_device(obj_path).await;
    }
}

async fn try_connect_candidate(
    conn: &Connection,
    obj_mgr: &ObjectManagerProxy<'_>,
    adapter_proxy: &Option<Adapter1Proxy<'_>>,
    candidate_path: &str,
    paired: bool,
    already_connected: bool,
) -> Option<ResolvedBwPaths> {
    let Ok(builder) = Device1Proxy::builder(conn).path(candidate_path.to_string()) else {
        return None;
    };
    let Ok(dev_proxy) = builder
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
    else {
        return None;
    };

    if !already_connected {
        let connect_res =
            tokio::time::timeout(Duration::from_secs(6), dev_proxy.connect()).await;
        match connect_res {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => {
                if !dev_proxy.connected().await.unwrap_or(false) {
                    try_remove_ephemeral_device(adapter_proxy, candidate_path, paired).await;
                    return None;
                }
            }
        }
    }

    for _ in 0..30 {
        if dev_proxy.services_resolved().await.unwrap_or(false) {
            break;
        }
        if !dev_proxy.connected().await.unwrap_or(false) {
            try_remove_ephemeral_device(adapter_proxy, candidate_path, paired).await;
            return None;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    if let Ok(objs) = obj_mgr.get_managed_objects().await
        && is_device_connected_and_resolved(&objs, candidate_path)
        && let Some(paths) = find_chars_for_device(&objs, candidate_path)
    {
        return Some(paths);
    }

    if !paired {
        let _ = dev_proxy.disconnect().await;
        try_remove_ephemeral_device(adapter_proxy, candidate_path, paired).await;
    }
    None
}

/// A GATT client for Bowers & Wilkins wireless headphones interacting with BlueZ over D-Bus.
#[derive(Clone)]
pub struct BluezGattClient {
    id: u64,
    conn: Connection,
    device_path: String,
    request_path: String,
    response_path: String,
    notification_path: Option<String>,
    write_with_response: bool,
    req_char: GattCharacteristic1Proxy<'static>,
    /// Proxy to the GATT characteristic receiving command responses and telemetry notifications.
    pub resp_char: GattCharacteristic1Proxy<'static>,
    /// Optional proxy to the GATT characteristic receiving unsolicited device notifications.
    pub notif_char: Option<GattCharacteristic1Proxy<'static>>,
    write_lock: Arc<Mutex<()>>,
    tasks: Arc<Mutex<Vec<AbortOnDrop>>>,
}

impl BluezGattClient {
    /// Discovers and resolves the D-Bus GATT characteristic object paths for a Bowers & Wilkins device.
    ///
    /// Searches `org.bluez` managed objects for connected and service-resolved GATT characteristics
    /// matching the B&W RPC UUIDs. Cleans up stale disconnected ephemeral RPAs and runs a brief LE
    /// discovery scan when needed to locate and connect the companion peripheral (e.g. `LE_BWHP`).
    pub async fn resolve_paths(
        conn: &Connection,
        address: &str,
    ) -> Result<Option<ResolvedBwPaths>, zbus::Error> {
        let proxy = ObjectManagerProxy::builder(conn)
            .destination("org.bluez")?
            .path("/")?
            .build()
            .await?;

        let mut managed_objects = proxy.get_managed_objects().await?;
        let mac_segment = address.replace(':', "_").to_uppercase();

        // Pass 1: Connected and service-resolved characteristics in current BlueZ tree
        if let Some(paths) = find_connected_chars(&managed_objects, &mac_segment) {
            return Ok(Some(paths));
        }

        // Determine adapter path (prefer the adapter owning the classic audio device)
        let mac_marker = format!("dev_{}", mac_segment);
        let mut adapter_path = managed_objects
            .keys()
            .map(|p| p.as_str())
            .find(|p| p.contains(&mac_marker) && p.starts_with("/org/bluez/"))
            .map(extract_adapter_path)
            .unwrap_or_default();

        if adapter_path.is_empty() {
            adapter_path = managed_objects
                .iter()
                .find(|(_, ifaces)| ifaces.keys().any(|k| k.as_str() == "org.bluez.Adapter1"))
                .map(|(p, _)| p.to_string())
                .unwrap_or_else(|| "/org/bluez/hci0".to_string());
        }

        let adapter_proxy = match Adapter1Proxy::builder(conn).path(adapter_path.clone()) {
            Ok(b) => b
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .ok(),
            Err(_) => None,
        };

        let mut failed_paths: HashSet<String> = HashSet::new();
        let mut pass2_candidates: Vec<(CandidatePriority, i16, bool, bool, String)> = Vec::new();

        // Pass 2: Inspect existing B&W LE candidates; purge stale disconnected RPAs with no live RSSI
        for (path, ifaces) in &managed_objects {
            let path_str = path.to_string();
            if path_str.contains(&mac_marker) {
                continue;
            }
            let Some((prio, rssi_opt)) = classify_bw_le_candidate(ifaces) else {
                continue;
            };
            let paired = device_prop_bool(ifaces, "Paired");
            let connected = device_prop_bool(ifaces, "Connected");

            if !paired && !connected && rssi_opt.is_none() {
                try_remove_ephemeral_device(&adapter_proxy, &path_str, paired).await;
                failed_paths.insert(path_str);
            } else {
                pass2_candidates.push((
                    prio,
                    rssi_opt.unwrap_or(i16::MIN),
                    paired,
                    connected,
                    path_str,
                ));
            }
        }

        pass2_candidates.sort_by(|a, b| {
            b.3.cmp(&a.3)
                .then_with(|| b.0.cmp(&a.0))
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.4.cmp(&b.4))
        });

        for (_, _, paired, connected, cand_path) in pass2_candidates.into_iter().take(2) {
            if let Some(paths) = try_connect_candidate(
                conn,
                &proxy,
                &adapter_proxy,
                &cand_path,
                paired,
                connected,
            )
            .await
            {
                return Ok(Some(paths));
            }
            failed_paths.insert(cand_path);
        }

        // Pass 3: Run a short LE discovery scan to discover fresh rotating RPAs (e.g. LE_BWHP)
        let mut scan_candidates: Vec<(CandidatePriority, i16, bool, bool, String)> = Vec::new();
        if let Some(ref adapter) = adapter_proxy {
            let already_discovering = adapter.discovering().await.unwrap_or(false);
            let mut started_discovery = false;
            if !already_discovering {
                let mut filter = HashMap::new();
                filter.insert("Transport".to_string(), Value::from("le"));
                let _ = adapter.set_discovery_filter(filter).await;
                started_discovery = adapter.start_discovery().await.is_ok();
            }

            for iter in 0..16 {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Ok(fresh) = proxy.get_managed_objects().await {
                    managed_objects = fresh;
                    if let Some(paths) = find_connected_chars(&managed_objects, &mac_segment) {
                        if started_discovery {
                            let _ = adapter.stop_discovery().await;
                        }
                        return Ok(Some(paths));
                    }

                    scan_candidates.clear();
                    for (path, ifaces) in &managed_objects {
                        let path_str = path.to_string();
                        if path_str.contains(&mac_marker) || failed_paths.contains(&path_str) {
                            continue;
                        }
                        if let Some((prio, rssi_opt)) = classify_bw_le_candidate(ifaces) {
                            let paired = device_prop_bool(ifaces, "Paired");
                            let connected = device_prop_bool(ifaces, "Connected");
                            if paired || connected || rssi_opt.is_some() {
                                scan_candidates.push((
                                    prio,
                                    rssi_opt.unwrap_or(i16::MIN),
                                    paired,
                                    connected,
                                    path_str,
                                ));
                            }
                        }
                    }

                    let has_model_named = scan_candidates
                        .iter()
                        .any(|(prio, ..)| *prio == CandidatePriority::ModelNamed);
                    let has_generic = !scan_candidates.is_empty();
                    if has_model_named || (iter >= 3 && has_generic) {
                        break;
                    }
                }
            }

            if started_discovery {
                let _ = adapter.stop_discovery().await;
            }
        }

        scan_candidates.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.4.cmp(&b.4))
        });

        for (_, _, paired, connected, cand_path) in scan_candidates.into_iter().take(2) {
            if let Some(paths) = try_connect_candidate(
                conn,
                &proxy,
                &adapter_proxy,
                &cand_path,
                paired,
                connected,
            )
            .await
            {
                return Ok(Some(paths));
            }
        }

        if let Ok(final_objs) = proxy.get_managed_objects().await {
            return Ok(find_connected_chars(&final_objs, &mac_segment));
        }

        Ok(None)
    }

    /// Creates a new `BluezGattClient` bound to the resolved request, response, and optional notification characteristics.
    pub async fn new(conn: Connection, paths: &ResolvedBwPaths) -> Result<Self, BluezError> {
        let req_char = GattCharacteristic1Proxy::builder(&conn)
            .path(paths.request_path.clone())?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;

        let resp_char = GattCharacteristic1Proxy::builder(&conn)
            .path(paths.response_path.clone())?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;

        if !resp_char.notifying().await.unwrap_or(false)
            && let Err(e) = resp_char.start_notify().await
        {
            let lower = e.to_string().to_lowercase();
            if !lower.contains("already") && !lower.contains("notifying") {
                return Err(BluezError::Dbus(e));
            }
        }

        let notif_char = if let Some(ref notif_path) = paths.notification_path
            && notif_path != &paths.response_path
        {
            if let Ok(proxy) = GattCharacteristic1Proxy::builder(&conn)
                .path(notif_path.clone())?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
            {
                if !proxy.notifying().await.unwrap_or(false) {
                    let _ = proxy.start_notify().await;
                }
                Some(proxy)
            } else {
                None
            }
        } else {
            None
        };

        Ok(Self {
            id: NEXT_BW_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            conn,
            device_path: paths.device_path.clone(),
            request_path: paths.request_path.clone(),
            response_path: paths.response_path.clone(),
            notification_path: paths.notification_path.clone(),
            write_with_response: paths.write_with_response,
            req_char,
            resp_char,
            notif_char,
            write_lock: Arc::new(Mutex::new(())),
            tasks: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Returns the unique monotonically increasing session ID for this client instance.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Returns the BlueZ `Device1` D-Bus object path owning this GATT session.
    pub fn device_path(&self) -> &str {
        &self.device_path
    }

    /// Returns the D-Bus object path of the BWRPC request characteristic.
    pub fn request_path(&self) -> &str {
        &self.request_path
    }

    /// Returns the D-Bus object path of the BWRPC response characteristic.
    pub fn response_path(&self) -> &str {
        &self.response_path
    }

    /// Returns the D-Bus object path of the optional BWRPC notification characteristic.
    pub fn notification_path(&self) -> Option<&str> {
        self.notification_path.as_deref()
    }

    /// Returns a reference to the underlying system D-Bus connection.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Attaches a background task handle so it aborts automatically when this client is dropped.
    pub async fn add_task(&self, handle: tokio::task::JoinHandle<()>) {
        self.tasks.lock().await.push(AbortOnDrop(handle));
    }

    /// Checks whether a BlueZ `Device1` object path is currently connected.
    pub async fn is_device_connected(conn: &Connection, device_path: &str) -> bool {
        let Ok(builder) = Device1Proxy::builder(conn).path(device_path.to_string()) else {
            return false;
        };
        let Ok(dev_proxy) = builder
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
        else {
            return false;
        };
        matches!(
            tokio::time::timeout(Duration::from_secs(1), dev_proxy.connected()).await,
            Ok(Ok(true))
        )
    }

    /// Checks whether the backing BLE peripheral is still connected in BlueZ.
    pub async fn is_alive(&self) -> bool {
        Self::is_device_connected(&self.conn, &self.device_path).await
    }

    /// Subscribes to every `Value` change on a `GattCharacteristic1` via `PropertiesChanged`.
    ///
    /// Unlike `PropertyStream` (`receive_value_changed`), `PropertiesChanged` preserves every
    /// incoming notification frame in order without coalescing rapid back-to-back BWRPC replies.
    pub async fn subscribe_value_packets(
        conn: &Connection,
        char_path: &str,
        tx: mpsc::Sender<Vec<u8>>,
    ) -> Result<tokio::task::JoinHandle<()>, zbus::Error> {
        let props_proxy = PropertiesProxy::builder(conn)
            .destination("org.bluez")?
            .path(char_path.to_string())?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;

        let mut stream = props_proxy.receive_properties_changed().await?;
        let handle = tokio::spawn(async move {
            use futures_lite::StreamExt;
            while let Some(sig) = stream.next().await {
                if let Ok(args) = sig.args()
                    && args.interface_name().as_str() == "org.bluez.GattCharacteristic1"
                    && let Some(val) = args.changed_properties().get("Value")
                    && let Ok(owned) = val.try_to_owned()
                    && let Ok(bytes) = <Vec<u8>>::try_from(owned)
                    && tx.send(bytes).await.is_err()
                {
                    break;
                }
            }
        });

        Ok(handle)
    }

    /// Serializes and writes a MessagePack RPC command to the request characteristic.
    pub async fn send_command<T: serde::Serialize>(
        &self,
        command: BWRPCCommand,
        payload: Option<&T>,
    ) -> Result<(), BluezError> {
        let raw = BWRPC::build_request(command, payload)
            .map_err(|e| BluezError::Dbus(zbus::Error::Failure(e.to_string())))?;

        let _write_guard = self.write_lock.lock().await;
        let mut options = HashMap::new();
        let write_type = if self.write_with_response {
            "request"
        } else {
            "command"
        };
        options.insert("type".to_string(), Value::from(write_type));

        let res = tokio::time::timeout(
            Duration::from_secs(4),
            self.req_char.write_value(raw, options),
        )
        .await;

        // Small pacing gap inside the write lock prevents BlueZ InProgress on back-to-back writes.
        tokio::time::sleep(Duration::from_millis(15)).await;

        match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(BluezError::Dbus(e)),
            Err(_) => Err(BluezError::Timeout),
        }
    }

    /// Sets the hardware ANC mode wire value.
    pub async fn set_anc(&self, mode: u8) -> Result<(), BluezError> {
        self.send_command(BWRPCatalog::ANC_SET, Some(&mode)).await
    }

    /// Sets the hardware bass and treble tone controls (-60 to +60 tenth-dB).
    pub async fn set_bass_treble(&self, bass: i32, treble: i32) -> Result<(), BluezError> {
        self.send_command(BWRPCatalog::BASS_SET, Some(&bass))
            .await?;
        self.send_command(BWRPCatalog::TREBLE_SET, Some(&treble))
            .await
    }

    /// Sets 5-band equalizer gains.
    pub async fn set_5band_eq(&self, bands: &[i32]) -> Result<(), BluezError> {
        self.send_command(BWRPCatalog::EQ_SET, Some(&bands.to_vec()))
            .await
    }

    /// Sets the auto-standby timer duration in minutes (0 = disabled, 10, 15, 30, etc.).
    pub async fn set_standby(&self, minutes: i32) -> Result<(), BluezError> {
        self.send_command(BWRPCatalog::SLEEP_SET, Some(&minutes))
            .await
    }

    /// Enables or disables the wear sensor for auto-pause / auto-standby.
    pub async fn set_wear_sensor(&self, enabled: bool) -> Result<(), BluezError> {
        self.send_command(BWRPCatalog::WEAR_SET, Some(&enabled))
            .await
    }

    /// Sets the wear sensor sensitivity (1 = Low, 2 = Normal, 3 = High).
    pub async fn set_wear_sensor_sensitivity(&self, level: u8) -> Result<(), BluezError> {
        self.send_command(BWRPCatalog::WEAR_SENSITIVITY_SET, Some(&level))
            .await
    }

    /// Requests the headphone to connect to a paired multipoint device by index.
    pub async fn connect_paired_device(&self, index: u8) -> Result<(), BluezError> {
        self.send_command(BWRPCatalog::PAIRED_DEVICE_CONNECT, Some(&index))
            .await
    }

    /// Requests the headphone to disconnect from a paired multipoint device by index.
    pub async fn disconnect_paired_device(&self, index: u8) -> Result<(), BluezError> {
        self.send_command(BWRPCatalog::PAIRED_DEVICE_DISCONNECT, Some(&index))
            .await
    }

    /// Configures the function of the customizable hardware action button.
    pub async fn set_action_button(&self, mode: u8) -> Result<(), BluezError> {
        self.send_command(BWRPCatalog::BUTTON_SET, Some(&mode))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_device_path_and_adapter() {
        let p = "/org/bluez/hci0/dev_60_F5_49_19_F3_E9/service0020/char0021";
        assert_eq!(
            extract_device_path(p).as_deref(),
            Some("/org/bluez/hci0/dev_60_F5_49_19_F3_E9")
        );
        assert_eq!(
            extract_adapter_path("/org/bluez/hci0/dev_60_F5_49_19_F3_E9"),
            "/org/bluez/hci0"
        );
        assert_eq!(
            extract_adapter_path("/org/bluez/hci1/dev_EC_66_D1_BE_1D_80"),
            "/org/bluez/hci1"
        );
        assert_eq!(extract_device_path("/org/bluez/hci0"), None);
    }

    #[test]
    fn test_classify_bw_le_candidate_filters_false_positives() {
        let iface_name = zbus::names::OwnedInterfaceName::try_from("org.bluez.Device1").unwrap();

        let make_ifaces = |name: &str, alias: &str, uuids: Vec<&str>| {
            let mut dev = HashMap::new();
            dev.insert("Name".to_string(), OwnedValue::from(zbus::zvariant::Str::from(name)));
            dev.insert("Alias".to_string(), OwnedValue::from(zbus::zvariant::Str::from(alias)));
            let uuid_strs: Vec<String> = uuids.into_iter().map(String::from).collect();
            dev.insert("UUIDs".to_string(), OwnedValue::try_from(Value::from(uuid_strs)).unwrap());
            let mut map = HashMap::new();
            map.insert(iface_name.clone(), dev);
            map
        };

        // Generic LE_BWHP
        let bwhp = make_ifaces("LE_BWHP", "LE_BWHP", vec![]);
        assert_eq!(
            classify_bw_le_candidate(&bwhp),
            Some((CandidatePriority::Generic, None))
        );

        // Model-named Px7 S2e / Px8
        let px8 = make_ifaces("Px8", "Px8", vec![]);
        assert_eq!(
            classify_bw_le_candidate(&px8),
            Some((CandidatePriority::ModelNamed, None))
        );

        // Unrelated device containing "bw" substring must NOT match
        let unrelated = make_ifaces("OBW-Keyboard", "OBW-Keyboard", vec![]);
        assert_eq!(classify_bw_le_candidate(&unrelated), None);

        // Device advertising B&W RPC UUID matches as ModelNamed
        let by_uuid = make_ifaces("Headphones", "Headphones", vec![bw::BW_REQUEST_UUID]);
        assert_eq!(
            classify_bw_le_candidate(&by_uuid),
            Some((CandidatePriority::ModelNamed, None))
        );
    }

    #[test]
    fn test_bluez_error_transport_disconnect_classification() {
        assert!(BluezError::Timeout.is_transport_disconnect());
        assert!(BluezError::CharacteristicNotFound("char".into()).is_transport_disconnect());
        let unknown_obj = BluezError::Dbus(zbus::Error::Failure(
            "org.freedesktop.DBus.Error.UnknownObject: Method \"WriteValue\" doesn't exist".into(),
        ));
        assert!(unknown_obj.is_transport_disconnect());

        let other = BluezError::Dbus(zbus::Error::Failure("unrelated parse issue".into()));
        assert!(!other.is_transport_disconnect());
    }
}
