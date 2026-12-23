//! Wire compatibility: unknown enum values, well-known types and proto3 JSON.

use cua_proto::env::v1::*;
use cua_proto::wkt;
use prost::Message;

#[test]
fn unknown_enum_values_survive_decoding() {
    // A newer peer may send enum values this build does not know; prost keeps
    // the raw i32 and the typed getter falls back to the default.
    let mut req = KeyboardPress::default();
    req.modifiers.push(9999);
    let decoded = KeyboardPress::decode(req.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.modifiers, vec![9999]);
    assert_eq!(Key::try_from(9999).ok(), None);
}

#[test]
fn wkt_types_are_wire_compatible_with_prost_types() {
    let ours = wkt::Timestamp {
        seconds: 1_767_225_600,
        nanos: 123,
    };
    let theirs = prost_types::Timestamp {
        seconds: 1_767_225_600,
        nanos: 123,
    };
    assert_eq!(ours.encode_to_vec(), theirs.encode_to_vec());
}

#[cfg(feature = "serde")]
mod json {
    use super::*;

    fn ts(seconds: i64, nanos: i32) -> wkt::Timestamp {
        wkt::Timestamp { seconds, nanos }
    }

    #[test]
    fn proto3_json_uses_camel_case_and_enum_names() {
        let req = PointerRequest {
            target: Some(InputTarget {
                delivery: Delivery::Foreground as i32,
                space: CoordinateSpace::Screen as i32,
                ..Default::default()
            }),
            action: Some(pointer_request::Action::Click(PointerClick {
                position: Some(Point { x: 1.0, y: 2.0 }),
                button: MouseButton::Right as i32,
                count: 2,
                modifiers: vec![Key::ControlLeft as i32],
            })),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["target"]["delivery"], "DELIVERY_FOREGROUND");
        assert_eq!(json["click"]["button"], "MOUSE_BUTTON_RIGHT");
        assert_eq!(json["click"]["modifiers"][0], "KEY_CONTROL_LEFT");
        let back: PointerRequest = serde_json::from_value(json).unwrap();
        assert_eq!(back, req);
    }

    #[test]
    fn json_int64_bytes_and_timestamps_follow_proto3_json() {
        let chunk = FileChunk {
            offset: 5,
            data: b"hi".to_vec(),
        };
        let json = serde_json::to_value(&chunk).unwrap();
        assert_eq!(json["offset"], "5"); // 64-bit ints are strings in proto3 JSON
        assert_eq!(json["data"], "aGk=");
        let start = ProcessStart {
            started_at: Some(ts(0, 5)),
            ..Default::default()
        };
        let json = serde_json::to_value(&start).unwrap();
        assert!(
            json["startedAt"]
                .as_str()
                .unwrap()
                .starts_with("1970-01-01T00:00:00.000000005")
        );
        let back: ProcessStart = serde_json::from_value(json).unwrap();
        assert_eq!(back, start);
    }
}

#[test]
fn audio_packet_magic_cannot_collide_with_length_prefixed_packets() {
    // Length-prefixed packets start with a big-endian u32 header length of
    // at most 1 MiB, so their first byte is always 0.
    let max_header_len: u32 = 1 << 20;
    assert_eq!(max_header_len.to_be_bytes()[0], 0);
    assert_ne!(cua_proto::AUDIO_PACKET_MAGIC[0], 0);
}
