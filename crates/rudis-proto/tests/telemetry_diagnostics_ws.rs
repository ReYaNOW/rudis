use chrono::{DateTime, TimeZone, Utc};
use rudis_proto::{
    AdminDiagnosticReportDetailDto, AdminDiagnosticReportSummaryDto,
    AdminDiagnosticReportsResponse, AdminTelemetryEventDto, AdminTelemetryEventsResponse,
    CALL_TELEMETRY_MAX_RTT_MS, ClientWsFrame, DiagnosticReportKind, DiagnosticReportRequest,
    DiagnosticReportResponse, MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES, MAX_DIAGNOSTIC_METADATA_JSON_BYTES,
    MAX_DIAGNOSTIC_SUMMARY_LEN, MAX_TELEMETRY_DETAIL_LEN, MAX_TELEMETRY_META_LEN,
    MAX_TELEMETRY_METRICS_JSON_BYTES, MAX_TELEMETRY_METRICS_JSON_KEYS,
    MAX_TELEMETRY_OS_VERSION_LEN, MAX_TELEMETRY_SESSION_ID_LEN, MIC_GAIN_MAX_PERMILLE,
    ServerWsFrame, TelemetryBatchRequest, TelemetryEventInput, TelemetryEventKind,
    VAD_THRESHOLD_MAX_TENTHS, VAD_THRESHOLD_MIN_TENTHS, ValidationError,
    validate_diagnostic_report, validate_telemetry_batch, validate_telemetry_event,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

fn sample_ts() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 31, 16, 0, 0).unwrap()
}

fn base_telemetry_event() -> TelemetryEventInput {
    TelemetryEventInput {
        kind: TelemetryEventKind::CallSample,
        occurred_at: sample_ts(),
        rtt_ms: Some(42),
        jitter_ms: Some(5),
        packet_loss_pct: Some(0.25),
        message_e2e_ms: None,
        error_code: None,
        client_version: Some("0.3.0".to_owned()),
        platform: Some("linux".to_owned()),
        call_id: None,
        session_id: None,
        os_version: None,
        detail: None,
        metrics_json: None,
    }
}

fn base_diagnostic_request() -> DiagnosticReportRequest {
    DiagnosticReportRequest {
        kind: DiagnosticReportKind::ManualBundle,
        occurred_at: sample_ts(),
        client_version: Some("0.3.0".to_owned()),
        platform: Some("linux".to_owned()),
        os_version: Some("Ubuntu 24.04".to_owned()),
        call_id: Some(Uuid::new_v4()),
        summary: "Audio underrun during group call".to_owned(),
        log_excerpt: "2026-12-31T16:00:00Z WARN audio buffer underrun\n".to_owned(),
        metadata_json: Some(json!({
            "audio_backend": "pipewire",
            "channels": 2,
            "rates": [48000, 44100],
            "device": { "name": "usb-mic", "muted": false }
        })),
    }
}

fn json_object_with_exact_serialized_bytes(target_bytes: usize) -> Value {
    // {"a":"<payload>"} has 8 bytes of overhead (`{"a":""}` is 8 bytes).
    let overhead = r#"{"a":""}"#.len();
    assert!(target_bytes >= overhead);
    let payload = "x".repeat(target_bytes - overhead);
    let val = json!({ "a": payload });
    assert_eq!(serde_json::to_vec(&val).unwrap().len(), target_bytes);
    val
}

fn json_object_with_n_keys(n: usize) -> Value {
    let mut map = Map::with_capacity(n);
    for i in 0..n {
        map.insert(format!("k{i}"), Value::from(i as u64));
    }
    Value::Object(map)
}

