//! Capture a real webcam or a synthetic source through the video pipeline.
//!
//! With `--camera 0` on a Linux build made with `--features v4l2`, the probe
//! opens the camera, converts each frame to I420 and reports the frame count,
//! checksum and optionally a PPM preview. Without a camera it runs the
//! synthetic source on every platform.

use std::io::Write;
use std::path::PathBuf;

use clap::Parser;
use ovvc_video::source::SyntheticSource;
use ovvc_video::{PassthroughEncoder, VideoPacket, VideoPipeline, VideoSource};

#[derive(Debug, Parser)]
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

    /// Frames to capture.
    #[arg(long, default_value_t = 30)]
    frames: u64,

    #[arg(long, default_value_t = 640)]
    width: u32,

    #[arg(long, default_value_t = 480)]
    height: u32,

    /// Write the first frame to this PPM file.
    #[arg(long)]
    ppm: Option<PathBuf>,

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
    let source = open_source(&args)?;
    let info = *source.info();
    let mut pipeline = VideoPipeline::new(source, PassthroughEncoder);
    let mut checksum = 0xcbf29ce484222325u64;
    let mut first: Option<VideoPacket> = None;
    let mut captured = 0u64;
    for _ in 0..args.frames {
        let Some(packet) = pipeline.next_packet()? else {
            break;
        };
        for byte in &packet.payload {
            checksum ^= u64::from(*byte);
            checksum = checksum.wrapping_mul(0x100000001b3);
        }
        captured += 1;
        if first.is_none() {
            first = Some(packet);
        }
    }
    if let (Some(path), Some(packet)) = (&args.ppm, &first) {
        write_ppm(path, packet)?;
    }
    println!(
        "source={:?} width={} height={} format={:?} frames={captured} codec=raw checksum={checksum:016x}",
        info.kind, info.width, info.height, info.format,
    );
    Ok(())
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

#[cfg(not(all(target_os = "linux", feature = "v4l2")))]
fn list_formats(_args: &Args) -> Result<(), Box<dyn std::error::Error>> {
    Err(
        "this build has no camera backend; rebuild with --features v4l2"
            .to_string()
            .into(),
    )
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
    #[cfg(not(all(target_os = "linux", feature = "v4l2")))]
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

fn write_ppm(path: &PathBuf, packet: &VideoPacket) -> std::io::Result<()> {
    let width = packet.width as usize;
    let height = packet.height as usize;
    let luma = &packet.payload[..width * height];
    let chroma = width * height / 4;
    let u = &packet.payload[width * height..width * height + chroma];
    let v = &packet.payload[width * height + chroma..width * height + 2 * chroma];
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
