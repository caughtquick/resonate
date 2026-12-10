//! BlueZ Bluetooth device inventory discovery and vendor heuristics.
//!
//! Interacts with BlueZ's standard `org.bluez.Device1` interfaces via D-Bus ObjectManager
//! to discover paired devices, extract hardware modalias strings, identify device manufacturers
//! (Apple, Bowers & Wilkins), and report initial battery levels.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use zbus::Connection;
use zbus::fdo::ObjectManagerProxy;
use zbus::zvariant::OwnedValue;

use crate::protocols::apple_models::AppleModel;

/// Recognized hardware manufacturers supported by Resonate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceVendor {
    /// Apple Inc. (AirPods and Beats devices).
    Apple,
    /// Bowers & Wilkins (Px / Pi series).
    BowersWilkins,
    /// Unidentified or unsupported Bluetooth device.
    Unknown,
}

impl std::fmt::Display for DeviceVendor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeviceVendor::Apple => write!(f, "Apple"),
            DeviceVendor::BowersWilkins => write!(f, "Bowers & Wilkins"),
            DeviceVendor::Unknown => write!(f, "Unknown"),
        }
    }
}

/// A paired Bluetooth device discovered via BlueZ.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedDevice {
    /// Normalized Bluetooth MAC address (e.g. `"6C:12:70:3F:8E:AE"`).
    pub address: String,
    /// Device friendly name or alias.
    pub name: String,
    /// Whether the device is paired in BlueZ.
    pub paired: bool,
    /// Whether the device currently has an active Bluetooth connection.
    pub connected: bool,
    /// Modalias string providing vendor/product IDs (e.g. `"bluetooth:v004Cp2024d0600"`).
    pub modalias: Option<String>,
    /// Advertised Bluetooth Service UUIDs.
    pub uuids: Vec<String>,
    /// Identified manufacturer vendor category.
    pub vendor: DeviceVendor,
    /// Resolved model name (e.g. `"AirPods Pro (2nd gen)"`).
    pub model_name: Option<String>,
    /// Battery percentage reported via BlueZ `org.bluez.Battery1` if available.
    pub battery_percent: Option<u8>,
}

impl PairedDevice {
    /// Returns true if this device is recognized as Apple or Bowers & Wilkins.
    pub fn is_supported(&self) -> bool {
        self.vendor != DeviceVendor::Unknown
    }
}

/// Inventory scanner querying BlueZ over system D-Bus.
pub struct BluetoothInventory;

impl BluetoothInventory {
    /// Queries BlueZ for all paired devices and classifies them by vendor and model.
    ///
    /// Returns a list of [`PairedDevice`] entries, sorted with supported devices first,
    /// then alphabetical by name (case-insensitive), and stably by MAC address.
    pub async fn fetch_paired_devices()
    -> Result<Vec<PairedDevice>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = Connection::system().await?;
        let proxy = ObjectManagerProxy::builder(&conn)
            .destination("org.bluez")?
            .path("/")?
            .build()
            .await?;

        let managed_objects = proxy.get_managed_objects().await?;
        let mut devices = Vec::new();

        for (_path, interfaces) in managed_objects {
            if let Some(dev_props) = interfaces.get("org.bluez.Device1") {
                let paired = get_bool_prop(dev_props, "Paired").unwrap_or(false);
                if !paired {
                    continue;
                }

                let address = match get_string_prop(dev_props, "Address") {
                    Some(a) => a,
                    None => continue,
                };

                let hw_name = get_string_prop(dev_props, "Name");
                let alias = get_string_prop(dev_props, "Alias");
                let (name, probe_name) =
                    resolve_device_names(hw_name.as_deref(), alias.as_deref(), &address);

                let connected = get_bool_prop(dev_props, "Connected").unwrap_or(false);
                let modalias = get_string_prop(dev_props, "Modalias");
                let uuids = get_string_vec_prop(dev_props, "UUIDs").unwrap_or_default();

                let mut battery_percent = None;
                if let Some(batt_props) = interfaces.get("org.bluez.Battery1")
                    && let Some(p) = get_u8_prop(batt_props, "Percentage")
                {
                    battery_percent = Some(p);
                }

                let mut vendor = identify_vendor(&probe_name, modalias.as_deref(), &uuids);
                if vendor == DeviceVendor::Unknown && probe_name != name {
                    vendor = identify_vendor(&name, modalias.as_deref(), &uuids);
                }
                let mut model_name = None;

                if vendor == DeviceVendor::Apple {
                    let apple_model = if let Some(m) = modalias.as_deref() {
                        let model = AppleModel::from_modalias(m);
                        if model != AppleModel::Unknown {
                            model
                        } else {
                            let from_probe = AppleModel::from_name(&probe_name);
                            if from_probe != AppleModel::Unknown {
                                from_probe
                            } else {
                                AppleModel::from_name(&name)
                            }
                        }
                    } else {
                        let from_probe = AppleModel::from_name(&probe_name);
                        if from_probe != AppleModel::Unknown {
                            from_probe
                        } else {
                            AppleModel::from_name(&name)
                        }
                    };
                    model_name = Some(apple_model.display_name().to_string());
                } else if vendor == DeviceVendor::BowersWilkins {
                    model_name = Some(probe_name);
                }

                devices.push(PairedDevice {
                    address: address.to_uppercase(),
                    name,
                    paired,
                    connected,
                    modalias,
                    uuids,
                    vendor,
                    model_name,
                    battery_percent,
                });
            }
        }

