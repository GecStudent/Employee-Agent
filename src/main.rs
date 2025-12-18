#![windows_subsystem = "windows"]

// Enhanced sender.rs - WITH AUTO-STARTUP FUNCTIONALITY
// High-performance streaming sender with compression, adaptive quality, robust error handling, and auto-startup
// NEW FEATURES: Auto-startup on boot, self-restart on crash, startup registry management
use anyhow::{Context, Result};
use image::{ImageBuffer, RgbaImage};
use scrap::{Capturer, Display};
use serde_json;
use std::env;
use std::fs;
use std::io::Cursor;
use std::io::{BufWriter, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use winreg::{enums::*, RegKey};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(unix)]
use std::os::unix::io::AsRawFd;

#[derive(serde::Serialize, serde::Deserialize)]
struct ConnectionConfig {
    ip: String,
    port: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StartupConfig {
    auto_startup_enabled: bool,
    auto_restart_enabled: bool,
    restart_delay_seconds: u64,
    max_restart_attempts: u32,
}

impl Default for StartupConfig {
    fn default() -> Self {
        Self {
            auto_startup_enabled: true,
            auto_restart_enabled: true,
            restart_delay_seconds: 5,
            max_restart_attempts: 10,
        }
    }
}

#[derive(serde::Serialize)]
struct DeviceInfo {
    name: String,
    width: u32,
    height: u32,
    version: String,
    capabilities: Vec<String>,
}

#[derive(serde::Serialize)]
struct FrameHeader {
    timestamp: u64,
    frame_id: u64,
    compressed_size: u32,
    original_size: u32,
    quality: u8,
}

struct StreamingConfig {
    target_fps: u32,
    quality: u8,
    compression_enabled: bool,
    adaptive_quality: bool,
    max_reconnect_attempts: u32,
    reconnect_delay: Duration,
}

impl Default for StreamingConfig {
    fn default() -> Self {
        Self {
            target_fps: 60,
            quality: 75,
            compression_enabled: true,
            adaptive_quality: true,
            max_reconnect_attempts: 10,
            reconnect_delay: Duration::from_millis(500),
        }
    }
}

// Performance constants
const MAX_FRAME_SKIP: u32 = 2;
const LARGE_BUFFER_SIZE: usize = 256 * 1024;

struct PerformanceMetrics {
    frames_sent: u64,
    bytes_sent: u64,
    start_time: Instant,
    last_fps_check: Instant,
    frames_since_last_check: u32,
    current_fps: f64,
    connection_issues: u32,
    frames_skipped: u32,
}

impl PerformanceMetrics {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            frames_sent: 0,
            bytes_sent: 0,
            start_time: now,
            last_fps_check: now,
            frames_since_last_check: 0,
            current_fps: 0.0,
            connection_issues: 0,
            frames_skipped: 0,
        }
    }

    fn update(&mut self, frame_size: usize) {
        self.frames_sent += 1;
        self.bytes_sent += frame_size as u64;
        self.frames_since_last_check += 1;

        let now = Instant::now();
        let elapsed = now.duration_since(self.last_fps_check);
        if elapsed >= Duration::from_secs(1) {
            self.current_fps = self.frames_since_last_check as f64 / elapsed.as_secs_f64();
            self.frames_since_last_check = 0;
            self.last_fps_check = now;
        }
    }

    fn skip_frame(&mut self) {
        self.frames_skipped += 1;
    }

    fn print_stats(&self) {
        let elapsed = self.start_time.elapsed().as_secs_f64();
        let avg_fps = if elapsed > 0.0 {
            self.frames_sent as f64 / elapsed
        } else {
            0.0
        };
        let mb_sent = self.bytes_sent as f64 / (1024.0 * 1024.0);

        println!(
            "📊 Stats: {} frames | {:.1} MB | Avg FPS: {:.1} | Current FPS: {:.1} | Skipped: {} | Issues: {}",
            self.frames_sent,
            mb_sent,
            avg_fps,
            self.current_fps,
            self.frames_skipped,
            self.connection_issues
        );
    }
}

