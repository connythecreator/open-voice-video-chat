//! Capture a webcam, the screen or a synthetic source through the video
//! pipeline.
//!
//! With `--camera 0` on a Linux build made with `--features v4l2`, the probe
//! opens the camera, converts each frame to I420, encodes it and reports the
//! packet count, checksum, timing and optionally a PPM preview and an IVF file.
//! With `--screen` it uses the Wayland portal on a Wayland session and the
//! FFmpeg grabber on X11 or Windows. The default encoder is `auto`: FFmpeg (out
//! of line, `libsvtav1`) when the binary is available, otherwise the pure-Rust
//! rav1e encoder. Without a camera or a screen it runs the synthetic source.

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Parser;
use ovvc_video::source::SyntheticSource;
use ovvc_video::{
    FfmpegScreenSource, PassthroughEncoder, ScreenSettings, VideoEncoder, VideoFrame,
    VideoPipeline, VideoSource, open_screen,
};

#[derive(Debug, Clone, Parser)]
#[command(
    name = "ovvc-video-probe",
    about = "Capture a webcam or synthetic source through the video pipeline"
)]
struct Args {
    /// Camera index, for example 0 for /dev/video0.
    #[arg(long)]
    camera: Option<usize>,

    /// Camera device path, for example /dev/video0.
    #[arg(long)]
    device: Option<PathBuf>,

    /// Capture the screen instead of the camera or a synthetic source.
    #[arg(long)]
    screen: bool,

    /// Screen capture width after scaling.
    #[arg(long, default_value_t = 1920)]
    screen_width: u32,

    /// Screen capture height after scaling.
    #[arg(long, default_value_t = 1080)]
    screen_height: u32,

    /// Screen capture frame rate.
    #[arg(long, default_value_t = 15)]
    screen_fps: u32,

    /// Force the FFmpeg X11 or Windows grabber instead of the Wayland portal.
    #[arg(long)]
    screen_ffmpeg: bool,

    /// Encoded packets to collect.
    #[arg(long, default_value_t = 30)]
    frames: u64,

    #[arg(long, default_value_t = 640)]
    width: u32,

    #[arg(long, default_value_t = 480)]
    height: u32,

    /// Encoder: `auto` (FFmpeg, then rav1e), `ffmpeg`, `av1` (pure Rust rav1e)
    /// or `raw` (I420 passthrough).
    #[arg(long, default_value = "auto")]
    encoder: String,

    /// AV1 target bitrate in kilobits per second, for the rav1e encoder.
    #[arg(long, default_value_t = 800)]
    bitrate: u32,

    /// rav1e speed preset, 0 slowest to 10 fastest.
    #[arg(long, default_value_t = 10)]
    speed: u8,

    /// FFmpeg executable to run.
    #[arg(long, default_value = "ffmpeg")]
    ffmpeg: String,

    /// FFmpeg AV1 encoder name.
    #[arg(long, default_value = "libsvtav1")]
    ffmpeg_codec: String,

    /// FFmpeg encoder preset.
    #[arg(long, default_value = "10")]
    ffmpeg_preset: String,

    /// Constant quality for the libavcodec encoders.
    #[arg(long, default_value_t = 35)]
    crf: u32,

    /// Frames that may wait for the FFmpeg worker before new frames are dropped.
    #[arg(long, default_value_t = 2)]
    queue_depth: usize,

    /// Maximum frames between keyframes.
    #[arg(long, default_value_t = 60)]
    keyframe_interval: u64,

    /// Extra FFmpeg arguments for a hardware encoder, repeated per argument.
    #[arg(long = "ffmpeg-extra")]
    ffmpeg_extra: Vec<String>,

    /// Write the latest frame to this PPM file.
    #[arg(long)]
    ppm: Option<PathBuf>,

    /// Write the encoded packets to this IVF file for a decoder.
    #[arg(long)]
    ivf: Option<PathBuf>,

    /// List the camera's formats and exit.
    #[arg(long)]
    list: bool,
}

fn main() {
    match run(Args::parse()) {
        Ok(()) => {}
        Err(error) => {
            eprintln!("ovvc-video-probe: {error}");
            std::process::exit(2);
        }
    }
}

fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    if args.list {
        return list_formats(&args);
    }
    let source = open_capture_source(&args)?;
    let info = *source.info();
    let (encoder, detail) = build_encoder(&args, &info)?;
    if let Some(detail) = &detail {
        println!("encoder_detail={detail}");
    }
    let codec = encoder.codec();
    let backend = encoder.backend();
    let mut pipeline =
        VideoPipeline::new(source, encoder).with_keyframe_interval(args.keyframe_interval);
    let synthetic = !args.screen && args.camera.is_none() && args.device.is_none();
    let pace = Duration::from_secs_f64(1.0 / info.frame_rate().max(1.0));
    let started = Instant::now();
    let mut checksum = 0xcbf29ce484222325u64;
    let mut captured = 0u64;
    let mut keyframes = 0u64;
    let mut encoded: Vec<Vec<u8>> = Vec::new();
    while captured < args.frames {
        let Some(packet) = pipeline.next_packet()? else {
            break;
        };
        for byte in &packet.payload {
            checksum ^= u64::from(*byte);
            checksum = checksum.wrapping_mul(0x100000001b3);
        }
        if packet.keyframe {
            keyframes += 1;
        }
        if args.ivf.is_some() {
            encoded.push(packet.payload.clone());
        }
        captured += 1;
        if synthetic {
            std::thread::sleep(pace);
        }
    }
    let elapsed_ms = started.elapsed().as_millis();
    let stats = pipeline.encoder().stats();
    if let Some(path) = &args.ivf {
        let fourcc = if codec == "av1" { "AV01" } else { "I420" };
        write_ivf(
            path,
            fourcc,
            info.width,
            info.height,
            info.frame_rate_num,
            info.frame_rate_den,
            &encoded,
        )?;
    }
    if let (Some(path), Some(frame)) = (&args.ppm, pipeline.last_frame()) {
        write_ppm(path, frame)?;
    }
    println!(
        "source={:?} width={} height={} format={:?} packets={captured} codec={codec} \
         backend={backend} keyframes={keyframes} checksum={checksum:016x} elapsed_ms={elapsed_ms} \
         submitted={} encoded={} dropped={} latency_ms={}/{}",
        info.kind,
        info.width,
        info.height,
        info.format,
        stats.submitted,
        stats.encoded,
        stats.dropped,
        stats.last_latency_ms,
        stats.max_latency_ms,
    );
    Ok(())
}

/// The chosen encoder and, for `auto`, a note on why it was chosen.
type BuiltEncoder = (Box<dyn VideoEncoder>, Option<String>);

fn build_encoder(
    args: &Args,
    info: &ovvc_video::SourceInfo,
) -> Result<BuiltEncoder, Box<dyn std::error::Error>> {
    match args.encoder.as_str() {
        "raw" => Ok((Box::new(PassthroughEncoder), None)),
        "av1" | "rav1e" => {
            #[cfg(feature = "av1")]
            {
                let bitrate_bps = args.bitrate.saturating_mul(1000).min(i32::MAX as u32) as i32;
                let encoder = ovvc_video::Rav1eEncoder::new(ovvc_video::Rav1eSettings {
                    bitrate_bps,
                    speed: args.speed,
                    keyframe_interval: args.keyframe_interval,
                    frame_rate_num: info.frame_rate_num,
                    frame_rate_den: info.frame_rate_den,
                });
                Ok((Box::new(encoder), None))
            }
            #[cfg(not(feature = "av1"))]
            {
                let _ = info;
                Err(
                    "this build has no pure-Rust AV1 encoder; rebuild with the av1 feature or \
                     use --encoder raw"
                        .to_string()
                        .into(),
                )
            }
        }
        "ffmpeg" => {
            #[cfg(feature = "ffmpeg")]
            {
                let settings = ffmpeg_settings(args);
                let encoder = ovvc_video::FfmpegEncoder::new(info, settings)?;
                Ok((Box::new(encoder), None))
            }
            #[cfg(not(feature = "ffmpeg"))]
            {
                let _ = info;
                Err(
                    "this build has no FFmpeg encoder; rebuild with the ffmpeg feature"
                        .to_string()
                        .into(),
                )
            }
        }
        "auto" => {
            #[cfg(feature = "ffmpeg")]
            {
                let selected = ovvc_video::AutoEncoder::select(info, &ffmpeg_settings(args))?;
                let detail = selected.detail().to_string();
                Ok((Box::new(selected), Some(detail)))
            }
            #[cfg(not(feature = "ffmpeg"))]
            {
                let (encoder, _) = build_encoder(
                    &Args {
                        encoder: "av1".to_string(),
                        ..args.clone()
                    },
                    info,
                )?;
                Ok((encoder, Some("without the ffmpeg feature".to_string())))
            }
        }
        other => {
            Err(format!("unsupported encoder {other:?}; expected auto, ffmpeg, av1 or raw").into())
        }
    }
}

#[cfg(feature = "ffmpeg")]
fn ffmpeg_settings(args: &Args) -> ovvc_video::FfmpegSettings {
    ovvc_video::FfmpegSettings {
        binary: args.ffmpeg.clone(),
        codec: args.ffmpeg_codec.clone(),
        preset: args.ffmpeg_preset.clone(),
        crf: args.crf,
        bitrate_kbps: 0,
        keyframe_interval: args.keyframe_interval,
        queue_depth: args.queue_depth,
        extra_args: args.ffmpeg_extra.clone(),
    }
}

#[cfg(all(target_os = "linux", feature = "v4l2"))]
fn list_formats(args: &Args) -> Result<(), Box<dyn std::error::Error>> {
    use v4l::video::Capture;
    let device = match (&args.device, args.camera) {
        (Some(path), _) => v4l::Device::with_path(path)?,
        (None, Some(index)) => v4l::Device::new(index)?,
        (None, None) => v4l::Device::new(0)?,
    };
    let caps = device.query_caps()?;
    println!("card={} driver={}", caps.card, caps.driver);
    let current = device.format()?;
    println!(
        "current {}x{} {}",
        current.width,
        current.height,
        String::from_utf8_lossy(&current.fourcc.repr)
    );
    for format in device.enum_formats()? {
        println!(
            "format {} {}",
            String::from_utf8_lossy(&format.fourcc.repr),
            format.description
        );
    }
    Ok(())
}

