//! SQL values, column types, and the on-disk tuple (row) encoding.

use serde::{Deserialize, Serialize};
use std::fmt;

/// A column's declared type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataType {
    Int,
    Text,
    Bool,
    /// Arbitrary binary data.
    Blob,
    /// 64-bit floating point.
    Real,
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DataType::Int => write!(f, "INT"),
            DataType::Text => write!(f, "TEXT"),
            DataType::Bool => write!(f, "BOOL"),
            DataType::Blob => write!(f, "BLOB"),
            DataType::Real => write!(f, "REAL"),
        }
    }
}

/// A runtime SQL value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Text(String),
    Bool(bool),
    Blob(Vec<u8>),
    Float(f64),
}

impl Value {
    /// The value's type, or `None` for `NULL` (which has no concrete type).
    pub fn data_type(&self) -> Option<DataType> {
        match self {
            Value::Null => None,
            Value::Int(_) => Some(DataType::Int),
            Value::Text(_) => Some(DataType::Text),
            Value::Bool(_) => Some(DataType::Bool),
            Value::Blob(_) => Some(DataType::Blob),
            Value::Float(_) => Some(DataType::Real),
        }
    }

    /// SQL "truthiness" of this value when used as a predicate result.
    /// `NULL` is treated as not-true (false), which is sufficient for `WHERE`.
    pub fn is_truthy(&self) -> bool {
        matches!(self, Value::Bool(true))
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => write!(f, "NULL"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Text(s) => write!(f, "{s}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Float(x) => write!(f, "{x}"),
            Value::Blob(b) => {
                write!(f, "X'")?;
                for byte in b {
                    write!(f, "{byte:02x}")?;
                }
                write!(f, "'")
            }
        }
    }
}

/// Decode a hex string (as in a SQL `X'..'` literal) into bytes.
pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Errors from tuple decoding.
#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("tuple is truncated or malformed")]
    Truncated,
    #[error("invalid utf-8 in TEXT value")]
    BadUtf8,
}

/// Encode a row of values into the on-disk tuple format.
///
/// Layout: a null bitmap (`ceil(n/8)` bytes, bit set = NULL) followed by the
/// non-null values in column order. `Int` → 8-byte LE; `Bool` → 1 byte;
/// `Text` → `u32` length + UTF-8 bytes.
pub fn encode_row(values: &[Value]) -> Vec<u8> {
    let n = values.len();
    let bitmap_len = n.div_ceil(8);
    let mut out = vec![0u8; bitmap_len];
    for (i, v) in values.iter().enumerate() {
        if matches!(v, Value::Null) {
            out[i / 8] |= 1 << (i % 8);
            continue;
        }
        match v {
            Value::Null => unreachable!(),
            Value::Int(x) => out.extend_from_slice(&x.to_le_bytes()),
            Value::Float(x) => out.extend_from_slice(&x.to_le_bytes()),
            Value::Bool(b) => out.push(*b as u8),
            Value::Text(s) => {
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Value::Blob(b) => {
                out.extend_from_slice(&(b.len() as u32).to_le_bytes());
                out.extend_from_slice(b);
            }
        }
    }
    out
}

/// Decode a tuple produced by [`encode_row`], given the column types.
pub fn decode_row(bytes: &[u8], types: &[DataType]) -> Result<Vec<Value>, CodecError> {
    let n = types.len();
    let bitmap_len = n.div_ceil(8);
    if bytes.len() < bitmap_len {
        return Err(CodecError::Truncated);
    }
    let bitmap = &bytes[..bitmap_len];
    let mut pos = bitmap_len;
    let mut out = Vec::with_capacity(n);
    for (i, ty) in types.iter().enumerate() {
        let is_null = (bitmap[i / 8] >> (i % 8)) & 1 == 1;
        if is_null {
            out.push(Value::Null);
            continue;
        }
        match ty {
            DataType::Int => {
                let end = pos + 8;
                let raw = bytes.get(pos..end).ok_or(CodecError::Truncated)?;
                out.push(Value::Int(i64::from_le_bytes(raw.try_into().unwrap())));
                pos = end;
            }
            DataType::Bool => {
                let b = *bytes.get(pos).ok_or(CodecError::Truncated)?;
                out.push(Value::Bool(b != 0));
                pos += 1;
            }
            DataType::Real => {
                let raw = bytes.get(pos..pos + 8).ok_or(CodecError::Truncated)?;
                out.push(Value::Float(f64::from_le_bytes(raw.try_into().unwrap())));
                pos += 8;
            }
            DataType::Text => {
                let lraw = bytes.get(pos..pos + 4).ok_or(CodecError::Truncated)?;
                let len = u32::from_le_bytes(lraw.try_into().unwrap()) as usize;
                pos += 4;
                let sraw = bytes.get(pos..pos + len).ok_or(CodecError::Truncated)?;
                let s = std::str::from_utf8(sraw).map_err(|_| CodecError::BadUtf8)?;
                out.push(Value::Text(s.to_string()));
                pos += len;
            }
            DataType::Blob => {
                let lraw = bytes.get(pos..pos + 4).ok_or(CodecError::Truncated)?;
                let len = u32::from_le_bytes(lraw.try_into().unwrap()) as usize;
                pos += 4;
                let braw = bytes.get(pos..pos + len).ok_or(CodecError::Truncated)?;
                out.push(Value::Blob(braw.to_vec()));
                pos += len;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_all_types_and_nulls() {
        let types = [DataType::Int, DataType::Text, DataType::Bool, DataType::Int];
        let row = vec![
            Value::Int(-42),
            Value::Text("héllo".to_string()),
            Value::Bool(true),
            Value::Null,
        ];
        let bytes = encode_row(&row);
        assert_eq!(decode_row(&bytes, &types).unwrap(), row);
    }

    #[test]
    fn all_null_row_round_trips() {
        let types = [DataType::Int, DataType::Text];
        let row = vec![Value::Null, Value::Null];
        let bytes = encode_row(&row);
        assert_eq!(decode_row(&bytes, &types).unwrap(), row);
    }

    #[test]
    fn truncated_input_errors() {
        let types = [DataType::Int];
        assert!(matches!(
            decode_row(&[], &types),
            Err(CodecError::Truncated)
        ));
    }
}