fn get_config_path() -> PathBuf {
    let mut path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    path.set_file_name("connection_config.json");
    path
}

fn get_startup_config_path() -> PathBuf {
    let mut path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    path.set_file_name("startup_config.json");
    path
}

fn save_connection_config(ip: &str, port: &str) -> Result<()> {
    let config = ConnectionConfig {
        ip: ip.to_string(),
        port: port.to_string(),
    };
    
    let config_path = get_config_path();
    let json_data = serde_json::to_string_pretty(&config)?;
    fs::write(&config_path, json_data)?;
    
    println!("💾 Connection configuration saved to: {:?}", config_path);
    Ok(())
}

fn load_connection_config() -> Option<ConnectionConfig> {
    let config_path = get_config_path();
    
    if !config_path.exists() {
        return None;
    }
    
    match fs::read_to_string(&config_path) {
        Ok(content) => {
            match serde_json::from_str::<ConnectionConfig>(&content) {
                Ok(config) => {
                    println!("📂 Using saved connection configuration: {}:{}", config.ip, config.port);
                    Some(config)
                }
                Err(e) => {
                    eprintln!("⚠️  Failed to parse config file: {}", e);
                    None
                }
            }
        }
        Err(e) => {
            eprintln!("⚠️  Failed to read config file: {}", e);
            None
        }
    }
}

fn save_startup_config(config: &StartupConfig) -> Result<()> {
    let config_path = get_startup_config_path();
    let json_data = serde_json::to_string_pretty(config)?;
    fs::write(&config_path, json_data)?;
    println!("💾 Startup configuration saved");
    Ok(())
}

fn load_startup_config() -> StartupConfig {
    let config_path = get_startup_config_path();
    
    if !config_path.exists() {
        let default_config = StartupConfig::default();
        let _ = save_startup_config(&default_config);
        return default_config;
    }
    
    match fs::read_to_string(&config_path) {
        Ok(content) => {
            match serde_json::from_str::<StartupConfig>(&content) {
                Ok(config) => config,
                Err(_) => {
                    let default_config = StartupConfig::default();
                    let _ = save_startup_config(&default_config);
                    default_config
                }
            }
        }
        Err(_) => {
            let default_config = StartupConfig::default();
            let _ = save_startup_config(&default_config);
            default_config
        }
    }
}

#[cfg(windows)]
fn add_to_startup() -> Result<()> {
    let exe_path = std::env::current_exe()?;
    let app_name = "StreamingSender";
    
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let startup_key = hkcu.open_subkey_with_flags(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
        KEY_SET_VALUE,
    )?;
    
    startup_key.set_value(app_name, &exe_path.to_string_lossy().to_string())?;
    println!("✅ Added to Windows startup registry");
    
    Ok(())
}

#[cfg(windows)]
fn remove_from_startup() -> Result<()> {
    let app_name = "StreamingSender";
    
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let startup_key = hkcu.open_subkey_with_flags(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
        KEY_SET_VALUE,
    )?;
    
    let _ = startup_key.delete_value(app_name);
    println!("✅ Removed from Windows startup registry");
    
    Ok(())
}

#[cfg(unix)]
fn add_to_startup() -> Result<()> {
    let home_dir = std::env::var("HOME").context("HOME environment variable not set")?;
    let autostart_dir = format!("{}/.config/autostart", home_dir);
    
    // Create autostart directory if it doesn't exist
    std::fs::create_dir_all(&autostart_dir)?;
    
    let exe_path = std::env::current_exe()?;
    let desktop_file_path = format!("{}/streaming-sender.desktop", autostart_dir);
    
    let desktop_content = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Streaming Sender\n\
         Exec={}\n\
         Hidden=false\n\
         NoDisplay=false\n\
         X-GNOME-Autostart-enabled=true\n\
         Comment=Auto-start streaming sender application\n",
        exe_path.to_string_lossy()
    );
    
    std::fs::write(&desktop_file_path, desktop_content)?;
    
    // Make the desktop file executable
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&desktop_file_path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&desktop_file_path, perms)?;
    }
    
    println!("✅ Added to Linux autostart");
    Ok(())
}

