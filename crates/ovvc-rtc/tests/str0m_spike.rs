//! Spike: prove the str0m sans-IO loop and the pure-Rust crypto provider.

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use str0m::change::{SdpAnswer, SdpOffer};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};

const MAX_PACKETS: usize = 10_000;

fn pump(rtc: &mut Rtc, socket: &UdpSocket, events: &mut Vec<Event>) {
    loop {
        match rtc.poll_output().expect("poll_output") {
            Output::Timeout(_) => break,
            Output::Transmit(transmit) => {
                socket
                    .send_to(&transmit.contents, transmit.destination)
                    .expect("send_to");
            }
            Output::Event(event) => events.push(event),
        }
    }

    let mut buf = [0u8; 2000];
    loop {
        match socket.recv_from(&mut buf) {
            Ok((n, source)) => {
                let destination = socket.local_addr().expect("local_addr");
                let input = Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination,
                        contents: buf[..n].try_into().expect("contents"),
                    },
                );
                rtc.handle_input(input).expect("handle_input");
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(err) => panic!("recv_from: {err}"),
        }
    }

    rtc.handle_input(Input::Timeout(Instant::now()))
        .expect("timeout input");
}

fn connect(a: &mut Rtc, b: &mut Rtc, a_sock: &UdpSocket, b_sock: &UdpSocket) {
    for _ in 0..MAX_PACKETS {
        pump(a, a_sock, &mut Vec::new());
        pump(b, b_sock, &mut Vec::new());
        if a.is_connected() && b.is_connected() {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("str0m peers did not connect");
}

#[test]
fn two_str0m_instances_carry_one_opus_payload_over_udp() {
    str0m::crypto::from_feature_flags().install_process_default();

    let a_sock = UdpSocket::bind("127.0.0.1:0").expect("bind a");
    let b_sock = UdpSocket::bind("127.0.0.1:0").expect("bind b");
    a_sock.set_nonblocking(true).expect("nonblocking a");
    b_sock.set_nonblocking(true).expect("nonblocking b");

    let a_addr = a_sock.local_addr().expect("addr a");
    let b_addr = b_sock.local_addr().expect("addr b");

    let mut a = Rtc::builder().build(Instant::now());
    let mut b = Rtc::builder().build(Instant::now());

    a.add_local_candidate(Candidate::host(a_addr, "udp").expect("candidate a"));
    b.add_local_candidate(Candidate::host(b_addr, "udp").expect("candidate b"));

    let mut change = a.sdp_api();
    let mid = change.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
    let (offer, pending) = change.apply().expect("offer");
    let offer = SdpOffer::from_sdp_string(&offer.to_sdp_string()).expect("parse offer");

    let answer = b.sdp_api().accept_offer(offer).expect("accept offer");
    let answer = SdpAnswer::from_sdp_string(&answer.to_sdp_string()).expect("parse answer");
    a.sdp_api()
        .accept_answer(pending, answer)
        .expect("accept answer");

    a.add_remote_candidate(Candidate::host(b_addr, "udp").expect("remote b"));
    b.add_remote_candidate(Candidate::host(a_addr, "udp").expect("remote a"));

    connect(&mut a, &mut b, &a_sock, &b_sock);

    let pt = a
        .writer(mid)
        .expect("writer")
        .payload_params()
        .find(|params| params.spec().codec == Codec::Opus)
        .expect("opus params")
        .pt();

    a.writer(mid)
        .expect("writer")
        .write(
            pt,
            Instant::now(),
            MediaTime::new(0, Frequency::FORTY_EIGHT_KHZ),
            b"opus-frame".to_vec(),
        )
        .expect("write");

    let mut received = None;
    for _ in 0..MAX_PACKETS {
        let mut events = Vec::new();
        pump(&mut b, &b_sock, &mut events);
        pump(&mut a, &a_sock, &mut Vec::new());
        for event in events {
            if let Event::MediaData(data) = event {
                received = Some(data.data.to_vec());
            }
        }
        if received.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    assert_eq!(received.as_deref(), Some(&b"opus-frame"[..]));
}
