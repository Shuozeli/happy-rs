//! socket.io-parser v4 (protocol 5): packet encode/decode with binary attachments.

use serde_json::Value;

use crate::data::Data;
use crate::engine::EioData;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketType {
    Connect = 0,
    Disconnect = 1,
    Event = 2,
    Ack = 3,
    ConnectError = 4,
    BinaryEvent = 5,
    BinaryAck = 6,
}

impl PacketType {
    fn from_digit(c: u8) -> Option<Self> {
        Some(match c {
            b'0' => Self::Connect,
            b'1' => Self::Disconnect,
            b'2' => Self::Event,
            b'3' => Self::Ack,
            b'4' => Self::ConnectError,
            b'5' => Self::BinaryEvent,
            b'6' => Self::BinaryAck,
            _ => return None,
        })
    }
}

/// Events a client may not emit (and a server may not send as event names).
pub const RESERVED_EVENTS: &[&str] = &["connect", "connect_error", "disconnect", "disconnecting", "newListener", "removeListener"];

#[derive(Debug, Clone, PartialEq)]
pub struct Packet {
    pub kind: PacketType,
    pub nsp: String,
    pub id: Option<u64>,
    pub data: Option<Data>,
}

impl Packet {
    pub fn new(kind: PacketType, nsp: &str, data: Option<Data>) -> Self {
        Self { kind, nsp: nsp.to_owned(), id: None, data }
    }

