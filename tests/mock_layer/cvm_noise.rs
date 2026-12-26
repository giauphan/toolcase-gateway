//! Scripted Loopback WebSocket + `Noise_XX_25519_ChaChaPoly_SHA256` CVM Mock Server.

use serde_json::Value;
use snow::params::NoiseParams;
use snow::Builder;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use toolcase_gateway::museai::noise::NOISE_PATTERN_XX;
use toolcase_gateway::museai::protocol::{
    decode_transport_frame, encode_body_chunk, encode_service_frame_body_chunk,
    encode_service_frame_reset, encode_transport_frames,
};
use tungstenite::{accept, Message, WebSocket};

#[derive(Debug, Clone)]
pub enum CvmMockAction {
    SendSseEvent {
        stream_id: u64,
        chunk_id: i64,
        event: Value,
        end_body: bool,
    },
    ExpectEncryptedRequest {
        expected_substring: Vec<u8>,
    },
    SendServiceReset {
        stream_id: u64,
        chunk_id: i64,
        code: u32,
        reason: String,
    },
    SendRawMediaResponse {
        stream_id: u64,
        chunk_id: i64,
        status: u64,
        body: Vec<u8>,
        end_body: bool,
    },
}

pub struct MockCvmNoiseServer {
    addr: SocketAddr,
    handle: Option<JoinHandle<Vec<Vec<u8>>>>,
}

impl MockCvmNoiseServer {
    pub fn spawn(script: Vec<CvmMockAction>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock CVM Noise listener");
        let addr = listener.local_addr().expect("mock CVM addr");

        let handle = thread::spawn(move || {
            let (tcp, _) = listener.accept().expect("accept CVM client");
            tcp.set_read_timeout(Some(Duration::from_secs(10)))
                .expect("set CVM read timeout");
            let mut ws = accept(tcp).expect("upgrade CVM WebSocket");
            let mut transport = complete_noise_xx_responder(&mut ws);
            let mut captured_requests = Vec::new();

            for step in script {
                match step {
                    CvmMockAction::SendSseEvent {
                        stream_id,
                        chunk_id,
                        event,
                        end_body,
                    } => {
                        let mut line = serde_json::to_vec(&event).expect("serialize sse event");
                        line.push(b'\n');
                        let sf = encode_service_frame_body_chunk(
                            stream_id,
                            &encode_body_chunk(&line, end_body),
                        );
                        send_encrypted_service_frame(&mut ws, &mut transport, chunk_id, &sf);
                    }
                    CvmMockAction::ExpectEncryptedRequest { expected_substring } => {
                        let payload = read_decrypted_client_payload(&mut ws, &mut transport);
                        assert!(
                            payload
                                .windows(expected_substring.len())
                                .any(|w| w == expected_substring.as_slice()),
                            "CVM mock expected substring {:?} in decrypted request ({} bytes)",
                            String::from_utf8_lossy(&expected_substring),
                            payload.len()
                        );
                        captured_requests.push(payload);
                    }
                    CvmMockAction::SendServiceReset {
                        stream_id,
                        chunk_id,
                        code,
                        reason,
                    } => {
                        let sf = encode_service_frame_reset(stream_id, code, &reason);
                        send_encrypted_service_frame(&mut ws, &mut transport, chunk_id, &sf);
                    }
                    CvmMockAction::SendRawMediaResponse {
                        stream_id,
                        chunk_id,
                        status,
                        body,
                        end_body,
                    } => {
                        let mut app_resp = Vec::new();
                        pb_varint_field(1, status, &mut app_resp);
                        pb_bytes_field(3, &body, &mut app_resp);
                        if end_body {
                            pb_varint_field(4, 1, &mut app_resp);
                        }
                        let mut sf_head = Vec::new();
                        pb_varint_field(1, stream_id, &mut sf_head);
                        pb_bytes_field(3, &app_resp, &mut sf_head);
                        send_encrypted_service_frame(&mut ws, &mut transport, chunk_id, &sf_head);
                    }
                }
            }
            captured_requests
        });

        Self {
            addr,
            handle: Some(handle),
        }
    }

    pub fn ws_url(&self) -> String {
        format!("ws://{}/v1/noise", self.addr)
    }

