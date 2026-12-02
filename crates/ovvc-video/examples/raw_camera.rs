//! Raw V4L2 streaming diagnostic: `cargo run --example raw_camera -- YUYV 640 480`.

#[cfg(all(target_os = "linux", feature = "v4l2"))]
fn main() {
    use std::time::Duration;
    use v4l::buffer::Type;
    use v4l::format::FourCC;
    use v4l::io::mmap::Stream;
    use v4l::io::traits::CaptureStream;
    use v4l::video::Capture;

    let mut args = std::env::args().skip(1);
    let fourcc = args.next().unwrap_or_else(|| "YUYV".to_string());
    let width: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(640);
    let height: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(480);
    let path = "/dev/video0";

    let device = v4l::Device::with_path(path).expect("open camera");
    let mut format = device.format().expect("read format");
    format.width = width;
    format.height = height;
    format.fourcc = FourCC::new(fourcc.as_bytes().try_into().expect("fourcc"));
    let actual = device.set_format(&format).expect("set format");
    println!(
        "requested {fourcc} {width}x{height}, actual {} {}x{} stride {}",
        String::from_utf8_lossy(&actual.fourcc.repr),
        actual.width,
        actual.height,
        actual.stride
    );

    let mode = args.next().unwrap_or_else(|| "mmap".to_string());
    if mode == "userptr" {
        let mut stream =
            v4l::io::userptr::Stream::with_buffers(&device, Type::VideoCapture, 4).expect("stream");
        for index in 0..3 {
            match stream.next() {
                Ok((buffer, metadata)) => println!(
                    "buffer {index}: {} bytes (bytesused {}), seq {}",
                    buffer.len(),
                    metadata.bytesused,
                    metadata.sequence
                ),
                Err(error) => {
                    println!("buffer {index} error: {error}");
                    break;
                }
            }
        }
        return;
    }
    let mut stream = Stream::with_buffers(&device, Type::VideoCapture, 4).expect("stream");
    stream.set_timeout(Duration::from_millis(500));
    for index in 0..3 {
        match stream.next() {
            Ok((buffer, metadata)) => println!(
                "buffer {index}: {} bytes (bytesused {}), seq {}",
                buffer.len(),
                metadata.bytesused,
                metadata.sequence
            ),
            Err(error) => {
                println!("buffer {index} error: {error}");
                break;
            }
        }
    }
}

#[cfg(not(all(target_os = "linux", feature = "v4l2")))]
fn main() {
    eprintln!("build with --features v4l2 on Linux");
}
