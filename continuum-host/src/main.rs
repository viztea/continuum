//! Continuum host: capture → encode → FEC → encrypted UDP, and input injection.

mod capture;
mod detect;
mod discovery;
mod encode;
mod input;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod scroll;
mod server;
mod shutdown;
mod tiles;
mod trust;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use continuum_core::crypto::Identity;
use continuum_core::wire::Codec;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum SourceKind {
  /// Synthetic moving pattern (any OS; for testing the pipeline)
  Testpattern,
  /// xdg-desktop-portal ScreenCast + RemoteDesktop via PipeWire (Linux)
  Portal,
  /// ScreenCaptureKit + VideoToolbox + CGEvent (macOS)
  Screen
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum AbrArg {
  /// Back off on light loss or queueing (wired / good Wi-Fi).
  Sensitive,
  /// Tolerate more loss and jitter before backing off, and back off gently
  /// (flaky Wi-Fi).
  Relaxed,
  /// Fixed bitrate.
  Off
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Aq {
  Off,
  /// Spatial: more bits to flat areas and edges within a frame.
  Spatial,
  /// Spatial plus temporal (static regions accumulate quality).
  Temporal
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Recovery {
  /// Reference-frame invalidation with HEVC on direct NVENC, intra refresh
  /// with H.264, keyframes otherwise.
  Auto,
  /// Reference-frame invalidation (direct NVENC): after a loss the encoder
  /// drops the lost frames from its references and the next frame builds
  /// on one the viewer has. A ~1 frame stall, no keyframe.
  Invalidate,
  /// Periodic intra refresh (H.264): losses heal within one period without
  /// keyframes (falls back to keyframes on encoders without support).
  Refresh,
  /// Freeze until a requested keyframe arrives.
  Keyframe
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CodecArg {
  /// HEVC when direct NVENC can recover it by reference invalidation,
  /// otherwise H.264.
  Auto,
  H264,
  Hevc,
  Av1
}

impl From<CodecArg> for Codec {
  fn from(c: CodecArg) -> Self {
    match c {
      CodecArg::Auto | CodecArg::H264 => Codec::H264,
      CodecArg::Hevc => Codec::Hevc,
      CodecArg::Av1 => Codec::Av1
    }
  }
}

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
  /// UDP address to listen on.
  #[arg(long, default_value = "0.0.0.0:9870")]
  bind: SocketAddr,
  #[arg(long, value_enum, default_value_t = default_source())]
  source: SourceKind,
  /// macOS can't decode past a lost HEVC frame, so HEVC needs reference
  /// invalidation (direct NVENC) to recover without keyframes; elsewhere
  /// H.264 with intra refresh is used. `auto` picks accordingly.
  #[arg(long, value_enum, default_value_t = CodecArg::Auto)]
  codec: CodecArg,
  /// FFmpeg encoder name (e.g. hevc_vaapi, hevc_nvenc, hevc_videotoolbox).
  /// Auto-selected when omitted.
  #[arg(long)]
  encoder: Option<String>,
  /// VAAPI render node (default: first AMD/Intel node; NVIDIA has no VAAPI
  /// encode).
  #[arg(long)]
  vaapi_device: Option<String>,
  /// Upper bound on encoded frames per second. Frames are encoded as soon as
  /// the compositor delivers them, up to this rate. Set it at or above the
  /// display refresh, or frames wait for a slot and latency goes up.
  #[arg(long, default_value_t = 144)]
  fps: u32,
  #[arg(long, default_value_t = 40)]
  bitrate_mbps: u32,
  /// Test pattern size, WxH.
  #[arg(long, default_value = "1920x1080", value_parser = parse_size)]
  size: (u32, u32),
  /// Parity shards as a fraction of data shards.
  #[arg(long, default_value_t = 0.10)]
  fec: f32,
  /// Largest UDP datagram to send.
  #[arg(long, default_value_t = continuum_core::wire::DEFAULT_MAX_DATAGRAM)]
  mtu: usize,
  /// Send pacing rate; defaults to 4× the video bitrate (min 200 Mbps).
  #[arg(long)]
  pace_mbps: Option<u32>,
  /// Accept and remember any new viewer (pairing mode).
  #[arg(long)]
  pair: bool,
  /// Accept any viewer without remembering it (development only).
  #[arg(long)]
  trust_any: bool,
  /// Don't advertise on mDNS.
  #[arg(long)]
  no_mdns: bool,
  /// Always copy captured frames through system memory (disables the
  /// DMA-BUF → CUDA → NVENC path used on NVIDIA GPUs).
  #[arg(long)]
  no_zero_copy: bool,
  /// How the stream recovers from packet loss.
  #[arg(long, value_enum, default_value_t = Recovery::Auto)]
  recovery: Recovery,
  /// Intra-refresh period in frames (one full wave of intra blocks).
  #[arg(long, default_value_t = 30)]
  refresh_period: u32,
  /// Slices per frame with direct NVENC; each is sent as soon as NVENC
  /// reports it done (sub-frame readback). Default 1: on an RTX 3060 /
  /// driver 615 slices only become readable at the very end of the frame,
  /// so splitting gains nothing. Worth trying on GPUs where they stream.
  #[arg(long, default_value_t = 1)]
  slices: u32,
  /// Direct NVENC preset: 1 (fastest) to 7 (best quality per bit, slowest).
  #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=7))]
  nvenc_preset: u8,
  /// Keep encoding the last frame for this long after the screen stops
  /// changing (tiny P-frames), so the viewer's pipeline stays warm. 0 = off.
  #[arg(long, default_value_t = 150)]
  idle_tail_ms: u32,
  /// Adaptive bitrate (the ceiling is --bitrate-mbps).
  #[arg(long, value_enum, default_value_t = AbrArg::Sensitive)]
  abr: AbrArg,
  /// Lowest QP (highest quality) the encoder may use, 0-51; 0 = no floor.
  /// Caps how big frames (keyframes, refinement) can get, which smooths
  /// bursts on the network. Direct NVENC only.
  #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(0..=51))]
  min_qp: u8,
  /// Direct NVENC adaptive quantization.
  #[arg(long, value_enum, default_value_t = Aq::Off)]
  aq: Aq,
  /// Per-frame QP offsets from the compositor's damage, as
  /// "CHANGED,UNCHANGED" (e.g. "-4,4": sharper where the screen changed),
  /// or "off". Measured worse than refinement alone; experimental. Direct
  /// NVENC.
  #[arg(long, default_value = "off", value_parser = parse_damage_qp, allow_hyphen_values = true)]
  damage_qp: DamageQp,
  /// Static refinement: this long after the screen stops changing,
  /// re-encode what changed since the last refinement at higher quality.
  /// 0 = off. Direct NVENC.
  #[arg(long, default_value_t = 100)]
  refine_ms: u32,
  /// QP offset for refinement frames.
  #[arg(long, default_value_t = -12, allow_hyphen_values = true)]
  refine_delta: i8,
  /// Refinement frames per settle.
  #[arg(long, default_value_t = 2)]
  refine_frames: u32,
  /// Bitrate multiplier while refining (skipped for 2 s after adaptive
  /// bitrate cuts).
  #[arg(long, default_value_t = 2.0)]
  refine_boost: f32,
  /// Lossless tiles: this long after the screen stops changing, send exact
  /// pixels for what changed, for viewers that draw them. 0 = off.
  #[arg(long, default_value_t = 250)]
  lossless_ms: u32,
  /// Lossless tiles are sent at up to this multiple of the video bitrate
  /// (less while they get lost: they back off on their own loss).
  #[arg(long, default_value_t = 2.0)]
  lossless_rate: f32,
  /// Don't move lossless tiles with scrolled content (viewers that can);
  /// drop them as before.
  #[arg(long, env = "CONTINUUM_NO_TILE_MOVES")]
  no_tile_moves: bool,
  /// Don't compare frames on the GPU to find what changed (Linux, CUDA
  /// capture); trust the compositor's damage, checked on the CPU as
  /// --lossless-diff says.
  #[arg(long, env = "CONTINUUM_NO_GPU_DETECT")]
  no_gpu_detect: bool,
  /// Damage covering more than this fraction of the frame is checked
  /// against the pixels before it drops lossless tiles (KWin's blur damages
  /// whole windows). Costs a copy of the frame off the GPU per such frame;
  /// 2 = never (only frames without damage info are checked).
  #[arg(long, env = "CONTINUUM_LOSSLESS_DIFF", default_value_t = 0.25)]
  lossless_diff: f32,
  /// Use FFmpeg's NVENC wrapper instead of driving NVENC directly (no
  /// per-slice sending).
  #[arg(long)]
  no_direct_nvenc: bool,
  /// Encode HEVC 4:4:4 (full-resolution chroma: sharp colored text and
  /// subpixel-rendered fonts) on direct NVENC. Needs a bit more bitrate.
  #[arg(long)]
  yuv444: bool,
  /// Don't create a virtual display sized to the viewer's window (KDE:
  /// a KWin virtual output; needs `--install-desktop-file` once).
  #[arg(long)]
  no_virtual_display: bool,
  /// Press Enter on the host (KWin fake input), e.g. to accept a dialog
  /// while the monitors are off, then exit.
  #[arg(long)]
  press_enter: bool,
  /// Install the .desktop file that lets KWin grant this binary the
  /// virtual-display and pointer protocols, then exit.
  #[arg(long)]
  install_desktop_file: bool,
  /// Install and start a systemd user service running this binary with the
  /// other flags given here, started with the graphical session and
  /// restarted if it exits. Then exit.
  #[arg(long)]
  install_service: bool,
  /// Don't stream the host's audio output.
  #[arg(long)]
  no_audio: bool,
  /// Leave windows where they are when streaming the virtual display
  /// (default: move them onto it while streaming, and back afterwards).
  #[arg(long)]
  no_move_windows: bool,
  /// Leave variable refresh rate alone (default: off on a physical monitor
  /// while it's streamed, for an even capture cadence; restored afterwards).
  #[arg(long)]
  keep_vrr: bool,
  /// Inject input through the portal's D-Bus calls instead of libei.
  #[arg(long)]
  no_libei: bool,
  /// Don't sync the clipboard with the viewer.
  #[arg(long)]
  no_clipboard: bool,
  /// Opus bitrate for host audio.
  #[arg(long, default_value_t = 128)]
  audio_kbps: u32,
  /// macOS: capture in 4:2:0 instead of BGRA. Cheaper to encode (no
  /// conversion pass: ~1.5 ms less per frame at 2560×1664), but there are
  /// no exact pixels for lossless tiles.
  #[arg(long)]
  capture_yuv: bool,
  /// macOS: VideoToolbox's low-latency rate control (each frame held to its
  /// share of the bitrate; measured 3–4 ms slower per frame on an M5).
  #[arg(long)]
  vt_low_latency: bool,
  /// Name advertised on the LAN.
  #[arg(long)]
  name: Option<String>
}

fn default_source() -> SourceKind {
  if cfg!(target_os = "linux") {
    SourceKind::Portal
  } else if cfg!(target_os = "macos") {
    SourceKind::Screen
  } else {
    SourceKind::Testpattern
  }
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
  let (w, h) = s.split_once('x').ok_or("expected WxH")?;
  let w: u32 = w.parse().map_err(|_| "bad width")?;
  let h: u32 = h.parse().map_err(|_| "bad height")?;
  if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
    return Err("width and height must be even and non-zero".into());
  }
  Ok((w, h))
}

/// Will GPU frames go to the direct NVENC encoder (which can invalidate
/// reference frames)?
fn direct_nvenc(args: &Args) -> bool {
  cfg!(target_os = "linux") &&
    matches!(args.source, SourceKind::Portal) &&
    std::path::Path::new("/proc/driver/nvidia/version").exists() &&
    !args.no_zero_copy &&
    !args.no_direct_nvenc &&
    args
      .encoder
      .as_deref()
      .is_none_or(|e| e.ends_with("_nvenc"))
}

/// Will capture frames go to VideoToolbox directly (macOS screen capture
/// without an FFmpeg encoder named)? It has no intra refresh, so HEVC.
fn direct_videotoolbox(args: &Args) -> bool {
  cfg!(target_os = "macos") && matches!(args.source, SourceKind::Screen) && args.encoder.is_none()
}

/// Codec and loss recovery. Intra refresh only helps if the viewer's decoder
/// conceals missing references: VideoToolbox does for H.264 but rejects
/// every HEVC frame after a loss, so HEVC needs reference invalidation (or
/// keyframes).
fn codec_and_recovery(args: &Args) -> (Codec, Option<u32>, bool) {
  let direct = direct_nvenc(args);
  let codec = match args.codec {
    CodecArg::Auto if direct || direct_videotoolbox(args) => Codec::Hevc,
    c => c.into()
  };
  let recovery = match args.recovery {
    Recovery::Auto if direct && codec != Codec::Av1 => {
      if codec == Codec::Hevc {
        Recovery::Invalidate
      } else {
        Recovery::Refresh
      }
    }
    Recovery::Auto if codec == Codec::H264 => Recovery::Refresh,
    Recovery::Auto => Recovery::Keyframe,
    r => r
  };
  match recovery {
    Recovery::Invalidate if !direct => {
      log::info!("reference invalidation needs direct NVENC; using keyframe recovery");
      (codec, None, false)
    }
    Recovery::Invalidate => (codec, None, true),
    Recovery::Refresh if codec != Codec::H264 => {
      log::info!(
        "intra-refresh recovery needs H.264 (macOS can't decode past a lost HEVC frame); using \
         keyframe recovery"
      );
      (codec, None, false)
    }
    Recovery::Refresh => (codec, Some(args.refresh_period.max(2)), false),
    _ => (codec, None, false)
  }
}

pub fn config_dir() -> PathBuf {
  dirs::config_dir()
    .unwrap_or_else(|| PathBuf::from("."))
    .join("continuum")
}

/// Write `~/.config/systemd/user/continuum-host.service` for this binary
/// (with the flags passed alongside `--install-service`) and enable it.
#[cfg(target_os = "linux")]
fn install_service() -> Result<()> {
  let exe = std::env::current_exe()?.canonicalize()?;
  let flags: Vec<String> = std::env::args()
    .skip(1)
    .filter(|a| a != "--install-service")
    .map(|a| {
      if a.contains(char::is_whitespace) {
        format!("\"{a}\"")
      } else {
        a
      }
    })
    .collect();
  let dir = dirs::config_dir()
    .context("no config directory")?
    .join("systemd/user");
  std::fs::create_dir_all(&dir)?;
  let path = dir.join("continuum-host.service");
  let unit = [
    "[Unit]".to_string(),
    "Description=Continuum remote desktop host".into(),
    "# Needs the Wayland session (portal, PipeWire, KWin).".into(),
    "PartOf=graphical-session.target".into(),
    // plasma-workspace.target: KWin and the KDE portal are up (ignored
    // elsewhere).
    "After=graphical-session.target plasma-workspace.target".into(),
    String::new(),
    "[Service]".into(),
    format!("ExecStart={} {}", exe.display(), flags.join(" ")),
    "Restart=on-failure".into(),
    "RestartSec=3".into(),
    String::new(),
    "[Install]".into(),
    "WantedBy=graphical-session.target".into(),
    String::new()
  ];
  std::fs::write(&path, unit.join("\n"))?;
  let run = |args: &[&str]| {
    let ok = std::process::Command::new("systemctl")
      .arg("--user")
      .args(args)
      .status()
      .is_ok_and(|s| s.success());
    if !ok {
      log::warn!("systemctl --user {} failed", args.join(" "));
    }
  };
  run(&["daemon-reload"]);
  run(&["enable", "--now", "continuum-host.service"]);
  println!(
    "installed {}\nLogs: journalctl --user -u continuum-host -f",
    path.display()
  );
  Ok(())
}

fn main() {
  // A panicked thread (net, input, audio, clipboard) would leave a host
  // that advertises but can't serve: exit, and let the supervisor restart.
  shutdown::install_panic_hook();
  if let Err(e) = run() {
    // One line with the causes ("binding UDP socket: Address already in
    // use"): the Mac app shows this line as the reason the host stopped.
    eprintln!("Error: {e:#}");
    shutdown::exit(1);
  }
  shutdown::exit(0);
}

fn run() -> Result<()> {
  env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
  shutdown::install();
  shutdown::exit_with_parent();
  let args = Args::parse();
  if args.install_service {
    #[cfg(target_os = "linux")]
    {
      install_service()?;
      return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("--install-service is for Linux (systemd)");
  }
  if args.press_enter {
    #[cfg(target_os = "linux")]
    {
      linux::kwin::press_enter()?;
      println!("pressed Enter");
      return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("--press-enter is for KDE Plasma on Linux");
  }
  if args.install_desktop_file {
    #[cfg(target_os = "linux")]
    {
      let path = linux::kwin::install_desktop_file()?;
      println!(
        "installed {}\nRestart continuum-host; KWin will now allow it to create a virtual display.",
        path.display()
      );
      return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("--install-desktop-file is only for KDE Plasma on Linux");
  }

  let identity =
    Identity::load_or_create(&config_dir().join("host.key")).context("loading host identity")?;
  log::info!("host fingerprint {}", identity.fingerprint());

  let trust = trust::TrustStore::load(config_dir().join("viewers"), args.pair, args.trust_any)?;

  let (source, input_sink): (capture::Source, Box<dyn input::InputSink>) = match args.source {
    SourceKind::Testpattern => (
      capture::testpattern::start(
        args.size.0,
        args.size.1,
        // CONTINUUM_TESTPATTERN_FPS: draw at a different rate than the
        // encode cap (e.g. 60 vs 144), as a real 60 Hz display does.
        std::env::var("CONTINUUM_TESTPATTERN_FPS")
          .ok()
          .and_then(|v| v.parse().ok())
          .unwrap_or(args.fps),
        (!args.no_audio).then_some(args.audio_kbps.clamp(16, 510) as i32 * 1000)
      ),
      Box::new(input::LogSink::default())
    ),
    #[cfg(target_os = "linux")]
    SourceKind::Portal => {
      // Zero-copy feeds CUDA frames, so it only applies when NVENC encodes.
      let nvenc_ok = args
        .encoder
        .as_deref()
        .is_none_or(|e| e.ends_with("_nvenc"));
      let nvidia = std::path::Path::new("/proc/driver/nvidia/version").exists();
      linux::portal::start(
        args.fps,
        !args.no_zero_copy && nvenc_ok && nvidia,
        !args.no_virtual_display,
        (!args.no_audio).then_some(args.audio_kbps.clamp(16, 510) as i32 * 1000),
        !args.no_clipboard,
        !args.no_move_windows,
        !args.no_libei,
        !args.keep_vrr
      )?
    }
    #[cfg(not(target_os = "linux"))]
    SourceKind::Portal => anyhow::bail!("the portal source is only available on Linux"),
    #[cfg(target_os = "macos")]
    SourceKind::Screen => macos::start(
      args.fps,
      args.capture_yuv,
      (!args.no_audio).then_some(args.audio_kbps.clamp(16, 510) as i32 * 1000),
      !args.no_clipboard
    )?,
    #[cfg(not(target_os = "macos"))]
    SourceKind::Screen => anyhow::bail!("the screen source is only available on macOS")
  };

  let bitrate = args.bitrate_mbps as u64 * 1_000_000;
  let (codec, refresh_period, invalidation) = codec_and_recovery(&args);
  let encoder_cfg = encode::EncoderConfig {
    codec,
    encoder: args.encoder.clone(),
    fps: args.fps,
    bitrate,
    vaapi_device: args.vaapi_device.clone(),
    refresh_period,
    invalidation,
    yuv444: {
      if args.yuv444 && codec != Codec::Hevc {
        log::warn!("--yuv444 needs HEVC; ignoring");
      }
      args.yuv444 && codec == Codec::Hevc
    },
    slices: args.slices.clamp(1, 32),
    direct_nvenc: !args.no_direct_nvenc,
    nvenc_preset: args.nvenc_preset,
    min_qp: args.min_qp,
    aq_spatial: args.aq != Aq::Off,
    aq_temporal: args.aq == Aq::Temporal,
    region_qp: args.damage_qp.0.is_some() || args.refine_ms > 0,
    vt_low_latency: args.vt_low_latency
  };
  let server_cfg = server::ServerConfig {
    bind: args.bind,
    max_datagram: args.mtu,
    parity_ratio: args.fec,
    idle_tail: std::time::Duration::from_millis(args.idle_tail_ms as u64),
    pace_bps: args
      .pace_mbps
      .map(|m| m as u64 * 1_000_000)
      .unwrap_or((bitrate * 4).max(200_000_000)),
    damage_qp: args.damage_qp.0,
    refine: (args.refine_ms > 0).then(|| server::Refine {
      after: std::time::Duration::from_millis(args.refine_ms as u64),
      frames: args.refine_frames.max(1),
      delta: args.refine_delta,
      boost: args.refine_boost.clamp(1.0, 4.0)
    }),
    lossless: (args.lossless_ms > 0).then(|| server::LosslessConfig {
      after: std::time::Duration::from_millis(args.lossless_ms as u64),
      rate_factor: args.lossless_rate.clamp(0.1, 20.0),
      diff_coverage: args.lossless_diff,
      moves: !args.no_tile_moves
    }),
    gpu_detect: !args.no_gpu_detect,
    abr: match args.abr {
      AbrArg::Sensitive => Some(continuum_core::abr::Sensitivity::Sensitive),
      AbrArg::Relaxed => Some(continuum_core::abr::Sensitivity::Relaxed),
      AbrArg::Off => None
    }
  };

  let _mdns = if args.no_mdns {
    None
  } else {
    let name = args.name.clone().unwrap_or_else(discovery::default_name);
    discovery::advertise(&name, args.bind.port(), &identity.fingerprint())
      .map_err(|e| log::warn!("mDNS advertisement failed: {e:#}"))
      .ok()
  };

  server::run(
    server_cfg,
    encoder_cfg,
    Arc::new(identity),
    trust,
    source,
    input_sink
  )
}

/// `--damage-qp`: "off" or "CHANGED,UNCHANGED" QP offsets.
#[derive(Clone, Copy, Debug)]
struct DamageQp(Option<(i8, i8)>);

fn parse_damage_qp(s: &str) -> Result<DamageQp, String> {
  if s == "off" {
    return Ok(DamageQp(None));
  }
  let (a, b) = s
    .split_once(',')
    .ok_or("expected \"off\" or \"CHANGED,UNCHANGED\", e.g. \"-4,4\"")?;
  let q = |v: &str| -> Result<i8, String> {
    let v: i8 = v.trim().parse().map_err(|e| format!("{v}: {e}"))?;
    if !(-51..=51).contains(&v) {
      return Err(format!("{v}: QP offsets are -51..51"));
    }
    Ok(v)
  };
  Ok(DamageQp(Some((q(a)?, q(b)?))))
}