        // Stable deterministic sort: supported first, then alphabetical by name (case-insensitive), then by MAC address.
        // This ensures paired and newly discovered devices maintain a predictable, stable order and do not bounce
        // around or shift positions whenever connected/disconnected states change.
        devices.sort_by(|a, b| {
            b.is_supported()
                .cmp(&a.is_supported())
                .then_with(|| a.name.trim().to_lowercase().cmp(&b.name.trim().to_lowercase()))
                .then_with(|| a.address.cmp(&b.address))
        });

        Ok(devices)
    }
}

/// Identifies the device vendor based on device name, modalias VID, and advertised service UUIDs.
pub fn identify_vendor(name: &str, modalias: Option<&str>, uuids: &[String]) -> DeviceVendor {
    let lower_name = name.to_lowercase();
    let lower_modalias = modalias.map(|m| m.to_lowercase()).unwrap_or_default();

    // 1. Apple
    // Vendor ID 0x004C
    if lower_modalias.contains("v004c") {
        return DeviceVendor::Apple;
    }
    // Apple Accessory UUID
    for u in uuids {
        if u.to_lowercase()
            .contains("74ec2172-0bad-4d01-8f77-99e2b2e07755")
        {
            return DeviceVendor::Apple;
        }
    }
    if lower_name.contains("airpods") || lower_name.contains("beats") {
        return DeviceVendor::Apple;
    }

    // 2. Bowers & Wilkins
    // Vendor ID 0x19B5 or known B&W GATT UUID
    if lower_modalias.contains("v19b5") {
        return DeviceVendor::BowersWilkins;
    }
    for u in uuids {
        let u_low = u.to_lowercase();
        if u_low.contains("ada50ce9-67b8-4a97-9d8e-37e1d083156c")
            || u_low.contains("00000001-0002-")
        {
            return DeviceVendor::BowersWilkins;
        }
    }
    if lower_name.contains("px7")
        || lower_name.contains("px8")
        || lower_name.contains("pi7")
        || lower_name.contains("pi8")
        || lower_name.contains("bowers & wilkins")
    {
        return DeviceVendor::BowersWilkins;
    }

    DeviceVendor::Unknown
}

fn resolve_device_names(
    hw_name: Option<&str>,
    alias: Option<&str>,
    address: &str,
) -> (String, String) {
    let hw_clean = hw_name.filter(|s| !s.trim().is_empty());
    let alias_clean = alias.filter(|s| !s.trim().is_empty());
    let display_name = alias_clean
        .or(hw_clean)
        .unwrap_or(address)
        .to_string();
    let probe_name = hw_clean
        .map(|s| s.to_string())
        .unwrap_or_else(|| display_name.clone());
    (display_name, probe_name)
}

fn get_string_prop(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    props.get(key).and_then(|v| {
        let str_ref: Result<&str, _> = v.try_into();
        str_ref.ok().map(|s| s.to_string())
    })
}

fn get_bool_prop(props: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    props.get(key).and_then(|v| {
        let b_res: Result<bool, _> = v.try_into();
        b_res.ok()
    })
}

fn get_u8_prop(props: &HashMap<String, OwnedValue>, key: &str) -> Option<u8> {
    props.get(key).and_then(|v| {
        let b_res: Result<u8, _> = v.try_into();
        b_res.ok()
    })
}

