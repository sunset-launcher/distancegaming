use anyhow::Result;
use clap::{Parser, Subcommand};
use distancegaming::config::{
    generate_password, ClientConfig, HostConfig, StreamSettings, DEFAULT_PORT,
};
use distancegaming::host::HostEngine;
use distancegaming::stun::{discover_local_ipv4, discover_public_ipv4};
use distancegaming::ui::DistanceGamingApp;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "distancegaming",
    version,
    about = "AnyDesk-style low-latency remote desktop & game streaming over UDP using a white IP"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start headless UDP host server
    Host {
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        #[arg(long)]
        password: Option<String>,
        #[arg(long, default_value_t = 60)]
        fps: u16,
        #[arg(long, default_value_t = 14_000)]
        bitrate: u32,
        #[arg(long, default_value_t = 1920)]
        max_width: u16,
        #[arg(long, default_value_t = 1080)]
        max_height: u16,
        #[arg(long, default_value_t = 0)]
        monitor: usize,
        #[arg(long)]
        no_audio: bool,
        #[arg(long)]
        test_pattern: bool,
    },
    /// Connect directly to a host and open the stream viewer
    Connect {
        /// Host address in IP:port format (port defaults to 29876)
        addr: String,
        #[arg(long)]
        password: String,
        #[arg(long, default_value_t = 60)]
        fps: u16,
        #[arg(long, default_value_t = 14_000)]
        bitrate: u32,
        #[arg(long, default_value_t = 1920)]
        max_width: u16,
        #[arg(long, default_value_t = 1080)]
        max_height: u16,
        #[arg(long)]
        no_audio: bool,
    },
    /// Discover public (white) IPv4 address via UDP STUN
    Stun,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        None => run_gui(None),
        Some(Commands::Stun) => {
            if let Some(lan) = discover_local_ipv4() {
                println!("Local IPv4 : {lan}");
            }
            match discover_public_ipv4() {
                Ok(ip) => println!("White IPv4 : {ip}"),
                Err(e) => println!("STUN error : {e}"),
            }
            Ok(())
        }
        Some(Commands::Host {
            port,
            password,
            fps,
            bitrate,
            max_width,
            max_height,
            monitor,
            no_audio,
            test_pattern,
        }) => {
            let pass = password.unwrap_or_else(|| generate_password(10));
            let cfg = HostConfig {
                bind_ip: "0.0.0.0".to_string(),
                port,
                password: pass.clone(),
                monitor_index: monitor,
                use_mock_capture: test_pattern,
                settings: StreamSettings {
                    max_width,
                    max_height,
                    fps,
                    bitrate_kbps: bitrate,
                    audio_enabled: !no_audio,
                    fec_group_size: 6,
                }
                .sanitized(),
            };
            let engine = HostEngine::start(cfg)?;
            println!("=== DistanceGaming Host ===");
            println!("UDP Listen : {}", engine.local_addr());
            if let Some(lan) = discover_local_ipv4() {
                println!("LAN Addr   : {lan}:{port}");
            }
            if let Ok(pub_ip) = discover_public_ipv4() {
                println!("White Addr : {pub_ip}:{port}");
            }
            println!("Password   : {pass}");
            let st = engine.stats();
            println!(
                "Backends   : video={}, input={}, audio={}",
                st.capture_backend, st.input_backend, st.audio_backend
            );
            println!("Press Ctrl+C to stop.");

            let running = Arc::new(AtomicBool::new(true));
            while running.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(2));
                let s = engine.stats();
                if let Some(cli) = s.connected_client {
                    tracing::info!(
                        "client={cli} fps={:.1} bitrate={}kbps frames={}",
                        s.fps,
                        s.bitrate_kbps,
                        s.frames_sent
                    );
                }
            }
            Ok(())
        }
        Some(Commands::Connect {
            addr,
            password,
            fps,
            bitrate,
            max_width,
            max_height,
            no_audio,
        }) => {
            let remote_addr = if addr.contains(':') {
                addr
            } else {
                format!("{addr}:{DEFAULT_PORT}")
            };
            let cfg = ClientConfig {
                remote_addr,
                password,
                settings: StreamSettings {
                    max_width,
                    max_height,
                    fps,
                    bitrate_kbps: bitrate,
                    audio_enabled: !no_audio,
                    fec_group_size: 6,
                }
                .sanitized(),
                audio_playback: !no_audio,
            };
            run_gui(Some(cfg))
        }
    }
}

fn run_gui(auto_connect: Option<ClientConfig>) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([980.0, 640.0])
            .with_min_inner_size([720.0, 480.0])
            .with_title("DistanceGaming — UDP Remote PC & Gaming"),
        ..Default::default()
    };
    eframe::run_native(
        "DistanceGaming",
        options,
        Box::new(|cc| Ok(Box::new(DistanceGamingApp::new(cc, auto_connect)))),
    )
    .map_err(|e| anyhow::anyhow!("GUI error: {e}"))
}