#[test]
fn telemetry_v020_backward_compatibility_and_skip_serializing_none() {
    let v020_json = r#"{
        "events": [
            {
                "kind": "call_sample",
                "occurred_at": "2026-12-31T16:00:00Z",
                "rtt_ms": 38,
                "jitter_ms": 4,
                "packet_loss_pct": 0.1,
                "message_e2e_ms": null,
                "error_code": null,
                "client_version": "0.2.0",
                "platform": "windows"
            },
            {
                "kind": "ws_error",
                "occurred_at": "2026-12-31T16:00:01Z",
                "error_code": "WS_TIMEOUT",
                "client_version": "0.2.0",
                "platform": "linux"
            }
        ]
    }"#;

    let batch: TelemetryBatchRequest = serde_json::from_str(v020_json).unwrap();
    assert_eq!(batch.events.len(), 2);
    for ev in &batch.events {
        assert_eq!(ev.call_id, None);
        assert_eq!(ev.session_id, None);
        assert_eq!(ev.os_version, None);
        assert_eq!(ev.detail, None);
        assert_eq!(ev.metrics_json, None);
    }
    assert!(validate_telemetry_batch(&batch).is_ok());

    let serialized = serde_json::to_string(&batch.events[0]).unwrap();
    assert!(!serialized.contains("call_id"));
    assert!(!serialized.contains("session_id"));
    assert!(!serialized.contains("os_version"));
    assert!(!serialized.contains("detail"));
    assert!(!serialized.contains("metrics_json"));
}

#[test]
fn telemetry_event_kind_all_variants_roundtrip_and_is_error() {
    let cases = [
        (TelemetryEventKind::CallSample, "call_sample", false),
        (TelemetryEventKind::CallEnded, "call_ended", false),
        (TelemetryEventKind::MessageE2e, "message_e2e", false),
        (TelemetryEventKind::WsError, "ws_error", true),
        (TelemetryEventKind::RtcError, "rtc_error", true),
        (TelemetryEventKind::UploadError, "upload_error", true),
        (TelemetryEventKind::AuthError, "auth_error", true),
        (TelemetryEventKind::UpdateError, "update_error", true),
        (TelemetryEventKind::AudioGlitch, "audio_glitch", false),
        (
            TelemetryEventKind::ScreenShareEvent,
            "screen_share_event",
            false,
        ),
        (TelemetryEventKind::AppLifecycle, "app_lifecycle", false),
    ];

    for (kind, expected_str, expected_is_error) in cases {
        assert_eq!(kind.as_str(), expected_str);
        assert_eq!(TelemetryEventKind::from_str_opt(expected_str), Some(kind));
        assert_eq!(kind.is_error(), expected_is_error);

        let serialized = serde_json::to_string(&kind).unwrap();
        assert_eq!(serialized, format!("\"{expected_str}\""));
        let deserialized: TelemetryEventKind = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, kind);
    }

    assert_eq!(TelemetryEventKind::from_str_opt("unknown_kind"), None);
    assert!(serde_json::from_str::<TelemetryEventKind>("\"unknown_kind\"").is_err());
}

