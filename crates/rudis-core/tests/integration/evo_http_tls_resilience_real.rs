//! Cross-OS mock-free HTTP and TLS resilience integration tests for `rudis-core`.
//!
//! Uses real loopback `TcpListener` servers (no mocks, no external network) to verify:
//! 1. `HttpClient` never follows 3xx redirects and never leaks `Authorization` headers.
//! 2. Mid-body TCP truncation returns `Err` cleanly without panicking.
//! 3. Invalid UTF-8 / malformed JSON returns `Err(HttpError::InvalidJson)` without panicking.
//! 4. Oversized JSON responses (> 16 MiB, both `Content-Length` and chunked) are aborted promptly.
//! 5. Real TLS 1.2 self-signed X.509 certificate is rejected fail-closed by both `HttpClient`
//!    (`https://`) and `WsSyncClient` (`wss://`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use rudis_core::{
    BackoffPolicy, HttpClient, HttpError, SessionTokens, WsConnectionState, WsSyncClient,
    WsSyncEvent,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

/// Self-signed ECDSA P-256 X.509 v3 certificate in DER format:
/// `CN=127.0.0.1`, `SAN=IP:127.0.0.1`, valid `2020-01-01` .. `2120-01-01`.
const TEST_SELF_SIGNED_CERT_DER: &[u8] = &[
    0x30, 0x82, 0x01, 0x6e, 0x30, 0x82, 0x01, 0x15, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14, 0x42,
    0x18, 0xe6, 0x22, 0x71, 0x1c, 0x5e, 0x0e, 0x9d, 0x06, 0x18, 0xb0, 0xa9, 0xe0, 0xaa, 0xdd, 0x2b,
    0x03, 0x85, 0x41, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x30,
    0x14, 0x31, 0x12, 0x30, 0x10, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x09, 0x31, 0x32, 0x37, 0x2e,
    0x30, 0x2e, 0x30, 0x2e, 0x31, 0x30, 0x20, 0x17, 0x0d, 0x32, 0x30, 0x30, 0x31, 0x30, 0x31, 0x30,
    0x30, 0x30, 0x30, 0x30, 0x30, 0x5a, 0x18, 0x0f, 0x32, 0x31, 0x32, 0x30, 0x30, 0x31, 0x30, 0x31,
    0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x5a, 0x30, 0x14, 0x31, 0x12, 0x30, 0x10, 0x06, 0x03, 0x55,
    0x04, 0x03, 0x0c, 0x09, 0x31, 0x32, 0x37, 0x2e, 0x30, 0x2e, 0x30, 0x2e, 0x31, 0x30, 0x59, 0x30,
    0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce,
    0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0xbd, 0x78, 0xd8, 0x17, 0x9a, 0xcb, 0xa8, 0x60,
    0x5c, 0xa2, 0x48, 0xf0, 0xd0, 0x7b, 0xd7, 0x3e, 0x18, 0x07, 0xf8, 0xa2, 0x89, 0xc4, 0xc6, 0xdf,
    0xd7, 0x3b, 0xe8, 0x5c, 0x38, 0x13, 0xac, 0x46, 0x2c, 0x12, 0xb3, 0xe9, 0x30, 0x2d, 0x61, 0x59,
    0x82, 0xe2, 0x49, 0xf0, 0x44, 0x20, 0x67, 0xfb, 0xd8, 0x0b, 0x04, 0x24, 0x1c, 0x63, 0x60, 0x95,
    0xdb, 0x2e, 0x86, 0x8c, 0xc1, 0x38, 0xe3, 0xfa, 0xa3, 0x43, 0x30, 0x41, 0x30, 0x1d, 0x06, 0x03,
    0x55, 0x1d, 0x0e, 0x04, 0x16, 0x04, 0x14, 0x21, 0x02, 0xef, 0x0a, 0xeb, 0x14, 0x96, 0xe2, 0x52,
    0x18, 0x76, 0xfc, 0x56, 0x94, 0xdd, 0xfc, 0x9a, 0xf2, 0xa5, 0xbc, 0x30, 0x0f, 0x06, 0x03, 0x55,
    0x1d, 0x13, 0x01, 0x01, 0xff, 0x04, 0x05, 0x30, 0x03, 0x01, 0x01, 0xff, 0x30, 0x0f, 0x06, 0x03,
    0x55, 0x1d, 0x11, 0x04, 0x08, 0x30, 0x06, 0x87, 0x04, 0x7f, 0x00, 0x00, 0x01, 0x30, 0x0a, 0x06,
    0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x47, 0x00, 0x30, 0x44, 0x02, 0x20,
    0x03, 0x6b, 0xcd, 0x21, 0xb2, 0x2c, 0xe8, 0x75, 0x0e, 0x14, 0xd7, 0xf3, 0xcb, 0xf2, 0xa3, 0xbf,
    0x63, 0x62, 0x2e, 0x30, 0x71, 0xde, 0x87, 0x57, 0xca, 0x5d, 0x03, 0xea, 0xc2, 0xab, 0x8e, 0x30,
    0x02, 0x20, 0x35, 0x1f, 0x76, 0x4d, 0xa7, 0xc3, 0x23, 0x7c, 0xc8, 0x4e, 0x1a, 0xe3, 0x7d, 0xa1,
    0x82, 0x6f, 0xe8, 0xc3, 0x85, 0x62, 0x66, 0x7c, 0x1a, 0x6e, 0xfb, 0x98, 0xb0, 0x13, 0x48, 0x50,
    0xac, 0x4e,
];

