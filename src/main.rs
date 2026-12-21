//! UziGamepad — Native Rust CLI, embedded HTTPS LAN PWA, and GNOME system tray daemon for PlayStation & Linux gamepads.

mod auth;
mod config;
mod devices;
mod idle;
mod notifications;
mod rumble;
mod server;
mod state;
mod tester;
mod tls;
mod tray;
mod vgamepad;

use auth::AuthManager;
use clap::{Parser, Subcommand};
use config::{config_path, load_config};
use devices::{
    ActionResult, ControllerInfo, disconnect_bluetooth, discover_controllers, find_controller,
    format_duration, make_player_one, swap_p1_p2,
};
use rumble::{RumblePattern, rumble_controller};
use serde_json::json;
use std::process::ExitCode;
use tls::detect_lan_ip;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "uzigamepad",
    version,
    about = "UziGamepad — Battery monitoring, HTTPS LAN WebApp, gamepad tester, power-off, idle sleep, and P1/P2 reordering for Linux gamepads."
)]
struct Cli {
    /// Output structured JSON
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Show connected controllers, slots, battery, and session info
    Status,
    /// Disconnect / turn off a Bluetooth controller (or 'all')
    Off {
        /// Controller slot (1/p1), name substring, MAC address, or 'all'
        target: String,
    },
    /// Vibrate / ping a connected controller to identify or find it
    Rumble {
        /// Controller slot (1/p1), name substring, or MAC address
        target: String,
        /// Pattern: ping (default), find, or pulse
        #[arg(default_value = "ping")]
        pattern: String,
    },
    /// Swap Player 1 and Player 2 joystick slots without disconnecting Bluetooth
    Swap,
    /// Move a controller to Player 1 slot without disconnecting Bluetooth
    #[command(name = "set-p1")]
    SetP1 {
        /// Controller slot (2/p2), name substring, or MAC address
        target: String,
    },
    /// Show WebApp HTTPS URL and 6-digit pairing PIN
    Pin,
    /// Rotate pairing PIN and revoke all paired web sessions
    #[command(name = "reset-pin")]
    ResetPin,
    /// Print path to config.json
    #[command(name = "config-path")]
    ConfigPath,
    /// Run daemon + embedded WebApp + GNOME system tray in foreground
    Run {
        /// Disable GNOME system tray
        #[arg(long)]
        no_tray: bool,
        /// Disable embedded HTTPS WebApp server
        #[arg(long)]
        no_web: bool,
    },
    /// Launch the system tray indicator + embedded WebApp in foreground (service entrypoint)
    Tray {
        /// Disable embedded HTTPS WebApp server
        #[arg(long)]
        no_web: bool,
    },
}

fn format_battery(ctrl: &ControllerInfo) -> String {
    let pct = ctrl
        .battery_percent
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "N/A".to_string());
    if ctrl.is_charging() {
        format!("⚡ {pct} (Charging)")
    } else if ctrl.is_full() {
        format!("🔋 {pct} (Full)")
    } else if ctrl.battery_percent.is_some_and(|p| p <= 25) {
        format!("🪫 {pct} ({})", ctrl.battery_status)
    } else {
        format!("🔋 {pct} ({})", ctrl.battery_status)
    }
}

fn print_status_human(controllers: &[ControllerInfo]) {
    if controllers.is_empty() {
        println!("No controllers connected.");
        return;
    }

    println!("Connected controllers ({}):", controllers.len());
    for ctrl in controllers {
        let dur = format_duration(ctrl.session_seconds);
        println!("  {} P{} · {}", ctrl.icon, ctrl.slot, ctrl.name);
        println!("      Battery:    {}", format_battery(ctrl));
        println!(
            "      Connection: {} ({}, {})",
            ctrl.connection,
            ctrl.js_dev,
            ctrl.event_dev.as_deref().unwrap_or("no event")
        );
        if !ctrl.mac.is_empty() {
            println!("      MAC:        {}", ctrl.mac);
        }
        println!("      Session:    Connected {dur}");
    }
}

fn print_result(res: &ActionResult, as_json: bool, stderr: bool) {
    let text = if as_json {
        serde_json::to_string_pretty(res).unwrap_or_else(|_| res.message.clone())
    } else {
        res.message.clone()
    };
    if stderr {
        eprintln!("{text}");
    } else {
        println!("{text}");
    }
}