#[test]
fn telemetry_new_fields_boundary_and_negative_validation() {
    let mut ev = base_telemetry_event();
    ev.call_id = Some(Uuid::new_v4());
    ev.session_id = Some("a".repeat(MAX_TELEMETRY_SESSION_ID_LEN));
    ev.os_version = Some("b".repeat(MAX_TELEMETRY_OS_VERSION_LEN));
    ev.detail = Some("line1\nline2\t".to_owned() + &"c".repeat(MAX_TELEMETRY_DETAIL_LEN - 12));
    ev.metrics_json = Some(json!({
        "frames": 120,
        "dropped": 0,
        "tags": ["audio", "opus", 48000, true, null],
        "nested": { "bitrate": 64000, "codec": "opus", "fec": true, "extra": null }
    }));
    assert!(validate_telemetry_event(&ev).is_ok());
    assert!(
        validate_telemetry_batch(&TelemetryBatchRequest {
            events: vec![ev.clone()],
        })
        .is_ok()
    );

    // session_id: 64 vs 65 chars + control chars + NUL
    let mut bad = base_telemetry_event();
    bad.session_id = Some("я".repeat(MAX_TELEMETRY_SESSION_ID_LEN));
    assert!(validate_telemetry_event(&bad).is_ok());
    bad.session_id = Some("s".repeat(MAX_TELEMETRY_SESSION_ID_LEN + 1));
    assert!(validate_telemetry_event(&bad).is_err());
    bad.session_id = Some("sess\nid".to_owned());
    assert!(validate_telemetry_event(&bad).is_err());
    bad.session_id = Some("sess\0id".to_owned());
    assert!(validate_telemetry_event(&bad).is_err());

    // os_version: 64 vs 65 chars + control chars
    let mut bad = base_telemetry_event();
    bad.os_version = Some("o".repeat(MAX_TELEMETRY_OS_VERSION_LEN));
    assert!(validate_telemetry_event(&bad).is_ok());
    bad.os_version = Some("o".repeat(MAX_TELEMETRY_OS_VERSION_LEN + 1));
    assert!(validate_telemetry_event(&bad).is_err());
    bad.os_version = Some("Linux\t6.8".to_owned());
    assert!(validate_telemetry_event(&bad).is_err());
    bad.os_version = Some("Linux\x006.8".to_owned());
    assert!(validate_telemetry_event(&bad).is_err());

    // detail: 512 vs 513 chars, newline allowed, NUL rejected
    let mut bad = base_telemetry_event();
    bad.detail = Some("d".repeat(MAX_TELEMETRY_DETAIL_LEN));
    assert!(validate_telemetry_event(&bad).is_ok());
    bad.detail = Some("d".repeat(MAX_TELEMETRY_DETAIL_LEN + 1));
    assert!(validate_telemetry_event(&bad).is_err());
    bad.detail = Some("line1\nline2\r\n\tindented".to_owned());
    assert!(validate_telemetry_event(&bad).is_ok());
    bad.detail = Some("has\0nul".to_owned());
    assert!(validate_telemetry_event(&bad).is_err());

    // metrics_json: non-objects rejected
    for non_obj in [
        json!([]),
        json!([1, 2, 3]),
        json!("scalar"),
        json!(42),
        json!(true),
        Value::Null,
    ] {
        let mut bad = base_telemetry_event();
        bad.metrics_json = Some(non_obj);
        assert!(validate_telemetry_event(&bad).is_err());
    }

    // metrics_json: depth > 2 rejected
    for too_deep in [
        json!({ "a": { "b": { "c": 1 } } }),
        json!({ "a": { "b": [1, 2] } }),
        json!({ "a": [[1]] }),
        json!({ "a": [{ "b": 1 }] }),
    ] {
        let mut bad = base_telemetry_event();
        bad.metrics_json = Some(too_deep);
        assert!(validate_telemetry_event(&bad).is_err());
    }

    // metrics_json: empty object & exact key limit (32 vs 33)
    let mut ok = base_telemetry_event();
    ok.metrics_json = Some(json!({}));
    assert!(validate_telemetry_event(&ok).is_ok());
    ok.metrics_json = Some(json_object_with_n_keys(MAX_TELEMETRY_METRICS_JSON_KEYS));
    assert!(validate_telemetry_event(&ok).is_ok());
    let mut bad = base_telemetry_event();
    bad.metrics_json = Some(json_object_with_n_keys(MAX_TELEMETRY_METRICS_JSON_KEYS + 1));
    assert!(validate_telemetry_event(&bad).is_err());

    // metrics_json: exact serialized byte limit (2048 vs 2049)
    let mut ok = base_telemetry_event();
    ok.metrics_json = Some(json_object_with_exact_serialized_bytes(
        MAX_TELEMETRY_METRICS_JSON_BYTES,
    ));
    assert!(validate_telemetry_event(&ok).is_ok());
    let mut bad = base_telemetry_event();
    bad.metrics_json = Some(json_object_with_exact_serialized_bytes(
        MAX_TELEMETRY_METRICS_JSON_BYTES + 1,
    ));
    assert!(validate_telemetry_event(&bad).is_err());

    // metrics_json: NUL inside string value or key rejected
    let mut bad = base_telemetry_event();
    bad.metrics_json = Some(json!({ "msg": "bad\0val" }));
    assert!(validate_telemetry_event(&bad).is_err());
    bad.metrics_json = Some(json!({ "bad\0key": 1 }));
    assert!(validate_telemetry_event(&bad).is_err());
}