fn fast_backoff() -> BackoffPolicy {
    BackoffPolicy {
        base_ms: 20,
        max_ms: 50,
        jitter_ratio: 0.0,
    }
}

/// Reads an HTTP/1.1 request head up to `\r\n\r\n` so closing the socket never sends RST
/// over unread client request bytes (important for deterministic behavior on Windows/macOS).
async fn drain_http_request_head(stream: &mut TcpStream) -> Vec<u8> {
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 512];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while buf.len() < 8192 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, stream.read(&mut tmp)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Ok(Err(_)) => break,
        }
    }
    buf
}

fn wrap_tls_handshake_record(hs_type: u8, body: &[u8]) -> Vec<u8> {
    let hs_len = body.len();
    let rec_len = 4 + hs_len;
    let mut out = Vec::with_capacity(5 + rec_len);
    // ContentType::Handshake (0x16), ProtocolVersion TLS 1.2 (0x03, 0x03).
    out.push(0x16);
    out.push(0x03);
    out.push(0x03);
    out.extend_from_slice(&(u16::try_from(rec_len).expect("TLS record fits u16")).to_be_bytes());
    out.push(hs_type);
    out.push(((hs_len >> 16) & 0xff) as u8);
    out.push(((hs_len >> 8) & 0xff) as u8);
    out.push((hs_len & 0xff) as u8);
    out.extend_from_slice(body);
    out
}

