//! End-to-end loopback Named Pipe (Windows) / Unix socket (non-Windows)
//! integration tests for `nova_player::ipc_server`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nova_engine::ipc::{IpcCommand, IpcRequest, IpcResponse, IpcValue};
use nova_player::ipc_server::{IpcClient, IpcServer};

static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(1);

fn unique_test_endpoint(label: &str) -> String {
    let seq = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let id = format!("{label}-{}-{seq}-{nanos}", std::process::id());
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\nova-player-test-{id}")
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir()
            .join(format!("nova-player-test-{id}.sock"))
            .to_string_lossy()
            .into_owned()
    }
}

#[derive(Default)]
struct FakePlayerState {
    paused: bool,
    volume: i64,
    position: f64,
    renderer: String,
    scaler: String,
}

#[test]
fn loopback_ipc_get_set_seek_cycle_renderer_and_clean_shutdown() {
    let endpoint = unique_test_endpoint("loopback");
    let state = Arc::new(Mutex::new(FakePlayerState {
        paused: false,
        volume: 100,
        position: 30.0,
        renderer: "wgpu-hdr".into(),
        scaler: "ewa-lanczos".into(),
    }));
    let handler_state = Arc::clone(&state);

    let server = IpcServer::start(&endpoint, move |req| {
        let mut st = handler_state.lock().unwrap();
        match req.command {
            IpcCommand::GetProperty { name } => match name.as_str() {
                "pause" => IpcResponse::ok(req.request_id, IpcValue::Bool(st.paused)),
                "volume" => IpcResponse::ok(req.request_id, IpcValue::Int(st.volume)),
                "time-pos" => IpcResponse::ok(req.request_id, IpcValue::Float(st.position)),
                "renderer" => {
                    IpcResponse::ok(req.request_id, IpcValue::String(st.renderer.clone()))
                }
                _ => IpcResponse::err(req.request_id, format!("unknown property: {name}")),
            },
            IpcCommand::SetProperty { name, value } => match (name.as_str(), value) {
                ("pause", IpcValue::Bool(b)) => {
                    st.paused = b;
                    IpcResponse::ok_empty(req.request_id)
                }
                ("volume", IpcValue::Int(v)) => {
                    st.volume = v.clamp(0, 150);
                    IpcResponse::ok_empty(req.request_id)
                }
                _ => IpcResponse::err(req.request_id, "invalid property or value"),
            },
            IpcCommand::Seek { seconds, relative } => {
                st.position = if relative {
                    (st.position + seconds).max(0.0)
                } else {
                    seconds.max(0.0)
                };
                IpcResponse::ok(req.request_id, IpcValue::Float(st.position))
            }
            IpcCommand::CycleRenderer { target } => {
                st.renderer = target.unwrap_or_else(|| {
                    if st.renderer == "wgpu-hdr" {
                        "wgpu-fast".into()
                    } else {
                        "wgpu-hdr".into()
                    }
                });
                IpcResponse::ok(req.request_id, IpcValue::String(st.renderer.clone()))
            }
            IpcCommand::CycleScaler { target } => {
                st.scaler = target.unwrap_or_else(|| "bilinear".into());
                IpcResponse::ok(req.request_id, IpcValue::String(st.scaler.clone()))
            }
            _ => IpcResponse::ok_empty(req.request_id),
        }
    })
    .expect("start IPC server");

    let mut client = IpcClient::connect(&endpoint).expect("connect IPC client");

    // 1. get_property
    let resp = client
        .send_request(&IpcRequest::new(
            IpcCommand::GetProperty {
                name: "volume".into(),
            },
            Some(1),
        ))
        .expect("get_property volume");
    assert!(resp.is_ok());
    assert_eq!(resp.request_id, Some(1));
    assert_eq!(resp.data, Some(IpcValue::Int(100)));

    // 2. set_property
    let resp = client
        .send_request(&IpcRequest::new(
            IpcCommand::SetProperty {
                name: "volume".into(),
                value: IpcValue::Int(72),
            },
            Some(2),
        ))
        .expect("set_property volume");
    assert!(resp.is_ok());
    assert_eq!(resp.request_id, Some(2));

    let verify_vol = client
        .send_request(&IpcRequest::new(
            IpcCommand::GetProperty {
                name: "volume".into(),
            },
            Some(3),
        ))
        .expect("verify volume");
    assert_eq!(verify_vol.data, Some(IpcValue::Int(72)));

    // 3. seek (relative + absolute via raw MPV JSON line)
    let raw_seek = client
        .send_raw_line(r#"{"command":["seek",15.5,"relative"],"request_id":4}"#)
        .expect("raw seek");
    let seek_resp = IpcResponse::parse_line(&raw_seek).expect("parse seek response");
    assert!(seek_resp.is_ok());
    assert_eq!(seek_resp.request_id, Some(4));
    assert_eq!(seek_resp.data, Some(IpcValue::Float(45.5)));

    // 4. cycle-renderer
    let raw_cycle = client
        .send_raw_line(r#"{"command":["cycle-renderer"],"request_id":5}"#)
        .expect("raw cycle-renderer");
    let cycle_resp = IpcResponse::parse_line(&raw_cycle).expect("parse cycle-renderer response");
    assert!(cycle_resp.is_ok());
    assert_eq!(cycle_resp.request_id, Some(5));
    assert_eq!(cycle_resp.data, Some(IpcValue::String("wgpu-fast".into())));

    // 5. malformed JSON returns safe error without killing connection
    let raw_err = client
        .send_raw_line(r#"{"command":["https://user:secret@example.com/private.m3u8"]}"#)
        .expect("malformed/unknown command");
    assert!(!raw_err.contains("secret"));
    assert!(!raw_err.contains("example.com"));
    let err_resp = IpcResponse::parse_line(&raw_err).expect("parse error response");
    assert!(!err_resp.is_ok());

    // 6. Clean shutdown even while client handle is still open!
    let drop_start = Instant::now();
    drop(server);
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "IpcServer::drop hung during shutdown"
    );
    drop(client);
}

#[test]
fn channel_mode_and_idle_server_shutdown_promptly() {
    let endpoint = unique_test_endpoint("channel");
    let (server, rx) = IpcServer::start_with_channel(&endpoint).expect("start channel server");

    let client_endpoint = endpoint.clone();
    let client_thread = std::thread::spawn(move || {
        let mut client = IpcClient::connect(&client_endpoint).expect("connect channel client");
        client
            .send_request(&IpcRequest::new(IpcCommand::GetStats, Some(99)))
            .expect("send get-stats")
    });

    let (req, reply_tx) = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("receive IPC request from channel");
    assert_eq!(req.request_id, Some(99));
    assert_eq!(req.command, IpcCommand::GetStats);
    reply_tx
        .send(IpcResponse::ok(
            req.request_id,
            IpcValue::String("ok-stats".into()),
        ))
        .expect("send channel reply");

    let resp = client_thread.join().expect("join client");
    assert!(resp.is_ok());
    assert_eq!(resp.data, Some(IpcValue::String("ok-stats".into())));

    let drop_start = Instant::now();
    drop(server);
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "idle IpcServer::drop took too long"
    );
}

#[test]
fn handles_oversized_line_and_multiple_clients_cleanly() {
    use nova_engine::ipc::MAX_IPC_LINE_BYTES;

    let endpoint = unique_test_endpoint("multi");
    let server = IpcServer::start(&endpoint, |req| match req.command {
        IpcCommand::Play => IpcResponse::ok(req.request_id, IpcValue::String("playing".into())),
        IpcCommand::Pause => IpcResponse::ok(req.request_id, IpcValue::String("paused".into())),
        _ => IpcResponse::ok_empty(req.request_id),
    })
    .expect("start multi-client server");

    let mut c1 = IpcClient::connect(&endpoint).expect("connect client 1");
    let mut c2 = IpcClient::connect(&endpoint).expect("connect client 2");

    // Oversized line on c1 produces a safe error response, and c1 stays usable afterwards.
    let huge_line = format!(
        r#"{{"command":["loadfile","{}"]}}"#,
        "a".repeat(MAX_IPC_LINE_BYTES + 128)
    );
    let err_raw = c1.send_raw_line(&huge_line).expect("send oversized line");
    let err_resp = IpcResponse::parse_line(&err_raw).expect("parse oversize error");
    assert!(!err_resp.is_ok());

    let r1 = c1
        .send_request(&IpcRequest::new(IpcCommand::Play, Some(10)))
        .expect("c1 play after oversize");
    assert!(r1.is_ok());
    assert_eq!(r1.data, Some(IpcValue::String("playing".into())));

    let r2 = c2
        .send_request(&IpcRequest::new(IpcCommand::Pause, Some(20)))
        .expect("c2 pause concurrently");
    assert!(r2.is_ok());
    assert_eq!(r2.data, Some(IpcValue::String("paused".into())));

    drop(c1);
    drop(c2);
    let drop_start = Instant::now();
    drop(server);
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "multi-client IpcServer::drop took too long"
    );
}