#[test]
fn admin_telemetry_and_diagnostic_dtos_serde_roundtrip() {
    let user_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();
    let ts = sample_ts();

    let events_resp = AdminTelemetryEventsResponse {
        events: vec![AdminTelemetryEventDto {
            id: 42,
            user_id,
            username: "alice".to_owned(),
            kind: "audio_glitch".to_owned(),
            occurred_at: ts,
            received_at: ts,
            rtt_ms: Some(30),
            jitter_ms: Some(3),
            packet_loss_pct: Some(0.5),
            message_e2e_ms: None,
            error_code: None,
            client_version: Some("0.3.0".to_owned()),
            platform: Some("linux".to_owned()),
            call_id: Some(call_id),
            session_id: Some("sess-1".to_owned()),
            os_version: Some("Ubuntu 24.04".to_owned()),
            detail: Some("underrun x2".to_owned()),
            metrics_json: Some(json!({ "underruns": 2 })),
        }],
        next_cursor: Some(41),
    };
    let roundtrip: AdminTelemetryEventsResponse =
        serde_json::from_str(&serde_json::to_string(&events_resp).unwrap()).unwrap();
    assert_eq!(roundtrip, events_resp);

    for (kind, s) in [
        (DiagnosticReportKind::Crash, "crash"),
        (DiagnosticReportKind::ManualBundle, "manual_bundle"),
    ] {
        assert_eq!(kind.as_str(), s);
        assert_eq!(DiagnosticReportKind::from_str_opt(s), Some(kind));
        let json = serde_json::to_string(&kind).unwrap();
        assert_eq!(json, format!("\"{s}\""));
        assert_eq!(
            serde_json::from_str::<DiagnosticReportKind>(&json).unwrap(),
            kind
        );
    }
    assert_eq!(DiagnosticReportKind::from_str_opt("other"), None);
    assert!(serde_json::from_str::<DiagnosticReportKind>("\"other\"").is_err());

    let diag_resp = DiagnosticReportResponse {
        id: 10,
        received_at: ts,
    };
    assert_eq!(
        serde_json::from_str::<DiagnosticReportResponse>(
            &serde_json::to_string(&diag_resp).unwrap()
        )
        .unwrap(),
        diag_resp
    );

    let list_resp = AdminDiagnosticReportsResponse {
        reports: vec![AdminDiagnosticReportSummaryDto {
            id: 10,
            user_id,
            username: "alice".to_owned(),
            kind: DiagnosticReportKind::Crash,
            occurred_at: ts,
            received_at: ts,
            client_version: Some("0.3.0".to_owned()),
            platform: Some("linux".to_owned()),
            os_version: Some("Ubuntu 24.04".to_owned()),
            call_id: Some(call_id),
            summary: "Panic in renderer".to_owned(),
            log_excerpt_bytes: 1024,
            metadata_json: Some(json!({ "gpu": "mesa" })),
        }],
        next_cursor: Some(9),
    };
    assert_eq!(
        serde_json::from_str::<AdminDiagnosticReportsResponse>(
            &serde_json::to_string(&list_resp).unwrap()
        )
        .unwrap(),
        list_resp
    );

    let detail = AdminDiagnosticReportDetailDto {
        id: 10,
        user_id,
        username: "alice".to_owned(),
        kind: DiagnosticReportKind::ManualBundle,
        occurred_at: ts,
        received_at: ts,
        client_version: None,
        platform: None,
        os_version: None,
        call_id: None,
        summary: "Manual diagnostics".to_owned(),
        log_excerpt: "log line 1\nlog line 2".to_owned(),
        metadata_json: None,
    };
    assert_eq!(
        serde_json::from_str::<AdminDiagnosticReportDetailDto>(
            &serde_json::to_string(&detail).unwrap()
        )
        .unwrap(),
        detail
    );

    // Minimal DiagnosticReportRequest JSON without optional fields.
    let minimal_json = r#"{
        "kind": "crash",
        "occurred_at": "2026-12-31T16:00:00Z",
        "summary": "Unhandled panic",
        "log_excerpt": "backtrace..."
    }"#;
    let minimal_req: DiagnosticReportRequest = serde_json::from_str(minimal_json).unwrap();
    assert_eq!(minimal_req.kind, DiagnosticReportKind::Crash);
    assert_eq!(minimal_req.client_version, None);
    assert_eq!(minimal_req.platform, None);
    assert_eq!(minimal_req.os_version, None);
    assert_eq!(minimal_req.call_id, None);
    assert_eq!(minimal_req.metadata_json, None);
    assert!(validate_diagnostic_report(&minimal_req).is_ok());

    // Unknown kind in DiagnosticReportRequest fails deserialization.
    let bad_kind_json = r#"{
        "kind": "hang",
        "occurred_at": "2026-12-31T16:00:00Z",
        "summary": "UI hang",
        "log_excerpt": ""
    }"#;
    assert!(serde_json::from_str::<DiagnosticReportRequest>(bad_kind_json).is_err());
}