fn init_tracing() {
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(true)
        .init();
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Commands::ConfigPath => {
            println!("{}", config_path().display());
            return ExitCode::SUCCESS;
        }
        Commands::Pin => {
            let cfg = load_config();
            match AuthManager::load_or_create() {
                Ok(auth) => {
                    let ip = detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
                    let url = format!("{}://{}:{}", cfg.web_scheme(), ip, cfg.web_port);
                    let pin = auth.pin();
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "url": url,
                                "pin": pin,
                                "require_pin": cfg.web_require_pin,
                            }))
                            .unwrap()
                        );
                    } else {
                        println!("UziGamepad WebApp: {url}");
                        println!("Pairing PIN:       {pin}");
                    }
                    return ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
        Commands::ResetPin => {
            let cfg = load_config();
            match AuthManager::load_or_create().and_then(|a| a.rotate()) {
                Ok(new_pin) => {
                    let ip = detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
                    let url = format!("{}://{}:{}", cfg.web_scheme(), ip, cfg.web_port);
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "url": url,
                                "pin": new_pin,
                            }))
                            .unwrap()
                        );
                    } else {
                        println!("Rotated UziGamepad pairing PIN (previous sessions revoked).");
                        println!("UziGamepad WebApp: {url}");
                        println!("New Pairing PIN:   {new_pin}");
                    }
                    return ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
        Commands::Run { no_tray, no_web } => {
            init_tracing();
            return match tray::run_daemon(!no_tray, !no_web).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("Error: {err}");
                    ExitCode::FAILURE
                }
            };
        }
        Commands::Tray { no_web } => {
            init_tracing();
            return match tray::run_daemon(true, !no_web).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("Error: {err}");
                    ExitCode::FAILURE
                }
            };
        }
        _ => {}
    }

    let cfg = load_config();
    let controllers = discover_controllers(&cfg, None, None).await;

    match cli.command {
        Commands::Status => {
            if cli.json {
                let out = json!({ "controllers": controllers });
                println!("{}", serde_json::to_string_pretty(&out).unwrap());
            } else {
                print_status_human(&controllers);
            }
            ExitCode::SUCCESS
        }
        Commands::Off { target } => {
            if target.trim().eq_ignore_ascii_case("all") {
                let bt_ctrls: Vec<&ControllerInfo> = controllers
                    .iter()
                    .filter(|c| c.is_bluetooth() && !c.mac.is_empty())
                    .collect();
                if bt_ctrls.is_empty() {
                    let res = ActionResult::err("No Bluetooth controllers connected.", "none");
                    print_result(&res, cli.json, false);
                    return ExitCode::FAILURE;
                }

                let sys_conn = zbus::Connection::system().await.ok();
                let mut results = Vec::with_capacity(bt_ctrls.len());
                let mut ok_all = true;
                for ctrl in bt_ctrls {
                    let r = disconnect_bluetooth(&ctrl.mac, sys_conn.as_ref()).await;
                    ok_all = ok_all && r.ok;
                    results.push(json!({
                        "controller": ctrl.name,
                        "ok": r.ok,
                        "message": r.message,
                        "code": r.code,
                    }));
                }

                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({ "ok": ok_all, "results": results }))
                            .unwrap()
                    );
                } else {
                    for item in &results {
                        let mark = if item["ok"].as_bool().unwrap_or(false) {
                            "✓"
                        } else {
                            "✗"
                        };
                        println!(
                            "{mark} {}: {}",
                            item["controller"].as_str().unwrap_or(""),
                            item["message"].as_str().unwrap_or("")
                        );
                    }
                }
                return if ok_all {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                };
            }

            let Some(ctrl) = find_controller(&controllers, &target) else {
                let res = ActionResult::err(format!("Controller not found: {target}"), "not_found");
                print_result(&res, cli.json, true);
                return ExitCode::FAILURE;
            };

            if !ctrl.is_bluetooth() {
                let res = ActionResult::err(
                    format!(
                        "{} is connected via USB and cannot be disconnected over Bluetooth.",
                        ctrl.name
                    ),
                    "usb_connected",
                );
                print_result(&res, cli.json, true);
                return ExitCode::FAILURE;
            }

            let res = disconnect_bluetooth(&ctrl.mac, None).await;
            if cli.json {
                print_result(&res, true, false);
            } else {
                println!("{}: {}", ctrl.name, res.message);
            }
            if res.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Commands::Rumble { target, pattern } => {
            let Some(ctrl) = find_controller(&controllers, &target) else {
                let res = ActionResult::err(format!("Controller not found: {target}"), "not_found");
                print_result(&res, cli.json, true);
                return ExitCode::FAILURE;
            };
            let Some(ref ev_path) = ctrl.event_dev else {
                let res = ActionResult::err(
                    format!("{} has no evdev node.", ctrl.name),
                    "no_event_dev",
                );
                print_result(&res, cli.json, true);
                return ExitCode::FAILURE;
            };
            let res = rumble_controller(
                ev_path.clone(),
                ctrl.name.clone(),
                RumblePattern::from_str(&pattern),
            )
            .await;
            print_result(&res, cli.json, !res.ok);
            if res.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Commands::Swap => {
            let res = swap_p1_p2(&cfg, &controllers).await;
            print_result(&res, cli.json, false);
            if res.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Commands::SetP1 { target } => {
            let Some(ctrl) = find_controller(&controllers, &target) else {
                let res = ActionResult::err(format!("Controller not found: {target}"), "not_found");
                print_result(&res, cli.json, true);
                return ExitCode::FAILURE;
            };
            let res = make_player_one(&cfg, &controllers, ctrl).await;
            print_result(&res, cli.json, false);
            if res.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Commands::ConfigPath
        | Commands::Pin
        | Commands::ResetPin
        | Commands::Run { .. }
        | Commands::Tray { .. } => unreachable!(),
    }
}
