//! Main executable entrypoint for the `resonate` CLI and background daemon.
//!
//! Handles command-line dispatch:
//! - When invoked as `resonate daemon`, starts the long-running background daemon,
//!   registers session D-Bus interface `org.headbridge.Manager`, and begins device monitoring.
//! - When invoked with management subcommands (`resonate daemon start/stop/status/install/uninstall`),
//!   controls the user systemd service.
//! - When invoked with user commands (`resonate status`, `resonate anc`, `resonate watch`, etc.),
//!   connects to the running daemon over D-Bus to query telemetry or execute controls.

use clap::{CommandFactory, Parser};
use clap_complete::{Shell, generate};
use futures_lite::stream::StreamExt;
use std::io::Write;
use std::sync::Arc;
use tokio::sync::RwLock;

use resonate::cli::{Cli, Commands};
use resonate::dbus_service::{ResonateDbusManager, ResonateState};
use resonate::inventory::BluetoothInventory;
use resonate::manager::DeviceManager;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    match cli.command.unwrap_or(Commands::Status) {
        Commands::Completion { shell } => {
            let mut cmd = Cli::command();
            let bin_name = cmd.get_name().to_string();
            let shell_type = match shell.to_lowercase().as_str() {
                "bash" => Shell::Bash,
                "zsh" => Shell::Zsh,
                "fish" => Shell::Fish,
                "powershell" => Shell::PowerShell,
                "elvish" => Shell::Elvish,
                other => {
                    eprintln!("Unknown shell: {}. Supported: bash, zsh, fish", other);
                    std::process::exit(1);
                }
            };
            generate(shell_type, &mut cmd, bin_name, &mut std::io::stdout());
        }

        Commands::Daemon { action } => {
            if let Some(act) = action {
                match act.as_str() {
                    "status" => {
                        let _ = std::process::Command::new("systemctl")
                            .args(["--user", "status", "resonate.service"])
                            .status();
                        return Ok(());
                    }
                    "start" => {
                        println!("Starting Resonate user service...");
                        let _ = std::process::Command::new("systemctl")
                            .args(["--user", "start", "resonate.service"])
                            .status();
                        return Ok(());
                    }
                    "stop" => {
                        println!("Stopping Resonate user service...");
                        let _ = std::process::Command::new("systemctl")
                            .args(["--user", "stop", "resonate.service"])
                            .status();
                        return Ok(());
                    }
                    "restart" => {
                        println!("Restarting Resonate user service...");
                        let _ = std::process::Command::new("systemctl")
                            .args(["--user", "restart", "resonate.service"])
                            .status();
                        return Ok(());
                    }
                    "install" => {
                        let home = std::env::var("HOME").unwrap_or_default();
                        let local_bin = format!("{}/.local/bin/resonate", home);
                        let exec_target = if std::path::Path::new(&local_bin).exists() {
                            "%h/.local/bin/resonate".to_string()
                        } else {
                            std::env::current_exe()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|_| "%h/.local/bin/resonate".to_string())
                        };

                        let service_content = format!(
                            r#"[Unit]
Description=Resonate Bluetooth Headphone Daemon
After=bluetooth.target sound.target

[Service]
Type=simple
ExecStart={} daemon
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
"#,
                            exec_target
                        );

                        let user_systemd_dir = resonate::settings::dirs_config_dir()
                            .join("systemd")
                            .join("user");
                        let _ = std::fs::create_dir_all(&user_systemd_dir);
                        let service_file = user_systemd_dir.join("resonate.service");
                        match std::fs::write(&service_file, service_content) {
                            Ok(_) => {
                                println!(
                                    "Systemd user service installed to: {}",
                                    service_file.display()
                                );
                                println!("Enabling and starting service via systemctl --user...");
                                let _ = std::process::Command::new("systemctl")
                                    .args(["--user", "daemon-reload"])
                                    .status();
                                let _ = std::process::Command::new("systemctl")
                                    .args(["--user", "enable", "--now", "resonate.service"])
                                    .status();
                                println!(
                                    "Resonate daemon is now installed and managed by systemd!"
                                );
                            }
                            Err(e) => eprintln!("Failed to write systemd service file: {}", e),
                        }
                        return Ok(());
                    }
                    "uninstall" => {
                        println!("Disabling and stopping Resonate service...");
                        let _ = std::process::Command::new("systemctl")
                            .args(["--user", "disable", "--now", "resonate.service"])
                            .status();
                        let service_file = resonate::settings::dirs_config_dir()
                            .join("systemd")
                            .join("user")
                            .join("resonate.service");
                        if service_file.exists() {
                            let _ = std::fs::remove_file(&service_file);
                        }
                        let _ = std::process::Command::new("systemctl")
                            .args(["--user", "daemon-reload"])
                            .status();
                        println!("Resonate systemd service uninstalled successfully.");
                        return Ok(());
                    }
                    _ => {}
                }
            }

            println!("Starting Resonate Bluetooth Headphone Daemon...");
            let initial_settings = resonate::settings::SettingsStore::load();
            let state = Arc::new(RwLock::new(ResonateState {
                connected: false,
                connection_state: "idle".to_string(),
                battery_percent: -1,
                battery_left: -1,
                battery_right: -1,
                battery_case: -1,
                wear_sensitivity: -1,
                noise_mode: "off".to_string(),
                auto_pause: initial_settings.data.auto_pause_enabled,
                ..Default::default()
            }));

            let device_mgr = Arc::new(DeviceManager::new(
                state.clone(),
                tokio::runtime::Handle::current(),
            ));
            device_mgr.set_verbose(cli.verbose);
            let dbus_mgr = ResonateDbusManager::new(device_mgr.clone());

            let _conn = zbus::connection::Builder::session()?
                .name("org.headbridge")?
                .name("org.resonate")?
                .serve_at("/org/headbridge", dbus_mgr)?
                .build()
                .await?;

            device_mgr.set_dbus_connection(_conn.clone()).await;

            println!(
                "Resonate D-Bus services registered: org.headbridge & org.resonate on /org/headbridge"
            );
            println!("Monitoring BlueZ device connections...");

            // Spawn auto-connect and monitoring loop
            tokio::spawn(device_mgr.clone().run_monitoring_loop());

            // Keep daemon alive
            std::future::pending::<()>().await;
        }

        Commands::Watch { format } => {
            let conn = match zbus::Connection::session().await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("Failed to connect to D-Bus session: {}", e);
                    std::process::exit(1);
                }
            };

            let proxy = match zbus::Proxy::new(
                &conn,
                "org.headbridge",
                "/org/headbridge",
                "org.headbridge.Manager",
            )
            .await
            {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("Failed to connect to Resonate D-Bus interface: {}", e);
                    std::process::exit(1);
                }
            };

            let initial_status: String = match proxy.call("GetStatus", &()).await {
                Ok(s) => s,
                Err(_) => r#"{"connected":false}"#.to_string(),
            };
            print_formatted_status(&initial_status, &format);

            let mut signal_stream = match proxy.receive_signal("StateChanged").await {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("Failed to subscribe to StateChanged signal: {}", e);
                    std::process::exit(1);
                }
            };

            while let Some(msg) = signal_stream.next().await {
                if let Ok((status_json,)) = msg.body().deserialize::<(String,)>() {
                    print_formatted_status(&status_json, &format);
                }
            }
        }

        Commands::Devices => {
            // First check if daemon is running and has device list
            let mut output_json: Option<String> = None;
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                let res: Result<String, _> = proxy.call("ListDevices", &()).await;
                if let Ok(json_str) = res
                    && json_str != "[]"
                {
                    output_json = Some(json_str);
                }
            }

            // Direct BlueZ discovery fallback if daemon not active or returned empty
            let devices = if let Some(j) = output_json {
                serde_json::from_str::<Vec<resonate::inventory::PairedDevice>>(&j)
                    .unwrap_or_default()
            } else {
                BluetoothInventory::fetch_paired_devices()
                    .await
                    .unwrap_or_default()
            };

            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&devices).unwrap_or_else(|_| "[]".to_string())
                );
            } else {
                println!("=== Paired Bluetooth Headphones ===");
                let supported: Vec<_> = devices.iter().filter(|d| d.is_supported()).collect();
                if supported.is_empty() {
                    println!("No supported AirPods or Bowers & Wilkins headphones found.");
                    println!("Ensure Bluetooth is turned on and your device is paired.");
                } else {
                    for d in supported {
                        let conn_tag = if d.connected {
                            "[Connected]"
                        } else {
                            "[Not connected]"
                        };
                        println!(" - {} ({}) - {} {}", d.name, d.address, d.vendor, conn_tag);
                    }
                }
            }
        }

        Commands::Multipoint { action, target } => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                let act = action.as_deref().unwrap_or("list").to_lowercase();
                match act.as_str() {
                    "connect" => {
                        let tgt = match target {
                            Some(t) if !t.trim().is_empty() => t,
                            _ => {
                                eprintln!("Usage: resonate multipoint connect <index|mac|name>");
                                std::process::exit(1);
                            }
                        };
                        let res: Result<(bool, String), _> =
                            proxy.call("ConnectMultipoint", &(tgt,)).await;
                        match res {
                            Ok((true, msg)) => println!("{}", msg),
                            Ok((false, msg)) => {
                                eprintln!("{}", msg);
                                std::process::exit(1);
                            }
                            Err(e) => {
                                eprintln!("D-Bus call ConnectMultipoint failed: {}", e);
                                std::process::exit(1);
                            }
                        }
                    }
                    "disconnect" => {
                        let tgt = match target {
                            Some(t) if !t.trim().is_empty() => t,
                            _ => {
                                eprintln!("Usage: resonate multipoint disconnect <index|mac|name>");
                                std::process::exit(1);
                            }
                        };
                        let res: Result<(bool, String), _> =
                            proxy.call("DisconnectMultipoint", &(tgt,)).await;
                        match res {
                            Ok((true, msg)) => println!("{}", msg),
                            Ok((false, msg)) => {
                                eprintln!("{}", msg);
                                std::process::exit(1);
                            }
                            Err(e) => {
                                eprintln!("D-Bus call DisconnectMultipoint failed: {}", e);
                                std::process::exit(1);
                            }
                        }
                    }
                    "list" => {
                        let res: Result<(bool, String), _> = proxy.call("GetMultipoint", &()).await;
                        match res {
                            Ok((true, json_str)) => {
                                if cli.json {
                                    if let Ok(val) =
                                        serde_json::from_str::<serde_json::Value>(&json_str)
                                    {
                                        println!(
                                            "{}",
                                            serde_json::to_string_pretty(&val).unwrap_or(json_str)
                                        );
                                    } else {
                                        println!("{}", json_str);
                                    }
                                } else {
                                    println!("=== Multipoint Paired Devices ===");
                                    let devices: Vec<resonate::protocols::bw::BwPairedDevice> =
                                        serde_json::from_str(&json_str).unwrap_or_default();
                                    if devices.is_empty() {
                                        println!("No multipoint paired devices reported.");
                                    } else {
                                        for dev in devices {
                                            let status = if dev.connected {
                                                "[Connected]"
                                            } else {
                                                "[Paired]"
                                            };
                                            println!(
                                                " - [{}] {} ({}) {}",
                                                dev.id, dev.name, dev.address, status
                                            );
                                        }
                                    }
                                }
                            }
                            Ok((false, err_msg)) => {
                                eprintln!("Multipoint query failed: {}", err_msg);
                                std::process::exit(1);
                            }
                            Err(e) => {
                                eprintln!("Multipoint D-Bus call failed: {}", e);
                                std::process::exit(1);
                            }
                        }
                    }
                    other => {
                        eprintln!(
                            "Unknown multipoint action '{}'. Usage: resonate multipoint [list|connect <target>|disconnect <target>]",
                            other
                        );
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            eprintln!("Resonate daemon is not running.");
            std::process::exit(1);
        }

        Commands::Connect { target } => {
            let conn = match zbus::Connection::session().await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("Failed to connect to D-Bus session: {}", e);
                    std::process::exit(1);
                }
            };

            let proxy = match zbus::Proxy::new(
                &conn,
                "org.headbridge",
                "/org/headbridge",
                "org.headbridge.Manager",
            )
            .await
            {
                Ok(p) => p,
                Err(e) => {
                    eprintln!(
                        "Resonate daemon is not running. Please start it with 'resonate daemon'. Error: {}",
                        e
                    );
                    std::process::exit(1);
                }
            };

            let target_str = match target {
                Some(t) => t,
                None => {
                    // Default to first supported device
                    let devs = BluetoothInventory::fetch_paired_devices()
                        .await
                        .unwrap_or_default();
                    if let Some(d) = devs.into_iter().find(|d| d.is_supported()) {
                        d.address
                    } else {
                        eprintln!("No supported paired devices found to connect to.");
                        std::process::exit(1);
                    }
                }
            };

            println!("Connecting to {}...", target_str);
            let res: Result<(bool, String), _> = proxy.call("Connect", &(target_str,)).await;
            match res {
                Ok((success, msg)) => {
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::json!({ "success": success, "message": msg })
                        );
                    } else if success {
                        println!("{}", msg);
                    } else {
                        eprintln!("{}", msg);
                    }
                    if !success {
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("Connect call failed: {}", e);
                    std::process::exit(1);
                }
            }
        }

        Commands::Disconnect => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                let res: Result<bool, _> = proxy.call("Disconnect", &()).await;
                if let Ok(true) = res {
                    if cli.json {
                        println!("{{\"disconnected\":true}}");
                    } else {
                        println!("Disconnected active session.");
                    }
                    return Ok(());
                }
            }
            eprintln!("Resonate daemon is not running or failed to disconnect.");
        }

        Commands::Status => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                let status_res: Result<String, _> = proxy.call("GetStatus", &()).await;
                if let Ok(status) = status_res {
                    if cli.json {
                        println!("{}", status);
                    } else {
                        println!("=== Resonate Status ===");
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&status) {
                            if val["connected"].as_bool().unwrap_or(false) {
                                let vendor = val["vendor"].as_str().unwrap_or("");
                                let conn_state = val["connectionState"].as_str().unwrap_or("");
                                let is_charging = val["isCharging"].as_bool().unwrap_or(false);
                                println!(
                                    "Device:      {}",
                                    val["deviceName"].as_str().unwrap_or("")
                                );
                                println!("Vendor:      {}", vendor);
                                if !conn_state.is_empty() {
                                    println!("Connection:  {}", conn_state);
                                }
                                if let Some(pct) = val["batteryPercent"].as_i64() {
                                    println!(
                                        "Battery:     {}%{}",
                                        pct,
                                        if is_charging { " (Charging)" } else { "" }
                                    );
                                }
                                if vendor != "Bowers & Wilkins" {
                                    if let Some(left) = val["batteryLeft"].as_i64() {
                                        println!("  Left Bud:  {}%", left);
                                    }
                                    if let Some(right) = val["batteryRight"].as_i64() {
                                        println!("  Right Bud: {}%", right);
                                    }
                                    if let Some(case) = val["batteryCase"].as_i64() {
                                        println!("  Case:      {}%", case);
                                    }
                                }
                                println!(
                                    "ANC Mode:    {}",
                                    val["noiseMode"].as_str().unwrap_or("")
                                );
                                if let Some(eq) = val["equalizerPreset"].as_str()
                                    && !eq.is_empty()
                                {
                                    println!("Equalizer:   {}", eq);
                                }
                                if vendor == "Bowers & Wilkins" {
                                    if let Some(mins) = val["standbyMinutes"].as_i64() {
                                        if mins <= 0 {
                                            println!("Standby:     Never");
                                        } else {
                                            println!("Standby:     {} min", mins);
                                        }
                                    }
                                    let btn = val["actionButton"].as_str().unwrap_or("anc");
                                    println!(
                                        "Action Btn:  {}",
                                        if btn == "voice" {
                                            "Voice Assistant"
                                        } else {
                                            "Cycle ANC Modes"
                                        }
                                    );
                                    if let Some(ear) = val["earDetection"].as_bool() {
                                        println!(
                                            "Wear Sensor: {}",
                                            if ear { "Enabled" } else { "Disabled" }
                                        );
                                    }
                                    if let Some(sens) = val["wearSensitivity"].as_i64()
                                        && let Some(label) =
                                            resonate::protocols::bw::format_bw_wear_sensitivity(
                                                sens as i32,
                                            )
                                    {
                                        println!("Wear Sens:   {}", label);
                                    }
                                } else {
                                    if let Some(in_ear) = val["inEar"].as_bool() {
                                        println!(
                                            "In-Ear:      {}",
                                            if in_ear {
                                                "Detected (wearing)"
                                            } else {
                                                "Not worn"
                                            }
                                        );
                                        let p = val["inEarPrimary"].as_str().unwrap_or("");
                                        let s = val["inEarSecondary"].as_str().unwrap_or("");
                                        if !p.is_empty() && !s.is_empty() {
                                            println!("  Primary:   {}", p);
                                            println!("  Secondary: {}", s);
                                        }
                                    } else if let Some(ear) = val["earDetection"].as_bool() {
                                        println!(
                                            "In-Ear:      {}",
                                            if ear {
                                                "Detected (wearing)"
                                            } else {
                                                "Not worn"
                                            }
                                        );
                                    }
                                    if let Some(ap) = val["autoPause"].as_bool() {
                                        println!(
                                            "Auto-Pause:  {}",
                                            if ap { "Enabled" } else { "Disabled" }
                                        );
                                    }
                                    if let Some(conv) = val["conversationAwareness"].as_bool() {
                                        println!(
                                            "Conv Aware:  {}",
                                            if conv { "Enabled" } else { "Disabled" }
                                        );
                                    }
                                    let mic = val["micMode"].as_str().unwrap_or("");
                                    if !mic.is_empty() {
                                        println!("Mic Mode:    {}", mic);
                                    }
                                }
                            } else {
                                println!("No supported headphones currently connected.");
                            }
                        } else {
                            println!("{}", status);
                        }
                    }
                    return Ok(());
                }
            }

            if cli.json {
                println!(r#"{{"error":"Resonate daemon is not running","connected":false}}"#);
            } else {
                eprintln!(
                    "Resonate daemon is not running. Please start it with 'resonate daemon'."
                );
            }
            std::process::exit(1);
        }

        Commands::Battery => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                let status_res: Result<String, _> = proxy.call("GetStatus", &()).await;
                if let Ok(status) = status_res
                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(&status)
                {
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "percent": val["batteryPercent"],
                                "left": val["batteryLeft"],
                                "right": val["batteryRight"],
                                "case": val["batteryCase"],
                                "charging": val["isCharging"]
                            }))
                            .unwrap()
                        );
                    } else {
                        println!("=== Battery Telemetry ===");
                        if let Some(pct) = val["batteryPercent"].as_i64() {
                            println!("Overall:  {}%", pct);
                        } else {
                            println!("Overall:  Unknown");
                        }
                        if let Some(l) = val["batteryLeft"].as_i64() {
                            println!("Left:     {}%", l);
                        }
                        if let Some(r) = val["batteryRight"].as_i64() {
                            println!("Right:    {}%", r);
                        }
                        if let Some(c) = val["batteryCase"].as_i64() {
                            println!("Case:     {}%", c);
                        }
                        println!(
                            "Charging: {}",
                            val["isCharging"].as_bool().unwrap_or(false)
                        );
                    }
                    return Ok(());
                }
            }
            eprintln!("Resonate daemon is not running.");
            std::process::exit(1);
        }

        Commands::Anc { mode } => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                if let Some(ref m) = mode
                    && (m.eq_ignore_ascii_case("get") || m.eq_ignore_ascii_case("status"))
                {
                    match proxy.call::<_, _, String>("GetStatus", &()).await {
                        Ok(s) => {
                            let v: serde_json::Value = serde_json::from_str(&s).unwrap_or_default();
                            let current = v["noiseMode"].as_str().unwrap_or("off");
                            let vendor = v["vendor"].as_str().unwrap_or("");
                            if cli.json {
                                println!(
                                    "{}",
                                    serde_json::json!({
                                        "noiseMode": current,
                                        "vendor": vendor
                                    })
                                );
                            } else {
                                println!("ANC Mode: {}", current);
                            }
                        }
                        Err(e) => {
                            eprintln!("Failed to query ANC mode: {}", e);
                            std::process::exit(1);
                        }
                    }
                    return Ok(());
                }

                let target_mode = match mode.as_deref() {
                    Some("toggle") | None => {
                        let status_res: Result<String, _> = proxy.call("GetStatus", &()).await;
                        let (current, vendor) = match status_res {
                            Ok(s) => {
                                let v: serde_json::Value =
                                    serde_json::from_str(&s).unwrap_or_default();
                                (
                                    v["noiseMode"].as_str().unwrap_or("off").to_string(),
                                    v["vendor"].as_str().unwrap_or("").to_string(),
                                )
                            }
                            Err(_) => ("off".to_string(), String::new()),
                        };
                        next_anc_toggle_mode(&current, &vendor).to_string()
                    }
                    Some(m) => m.to_string(),
                };

                let res: Result<(bool, String), _> =
                    proxy.call("SetAnc", &(target_mode.clone(),)).await;
                match res {
                    Ok((success, msg)) => {
                        if cli.json {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "success": success,
                                    "mode": target_mode,
                                    "message": msg
                                })
                            );
                        } else if success {
                            println!("{}", msg);
                        } else {
                            eprintln!("{}", msg);
                        }
                        if !success {
                            std::process::exit(1);
                        }
                    }
                    Err(e) => {
                        eprintln!("Failed to set ANC mode: {}", e);
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            eprintln!("Resonate daemon is not running.");
            std::process::exit(1);
        }

        Commands::ConvAware { action } => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                let enable = match action.as_deref() {
                    Some("on") | Some("enable") | Some("true") | Some("1") => true,
                    Some("off") | Some("disable") | Some("false") | Some("0") => false,
                    _ => true,
                };
                let res: Result<bool, _> = proxy.call("SetConversationAwareness", &(enable,)).await;
                if let Ok(true) = res {
                    println!("Conversation Awareness set to: {}", enable);
                } else {
                    eprintln!("Failed to set Conversation Awareness.");
                }
                return Ok(());
            }
            eprintln!("Resonate daemon is not running.");
        }

        Commands::WearSensor { action } => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                if let Some(act) = action {
                    let res: Result<(bool, String), _> =
                        proxy.call("SetWearSensorString", &(act.clone(),)).await;
                    match res {
                        Ok((true, msg)) => println!("{}", msg),
                        Ok((false, msg)) => {
                            eprintln!("{}", msg);
                            std::process::exit(1);
                        }
                        Err(_) => {
                            // Fallback to legacy boolean SetWearSensor
                            let enable = match act.to_lowercase().as_str() {
                                "on" | "enable" | "true" | "1" => true,
                                "off" | "disable" | "false" | "0" => false,
                                _ => true,
                            };
                            let legacy: Result<bool, _> =
                                proxy.call("SetWearSensor", &(enable,)).await;
                            if let Ok(true) = legacy {
                                println!("Wear / in-ear detection set to: {}", enable);
                            } else {
                                eprintln!("Failed to set wear sensor.");
                                std::process::exit(1);
                            }
                        }
                    }
                } else {
                    // Inspect current wear status
                    let status_res: Result<String, _> = proxy.call("GetStatus", &()).await;
                    match status_res {
                        Ok(json_str) => {
                            if cli.json {
                                println!("{}", json_str);
                            } else if let Ok(val) =
                                serde_json::from_str::<serde_json::Value>(&json_str)
                            {
                                println!("=== Wear Sensor Status ===");
                                let enabled = val
                                    .get("earDetection")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                println!(
                                    "Wear Detection: {}",
                                    if enabled { "Enabled" } else { "Disabled" }
                                );

                                let vendor =
                                    val.get("vendor").and_then(|v| v.as_str()).unwrap_or("");
                                let primary = val
                                    .get("inEarPrimary")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                let secondary = val
                                    .get("inEarSecondary")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");

                                if vendor != "Bowers & Wilkins"
                                    || !primary.is_empty()
                                    || !secondary.is_empty()
                                {
                                    let in_ear = val
                                        .get("inEar")
                                        .and_then(|v| v.as_bool())
                                        .unwrap_or(false);
                                    println!(
                                        "Currently Worn: {}",
                                        if in_ear { "Yes" } else { "No" }
                                    );
                                }

                                if let Some(sens) =
                                    val.get("wearSensitivity").and_then(|v| v.as_i64())
                                {
                                    let sens_str = resonate::protocols::bw::format_bw_wear_sensitivity(
                                        sens as i32,
                                    )
                                    .unwrap_or("Unknown");
                                    println!("Sensitivity:    {}", sens_str);
                                }

                                if !primary.is_empty() || !secondary.is_empty() {
                                    println!("Left Earbud:    {}", primary);
                                    println!("Right Earbud:   {}", secondary);
                                }
                            } else {
                                println!("{}", json_str);
                            }
                        }
                        Err(e) => {
                            eprintln!("Failed to query wear sensor status: {}", e);
                            std::process::exit(1);
                        }
                    }
                }
                return Ok(());
            }
            eprintln!("Resonate daemon is not running.");
            std::process::exit(1);
        }

        Commands::AutoPause { action } => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                if let Some(act) = action {
                    let enable = match act.to_lowercase().as_str() {
                        "on" | "enable" | "true" | "1" => true,
                        "off" | "disable" | "false" | "0" => false,
                        _ => {
                            eprintln!("Invalid action '{}'. Use 'on' or 'off'.", act);
                            return Ok(());
                        }
                    };
                    let res: Result<bool, _> = proxy.call("SetAutoPause", &(enable,)).await;
                    if let Ok(true) = res {
                        println!(
                            "Smart auto-pause: {}",
                            if enable { "Enabled" } else { "Disabled" }
                        );
                    } else {
                        eprintln!("Failed to set smart auto-pause.");
                    }
                } else {
                    let current: Result<bool, _> = proxy.get_property("AutoPause").await;
                    match current {
                        Ok(val) => println!(
                            "Smart auto-pause: {}",
                            if val { "Enabled" } else { "Disabled" }
                        ),
                        Err(e) => eprintln!("Failed to get auto-pause state: {}", e),
                    }
                }
                return Ok(());
            }

            // Fallback when daemon is not running: read/write settings file directly
            let mut store = resonate::settings::SettingsStore::load();
            if let Some(act) = action {
                let enable = match act.to_lowercase().as_str() {
                    "on" | "enable" | "true" | "1" => true,
                    "off" | "disable" | "false" | "0" => false,
                    _ => {
                        eprintln!("Invalid action '{}'. Use 'on' or 'off'.", act);
                        return Ok(());
                    }
                };
                store.set_auto_pause(enable);
                println!(
                    "Resonate daemon is not running. Smart auto-pause set to {} in configuration.",
                    if enable { "Enabled" } else { "Disabled" }
                );
            } else {
                let current = store.get_auto_pause();
                println!(
                    "Resonate daemon is not running. Configured smart auto-pause: {}",
                    if current { "Enabled" } else { "Disabled" }
                );
            }
        }

        Commands::Mic { mode } => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                let target = mode.unwrap_or_else(|| "auto".to_string());
                let res: Result<bool, _> =
                    proxy.call("SetMicrophoneMode", &(target.clone(),)).await;
                if let Ok(true) = res {
                    println!("Microphone routing set to: {}", target);
                } else {
                    eprintln!("Failed to set microphone mode.");
                }
                return Ok(());
            }
            eprintln!("Resonate daemon is not running.");
        }

        Commands::OneBudAnc { action } => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                let enable = match action.as_deref() {
                    Some("on") | Some("enable") | Some("true") | Some("1") => true,
                    Some("off") | Some("disable") | Some("false") | Some("0") => false,
                    _ => true,
                };
                let res: Result<bool, _> = proxy.call("SetOneBudAnc", &(enable,)).await;
                if let Ok(true) = res {
                    println!("Single-bud ANC set to: {}", enable);
                } else {
                    eprintln!("Failed to set single-bud ANC.");
                }
                return Ok(());
            }
            eprintln!("Resonate daemon is not running.");
        }

        Commands::Chime { volume } => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                let vol = volume.unwrap_or(80);
                let res: Result<bool, _> = proxy.call("SetChimeVolume", &(vol,)).await;
                if let Ok(true) = res {
                    println!("Chime tone volume set to: {}", vol);
                } else {
                    eprintln!("Failed to set chime volume.");
                }
                return Ok(());
            }
            eprintln!("Resonate daemon is not running.");
        }

        Commands::Eq { args } => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                if args.is_empty() {
                    if cli.json {
                        match proxy.call::<_, _, String>("GetStatus", &()).await {
                            Ok(status) => {
                                let val: serde_json::Value =
                                    serde_json::from_str(&status).unwrap_or_default();
                                println!(
                                    "{}",
                                    serde_json::json!({
                                        "equalizerPreset": val["equalizerPreset"],
                                        "bwEqMode": val["bwEqMode"],
                                        "bwBass": val["bwBass"],
                                        "bwTreble": val["bwTreble"],
                                        "bwEqBands": val["bwEqBands"]
                                    })
                                );
                            }
                            Err(e) => {
                                eprintln!("Equalizer query failed: {}", e);
                                std::process::exit(1);
                            }
                        }
                    } else {
                        let res: Result<String, _> = proxy.get_property("EqualizerPreset").await;
                        match res {
                            Ok(current) if !current.is_empty() => {
                                println!("Current equalizer: {}", current)
                            }
                            _ => println!("Equalizer: default / flat"),
                        }
                    }
                    return Ok(());
                }
                let arg_str = args.join(" ");
                let res: Result<(bool, String), _> = proxy.call("SetEqualizer", &(arg_str,)).await;
                match res {
                    Ok((ok, msg)) => {
                        if cli.json {
                            println!("{}", serde_json::json!({ "success": ok, "message": msg }));
                        } else if ok {
                            println!("{}", msg);
                        } else {
                            eprintln!("{}", msg);
                        }
                        if !ok {
                            std::process::exit(1);
                        }
                    }
                    Err(e) => {
                        eprintln!("Equalizer call failed: {}", e);
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            eprintln!("Resonate daemon is not running.");
            std::process::exit(1);
        }

        Commands::Standby { val } => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                match val {
                    None => match proxy.get_property::<i32>("StandbyMinutes").await {
                        Ok(mins) => {
                            if cli.json {
                                println!("{}", serde_json::json!({ "standbyMinutes": mins }));
                            } else if mins <= 0 {
                                println!("Auto-standby: Never (disabled)");
                            } else {
                                println!("Auto-standby: {} minutes", mins);
                            }
                        }
                        Err(e) => {
                            eprintln!("Failed to query standby timer: {}", e);
                            std::process::exit(1);
                        }
                    },
                    Some(target) => {
                        let res: Result<bool, _> = proxy.call("SetStandby", &(target.clone(),)).await;
                        match res {
                            Ok(true) => {
                                let confirmed = proxy
                                    .get_property::<i32>("StandbyMinutes")
                                    .await
                                    .ok();
                                if cli.json {
                                    println!(
                                        "{}",
                                        serde_json::json!({
                                            "success": true,
                                            "standbyMinutes": confirmed
                                        })
                                    );
                                } else if let Some(mins) = confirmed {
                                    if mins <= 0 {
                                        println!("Auto-standby set to: Never (disabled)");
                                    } else {
                                        println!("Auto-standby set to: {} minutes", mins);
                                    }
                                } else {
                                    println!("Auto-standby updated ({})", target);
                                }
                            }
                            Ok(false) => {
                                eprintln!("Failed to set standby timer.");
                                std::process::exit(1);
                            }
                            Err(e) => {
                                eprintln!("Standby D-Bus call failed: {}", e);
                                std::process::exit(1);
                            }
                        }
                    }
                }
                return Ok(());
            }
            eprintln!("Resonate daemon is not running.");
            std::process::exit(1);
        }

        Commands::Button { action } => {
            if let Ok(conn) = zbus::Connection::session().await
                && let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.headbridge",
                    "/org/headbridge",
                    "org.headbridge.Manager",
                )
                .await
            {
                match action {
                    None => match proxy.get_property::<String>("ActionButton").await {
                        Ok(btn) => {
                            if cli.json {
                                println!("{}", serde_json::json!({ "actionButton": btn }));
                            } else {
                                println!("Action button: {}", btn);
                            }
                        }
                        Err(e) => {
                            eprintln!("Failed to query action button: {}", e);
                            std::process::exit(1);
                        }
                    },
                    Some(act) => {
                        let res: Result<(bool, String), _> =
                            proxy.call("SetActionButton", &(act,)).await;
                        match res {
                            Ok((ok, msg)) => {
                                if cli.json {
                                    println!(
                                        "{}",
                                        serde_json::json!({ "success": ok, "message": msg })
                                    );
                                } else if ok {
                                    println!("{}", msg);
                                } else {
                                    eprintln!("{}", msg);
                                }
                                if !ok {
                                    std::process::exit(1);
                                }
                            }
                            Err(e) => {
                                eprintln!("Action button call failed: {}", e);
                                std::process::exit(1);
                            }
                        }
                    }
                }
                return Ok(());
            }
            eprintln!("Resonate daemon is not running.");
            std::process::exit(1);
        }

        Commands::Rename { name } => {
            let conn = match zbus::Connection::session().await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("Failed to connect to D-Bus session: {}", e);
                    std::process::exit(1);
                }
            };
            let proxy = match zbus::Proxy::new(
                &conn,
                "org.headbridge",
                "/org/headbridge",
                "org.headbridge.Manager",
            )
            .await
            {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("Resonate daemon is not running: {}", e);
                    std::process::exit(1);
                }
            };

            if name.is_empty() {
                match proxy.call::<_, _, String>("GetStatus", &()).await {
                    Ok(status_json) => {
                        let val: serde_json::Value =
                            serde_json::from_str(&status_json).unwrap_or_default();
                        let connected = val["connected"].as_bool().unwrap_or(false);
                        let dev_name = val["deviceName"].as_str().unwrap_or("");
                        if cli.json {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "connected": connected,
                                    "deviceName": dev_name
                                })
                            );
                        } else if connected {
                            println!("Device name: {}", dev_name);
                        } else {
                            println!("No supported headphones currently connected.");
                        }
                    }
                    Err(e) => {
                        eprintln!("Failed to query status: {}", e);
                        std::process::exit(1);
                    }
                }
            } else {
                let new_name = name.join(" ");
                match proxy
                    .call::<_, _, (bool, String)>("Rename", &(new_name.clone(),))
                    .await
                {
                    Ok((ok, msg)) => {
                        if cli.json {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "success": ok,
                                    "name": new_name,
                                    "message": msg
                                })
                            );
                            if !ok {
                                std::process::exit(1);
                            }
                        } else if ok {
                            println!("{}", msg);
                        } else {
                            eprintln!("{}", msg);
                            std::process::exit(1);
                        }
                    }
                    Err(e) => {
                        eprintln!("Rename D-Bus call failed: {}", e);
                        std::process::exit(1);
                    }
                }
            }
        }
    }

    Ok(())
}