/// Builds a TLS 1.2 plaintext server handshake flight (`ServerHello`, `Certificate` with
/// `TEST_SELF_SIGNED_CERT_DER`, `ServerKeyExchange`, `ServerHelloDone`) so real `rustls`
/// clients receive and validate the self-signed X.509 certificate and abort with a TLS alert.
fn build_self_signed_tls12_server_flight() -> Vec<u8> {
    // 1. ServerHello (TLS 1.2, TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256 = 0xC02B).
    let mut server_hello = Vec::with_capacity(49);
    server_hello.extend_from_slice(&[0x03, 0x03]); // server_version = TLS 1.2
    server_hello.extend_from_slice(&[0x42u8; 32]); // random (no RFC 8446 downgrade sentinel)
    server_hello.push(0x00); // session_id length = 0
    server_hello.extend_from_slice(&[0xC0, 0x2B]); // TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
    server_hello.push(0x00); // compression_method = null
    // Extensions: extended_master_secret (0x0017) + renegotiation_info (0xFF01).
    server_hello.extend_from_slice(&[0x00, 0x09]);
    server_hello.extend_from_slice(&[0x00, 0x17, 0x00, 0x00]);
    server_hello.extend_from_slice(&[0xFF, 0x01, 0x00, 0x01, 0x00]);

    // 2. Certificate (single self-signed X.509 v3 DER certificate for 127.0.0.1).
    let cert_len = TEST_SELF_SIGNED_CERT_DER.len();
    let list_len = 3 + cert_len;
    let mut cert_msg = Vec::with_capacity(6 + cert_len);
    cert_msg.push(((list_len >> 16) & 0xff) as u8);
    cert_msg.push(((list_len >> 8) & 0xff) as u8);
    cert_msg.push((list_len & 0xff) as u8);
    cert_msg.push(((cert_len >> 16) & 0xff) as u8);
    cert_msg.push(((cert_len >> 8) & 0xff) as u8);
    cert_msg.push((cert_len & 0xff) as u8);
    cert_msg.extend_from_slice(TEST_SELF_SIGNED_CERT_DER);

    // 3. ServerKeyExchange (ECDHE x25519 + ECDSA-SHA256 ASN.1 DER signature structure).
    // `rustls` validates the server certificate chain before verifying this signature.
    let mut ske = Vec::with_capacity(110);
    ske.push(0x03); // ECCurveType::named_curve
    ske.extend_from_slice(&[0x00, 0x1D]); // NamedGroup::x25519
    ske.push(0x20); // 32-byte public key
    let mut x25519_pub = [0u8; 32];
    x25519_pub[0] = 0x09; // standard x25519 generator point
    ske.extend_from_slice(&x25519_pub);
    ske.extend_from_slice(&[0x04, 0x03]); // SignatureScheme::ecdsa_secp256r1_sha256
    ske.extend_from_slice(&[0x00, 0x46]); // 70-byte DER ECDSA signature
    ske.extend_from_slice(&[0x30, 0x44, 0x02, 0x20]);
    ske.extend_from_slice(&[0x11u8; 32]);
    ske.extend_from_slice(&[0x02, 0x20]);
    ske.extend_from_slice(&[0x22u8; 32]);

    let mut flight = Vec::new();
    flight.extend_from_slice(&wrap_tls_handshake_record(0x02, &server_hello));
    flight.extend_from_slice(&wrap_tls_handshake_record(0x0B, &cert_msg));
    flight.extend_from_slice(&wrap_tls_handshake_record(0x0C, &ske));
    flight.extend_from_slice(&wrap_tls_handshake_record(0x0E, &[]));
    flight
}