    pub fn finish(mut self) -> Vec<Vec<u8>> {
        self.handle
            .take()
            .expect("CVM mock join handle")
            .join()
            .expect("CVM mock thread panicked")
    }
}

pub fn synthetic_mp4_ftyp_bytes(size: usize) -> Vec<u8> {
    let mut out = vec![0x5Au8; size.max(32)];
    out[0..4].copy_from_slice(&24u32.to_be_bytes());
    out[4..8].copy_from_slice(b"ftyp");
    out[8..12].copy_from_slice(b"mp42");
    out[12..16].copy_from_slice(&0u32.to_be_bytes());
    out[16..24].copy_from_slice(b"isommp42");
    out
}

fn pb_write_varint(mut val: u64, out: &mut Vec<u8>) {
    while val >= 0x80 {
        out.push((val as u8) | 0x80);
        val >>= 7;
    }
    out.push(val as u8);
}

fn pb_varint_field(field: u64, val: u64, out: &mut Vec<u8>) {
    pb_write_varint(field << 3, out);
    pb_write_varint(val, out);
}

fn pb_bytes_field(field: u64, data: &[u8], out: &mut Vec<u8>) {
    pb_write_varint((field << 3) | 2, out);
    pb_write_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

fn send_encrypted_service_frame(
    ws: &mut WebSocket<TcpStream>,
    transport: &mut snow::TransportState,
    chunk_id: i64,
    service_frame_bytes: &[u8],
) {
    let mut svc_resp = Vec::new();
    pb_bytes_field(1, service_frame_bytes, &mut svc_resp);
    for frame in encode_transport_frames(chunk_id, &svc_resp).expect("encode transport frames") {
        let mut cipher = vec![0u8; frame.len() + 64];
        let n = transport
            .write_message(&frame, &mut cipher)
            .expect("noise responder encrypt");
        cipher.truncate(n);
        ws.send(Message::Binary(cipher))
            .expect("send encrypted frame");
    }
}

fn read_decrypted_client_payload(
    ws: &mut WebSocket<TcpStream>,
    transport: &mut snow::TransportState,
) -> Vec<u8> {
    loop {
        match ws.read().expect("read CVM ws frame") {
            Message::Binary(cipher) => {
                let mut plain = vec![0u8; cipher.len() + 64];
                let n = transport
                    .read_message(&cipher, &mut plain)
                    .expect("decrypt client frame");
                let tf = decode_transport_frame(&plain[..n]).expect("decode transport frame");
                return tf.payload;
            }
            Message::Ping(payload) => {
                let _ = ws.send(Message::Pong(payload));
            }
            other => panic!("unexpected WebSocket frame in CVM mock: {other:?}"),
        }
    }
}

fn complete_noise_xx_responder(ws: &mut WebSocket<TcpStream>) -> snow::TransportState {
    let params: NoiseParams = NOISE_PATTERN_XX.parse().expect("valid Noise XX pattern");
    let keypair = Builder::new(params)
        .generate_keypair()
        .expect("responder keypair");
    let mut responder = Builder::new(NOISE_PATTERN_XX.parse().expect("pattern"))
        .local_private_key(&keypair.private)
        .expect("local_private_key")
        .build_responder()
        .expect("build_responder");

    let mut buf = vec![0u8; 65535];
    let mut plain = vec![0u8; 65535];

    let m1 = loop {
        match ws.read().expect("read handshake msg1") {
            Message::Binary(b) => break b,
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p));
            }
            other => panic!("expected binary msg1, got {other:?}"),
        }
    };
    let _ = responder.read_message(&m1, &mut plain).expect("noise msg1");
    let n2 = responder
        .write_message(b"cvm-mock-layer-challenge", &mut buf)
        .expect("noise msg2");
    ws.send(Message::Binary(buf[..n2].to_vec()))
        .expect("send msg2");

    let m3 = loop {
        match ws.read().expect("read handshake msg3") {
            Message::Binary(b) => break b,
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p));
            }
            other => panic!("expected binary msg3, got {other:?}"),
        }
    };
    let _ = responder.read_message(&m3, &mut plain).expect("noise msg3");
    responder.into_transport_mode().expect("transport mode")
}