#[test]
fn diagnostic_report_validation_boundaries_and_negatives() {
    let valid = base_diagnostic_request();
    assert!(validate_diagnostic_report(&valid).is_ok());

    // Empty / whitespace-only summary
    for empty in ["", "   ", "\t\n  "] {
        let mut req = base_diagnostic_request();
        req.summary = empty.to_owned();
        assert_eq!(
            validate_diagnostic_report(&req),
            Err(ValidationError::EmptyField("summary"))
        );
    }

    // Summary NUL
    let mut req = base_diagnostic_request();
    req.summary = "crash\0detail".to_owned();
    assert!(matches!(
        validate_diagnostic_report(&req),
        Err(ValidationError::InvalidCharacters {
            field: "summary",
            ..
        })
    ));

    // Summary length: 256 vs 257 chars
    let mut req = base_diagnostic_request();
    req.summary = "s".repeat(MAX_DIAGNOSTIC_SUMMARY_LEN);
    assert!(validate_diagnostic_report(&req).is_ok());
    req.summary = "s".repeat(MAX_DIAGNOSTIC_SUMMARY_LEN + 1);
    assert!(matches!(
        validate_diagnostic_report(&req),
        Err(ValidationError::InvalidLength {
            field: "summary",
            max: MAX_DIAGNOSTIC_SUMMARY_LEN,
            ..
        })
    ));

    // log_excerpt: empty OK, 128 KiB OK, 128 KiB + 1 Err, NUL Err
    let mut req = base_diagnostic_request();
    req.log_excerpt = String::new();
    assert!(validate_diagnostic_report(&req).is_ok());
    req.log_excerpt = "L".repeat(MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES);
    assert!(validate_diagnostic_report(&req).is_ok());
    req.log_excerpt = "L".repeat(MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES + 1);
    assert!(matches!(
        validate_diagnostic_report(&req),
        Err(ValidationError::InvalidLength {
            field: "log_excerpt",
            max: MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES,
            ..
        })
    ));
    req.log_excerpt = "ok\nline\0bad".to_owned();
    assert!(matches!(
        validate_diagnostic_report(&req),
        Err(ValidationError::InvalidCharacters {
            field: "log_excerpt",
            ..
        })
    ));

    // client_version / platform (32 chars, no control chars)
    let mut req = base_diagnostic_request();
    req.client_version = Some("v".repeat(MAX_TELEMETRY_META_LEN));
    assert!(validate_diagnostic_report(&req).is_ok());
    req.client_version = Some("v".repeat(MAX_TELEMETRY_META_LEN + 1));
    assert!(validate_diagnostic_report(&req).is_err());
    req.client_version = Some("0.3\n0".to_owned());
    assert!(validate_diagnostic_report(&req).is_err());

    let mut req = base_diagnostic_request();
    req.platform = Some("p".repeat(MAX_TELEMETRY_META_LEN));
    assert!(validate_diagnostic_report(&req).is_ok());
    req.platform = Some("p".repeat(MAX_TELEMETRY_META_LEN + 1));
    assert!(validate_diagnostic_report(&req).is_err());
    req.platform = Some("win\x1f".to_owned());
    assert!(validate_diagnostic_report(&req).is_err());

    // os_version (64 chars, no control chars)
    let mut req = base_diagnostic_request();
    req.os_version = Some("o".repeat(MAX_TELEMETRY_OS_VERSION_LEN));
    assert!(validate_diagnostic_report(&req).is_ok());
    req.os_version = Some("o".repeat(MAX_TELEMETRY_OS_VERSION_LEN + 1));
    assert!(validate_diagnostic_report(&req).is_err());
    req.os_version = Some("macOS\t15".to_owned());
    assert!(validate_diagnostic_report(&req).is_err());

    // metadata_json: non-object, depth > 2, >32 keys, 4096 vs 4097 bytes, NUL
    for non_obj in [
        json!([]),
        json!("str"),
        json!(123),
        json!(false),
        Value::Null,
    ] {
        let mut req = base_diagnostic_request();
        req.metadata_json = Some(non_obj);
        assert!(matches!(
            validate_diagnostic_report(&req),
            Err(ValidationError::InvalidJson {
                field: "metadata_json",
                ..
            })
        ));
    }

    for too_deep in [
        json!({ "a": { "b": { "c": "d" } } }),
        json!({ "a": [[1, 2]] }),
        json!({ "a": [{ "k": "v" }] }),
    ] {
        let mut req = base_diagnostic_request();
        req.metadata_json = Some(too_deep);
        assert!(matches!(
            validate_diagnostic_report(&req),
            Err(ValidationError::InvalidJson {
                field: "metadata_json",
                ..
            })
        ));
    }

    let mut req = base_diagnostic_request();
    req.metadata_json = Some(json_object_with_n_keys(MAX_TELEMETRY_METRICS_JSON_KEYS));
    assert!(validate_diagnostic_report(&req).is_ok());
    req.metadata_json = Some(json_object_with_n_keys(MAX_TELEMETRY_METRICS_JSON_KEYS + 1));
    assert!(matches!(
        validate_diagnostic_report(&req),
        Err(ValidationError::InvalidLength {
            field: "metadata_json",
            max: MAX_TELEMETRY_METRICS_JSON_KEYS,
            ..
        })
    ));

    let mut req = base_diagnostic_request();
    req.metadata_json = Some(json_object_with_exact_serialized_bytes(
        MAX_DIAGNOSTIC_METADATA_JSON_BYTES,
    ));
    assert!(validate_diagnostic_report(&req).is_ok());
    req.metadata_json = Some(json_object_with_exact_serialized_bytes(
        MAX_DIAGNOSTIC_METADATA_JSON_BYTES + 1,
    ));
    assert!(matches!(
        validate_diagnostic_report(&req),
        Err(ValidationError::InvalidLength {
            field: "metadata_json",
            max: MAX_DIAGNOSTIC_METADATA_JSON_BYTES,
            ..
        })
    ));

    let mut req = base_diagnostic_request();
    req.metadata_json = Some(json!({ "k": "bad\0value" }));
    assert!(matches!(
        validate_diagnostic_report(&req),
        Err(ValidationError::InvalidCharacters {
            field: "metadata_json",
            ..
        })
    ));
}