// ---------------------------------------------------------------------------
// 1. Redirect is NOT followed and Authorization token never leaks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_client_does_not_follow_redirects_or_leak_bearer_token() {
    let trap_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind trap listener");
    let trap_addr = trap_listener.local_addr().expect("trap local addr");
    let trap_hits = Arc::new(AtomicUsize::new(0));
    let trap_hits_bg = Arc::clone(&trap_hits);

    let trap_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = trap_listener.accept().await {
            trap_hits_bg.fetch_add(1, Ordering::SeqCst);
            let _ = drain_http_request_head(&mut stream).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
            let _ = stream.shutdown().await;
        }
    });

    let origin_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind origin listener");
    let origin_addr = origin_listener.local_addr().expect("origin local addr");
    let origin_hits = Arc::new(AtomicUsize::new(0));
    let origin_hits_bg = Arc::clone(&origin_hits);
    let saw_auth_on_origin = Arc::new(AtomicBool::new(false));
    let saw_auth_bg = Arc::clone(&saw_auth_on_origin);
    let redirect_location = format!("http://{trap_addr}/steal");

    let origin_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = origin_listener.accept().await {
            origin_hits_bg.fetch_add(1, Ordering::SeqCst);
            let req = drain_http_request_head(&mut stream).await;
            let req_text = String::from_utf8_lossy(&req);
            if req_text.contains("secret-bearer-token") {
                saw_auth_bg.store(true, Ordering::SeqCst);
            }
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: {redirect_location}\r\nContent-Length: 8\r\nConnection: close\r\n\r\nredirect"
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let client = HttpClient::new(&format!("http://{origin_addr}")).expect("build HttpClient");
    client
        .set_tokens(Some(SessionTokens {
            access_token: "secret-bearer-token".to_string(),
            refresh_token: "secret-refresh-token".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 3600,
        }))
        .await;

    // Unauthenticated endpoint must return 302 error without following Location.
    let health_err = client
        .healthz()
        .await
        .expect_err("302 redirect on /healthz must return Err");
    assert!(
        matches!(health_err, HttpError::HttpStatus { status: 302, .. }),
        "expected HttpStatus(302) for /healthz, got {health_err:?}"
    );

    // Authenticated endpoint must also reject 302 without forwarding Authorization to trap host.
    let chats_err = client
        .list_chats()
        .await
        .expect_err("302 redirect on /api/v1/chats must return Err");
    assert!(
        matches!(chats_err, HttpError::HttpStatus { status: 302, .. }),
        "expected HttpStatus(302) for /api/v1/chats, got {chats_err:?}"
    );

    assert!(
        origin_hits.load(Ordering::SeqCst) >= 2,
        "origin server must have received both requests"
    );
    assert!(
        saw_auth_on_origin.load(Ordering::SeqCst),
        "origin request must carry the bearer token to prove it was sent"
    );
    assert_eq!(
        trap_hits.load(Ordering::SeqCst),
        0,
        "redirect target must receive 0 requests so Authorization header never leaks"
    );

    origin_task.abort();
    trap_task.abort();
}

// ---------------------------------------------------------------------------
// 2. Mid-JSON TCP drop returns Err cleanly without panic
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_client_handles_mid_json_tcp_truncation_cleanly() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind TCP listener");
    let addr = listener.local_addr().expect("local addr");

    let server_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let _ = drain_http_request_head(&mut stream).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n{\"partial\":",
                )
                .await;
            let _ = stream.flush().await;
            drop(stream);
        }
    });

    let client = HttpClient::new(&format!("http://{addr}")).expect("build HttpClient");
    let res = tokio::time::timeout(Duration::from_secs(5), client.healthz())
        .await
        .expect("truncated TCP response must fail promptly");
    assert!(
        matches!(res, Err(HttpError::Transport(_))),
        "expected Transport error on mid-JSON TCP drop, got {res:?}"
    );

    server_task.abort();
}

// ---------------------------------------------------------------------------
// 3. Invalid UTF-8 / malformed JSON returns InvalidJson without panic
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_client_rejects_invalid_utf8_and_garbage_json() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind TCP listener");
    let addr = listener.local_addr().expect("local addr");

    let server_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let _ = drain_http_request_head(&mut stream).await;
            let body: &[u8] = b"\xff\xfe\x00\x80{not-valid-utf8-json";
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes()).await;
            let _ = stream.write_all(body).await;
            let _ = stream.shutdown().await;
        }
    });

    let client = HttpClient::new(&format!("http://{addr}")).expect("build HttpClient");
    let res = tokio::time::timeout(Duration::from_secs(5), client.healthz())
        .await
        .expect("malformed JSON response must complete promptly");
    assert!(
        matches!(res, Err(HttpError::InvalidJson { status: 200, .. })),
        "expected InvalidJson(200) for non-UTF-8 garbage body, got {res:?}"
    );

    server_task.abort();
}

