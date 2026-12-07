//! Socket.IO argument values: JSON plus binary blobs anywhere in the tree
//! (JS `Buffer` / `ArrayBuffer`), carried as attachments on the wire.

use serde_json::{Map, Number, Value};

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Data {
    #[default]
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Binary(Vec<u8>),
    Array(Vec<Data>),
    Object(Vec<(String, Data)>),
}

impl Data {
    pub fn has_binary(&self) -> bool {
        match self {
            Data::Binary(_) => true,
            Data::Array(a) => a.iter().any(Data::has_binary),
            Data::Object(o) => o.iter().any(|(_, v)| v.has_binary()),
            _ => false,
        }
    }

    /// The JSON value, if this tree contains no binary.
    pub fn to_json(&self) -> Option<Value> {
        Some(match self {
            Data::Null => Value::Null,
            Data::Bool(b) => Value::Bool(*b),
            Data::Number(n) => Value::Number(n.clone()),
            Data::String(s) => Value::String(s.clone()),
            Data::Binary(_) => return None,
            Data::Array(a) => Value::Array(a.iter().map(Data::to_json).collect::<Option<_>>()?),
            Data::Object(o) => Value::Object(o.iter().map(|(k, v)| Some((k.clone(), v.to_json()?))).collect::<Option<Map<_, _>>>()?),
        })
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Data::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Data::Binary(b) => Some(b),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Data> {
        match self {
            Data::Object(o) => o.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Replace binaries with `{"_placeholder":true,"num":n}` (socket.io-parser `deconstructPacket`).
    pub(crate) fn deconstruct(&self, buffers: &mut Vec<Vec<u8>>) -> Value {
        match self {
            Data::Binary(b) => {
                let num = buffers.len();
                buffers.push(b.clone());
                serde_json::json!({"_placeholder": true, "num": num})
            }
            Data::Array(a) => Value::Array(a.iter().map(|d| d.deconstruct(buffers)).collect()),
            Data::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), v.deconstruct(buffers))).collect()),
            other => other.to_json().unwrap(),
        }
    }

    /// Inverse of [`Data::deconstruct`] (`reconstructPacket`). Errors on an out-of-range placeholder.
    pub(crate) fn reconstruct(v: Value, buffers: &[Vec<u8>]) -> Result<Data, String> {
        Ok(match v {
            Value::Object(o) if o.get("_placeholder") == Some(&Value::Bool(true)) => {
                let num = o.get("num").and_then(Value::as_u64).ok_or("illegal attachments")? as usize;
                Data::Binary(buffers.get(num).ok_or("illegal attachments")?.clone())
            }
            Value::Array(a) => Data::Array(a.into_iter().map(|x| Data::reconstruct(x, buffers)).collect::<Result<_, _>>()?),
            Value::Object(o) => Data::Object(o.into_iter().map(|(k, x)| Ok((k, Data::reconstruct(x, buffers)?))).collect::<Result<_, String>>()?),
            other => Data::from(other),
        })
    }
}

impl From<Value> for Data {
    fn from(v: Value) -> Self {
        match v {
            Value::Null => Data::Null,
            Value::Bool(b) => Data::Bool(b),
            Value::Number(n) => Data::Number(n),
            Value::String(s) => Data::String(s),
            Value::Array(a) => Data::Array(a.into_iter().map(Data::from).collect()),
            Value::Object(o) => Data::Object(o.into_iter().map(|(k, v)| (k, Data::from(v))).collect()),
        }
    }
}

impl From<Vec<u8>> for Data {
    fn from(b: Vec<u8>) -> Self {
        Data::Binary(b)
    }
}

impl From<&str> for Data {
    fn from(s: &str) -> Self {
        Data::String(s.to_owned())
    }
}

impl From<String> for Data {
    fn from(s: String) -> Self {
        Data::String(s)
    }
}
