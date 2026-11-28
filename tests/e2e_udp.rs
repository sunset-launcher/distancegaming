use distancegaming::audio::MockAudioCapturer;
use distancegaming::capture::mock::MockCapturer;
use distancegaming::client::ClientEngine;
use distancegaming::config::{ClientConfig, HostConfig, StreamSettings};
use distancegaming::host::HostEngine;
use distancegaming::input::keymap::KeyCode;
use distancegaming::input::MockInjector;
use distancegaming::protocol::{InputEvent, MouseButton};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn e2e_udp_video_audio_input_and_auth() {
    let injected_events = Arc::new(Mutex::new(Vec::new()));
    let host_cfg = HostConfig {
        bind_ip: "127.0.0.1".to_string(),
        port: 0,
        password: "test-gaming-password".to_string(),
        monitor_index: 0,
        use_mock_capture: true,
        settings: StreamSettings {
            max_width: 640,
            max_height: 360,
            fps: 60,
            bitrate_kbps: 4_000,
            audio_enabled: true,
            fec_group_size: 4,
        },
    };

    let host = HostEngine::start_custom(
        host_cfg,
        Box::new(MockCapturer::new(640, 360)),
        Box::new(MockInjector::new(Arc::clone(&injected_events))),
        Some(Box::new(MockAudioCapturer::new())),
    )
    .expect("host start");

    let addr = host.local_addr().to_string();

    // 1. Wrong password must be rejected
    let bad_client = ClientEngine::connect_custom(
        ClientConfig {
            remote_addr: addr.clone(),
            password: "wrong-password".to_string(),
            settings: StreamSettings::default(),
            audio_playback: false,
        },
        None,
        None,
    );
    assert!(bad_client.is_err(), "wrong password must be rejected");

    // 2. Valid password connects and streams H.264 video + IMA-ADPCM audio + inputs
    let client = ClientEngine::connect_custom(
        ClientConfig {
            remote_addr: addr,
            password: "test-gaming-password".to_string(),
            settings: StreamSettings {
                max_width: 640,
                max_height: 360,
                fps: 60,
                bitrate_kbps: 4_000,
                audio_enabled: true,
                fec_group_size: 4,
            },
            audio_playback: true,
        },
        None,
        None,
    )
    .expect("valid client connect");

    client.send_input_batch(&[
        InputEvent::MouseAbsMove { x: 12345, y: 23456 },
        InputEvent::MouseRelMove { dx: 12, dy: -8 },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        },
        InputEvent::Key {
            key: KeyCode::W,
            pressed: true,
        },
    ]);

    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let st = client.stats();
        let ev_count = injected_events.lock().len();
        if st.decoded_frames >= 8 && st.audio_frames >= 5 && ev_count >= 4 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for E2E stream: decoded_frames={}, audio_frames={}, injected={}",
            st.decoded_frames,
            st.audio_frames,
            ev_count
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let final_stats = client.stats();
    assert!(final_stats.connected);
    assert!(final_stats.decoded_frames >= 8);
    assert!(final_stats.audio_frames >= 5);

    let frame = client
        .latest_frame_if_newer(0)
        .expect("decoded frame snapshot present");
    assert_eq!((frame.width, frame.height), (640, 360));
    assert_eq!(frame.image.pixels.len(), 640 * 360);

    let got_events = injected_events.lock().clone();
    assert!(got_events.contains(&InputEvent::MouseAbsMove { x: 12345, y: 23456 }));
    assert!(got_events.contains(&InputEvent::MouseRelMove { dx: 12, dy: -8 }));
    assert!(got_events.contains(&InputEvent::Key {
        key: KeyCode::W,
        pressed: true,
    }));

    client.disconnect();
    host.stop();
}