fn get_string_vec_prop(props: &HashMap<String, OwnedValue>, key: &str) -> Option<Vec<String>> {
    props
        .get(key)
        .and_then(|v| <Vec<String>>::try_from(v.clone()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_fetch_paired_devices_on_system() {
        if let Ok(devices) = BluetoothInventory::fetch_paired_devices().await {
            println!("Discovered {} paired devices via BlueZ:", devices.len());
            for d in devices {
                println!(
                    " - {} [{}] Vendor: {} Supported: {} Connected: {}",
                    d.name,
                    d.address,
                    d.vendor,
                    d.is_supported(),
                    d.connected
                );
            }
        } else {
            println!("BlueZ D-Bus daemon not available or no adapter active in test environment.");
        }
    }

    #[test]
    fn test_device_sorting_is_stable_and_does_not_bounce_on_connection() {
        let mut devices = [
            PairedDevice {
                address: "BB:BB:BB:BB:BB:BB".to_string(),
                name: "Zebra Headphone".to_string(),
                paired: true,
                connected: true, // connected!
                modalias: None,
                uuids: vec![],
                vendor: DeviceVendor::Apple,
                model_name: None,
                battery_percent: None,
            },
            PairedDevice {
                address: "AA:AA:AA:AA:AA:AA".to_string(),
                name: "Alpha Pods".to_string(),
                paired: true,
                connected: false, // disconnected!
                modalias: None,
                uuids: vec![],
                vendor: DeviceVendor::Apple,
                model_name: None,
                battery_percent: None,
            },
            PairedDevice {
                address: "CC:CC:CC:CC:CC:02".to_string(),
                name: "Identical Name".to_string(),
                paired: true,
                connected: false,
                modalias: None,
                uuids: vec![],
                vendor: DeviceVendor::BowersWilkins,
                model_name: None,
                battery_percent: None,
            },
            PairedDevice {
                address: "CC:CC:CC:CC:CC:01".to_string(),
                name: "Identical Name".to_string(),
                paired: true,
                connected: true,
                modalias: None,
                uuids: vec![],
                vendor: DeviceVendor::BowersWilkins,
                model_name: None,
                battery_percent: None,
            },
            PairedDevice {
                address: "DD:DD:DD:DD:DD:DD".to_string(),
                name: "Generic Keyboard".to_string(),
                paired: true,
                connected: true,
                modalias: None,
                uuids: vec![],
                vendor: DeviceVendor::Unknown,
                model_name: None,
                battery_percent: None,
            },
        ];

        devices.sort_by(|a, b| {
            b.is_supported()
                .cmp(&a.is_supported())
                .then_with(|| a.name.trim().to_lowercase().cmp(&b.name.trim().to_lowercase()))
                .then_with(|| a.address.cmp(&b.address))
        });

        // 1. Supported devices come first
        assert!(devices[0].is_supported());
        assert!(devices[1].is_supported());
        assert!(devices[2].is_supported());
        assert!(devices[3].is_supported());
        assert!(!devices[4].is_supported());

        // 2. Alpha Pods is first alphabetically, regardless of disconnected status
        assert_eq!(devices[0].name, "Alpha Pods");

        // 3. Identical names are tie-broken stably by MAC address, not connection state
        assert_eq!(devices[1].address, "CC:CC:CC:CC:CC:01");
        assert_eq!(devices[2].address, "CC:CC:CC:CC:CC:02");

        // 4. Zebra Headphone is last among supported even though connected
        assert_eq!(devices[3].name, "Zebra Headphone");
    }

    #[test]
    fn test_resolve_device_names_prefers_alias_and_preserves_hardware_probe() {
        let (display, probe) =
            resolve_device_names(Some("Px7 S2e"), Some("Work Headphones"), "AA:BB:CC:DD:EE:FF");
        assert_eq!(display, "Work Headphones");
        assert_eq!(probe, "Px7 S2e");

        let (display2, probe2) =
            resolve_device_names(Some("AirPods Pro"), Some("   "), "AA:BB:CC:DD:EE:FF");
        assert_eq!(display2, "AirPods Pro");
        assert_eq!(probe2, "AirPods Pro");

        let (display3, probe3) =
            resolve_device_names(None, Some("Custom Alias"), "AA:BB:CC:DD:EE:FF");
        assert_eq!(display3, "Custom Alias");
        assert_eq!(probe3, "Custom Alias");

        let (display4, probe4) = resolve_device_names(None, None, "AA:BB:CC:DD:EE:FF");
        assert_eq!(display4, "AA:BB:CC:DD:EE:FF");
        assert_eq!(probe4, "AA:BB:CC:DD:EE:FF");
    }
}