    /// `Encoder.encode`: one text frame, plus one binary frame per attachment.
    pub fn encode(&self) -> Vec<EioData> {
        let binary = matches!(self.kind, PacketType::Event | PacketType::Ack) && self.data.as_ref().is_some_and(Data::has_binary);
        let mut buffers = Vec::new();
        let json = self.data.as_ref().map(|d| d.deconstruct(&mut buffers));
        let kind = match (binary, self.kind) {
            (true, PacketType::Event) => PacketType::BinaryEvent,
            (true, PacketType::Ack) => PacketType::BinaryAck,
            (_, k) => k,
        };
        let mut s = (kind as u8).to_string();
        if binary {
            s.push_str(&buffers.len().to_string());
            s.push('-');
        }
        if !self.nsp.is_empty() && self.nsp != "/" {
            s.push_str(&self.nsp);
            s.push(',');
        }
        if let Some(id) = self.id {
            s.push_str(&id.to_string());
        }
        if let Some(j) = json {
            s.push_str(&j.to_string());
        }
        let mut out = vec![EioData::Text(s)];
        out.extend(buffers.into_iter().map(EioData::Binary));
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ParseError(pub String);

fn err(s: &str) -> ParseError {
    ParseError(s.to_owned())
}

/// `Decoder`: feed engine messages, get complete packets (binary ones after all attachments).
#[derive(Debug, Default)]
pub struct Decoder {
    pending: Option<(Packet, Value, usize, Vec<Vec<u8>>)>,
}

impl Decoder {
    pub fn add(&mut self, msg: EioData) -> Result<Option<Packet>, ParseError> {
        match msg {
            EioData::Text(s) => {
                if self.pending.is_some() {
                    return Err(err("got plaintext data when reconstructing a packet"));
                }
                let (mut p, raw, attachments) = decode_string(&s)?;
                match p.kind {
                    PacketType::BinaryEvent | PacketType::BinaryAck => {
                        p.kind = if p.kind == PacketType::BinaryEvent { PacketType::Event } else { PacketType::Ack };
                        let raw = raw.unwrap_or(Value::Null);
                        if attachments == 0 {
                            p.data = Some(Data::reconstruct(raw, &[]).map_err(ParseError)?);
                            Ok(Some(p))
                        } else {
                            self.pending = Some((p, raw, attachments, Vec::new()));
                            Ok(None)
                        }
                    }
                    _ => {
                        p.data = raw.map(Data::from);
                        Ok(Some(p))
                    }
                }
            }
            EioData::Binary(b) => {
                let Some((_, _, n, bufs)) = self.pending.as_mut() else {
                    return Err(err("got binary data when not reconstructing a packet"));
                };
                bufs.push(b);
                if bufs.len() < *n {
                    return Ok(None);
                }
                let (mut p, raw, _, bufs) = self.pending.take().unwrap();
                p.data = Some(Data::reconstruct(raw, &bufs).map_err(ParseError)?);
                Ok(Some(p))
            }
        }
    }

    /// Drop a half-received binary packet (`Decoder.destroy`).
    pub fn reset(&mut self) {
        self.pending = None;
    }
}

/// `decodeString` with the same validation as `Decoder.isPayloadValid`.
/// Returns the packet (data unset), the raw JSON payload if any, and the attachment count.
fn decode_string(s: &str) -> Result<(Packet, Option<Value>, usize), ParseError> {
    let b = s.as_bytes();
    let kind = b.first().and_then(|c| PacketType::from_digit(*c)).ok_or_else(|| err("unknown packet type"))?;
    let mut i = 1;
    let mut attachments = 0;
    if matches!(kind, PacketType::BinaryEvent | PacketType::BinaryAck) {
        let start = i;
        while i < b.len() && b[i] != b'-' {
            i += 1;
        }
        if i >= b.len() {
            return Err(err("Illegal attachments"));
        }
        attachments = s[start..i].parse().map_err(|_| err("Illegal attachments"))?;
        i += 1;
    }
    let mut nsp = "/".to_owned();
    if b.get(i) == Some(&b'/') {
        let start = i;
        while i < b.len() && b[i] != b',' {
            i += 1;
        }
        nsp = s[start..i].to_owned();
        if i < b.len() {
            i += 1; // skip ','
        }
    }
    let start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let id = if i > start { Some(s[start..i].parse().map_err(|_| err("invalid ack id"))?) } else { None };
    let raw = if i < b.len() { Some(serde_json::from_str::<Value>(&s[i..]).map_err(|_| err("invalid payload"))?) } else { None };
    let valid = match (kind, &raw) {
        (PacketType::Connect, r) => r.as_ref().is_none_or(Value::is_object),
        (PacketType::Disconnect, r) => r.is_none(),
        (PacketType::ConnectError, Some(r)) => r.is_string() || r.is_object(),
        (PacketType::Event | PacketType::BinaryEvent, Some(r)) => match r.as_array().and_then(|a| a.first()) {
            Some(Value::Number(_)) => true,
            Some(Value::String(n)) => !RESERVED_EVENTS.contains(&n.as_str()),
            _ => false,
        },
        (PacketType::Ack | PacketType::BinaryAck, Some(r)) => r.is_array(),
        _ => false,
    };
    if !valid {
        return Err(err("invalid payload"));
    }
    Ok((Packet { kind, nsp, id, data: None }, raw, attachments))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(p: &Packet) -> String {
        match &p.encode()[0] {
            EioData::Text(s) => s.clone(),
            _ => unreachable!(),
        }
    }

    fn decode_all(frames: Vec<EioData>) -> Packet {
        let mut d = Decoder::default();
        let mut out = None;
        for f in frames {
            out = d.add(f).unwrap();
        }
        out.unwrap()
    }

    #[test]
    fn text_round_trips() {
        for s in [
            "0", r#"0{"token":"t"}"#, r#"0/admin,{"sid":"x"}"#, r#"212["rpc-request",{"a":1}]"#, r#"3/admin,7["ok"]"#,
            r#"4{"message":"nope","data":{"x":1}}"#, "1", "1/admin,", r#"2[1,2]"#,
        ] {
            let p = decode_all(vec![EioData::Text(s.into())]);
            assert_eq!(text(&p), s, "{s}");
        }
    }

    #[test]
    fn validation_matches_js() {
        let mut d = Decoder::default();
        for bad in [r#"2["connect"]"#, r#"2{"a":1}"#, r#"3{"a":1}"#, r#"0"str""#, r#"1{"x":1}"#, "9", r#"2[true]"#, r#"51["x"]"#] {
            assert!(d.add(EioData::Text(bad.into())).is_err(), "{bad}");
            d.reset();
        }
    }

    #[test]
    fn binary_event_round_trip() {
        let data = Data::Array(vec![
            "upload".into(),
            Data::Object(vec![("name".into(), "f".into()), ("blob".into(), Data::Binary(vec![1, 2, 3])), ("more".into(), Data::Array(vec![Data::Binary(vec![9])]))]),
        ]);
        let mut p = Packet::new(PacketType::Event, "/files", Some(data.clone()));
        p.id = Some(4);
        let frames = p.encode();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0], EioData::Text(r#"52-/files,4["upload",{"name":"f","blob":{"_placeholder":true,"num":0},"more":[{"_placeholder":true,"num":1}]}]"#.into()));
        let back = decode_all(frames);
        assert_eq!((back.kind, back.nsp.as_str(), back.id, back.data), (PacketType::Event, "/files", Some(4), Some(data)));
    }

    #[test]
    fn binary_ack_and_zero_attachments() {
        let p = Packet { kind: PacketType::Ack, nsp: "/".into(), id: Some(1), data: Some(Data::Array(vec![Data::Binary(vec![])])) };
        assert_eq!(decode_all(p.encode()).data, p.data);
        let zero = decode_all(vec![EioData::Text(r#"50-["x",1]"#.into())]);
        assert_eq!(zero.data, Some(Data::from(json!(["x", 1]))));
    }

    #[test]
    fn decoder_state_errors() {
        let mut d = Decoder::default();
        assert!(d.add(EioData::Binary(vec![1])).is_err());
        assert!(d.add(EioData::Text(r#"51-["x",{"_placeholder":true,"num":0}]"#.into())).unwrap().is_none());
        assert!(d.add(EioData::Text("2[\"y\"]".into())).is_err());
    }
}