fn next_anc_toggle_mode(current: &str, vendor: &str) -> &'static str {
    match current.trim().to_lowercase().as_str() {
        "anc" | "noise_cancellation" | "noise_cancelling" => {
            if vendor == "Bowers & Wilkins" {
                "transparency"
            } else {
                "ambient"
            }
        }
        "ambient" | "transparency" | "passthrough" | "pass-through" => "off",
        _ => "anc",
    }
}

fn format_waybar(status_json: &str) -> String {
    let val: serde_json::Value = serde_json::from_str(status_json).unwrap_or_default();
    let connected = val["connected"].as_bool().unwrap_or(false);

    if !connected {
        return serde_json::json!({
            "text": "🎧 Disconnected",
            "tooltip": "No supported headphones connected",
            "class": "disconnected",
            "percentage": 0
        })
        .to_string();
    }

    let dev_name = val["deviceName"].as_str().unwrap_or("Headphones");
    let vendor = val["vendor"].as_str().unwrap_or("");
    let batt = val["batteryPercent"].as_i64().unwrap_or(-1);
    let left = val["batteryLeft"].as_i64();
    let right = val["batteryRight"].as_i64();
    let case = val["batteryCase"].as_i64();
    let noise_mode = val["noiseMode"].as_str().unwrap_or("off");
    let is_charging = val["isCharging"].as_bool().unwrap_or(false);
    let sink = val["audioSink"].as_str().unwrap_or("");

    let mode_tag = match noise_mode.to_lowercase().as_str() {
        "anc" | "noise_cancellation" | "noise_cancelling" => "ANC",
        "ambient" | "transparency" | "passthrough" | "pass-through" => {
            if vendor == "Bowers & Wilkins" {
                "Pass-Through"
            } else {
                "Transparency"
            }
        }
        "adaptive" => "Adaptive",
        _ => "Off",
    };

    let text = if batt >= 0 {
        format!(
            "🎧 {}% ({}){}",
            batt,
            mode_tag,
            if is_charging { " ⚡" } else { "" }
        )
    } else {
        format!("🎧 ({})", mode_tag)
    };

    let mut tooltip = format!("{}\nVendor: {}\nMode: {}", dev_name, vendor, mode_tag);
    if let (Some(l), Some(r)) = (left, right) {
        tooltip.push_str(&format!("\nLeft: {}% | Right: {}%", l, r));
    }
    if let Some(b) = case {
        tooltip.push_str(&format!("\nCase: {}%", b));
    }
    if !sink.is_empty() {
        tooltip.push_str(&format!("\nSink: {}", sink));
    }

    serde_json::json!({
        "text": text,
        "tooltip": tooltip,
        "class": format!("connected {}", noise_mode),
        "percentage": batt.max(0)
    })
    .to_string()
}

