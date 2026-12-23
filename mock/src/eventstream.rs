// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// AWS event stream framing (`application/vnd.amazon.eventstream`): what Bedrock's ConverseStream and
// InvokeModelWithResponseStream answer with instead of SSE. Encoding only, and only the string headers
// Bedrock sends. Every frame is built once at boot, so nothing here is on the hot path.
//
// One message: total length (u32), headers length (u32), CRC-32 of those eight bytes (u32), headers,
// payload, CRC-32 of everything before it (u32). Integers are big-endian. A header is a one byte name
// length, the name, a value type (7 = string), a two byte value length, the value.

use hyper::body::Bytes;

pub const CONTENT_TYPE: &str = "application/vnd.amazon.eventstream";

/// CRC-32 (IEEE, reflected), the checksum the framing specifies. Bit by bit: it runs at boot only.
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, b| {
        (0..8).fold(crc ^ u32::from(*b), |c, _| {
            (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())
        })
    })
}

fn message(headers: &[(&str, &str)], payload: &[u8]) -> Bytes {
    let mut encoded = Vec::new();
    for (name, value) in headers {
        encoded.push(name.len() as u8);
        encoded.extend_from_slice(name.as_bytes());
        encoded.push(7);
        encoded.extend_from_slice(&(value.len() as u16).to_be_bytes());
        encoded.extend_from_slice(value.as_bytes());
    }
    let total = 16 + encoded.len() + payload.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
    out.extend_from_slice(&crc32(&out).to_be_bytes());
    out.extend_from_slice(&encoded);
    out.extend_from_slice(payload);
    out.extend_from_slice(&crc32(&out).to_be_bytes());
    Bytes::from(out)
}

/// One Bedrock stream event: its name in `:event-type`, its JSON as the payload.
pub fn event(name: &str, json: &str) -> Bytes {
    message(
        &[
            (":event-type", name),
            (":content-type", "application/json"),
            (":message-type", "event"),
        ],
        json.as_bytes(),
    )
}

/// One InvokeModelWithResponseStream chunk: the model's own stream event, base64 in `bytes`.
pub fn invoke_chunk(json: &str) -> Bytes {
    event(
        "chunk",
        &format!(r#"{{"bytes":"{}"}}"#, base64(json.as_bytes())),
    )
}

/// Standard base64 with padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let n = (0..3).fold(0u32, |n, i| {
            (n << 8) | u32::from(group.get(i).copied().unwrap_or(0))
        });
        for i in 0..4 {
            if i <= group.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i)) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Split a body back into (event type, payload), checking both checksums of every message.
#[cfg(test)]
pub fn decode(mut body: &[u8]) -> Vec<(String, Vec<u8>)> {
    let word = |b: &[u8], at: usize| u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    let mut out = Vec::new();
    while !body.is_empty() {
        let total = word(body, 0) as usize;
        let headers_end = 12 + word(body, 4) as usize;
        assert_eq!(crc32(&body[..8]), word(body, 8), "prelude checksum");
        assert_eq!(
            crc32(&body[..total - 4]),
            word(body, total - 4),
            "message checksum"
        );
        let (mut at, mut kind) = (12, String::new());
        while at < headers_end {
            let name_end = at + 1 + body[at] as usize;
            let name = &body[at + 1..name_end];
            assert_eq!(body[name_end], 7, "every header is a string");
            let len = u16::from_be_bytes([body[name_end + 1], body[name_end + 2]]) as usize;
            let value = &body[name_end + 3..name_end + 3 + len];
            if name == b":event-type" {
                kind = String::from_utf8_lossy(value).into_owned();
            }
            at = name_end + 3 + len;
        }
        out.push((kind, body[headers_end..total - 4].to_vec()));
        body = &body[total..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // The framing's published vectors: the CRC-32 check value and the empty message.
    #[test]
    fn the_framing_matches_the_published_vectors() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(
            &message(&[], b"")[..],
            [
                0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x05, 0xc2, 0x48, 0xeb, 0x7d, 0x98,
                0xc8, 0xff
            ]
        );
    }

    #[test]
    fn base64_pads_every_remainder() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), coded);
        }
    }

    #[test]
    fn events_decode_back_to_their_name_and_payload() {
        let mut body = event("messageStart", r#"{"role":"assistant"}"#).to_vec();
        body.extend_from_slice(&invoke_chunk("{}"));
        assert_eq!(
            decode(&body),
            vec![
                (
                    "messageStart".to_string(),
                    br#"{"role":"assistant"}"#.to_vec()
                ),
                ("chunk".to_string(), br#"{"bytes":"e30="}"#.to_vec()),
            ]
        );
    }
}
