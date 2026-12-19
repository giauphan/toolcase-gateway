//! Built-in Muse AI v0.17.1 video pipeline & Noise XX keepalive E2E verification suite:
//! 1. Loopback Noise XX CVM responder + 10s default WS Ping heartbeat + chunked `/fs/raw` MP4 transfer.
//! 2. 6-scene single-prompt bilingual screenplay with real FFmpeg H.264+AAC clips, continuity frames & zero dialogue bleed.
//! 3. Multi-account pool quota cooldown failover + video request SSRF/schema security guards.

#![forbid(unsafe_code)]

use serde_json::{json, Value};
use snow::params::NoiseParams;
use snow::Builder;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use toolcase_gateway::config::Config;
use toolcase_gateway::museai::accounts::{MuseAccount, MuseAccountPool};
use toolcase_gateway::museai::noise::{MuseNoiseSession, NOISE_PATTERN_XX};
use toolcase_gateway::museai::protocol::{
    decode_transport_frame, encode_body_chunk, encode_service_frame_body_chunk,
    encode_transport_frames,
};
use toolcase_gateway::museai::transport::{MuseWebSocket, DEFAULT_MUSE_WS_HEARTBEAT_SECS};
use toolcase_gateway::museai::video::{
    create_video_with_completion, fetch_vm_media_to_file_over_noise,
    parse_and_validate_video_request, probe_local_video_metadata, save_video_media,
    video_media_path,
};
use tungstenite::{accept, Message, WebSocket};

static GW_VIDEO_E2E_LOCK: Mutex<()> = Mutex::new(());

const DIALOGUE_TOKENS: [&str; 6] = [
    "GW_SCENE_TOKEN_01_OPENING",
    "GW_SCENE_TOKEN_02_REGRET",
    "GW_SCENE_TOKEN_03_CLIMB",
    "GW_SCENE_TOKEN_04_STREAM",
    "GW_SCENE_TOKEN_05_RELEASE",
    "GW_SCENE_TOKEN_06_SUNRISE",
];

fn synth_av_clip(dest: &Path, dimensions: &str, hue: &str, hz: u32) {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let v_arg = format!("color=c={hue}:s={dimensions}:d=1.0:r=24");
    let a_arg = format!("sine=frequency={hz}:duration=1.0");
    let st = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &v_arg,
            "-f",
            "lavfi",
            "-i",
            &a_arg,
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-shortest",
            "-movflags",
            "+faststart",
        ])
        .arg(dest)
        .status()
        .expect("ffmpeg binary required");
    assert!(st.success(), "ffmpeg clip synthesis failed");
}

fn write_pb_varint(mut n: u64, dst: &mut Vec<u8>) {
    while n >= 0x80 {
        dst.push((n as u8) | 0x80);
        n >>= 7;
    }
    dst.push(n as u8);
}

fn push_varint_tag(tag: u64, val: u64, dst: &mut Vec<u8>) {
    write_pb_varint(tag << 3, dst);
    write_pb_varint(val, dst);
}

fn push_bytes_tag(tag: u64, payload: &[u8], dst: &mut Vec<u8>) {
    write_pb_varint((tag << 3) | 2, dst);
    write_pb_varint(payload.len() as u64, dst);
    dst.extend_from_slice(payload);
}

fn wrap_noise_service_packets(
    state: &mut snow::TransportState,
    chunk_id: i64,
    service_frame: &[u8],
) -> Vec<Vec<u8>> {
    let mut envelope = Vec::new();
    push_bytes_tag(1, service_frame, &mut envelope);
    encode_transport_frames(chunk_id, &envelope)
        .unwrap()
        .into_iter()
        .map(|raw| {
            let mut out = vec![0u8; raw.len() + 64];
            let written = state.write_message(&raw, &mut out).unwrap();
            out.truncate(written);
            out
        })
        .collect()
}

fn accept_noise_responder(ws: &mut WebSocket<TcpStream>) -> snow::TransportState {
    let params: NoiseParams = NOISE_PATTERN_XX.parse().unwrap();
    let kp = Builder::new(params).generate_keypair().unwrap();
    let mut state = Builder::new(NOISE_PATTERN_XX.parse().unwrap())
        .local_private_key(&kp.private)
        .unwrap()
        .build_responder()
        .unwrap();

    let mut scratch = vec![0u8; 65535];
    let mut decoded = vec![0u8; 65535];

    let Message::Binary(m1) = ws.read().unwrap() else {
        panic!("expected binary m1");
    };
    state.read_message(&m1, &mut decoded).unwrap();

    let m2_len = state
        .write_message(b"gw-cvm-challenge", &mut scratch)
        .unwrap();
    ws.send(Message::Binary(scratch[..m2_len].to_vec()))
        .unwrap();

    let Message::Binary(m3) = ws.read().unwrap() else {
        panic!("expected binary m3");
    };
    let n3 = state.read_message(&m3, &mut decoded).unwrap();
    assert!(decoded[..n3].windows(12).any(|w| w == b"gw-notary-17"));
    state.into_transport_mode().unwrap()
}