#[cfg(unix)]
fn remove_from_startup() -> Result<()> {
    let home_dir = std::env::var("HOME").context("HOME environment variable not set")?;
    let desktop_file_path = format!("{}/.config/autostart/streaming-sender.desktop", home_dir);
    
    if std::path::Path::new(&desktop_file_path).exists() {
        std::fs::remove_file(&desktop_file_path)?;
        println!("✅ Removed from Linux autostart");
    }
    
    Ok(())
}

fn setup_auto_startup(enable: bool) -> Result<()> {
    if enable {
        add_to_startup()?;
    } else {
        remove_from_startup()?;
    }
    Ok(())
}

fn is_auto_restart_process() -> bool {
    std::env::args().any(|arg| arg == "--auto-restart")
}

fn restart_application(startup_config: &StartupConfig) -> Result<()> {
    if !startup_config.auto_restart_enabled {
        println!("🔄 Auto-restart is disabled");
        return Ok(());
    }

    println!("🔄 Preparing to restart application in {} seconds...", startup_config.restart_delay_seconds);
    thread::sleep(Duration::from_secs(startup_config.restart_delay_seconds));

    let current_exe = std::env::current_exe()?;
    let mut args: Vec<String> = std::env::args().collect();
    
    // Add auto-restart flag if not already present
    if !args.iter().any(|arg| arg == "--auto-restart") {
        args.push("--auto-restart".to_string());
    }

    println!("🚀 Restarting application...");
    
    #[cfg(windows)]
    {
        Command::new(current_exe)
            .args(&args[1..])
            .creation_flags(0x00000008) // DETACHED_PROCESS
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }
    
    #[cfg(unix)]
    {
        Command::new(current_exe)
            .args(&args[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }

    println!("✅ Application restarted successfully");
    Ok(())
}

fn get_device_info() -> DeviceInfo {
    let name = env::var("COMPUTERNAME")
        .or_else(|_| env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Unknown Device".to_string());

    DeviceInfo {
        name,
        width: 0,
        height: 0,
        version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: vec![
            "screen_capture".to_string(),
            "jpeg_compression".to_string(),
            "adaptive_quality".to_string(),
            "performance_metrics".to_string(),
            "frame_skipping".to_string(),
            "optimized_streaming".to_string(),
            "auto_startup".to_string(),
            "auto_restart".to_string(),
        ],
    }
}

fn compress_frame(frame: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    let mut rgba_data = Vec::with_capacity(frame.len());
    for chunk in frame.chunks_exact(4) {
        rgba_data.extend_from_slice(&[chunk[2], chunk[1], chunk[0], chunk[3]]);
    }

    let img: RgbaImage =
        ImageBuffer::from_raw(width, height, rgba_data).context("Failed to create image buffer")?;

    let mut compressed = Cursor::new(Vec::new());
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut compressed, quality);

    let rgb_img = image::DynamicImage::ImageRgba8(img).to_rgb8();
    encoder
        .encode_image(&rgb_img)
        .context("Failed to encode JPEG")?;

    Ok(compressed.into_inner())
}

fn establish_connection(addr: &str, config: &StreamingConfig) -> Result<BufWriter<TcpStream>> {
    let mut attempts = 0;

    loop {
        match addr.parse::<SocketAddr>() {
            Ok(socket_addr) => {
                match TcpStream::connect_timeout(&socket_addr, Duration::from_secs(10)) {
                    Ok(stream) => {
                        stream.set_nodelay(true)?;
                        stream.set_write_timeout(Some(Duration::from_millis(100)))?;

                        #[cfg(unix)]
                        {
                            let fd = stream.as_raw_fd();
                            unsafe {
                                let optval: libc::c_int = 1;
                                libc::setsockopt(
                                    fd,
                                    libc::IPPROTO_TCP,
                                    libc::TCP_QUICKACK,
                                    &optval as *const _ as *const libc::c_void,
                                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                                );

                                let send_buf_size: libc::c_int = LARGE_BUFFER_SIZE as i32;
                                libc::setsockopt(
                                    fd,
                                    libc::SOL_SOCKET,
                                    libc::SO_SNDBUF,
                                    &send_buf_size as *const _ as *const libc::c_void,
                                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                                );
                            }
                        }

                        println!("✅ Connected to server at {} with optimized settings", addr);
                        return Ok(BufWriter::with_capacity(LARGE_BUFFER_SIZE, stream));
                    }
                    Err(e) => {
                        attempts += 1;
                        if attempts >= config.max_reconnect_attempts {
                            return Err(anyhow::anyhow!(
                                "Failed to connect after {} attempts: {}",
                                attempts,
                                e
                            ));
                        }
                        println!(
                            "🔄 Connection attempt {} failed: {}. Retrying in {:?}...",
                            attempts, e, config.reconnect_delay
                        );
                        thread::sleep(config.reconnect_delay);
                    }
                }
            }
            Err(e) => return Err(anyhow::anyhow!("Invalid address format: {}", e)),
        }
    }
}

fn send_device_registration(
    stream: &mut BufWriter<TcpStream>,
    device_info: &DeviceInfo,
) -> Result<()> {
    let json_data = serde_json::to_vec(device_info)?;
    let size = json_data.len() as u32;

    stream.write_all(b"STRM")?;
    stream.write_all(&1u32.to_le_bytes())?;
    stream.write_all(&size.to_le_bytes())?;
    stream.write_all(&json_data)?;
    stream.flush()?;

    println!("📝 Device registration sent: {}", device_info.name);
    Ok(())
}

fn adaptive_quality_adjustment(
    metrics: &PerformanceMetrics,
    current_quality: u8,
    target_fps: u32,
) -> u8 {
    let target_fps_f64 = target_fps as f64;

    if metrics.connection_issues > 0 && current_quality > 60 {
        (current_quality - 15).max(50)
    } else if metrics.current_fps < (target_fps_f64 * 0.7) && current_quality > 50 {
        (current_quality - 10).max(40)
    } else if metrics.current_fps < (target_fps_f64 * 0.85) && current_quality > 60 {
        (current_quality - 5).max(50)
    } else if metrics.current_fps > (target_fps_f64 * 0.95)
        && current_quality < 90
        && metrics.connection_issues == 0
    {
        (current_quality + 5).min(95)
    } else {
        current_quality
    }
}

fn main() -> Result<()> {
    println!(
        "🚀 Enhanced Streaming Platform Sender v{} - WITH AUTO-STARTUP",
        env!("CARGO_PKG_VERSION")
    );

    let args: Vec<String> = env::args().collect();
    let startup_config = load_startup_config();
    
    // Handle startup management commands
    if args.len() > 1 {
        match args[1].as_str() {
            "--enable-startup" => {
                setup_auto_startup(true)?;
                let mut config = startup_config;
                config.auto_startup_enabled = true;
                save_startup_config(&config)?;
                println!("✅ Auto-startup enabled");
                return Ok(());
            }
            "--disable-startup" => {
                setup_auto_startup(false)?;
                let mut config = startup_config;
                config.auto_startup_enabled = false;
                save_startup_config(&config)?;
                println!("✅ Auto-startup disabled");
                return Ok(());
            }
            "--enable-restart" => {
                let mut config = startup_config;
                config.auto_restart_enabled = true;
                save_startup_config(&config)?;
                println!("✅ Auto-restart enabled");
                return Ok(());
            }
            "--disable-restart" => {
                let mut config = startup_config;
                config.auto_restart_enabled = false;
                save_startup_config(&config)?;
                println!("✅ Auto-restart disabled");
                return Ok(());
            }
            "--status" => {
                println!("🔧 Startup Configuration:");
                println!("  Auto-startup: {}", if startup_config.auto_startup_enabled { "✅ Enabled" } else { "❌ Disabled" });
                println!("  Auto-restart: {}", if startup_config.auto_restart_enabled { "✅ Enabled" } else { "❌ Disabled" });
                println!("  Restart delay: {} seconds", startup_config.restart_delay_seconds);
                println!("  Max restart attempts: {}", startup_config.max_restart_attempts);
                return Ok(());
            }
            _ => {}
        }
    }

    // Auto-enable startup on first run if not explicitly disabled
    if startup_config.auto_startup_enabled {
        if let Err(e) = setup_auto_startup(true) {
            eprintln!("⚠️  Failed to setup auto-startup: {}", e);
        }
    }

    let (ip, port) = if let Some(config) = load_connection_config() {
        (config.ip, config.port)
    } else {
        if args.len() < 2 || args[1].starts_with("--") {
            eprintln!(
                "First time setup - Usage: {} <SERVER_IP> [PORT] [OPTIONS]",
                args[0]
            );
            eprintln!("Example: {} 192.168.1.100 7878 --fps 60 --quality 75", args[0]);
            eprintln!("\nStartup Management:");
            eprintln!("  --enable-startup   Enable auto-startup on boot");
            eprintln!("  --disable-startup  Disable auto-startup");
            eprintln!("  --enable-restart   Enable auto-restart on crash");
            eprintln!("  --disable-restart  Disable auto-restart");
            eprintln!("  --status          Show current startup configuration");
            return Ok(());
        }

        let ip = args[1].clone();
        let port = args.get(2).map(|s| s.clone()).unwrap_or_else(|| "7878".to_string());
        
        if let Err(e) = save_connection_config(&ip, &port) {
            eprintln!("⚠️  Failed to save configuration: {}", e);
        }
        
        (ip, port)
    };

    let addr = format!("{}:{}", ip, port);
    
    // Parse streaming options
    let mut config = StreamingConfig::default();
    let has_saved_config = load_connection_config().is_some();
    let start_index = if has_saved_config { 1 } else { 3 };
    let mut i = start_index;
    
    while i < args.len() {
        match args[i].as_str() {
            "--fps" if i + 1 < args.len() => {
                if let Ok(fps) = args[i + 1].parse::<u32>() {
                    config.target_fps = fps.clamp(1, 120);
                }
                i += 2;
            }
            "--quality" if i + 1 < args.len() => {
                if let Ok(quality) = args[i + 1].parse::<u8>() {
                    config.quality = quality.clamp(10, 100);
                }
                i += 2;
            }
            "--no-compression" => {
                config.compression_enabled = false;
                i += 1;
            }
            "--no-adaptive" => {
                config.adaptive_quality = false;
                i += 1;
            }
            "--auto-restart" => {
                // This flag is used internally for restart detection
                i += 1;
            }
            _ => i += 1,
        }
    }

    println!(
        "📋 Configuration: {}:{}, {}fps, {}% quality, compression: {}, adaptive: {}",
        ip, port, config.target_fps, config.quality, config.compression_enabled, config.adaptive_quality
    );

    if is_auto_restart_process() {
        println!("🔄 Application restarted automatically");
    }

    let display = Display::primary().context("Failed to get primary display")?;
    let mut capturer = Capturer::new(display).context("Failed to create capturer")?;
    let (width, height) = (capturer.width(), capturer.height());

    println!("🖥️  Screen resolution: {}x{}", width, height);

    let mut device_info = get_device_info();
    device_info.width = width as u32;
    device_info.height = height as u32;

    let running = Arc::new(AtomicBool::new(true));
    let running_clone = running.clone();

    ctrlc::set_handler(move || {
        println!("\n🛑 Shutdown signal received...");
        running_clone.store(false, Ordering::SeqCst);
    })
    .expect("Error setting Ctrl+C handler");

    let mut reconnect_count = 0;
    let mut restart_attempts = 0;

    // Main application loop with restart functionality
    loop {
        let session_result = run_main_loop(
            &mut capturer,
            &addr,
            &device_info,
            &config,
            &running,
            &mut reconnect_count,
        );

        match session_result {
            Ok(_) => {
                println!("✅ Application ended normally");
                break;
            }
            Err(e) => {
                println!("❌ Application crashed: {}", e);

                if !startup_config.auto_restart_enabled {
                    println!("🚫 Auto-restart is disabled. Exiting.");
                    break;
                }

                restart_attempts += 1;
                if restart_attempts >= startup_config.max_restart_attempts {
                    println!("💥 Maximum restart attempts reached. Exiting.");
                    break;
                }

                if !running.load(Ordering::SeqCst) {
                    println!("🛑 Application was intentionally stopped. Not restarting.");
                    break;
                }

                println!(
                    "🔄 Attempting restart {} of {}...",
                    restart_attempts, startup_config.max_restart_attempts
                );

                if let Err(restart_err) = restart_application(&startup_config) {
                    eprintln!("❌ Failed to restart application: {}", restart_err);
                    thread::sleep(Duration::from_secs(startup_config.restart_delay_seconds));
                    continue;
                } else {
                    // If restart was successful, exit this instance
                    break;
                }
            }
        }
    }

    println!("👋 Sender shutdown complete");
    Ok(())
}

fn run_main_loop(
    capturer: &mut Capturer,
    addr: &str,
    device_info: &DeviceInfo,
    config: &StreamingConfig,
    running: &Arc<AtomicBool>,
    reconnect_count: &mut u32,
) -> Result<()> {
    while running.load(Ordering::SeqCst) && *reconnect_count < config.max_reconnect_attempts {
        match run_streaming_session(capturer, addr, device_info, config, running) {
            Ok(_) => {
                println!("✅ Streaming session ended normally");
                *reconnect_count = 0; // Reset on successful session
                break;
            }
            Err(e) => {
                *reconnect_count += 1;
                println!(
                    "❌ Streaming error (attempt {}/{}): {}",
                    *reconnect_count, config.max_reconnect_attempts, e
                );

                if *reconnect_count < config.max_reconnect_attempts {
                    println!("🔄 Reconnecting in {:?}...", config.reconnect_delay);
                    thread::sleep(config.reconnect_delay);
                }
            }
        }
    }

    if *reconnect_count >= config.max_reconnect_attempts {
        return Err(anyhow::anyhow!("Maximum reconnection attempts reached"));
    }

    Ok(())
}

fn run_streaming_session(
    capturer: &mut Capturer,
    addr: &str,
    device_info: &DeviceInfo,
    config: &StreamingConfig,
    running: &Arc<AtomicBool>,
) -> Result<()> {
    let mut stream = establish_connection(addr, config)?;
    send_device_registration(&mut stream, device_info)?;

    let mut metrics = PerformanceMetrics::new();
    let mut frame_id = 0u64;
    let mut current_quality = config.quality;
    let mut last_stats_print = Instant::now();
    let mut frames_skipped = 0u32;

    let fps = config.target_fps.max(1).min(1000);
    let frame_duration = Duration::from_nanos(1_000_000_000u64 / fps as u64);
    let mut next_frame_time = Instant::now();

    println!(
        "🎬 Starting streaming at {}fps with {:.2}ms frame intervals",
        fps,
        frame_duration.as_millis()
    );

    while running.load(Ordering::SeqCst) {
        let now = Instant::now();

        if now > next_frame_time + frame_duration && frames_skipped < MAX_FRAME_SKIP {
            frames_skipped += 1;
            metrics.skip_frame();
            next_frame_time = now + frame_duration;
            continue;
        }
        frames_skipped = 0;

        match capturer.frame() {
            Ok(frame) => {
                let frame = &*frame;
                frame_id += 1;

                let dynamic_quality = if metrics.current_fps < (fps as f64 * 0.8) {
                    (current_quality.saturating_mul(85) / 100).max(50)
                } else {
                    current_quality
                };

                let frame_data = if config.compression_enabled {
                    match compress_frame(
                        &frame,
                        device_info.width,
                        device_info.height,
                        dynamic_quality,
                    ) {
                        Ok(compressed) => compressed,
                        Err(e) => {
                            eprintln!("⚠️  Compression failed: {}, skipping frame", e);
                            continue;
                        }
                    }
                } else {
                    frame.to_vec()
                };

                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();

                let header = FrameHeader {
                    timestamp,
                    frame_id,
                    compressed_size: frame_data.len() as u32,
                    original_size: frame.len() as u32,
                    quality: dynamic_quality,
                };

                let header_json = serde_json::to_vec(&header)?;
                let header_size = header_json.len() as u32;

                let total_size = 4 + header_json.len() + frame_data.len();
                let mut send_buffer = Vec::with_capacity(total_size);
                send_buffer.extend_from_slice(&header_size.to_le_bytes());
                send_buffer.extend_from_slice(&header_json);
                send_buffer.extend_from_slice(&frame_data);

                if let Err(e) = stream.write_all(&send_buffer).and_then(|_| stream.flush()) {
                    metrics.connection_issues += 1;
                    return Err(anyhow::anyhow!("Connection error: {}", e));
                }

                metrics.update(frame_data.len());

                if config.adaptive_quality && frame_id % (fps as u64).saturating_mul(2) == 0 {
                    let new_quality = adaptive_quality_adjustment(&metrics, current_quality, fps);
                    if new_quality != current_quality {
                        println!(
                            "🎛️  Quality adjusted: {}% -> {}% (Current FPS: {:.1})",
                            current_quality, new_quality, metrics.current_fps
                        );
                        current_quality = new_quality;
                    }
                    metrics.connection_issues = 0;
                }

                if last_stats_print.elapsed() >= Duration::from_secs(3) {
                    metrics.print_stats();
                    last_stats_print = Instant::now();
                }
            }
            Err(_) => {
                continue;
            }
        }

        next_frame_time = next_frame_time + frame_duration;
        let now = Instant::now();
        if next_frame_time > now {
            let sleep_duration = next_frame_time - now;
            if sleep_duration > Duration::from_micros(500) {
                thread::sleep(sleep_duration);
            }
        } else {
            next_frame_time = now;
        }
    }

    println!("📊 Final session stats:");
    metrics.print_stats();
    Ok(())
}

/*
Required Cargo.toml dependencies:
[dependencies]
scrap = "0.5"
anyhow = "1.0"
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"
image = { version = "0.25.8", features = ["jpeg"] }
ctrlc = "3.4"

[target.'cfg(windows)'.dependencies]
winreg = "0.52"

[target.'cfg(unix)'.dependencies]
libc = "0.2"

# Usage Examples:

## First Time Setup:
streaming_sender.exe 192.168.1.100 7878

## Enable/Disable Auto-Startup:
streaming_sender.exe --enable-startup
streaming_sender.exe --disable-startup

## Enable/Disable Auto-Restart:
streaming_sender.exe --enable-restart
streaming_sender.exe --disable-restart

## Check Status:
streaming_sender.exe --status

## Advanced Usage:
streaming_sender.exe --fps 30 --quality 85 --no-adaptive

# Features Added:

1. **Auto-Startup on Boot:**
   - Windows: Adds to registry HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run
   - Linux: Creates .desktop file in ~/.config/autostart/
   - Configurable via command line flags

2. **Auto-Restart on Crash:**
   - Automatically restarts the application if it crashes
   - Configurable restart delay and maximum attempts
   - Detects intentional shutdown vs crash

3. **Configuration Persistence:**
   - Saves startup preferences in startup_config.json
   - Connection settings persist across restarts
   - Easy management via command line

4. **Enhanced Error Handling:**
   - Distinguishes between network errors and application crashes
   - Graceful handling of restart scenarios
   - Better logging for troubleshooting

5. **Cross-Platform Support:**
   - Works on both Windows and Linux/Unix systems
   - Platform-specific startup integration
   - Proper process detachment for background operation
*/