// ---------------------------------------------------------------------------
// 4. Oversized JSON body (> 16 MiB) is aborted promptly (Content-Length & chunked)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_client_aborts_oversized_json_response_content_length_and_chunked() {
    const OVERSIZED_BYTES: usize = 20 * 1024 * 1024;
    const CHUNK_SIZE: usize = 64 * 1024;

    // Part A: Declared Content-Length > 16 MiB is rejected immediately without draining the stream.
    let cl_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind oversized CL listener");
    let cl_addr = cl_listener.local_addr().expect("CL local addr");

    let cl_server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = cl_listener.accept().await {
            let _ = drain_http_request_head(&mut stream).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {OVERSIZED_BYTES}\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(header.as_bytes()).await.is_ok() {
                let chunk = vec![b' '; CHUNK_SIZE];
                let mut sent = 0usize;
                while sent < OVERSIZED_BYTES {
                    if stream.write_all(&chunk).await.is_err() {
                        break;
                    }
                    sent += chunk.len();
                }
            }
        }
    });

    let cl_client = HttpClient::new(&format!("http://{cl_addr}")).expect("build HttpClient");
    let cl_res = tokio::time::timeout(Duration::from_secs(5), cl_client.healthz())
        .await
        .expect("oversized Content-Length response must fail promptly");
    assert!(
        matches!(cl_res, Err(HttpError::Transport(_))),
        "expected Transport error for Content-Length > 16 MiB, got {cl_res:?}"
    );
    cl_server.abort();

    // Part B: Chunked transfer-encoding streaming > 16 MiB (no Content-Length) is capped mid-stream.
    let chunked_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind oversized chunked listener");
    let chunked_addr = chunked_listener.local_addr().expect("chunked local addr");

    let chunked_server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = chunked_listener.accept().await {
            let _ = drain_http_request_head(&mut stream).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            if stream.write_all(header.as_bytes()).await.is_ok() {
                let mut frame = Vec::with_capacity(CHUNK_SIZE + 16);
                frame.extend_from_slice(format!("{CHUNK_SIZE:x}\r\n").as_bytes());
                frame.resize(frame.len() + CHUNK_SIZE, b' ');
                frame.extend_from_slice(b"\r\n");

                let mut sent = 0usize;
                while sent < 32 * 1024 * 1024 {
                    if stream.write_all(&frame).await.is_err() {
                        break;
                    }
                    sent += CHUNK_SIZE;
                }
                let _ = stream.write_all(b"0\r\n\r\n").await;
            }
        }
    });

    let chunked_client =
        HttpClient::new(&format!("http://{chunked_addr}")).expect("build HttpClient");
    let chunked_res = tokio::time::timeout(Duration::from_secs(10), chunked_client.healthz())
        .await
        .expect("oversized chunked response must be capped promptly");
    assert!(
        matches!(chunked_res, Err(HttpError::Transport(_))),
        "expected Transport error for chunked JSON > 16 MiB, got {chunked_res:?}"
    );
    chunked_server.abort();
}