#[cfg(windows)]
fn list_formats(_args: &Args) -> Result<(), Box<dyn std::error::Error>> {
    for (index, name) in ovvc_video::media_foundation::list_cameras()?
        .into_iter()
        .enumerate()
    {
        println!("camera {index} {name}");
    }
    Ok(())
}

#[cfg(all(not(windows), not(all(target_os = "linux", feature = "v4l2"))))]
fn list_formats(_args: &Args) -> Result<(), Box<dyn std::error::Error>> {
    Err(
        "this build has no camera backend; rebuild with --features v4l2"
            .to_string()
            .into(),
    )
}

fn open_capture_source(args: &Args) -> Result<Box<dyn VideoSource>, Box<dyn std::error::Error>> {
    if args.screen {
        let settings = ScreenSettings {
            width: args.screen_width,
            height: args.screen_height,
            frame_rate_num: args.screen_fps,
            frame_rate_den: 1,
            cursor: true,
            multiple: false,
        };
        if args.screen_ffmpeg {
            return Ok(Box::new(FfmpegScreenSource::open(&settings)?));
        }
        return Ok(open_screen(&settings)?);
    }
    open_source(args)
}

fn open_source(args: &Args) -> Result<Box<dyn VideoSource>, Box<dyn std::error::Error>> {
    #[cfg(all(target_os = "linux", feature = "v4l2"))]
    {
        if let Some(path) = &args.device {
            return Ok(Box::new(ovvc_video::V4l2Camera::open_path(path)?));
        }
        if let Some(index) = args.camera {
            return Ok(Box::new(ovvc_video::V4l2Camera::open(index)?));
        }
    }
    #[cfg(windows)]
    {
        if let Some(index) = args.camera {
            return Ok(Box::new(ovvc_video::MediaFoundationCamera::open(index)?));
        }
        if args.device.is_some() {
            return Err("--device is the V4L2 path; use --camera on Windows"
                .to_string()
                .into());
        }
    }
    #[cfg(all(not(windows), not(all(target_os = "linux", feature = "v4l2"))))]
    {
        if args.camera.is_some() || args.device.is_some() {
            return Err(
                "this build has no camera backend; rebuild with --features v4l2 on Linux"
                    .to_string()
                    .into(),
            );
        }
    }
    Ok(Box::new(SyntheticSource::camera(args.width, args.height)))
}

fn write_ivf(
    path: &PathBuf,
    fourcc: &str,
    width: u32,
    height: u32,
    rate_num: u32,
    rate_den: u32,
    packets: &[Vec<u8>],
) -> std::io::Result<()> {
    let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
    file.write_all(b"DKIF")?;
    file.write_all(&0u16.to_le_bytes())?;
    file.write_all(&32u16.to_le_bytes())?;
    file.write_all(fourcc.as_bytes())?;
    file.write_all(&(width as u16).to_le_bytes())?;
    file.write_all(&(height as u16).to_le_bytes())?;
    // IVF's rate is the timebase denominator and its scale is the numerator,
    // so 30 fps is rate 30, scale 1.
    file.write_all(&rate_num.to_le_bytes())?;
    file.write_all(&rate_den.to_le_bytes())?;
    file.write_all(&(packets.len() as u32).to_le_bytes())?;
    file.write_all(&0u32.to_le_bytes())?;
    for (index, packet) in packets.iter().enumerate() {
        file.write_all(&(packet.len() as u32).to_le_bytes())?;
        file.write_all(&(index as u64).to_le_bytes())?;
        file.write_all(packet)?;
    }
    file.flush()
}

fn write_ppm(path: &PathBuf, frame: &VideoFrame) -> std::io::Result<()> {
    let width = frame.width as usize;
    let height = frame.height as usize;
    let luma = &frame.data[..width * height];
    let chroma = width * height / 4;
    let u = &frame.data[width * height..width * height + chroma];
    let v = &frame.data[width * height + chroma..width * height + 2 * chroma];
    let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
    write!(file, "P6\n{width} {height}\n255\n")?;
    let mut rgb = Vec::with_capacity(width * height * 3);
    for row in 0..height {
        for column in 0..width {
            let y = f32::from(luma[row * width + column]);
            let u = f32::from(u[(row / 2) * (width / 2) + column / 2]) - 128.0;
            let v = f32::from(v[(row / 2) * (width / 2) + column / 2]) - 128.0;
            let red = (y + 1.402 * v).clamp(0.0, 255.0) as u8;
            let green = (y - 0.344 * u - 0.714 * v).clamp(0.0, 255.0) as u8;
            let blue = (y + 1.772 * u).clamp(0.0, 255.0) as u8;
            rgb.extend_from_slice(&[red, green, blue]);
        }
    }
    file.write_all(&rgb)?;
    file.flush()
}
