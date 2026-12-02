// Connection request envelope + framing, mirroring `packages/env/src/connection.ts` + protocol.md.

use dpi_env::connection::frame;

const REQUEST: u8 = 1;

#[test]
fn request_envelope_adds_op() {
    // {...json, op} ; payload appended
    let mut json = serde_json::Map::new();
    json.insert("op".to_string(), serde_json::Value::from("exec"));
    json.insert("cwd".to_string(), serde_json::Value::from("/work"));
    json.insert("env".to_string(), serde_json::json!({"A":"b"}));
    let f = frame(REQUEST, 5, &serde_json::Value::Object(json), b"raw");
    // length = 9 + body + payload
    let length = u32::from_be_bytes([f[0], f[1], f[2], f[3]]) as usize;
    assert_eq!(length, f.len() - 4);
    let type_ = f[4];
    let id = u32::from_be_bytes([f[5], f[6], f[7], f[8]]);
    let json_len = u32::from_be_bytes([f[9], f[10], f[11], f[12]]) as usize;
    assert_eq!(type_, REQUEST);
    assert_eq!(id, 5);
    let body: serde_json::Value = serde_json::from_slice(&f[13..13 + json_len]).unwrap();
    assert_eq!(body.get("op").and_then(|v| v.as_str()), Some("exec"));
    assert_eq!(body.get("cwd").and_then(|v| v.as_str()), Some("/work"));
    assert_eq!(&f[13 + json_len..], b"raw");
}

#[test]
fn big_endian_lengths() {
    let json = serde_json::json!({ "x": 1 });
    let f = frame(1, 0x01020304, &json, &[]);
    assert_eq!(&f[5..9], &[1, 2, 3, 4]);
    assert_eq!(f[4], 1); // type
}

#[test]
fn ping_frame_type_6() {
    let f = frame(6, 0, &serde_json::json!({}), &[]);
    assert_eq!(f[4], 6);
    let json_len = u32::from_be_bytes([f[9], f[10], f[11], f[12]]);
    assert_eq!(json_len, 2);
}

#[test]
fn cancel_frame_type_5() {
    let f = frame(5, 3, &serde_json::json!({}), &[]);
    assert_eq!(f[4], 5);
}

#[test]
fn is_connection_lost() {
    use dpi_env::connection::{RemoteError, is_connection_lost};
    let lost = RemoteError::lost("x");
    assert!(is_connection_lost(&lost));
    let refused = RemoteError::from_fields(serde_json::json!({ "code": "ENOENT", "message": "m" }));
    assert!(!is_connection_lost(&refused));
}

#[test]
fn node_platform_mapping() {
    use dpi_env::connection::{RemoteInfo, node_platform};
    let info = RemoteInfo {
        protocol: 1,
        version: "v".into(),
        os: "windows".into(),
        arch: "x86_64".into(),
        home: "h".into(),
        tmpdir: "t".into(),
        separator: "\\".into(),
        cwd: "c".into(),
        drive_cwds: Default::default(),
        pid: 1,
        features: None,
    };
    let p = node_platform(&info);
    assert_eq!(p.platform, "win32");
    assert_eq!(p.arch, "x64");
}