#[test]
fn ws_frames_negative_and_boundary_deserialization() {
    let call_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();

    // Unknown `type` tags fail on both ClientWsFrame and ServerWsFrame.
    assert!(serde_json::from_str::<ClientWsFrame>(r#"{"type":"unknown_frame"}"#).is_err());
    assert!(serde_json::from_str::<ServerWsFrame>(r#"{"type":"unknown_frame"}"#).is_err());

    // Missing `type` tag fails.
    assert!(serde_json::from_str::<ClientWsFrame>(r#"{"seq":1}"#).is_err());
    assert!(serde_json::from_str::<ServerWsFrame>(r#"{"seq":1}"#).is_err());

    // Non-object JSON values fail.
    for raw in ["[]", "\"ping\"", "123", "true", "null", "{invalid"] {
        assert!(serde_json::from_str::<ClientWsFrame>(raw).is_err());
        assert!(serde_json::from_str::<ServerWsFrame>(raw).is_err());
    }

    // Missing required fields fail.
    assert!(serde_json::from_str::<ClientWsFrame>(r#"{"type":"hello"}"#).is_err());
    assert!(serde_json::from_str::<ClientWsFrame>(r#"{"type":"typing"}"#).is_err());
    assert!(
        serde_json::from_str::<ClientWsFrame>(&format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{call_id}"}}"#
        ))
        .is_err()
    );
    assert!(serde_json::from_str::<ServerWsFrame>(r#"{"type":"pong"}"#).is_err());
    assert!(
        serde_json::from_str::<ServerWsFrame>(&format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","rtt_ms":10}}"#
        ))
        .is_err()
    );
    assert!(
        serde_json::from_str::<ServerWsFrame>(&format!(
            r#"{{"type":"message_edited","chat_id":"{call_id}","event_seq":1,"message_id":"{user_id}"}}"#
        ))
        .is_err()
    );

    // Invalid UUIDs fail.
    assert!(
        serde_json::from_str::<ClientWsFrame>(r#"{"type":"typing","chat_id":"not-a-uuid"}"#)
            .is_err()
    );
    assert!(
        serde_json::from_str::<ClientWsFrame>(
            r#"{"type":"call_peer_telemetry","call_id":"12345","rtt_ms":10}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<ServerWsFrame>(
            r#"{"type":"session_revoked","session_id":"not-a-uuid"}"#
        )
        .is_err()
    );

    // Extra unknown fields are tolerated for forward compatibility.
    let client_with_extra: ClientWsFrame =
        serde_json::from_str(r#"{"type":"ping","seq":7,"future_field":"ignored","extra_num":99}"#)
            .unwrap();
    assert_eq!(client_with_extra, ClientWsFrame::Ping { seq: 7 });

    let server_with_extra: ServerWsFrame = serde_json::from_str(&format!(
        r#"{{"type":"typing","chat_id":"{call_id}","user_id":"{user_id}","future_flag":true}}"#
    ))
    .unwrap();
    assert_eq!(
        server_with_extra,
        ServerWsFrame::Typing {
            chat_id: call_id,
            user_id,
        }
    );

    // Boundary values for rtt_ms, vad_threshold_db_tenths, and mic_gain_permille.
    let min_client: ClientWsFrame = serde_json::from_str(&format!(
        r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","rtt_ms":0,"vad_threshold_db_tenths":{VAD_THRESHOLD_MIN_TENTHS},"mic_gain_permille":0}}"#
    ))
    .unwrap();
    assert_eq!(
        min_client,
        ClientWsFrame::CallPeerTelemetry {
            call_id,
            rtt_ms: 0,
            vad_threshold_db_tenths: Some(VAD_THRESHOLD_MIN_TENTHS),
            mic_gain_permille: Some(0),
        }
    );

    let max_client: ClientWsFrame = serde_json::from_str(&format!(
        r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","rtt_ms":{CALL_TELEMETRY_MAX_RTT_MS},"vad_threshold_db_tenths":{VAD_THRESHOLD_MAX_TENTHS},"mic_gain_permille":{MIC_GAIN_MAX_PERMILLE}}}"#
    ))
    .unwrap();
    assert_eq!(
        max_client,
        ClientWsFrame::CallPeerTelemetry {
            call_id,
            rtt_ms: CALL_TELEMETRY_MAX_RTT_MS,
            vad_threshold_db_tenths: Some(VAD_THRESHOLD_MAX_TENTHS),
            mic_gain_permille: Some(MIC_GAIN_MAX_PERMILLE),
        }
    );

    // Numeric type bounds: negative / overflow rejected by serde.
    assert!(
        serde_json::from_str::<ClientWsFrame>(&format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","rtt_ms":-1}}"#
        ))
        .is_err()
    );
    assert!(
        serde_json::from_str::<ClientWsFrame>(&format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","rtt_ms":4294967296}}"#
        ))
        .is_err()
    );
    assert!(
        serde_json::from_str::<ClientWsFrame>(&format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","rtt_ms":10,"vad_threshold_db_tenths":-32769}}"#
        ))
        .is_err()
    );
    assert!(
        serde_json::from_str::<ClientWsFrame>(&format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","rtt_ms":10,"vad_threshold_db_tenths":32768}}"#
        ))
        .is_err()
    );
    assert!(
        serde_json::from_str::<ClientWsFrame>(&format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","rtt_ms":10,"mic_gain_permille":-1}}"#
        ))
        .is_err()
    );
    assert!(
        serde_json::from_str::<ClientWsFrame>(&format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","rtt_ms":10,"mic_gain_permille":65536}}"#
        ))
        .is_err()
    );

    // ServerWsFrame boundary & overflow checks.
    let server_extremes: ServerWsFrame = serde_json::from_str(&format!(
        r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","user_id":"{user_id}","rtt_ms":{},"vad_threshold_db_tenths":{},"mic_gain_permille":{}}}"#,
        u32::MAX,
        i16::MIN,
        u16::MAX,
    ))
    .unwrap();
    assert_eq!(
        server_extremes,
        ServerWsFrame::CallPeerTelemetry {
            call_id,
            user_id,
            rtt_ms: u32::MAX,
            vad_threshold_db_tenths: Some(i16::MIN),
            mic_gain_permille: Some(u16::MAX),
        }
    );
    assert!(
        serde_json::from_str::<ServerWsFrame>(&format!(
            r#"{{"type":"call_peer_telemetry","call_id":"{call_id}","user_id":"{user_id}","rtt_ms":-5}}"#
        ))
        .is_err()
    );
    assert!(
        serde_json::from_str::<ServerWsFrame>(&format!(
            r#"{{"type":"call_remote_audio_control","call_id":"{call_id}","actor_user_id":"{user_id}","target_user_id":"{user_id}","vad_threshold_db_tenths":40000}}"#
        ))
        .is_err()
    );
}