fn print_formatted_status(status_json: &str, format: &str) {
    match format.to_lowercase().as_str() {
        "raw" | "json" => {
            println!("{}", status_json.trim());
        }
        "compact" => {
            let val: serde_json::Value = serde_json::from_str(status_json).unwrap_or_default();
            if val["connected"].as_bool().unwrap_or(false) {
                let batt = val["batteryPercent"].as_i64().unwrap_or(-1);
                let mode = val["noiseMode"].as_str().unwrap_or("off");
                println!("🎧 {}% • {}", batt, mode.to_uppercase());
            } else {
                println!("🎧 Disconnected");
            }
        }
        _ => {
            // Default: Waybar JSON
            println!("{}", format_waybar(status_json));
        }
    }
    let _ = std::io::stdout().flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_next_anc_toggle_mode_for_apple_and_bw() {
        assert_eq!(next_anc_toggle_mode("off", "Bowers & Wilkins"), "anc");
        assert_eq!(
            next_anc_toggle_mode("anc", "Bowers & Wilkins"),
            "transparency"
        );
        assert_eq!(
            next_anc_toggle_mode("transparency", "Bowers & Wilkins"),
            "off"
        );

        assert_eq!(next_anc_toggle_mode("off", "Apple"), "anc");
        assert_eq!(next_anc_toggle_mode("anc", "Apple"), "ambient");
        assert_eq!(next_anc_toggle_mode("ambient", "Apple"), "off");
        assert_eq!(next_anc_toggle_mode("adaptive", "Apple"), "anc");
    }

    #[test]
    fn test_format_waybar_modes() {
        let bw_json = serde_json::json!({
            "connected": true,
            "deviceName": "Px7 S2e",
            "vendor": "Bowers & Wilkins",
            "batteryPercent": 45,
            "noiseMode": "transparency",
            "isCharging": false,
            "audioSink": "bluez_output.test"
        })
        .to_string();
        let out_bw: serde_json::Value = serde_json::from_str(&format_waybar(&bw_json)).unwrap();
        assert_eq!(out_bw["text"], "🎧 45% (Pass-Through)");

        let apple_json = serde_json::json!({
            "connected": true,
            "deviceName": "AirPods Pro",
            "vendor": "Apple",
            "batteryPercent": 80,
            "noiseMode": "ambient",
            "isCharging": true
        })
        .to_string();
        let out_apple: serde_json::Value =
            serde_json::from_str(&format_waybar(&apple_json)).unwrap();
        assert_eq!(out_apple["text"], "🎧 80% (Transparency) ⚡");
    }
}