#[test]
fn gateway_noise_xx_10s_default_heartbeat_and_chunked_video_download_e2e() {
    let _guard = GW_VIDEO_E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(DEFAULT_MUSE_WS_HEARTBEAT_SECS, 10);

    let tmp = std::env::temp_dir().join(format!("gw_noise_vid_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    let fixture = tmp.join("source.mp4");
    synth_av_clip(&fixture, "360x640", "midnightblue", 480);
    let expected = std::fs::read(&fixture).unwrap();
    let payload_copy = expected.clone();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let responder = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut ws = accept(tcp).unwrap();
        let mut transport = accept_noise_responder(&mut ws);

        let Message::Binary(cipher_req) = ws.read().unwrap() else {
            panic!("expected encrypted /fs/raw request");
        };
        let mut plain_req = vec![0u8; cipher_req.len() + 64];
        let rlen = transport.read_message(&cipher_req, &mut plain_req).unwrap();
        let tf = decode_transport_frame(&plain_req[..rlen]).unwrap();
        assert!(tf
            .payload
            .windows(b"/fs/raw/workspace/out.mp4".len())
            .any(|w| w == b"/fs/raw/workspace/out.mp4"));

        ws.get_mut()
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let wait_until = Instant::now() + Duration::from_millis(2200);
        let mut hb_count = 0usize;
        while Instant::now() < wait_until {
            if let Ok(Message::Ping(p)) = ws.read() {
                if p == b"muse-hb" {
                    hb_count += 1;
                }
                let _ = ws.send(Message::Pong(p));
            }
        }
        ws.get_mut()
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();

        let split = payload_copy.len() / 2;
        let mut head_resp = Vec::new();
        push_varint_tag(1, 200, &mut head_resp);
        push_bytes_tag(3, &payload_copy[..split], &mut head_resp);
        push_varint_tag(4, 0, &mut head_resp);
        let mut sf1 = Vec::new();
        push_varint_tag(1, 9, &mut sf1);
        push_bytes_tag(3, &head_resp, &mut sf1);
        for pkt in wrap_noise_service_packets(&mut transport, 201, &sf1) {
            ws.send(Message::Binary(pkt)).unwrap();
        }

        let sf2 =
            encode_service_frame_body_chunk(9, &encode_body_chunk(&payload_copy[split..], true));
        for pkt in wrap_noise_service_packets(&mut transport, 202, &sf2) {
            ws.send(Message::Binary(pkt)).unwrap();
        }
        hb_count
    });

    std::env::set_var("GW_MUSEAI_WS_HEARTBEAT_SECS", "1");
    let ws_url = format!("ws://{addr}/v1/noise");
    let mut client_ws =
        MuseWebSocket::connect(&ws_url, "http://127.0.0.1", "hatch_sess=gw_test").unwrap();
    let mut noise = MuseNoiseSession::new_initiator(NOISE_PATTERN_XX, None).unwrap();
    noise
        .perform_client_handshake(&mut client_ws, "gw-notary-17")
        .unwrap();

    let downloaded = tmp.join("downloaded.mp4");
    let bytes_written = fetch_vm_media_to_file_over_noise(
        &mut client_ws,
        &mut noise,
        9,
        "workspace/out.mp4",
        &downloaded,
    )
    .unwrap();
    std::env::remove_var("GW_MUSEAI_WS_HEARTBEAT_SECS");

    let hb_pings = responder.join().unwrap();
    assert!(hb_pings >= 1, "expected >=1 muse-hb ping, got {hb_pings}");
    assert_eq!(bytes_written, expected.len() as u64);
    assert_eq!(std::fs::read(&downloaded).unwrap(), expected);

    let meta = probe_local_video_metadata(&downloaded).unwrap();
    assert_eq!((meta.width, meta.height), (360, 640));
    assert!(meta.has_audio);
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn gateway_6_scene_screenplay_ffmpeg_stitch_and_pool_failover_e2e() {
    let _guard = GW_VIDEO_E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = std::env::temp_dir().join(format!("gw_multiscene_{}", uuid::Uuid::new_v4()));
    let state_dir = tmp.join("gw_state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::env::set_var("GW_STATE_DIR", &state_dir);

    let mut script =
        String::from("Title: The Fox and the Stones\nVoice style: Calm cinematic narrator.\n");
    for (i, tok) in DIALOGUE_TOKENS.iter().enumerate() {
        script.push_str(&format!(
            "\nScene {} ({}s - {}s): Beat {}\nVisual: Red fox walking in sunlit pines #{}.\nNarration: \"{tok}\"\n",
            i + 1,
            i * 10,
            (i + 1) * 10,
            i + 1,
            i + 1
        ));
    }

    let raw_req = serde_json::to_vec(&json!({
        "model": "muse-video",
        "prompt": script,
        "aspect_ratio": "9:16",
        "duration": 60
    }))
    .unwrap();

    let captured_prompts: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured_prompts);
    let clips_dir = tmp.join("clips");
    let hues = ["darkred", "darkgreen", "navy", "olive", "teal", "maroon"];

    let res = create_video_with_completion(&raw_req, &Config::default(), move |body, _, _| {
        let parsed: Value = serde_json::from_slice(body).unwrap();
        let clip_id = parsed["job_id"].as_str().unwrap().to_string();
        let content = parsed["messages"][0]["content"].as_str().unwrap().to_string();
        let has_cont = parsed
            .get("attachment_items")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.first()
                    .and_then(|x| x["internal_job_id"].as_str())
                    .is_some_and(|id| id.starts_with("img-cont-"))
            });

        let idx = {
            let mut g = cap_clone.lock().unwrap();
            let cur = g.len();
            g.push((content, has_cont));
            cur
        };

        let clip_path = clips_dir.join(format!("c_{idx}.mp4"));
        synth_av_clip(&clip_path, "720x1280", hues[idx % hues.len()], 300 + (idx as u32) * 60);
        save_video_media(&clip_id, &std::fs::read(&clip_path).unwrap()).unwrap();

        Ok(json!({
            "id": format!("cmpl-{idx}"),
            "thread_id": format!("thr-{idx}"),
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": format!(
                        "https://57004190-bb16-4e36-8c1f-695a4de1d5e1.metaaivm.com/fs/raw/workspace/your_files/{clip_id}.mp4"
                    )
                }
            }]
        })
        .to_string())
    })
    .unwrap();

    let turns = captured_prompts.lock().unwrap();
    assert_eq!(turns.len(), 6);
    for (idx, (prompt, has_cont)) in turns.iter().enumerate() {
        assert!(prompt.contains(DIALOGUE_TOKENS[idx]));
        assert!(prompt.contains("Calm cinematic narrator"));
        for (j, other) in DIALOGUE_TOKENS.iter().enumerate() {
            if j != idx {
                assert!(!prompt.contains(other), "scene {} leaked {other}", idx + 1);
            }
        }
        assert_eq!(*has_cont, idx > 0);
    }

    assert_eq!(res["status"], "completed");
    assert_eq!(res["stitched"], true);
    assert_eq!(res["auto_expanded"], false);
    assert_eq!(res["total_scenes"], 6);

    let final_mp4 = video_media_path(res["id"].as_str().unwrap());
    let final_meta = probe_local_video_metadata(&final_mp4).unwrap();
    assert_eq!((final_meta.width, final_meta.height), (720, 1280));
    assert!(final_meta.has_audio);
    assert!((5.2..=7.2).contains(&final_meta.duration_secs));

    // Verify account pool failover + strict SSRF/schema request guards
    let mk_acc = |id: &str| MuseAccount {
        id: id.into(),
        label: id.into(),
        base_url: "https://muse.ai".into(),
        cookie: format!("hatch_sess={id}"),
        ws_url: String::new(),
        vm_id: String::new(),
        access_token: String::new(),
        notary_token: String::new(),
        proxy_url: None,
        enabled: true,
    };
    let pool = MuseAccountPool::new(vec![mk_acc("acc-1"), mk_acc("acc-2")], 2, 120, 300);
    pool.mark_cooldown("acc-1", "quota limit");
    let lease = pool
        .acquire_with_wait(&[], None, Duration::from_secs(1))
        .unwrap();
    assert_eq!(lease.account_id(), "acc-2");
    drop(lease);

    assert!(parse_and_validate_video_request(
        br#"{"prompt":"ssrf","duration":5,"callback_url":"https://10.0.0.8/hook"}"#
    )
    .is_err());
    assert!(parse_and_validate_video_request(
        br#"{"prompt":"ratio","duration":5,"aspect_ratio":"99:1"}"#
    )
    .is_err());

    let _ = std::fs::remove_dir_all(tmp);
}