// ---------------------------------------------------------------------------
// 5. Real TLS fail-closed against self-signed X.509 certificate (https:// & wss://)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn https_and_wss_clients_reject_self_signed_tls_certificate_fail_closed() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind TLS loopback listener");
    let addr = listener.local_addr().expect("TLS local addr");
    let server_flight = Arc::new(build_self_signed_tls12_server_flight());
    let client_hellos = Arc::new(AtomicUsize::new(0));
    let fatal_alerts = Arc::new(AtomicUsize::new(0));
    let client_hellos_bg = Arc::clone(&client_hellos);
    let fatal_alerts_bg = Arc::clone(&fatal_alerts);

    let tls_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let flight = Arc::clone(&server_flight);
            let hellos = Arc::clone(&client_hellos_bg);
            let alerts = Arc::clone(&fatal_alerts_bg);
            tokio::spawn(async move {
                let mut hdr = [0u8; 5];
                if tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut hdr))
                    .await
                    .is_err()
                {
                    return;
                }
                if hdr[0] != 0x16 {
                    return;
                }
                let rec_len = usize::from(u16::from_be_bytes([hdr[3], hdr[4]]));
                let mut client_hello = vec![0u8; rec_len];
                if tokio::time::timeout(
                    Duration::from_secs(2),
                    stream.read_exact(&mut client_hello),
                )
                .await
                .is_err()
                {
                    return;
                }
                hellos.fetch_add(1, Ordering::SeqCst);

                if stream.write_all(&flight).await.is_err() || stream.flush().await.is_err() {
                    return;
                }

                // Expect client to send a TLS Fatal Alert (0x15, ..., level=0x02) after
                // rejecting our untrusted self-signed certificate.
                let mut reply = [0u8; 64];
                if let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_secs(2), stream.read(&mut reply)).await
                    && n >= 7
                    && reply[0] == 0x15
                    && reply[5] == 0x02
                {
                    alerts.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });

    let https_url = format!("https://{addr}");
    let wss_url = format!("wss://{addr}/api/v1/ws");

    // Part A: HttpClient (https://) must reject the self-signed certificate fail-closed.
    let http = HttpClient::new(&https_url).expect("build HTTPS HttpClient");
    assert_eq!(
        http.ws_url().expect("derive wss url").as_str(),
        wss_url,
        "https:// server URL must map to wss:// WebSocket URL"
    );
    let health_res = tokio::time::timeout(Duration::from_secs(5), http.healthz())
        .await
        .expect("HTTPS request against self-signed cert must fail promptly");
    assert!(
        matches!(health_res, Err(HttpError::Transport(_))),
        "HttpClient must reject self-signed certificate, got {health_res:?}"
    );

    // Part B: Direct wss:// handshake (same tokio-tungstenite connector used by WsSyncClient)
    // must reject the self-signed certificate fail-closed.
    let direct_wss_res = tokio::time::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::connect_async(wss_url.as_str()),
    )
    .await
    .expect("wss:// handshake against self-signed cert must fail promptly");
    assert!(
        direct_wss_res.is_err(),
        "wss:// connect must reject untrusted self-signed certificate"
    );

    // Part C: WsSyncClient with https:// server URL emits ProtocolError and stops cleanly.
    http.set_tokens(Some(SessionTokens {
        access_token: "test-access".to_string(),
        refresh_token: "test-refresh".to_string(),
        session_id: Uuid::new_v4(),
        expires_in_secs: 3600,
    }))
    .await;

    let (handle, mut events) = WsSyncClient::new(http)
        .with_backoff(fast_backoff())
        .spawn(BTreeMap::new());

    let mut saw_protocol_error = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_protocol_error {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for WsSyncEvent::ProtocolError on self-signed cert"
        );
        let event = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("timed out receiving WsSyncEvent")
            .expect("WsSyncEvent channel closed unexpectedly");
        match event {
            WsSyncEvent::ProtocolError(msg) => {
                assert!(!msg.is_empty());
                saw_protocol_error = true;
            }
            WsSyncEvent::StateChanged(WsConnectionState::Connected)
            | WsSyncEvent::HelloAck { .. } => {
                panic!("WsSyncClient must never connect with an untrusted self-signed cert");
            }
            _ => {}
        }
    }

    handle.stop();

    let mut saw_disconnected = false;
    let stop_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = stop_deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for WsSyncClient clean shutdown"
        );
        match tokio::time::timeout(remaining, events.recv())
            .await
            .expect("timed out waiting for WsSyncClient shutdown event")
        {
            Some(WsSyncEvent::StateChanged(WsConnectionState::Disconnected)) => {
                saw_disconnected = true;
            }
            Some(_) => {}
            None => break,
        }
    }

    assert!(
        saw_disconnected,
        "WsSyncClient must emit Disconnected on clean stop"
    );

    // Wait briefly for server connection tasks to finish reading the clients' TLS Fatal Alerts.
    let alert_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while fatal_alerts.load(Ordering::SeqCst) < 3 && tokio::time::Instant::now() < alert_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        client_hellos.load(Ordering::SeqCst) >= 3,
        "expected HttpClient, direct wss://, and WsSyncClient to send TLS ClientHello"
    );
    assert!(
        fatal_alerts.load(Ordering::SeqCst) >= 3,
        "expected HttpClient, direct wss://, and WsSyncClient to abort with a TLS Fatal Alert"
    );

    tls_task.abort();
}
