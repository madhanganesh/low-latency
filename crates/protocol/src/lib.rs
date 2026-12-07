//! Messages exchanged between loadgen, gateway and mock exchange.
//!
//! The fields stay fixed for the whole project; only the encoding changes.
//! Step 0 uses newline-delimited JSON (`json` module). Step 3 adds a binary codec.

use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum Side {
    Buy = 1,
    Sell = 2,
}

/// Ack status; the numeric values match `msg_type` in the binary spec (2 = Ack, 3 = Reject).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum AckStatus {
    Accepted = 2,
    Rejected = 3,
}

/// Reject reason codes carried in `Ack::reason`.
pub mod reason {
    pub const OK: u8 = 0;
    /// Rejected by the mock exchange's random `--reject-rate`.
    pub const RANDOM: u8 = 1;
}

/// Space-padded 8-byte ASCII symbol. Fixed size so it maps directly to the binary layout later.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Symbol([u8; 8]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidSymbol;

impl fmt::Display for InvalidSymbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("symbol must be 1-8 printable ASCII characters")
    }
}

impl std::error::Error for InvalidSymbol {}

impl Symbol {
    pub fn new(s: &str) -> Result<Self, InvalidSymbol> {
        let valid = !s.is_empty() && s.len() <= 8 && s.bytes().all(|b| b.is_ascii_graphic());
        if !valid {
            return Err(InvalidSymbol);
        }
        let mut bytes = [b' '; 8];
        bytes[..s.len()].copy_from_slice(s.as_bytes());
        Ok(Self(bytes))
    }

    pub fn as_str(&self) -> &str {
        // Invariant: `new` only accepts ASCII, so the bytes are always valid UTF-8.
        std::str::from_utf8(&self.0)
            .expect("symbol bytes are ASCII")
            .trim_end()
    }

    pub fn as_bytes(&self) -> &[u8; 8] {
        &self.0
    }
}

impl fmt::Debug for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Symbol({:?})", self.as_str())
    }
}

impl Serialize for Symbol {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Symbol {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // A visitor (rather than deserializing into String) avoids an allocation per message.
        struct SymbolVisitor;
        impl Visitor<'_> for SymbolVisitor {
            type Value = Symbol;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a 1-8 character ASCII symbol")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Symbol, E> {
                Symbol::new(v).map_err(E::custom)
            }
        }
        d.deserialize_str(SymbolVisitor)
    }
}

/// Client -> gateway -> exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewOrder {
    pub client_order_id: u64,
    pub symbol: Symbol,
    pub side: Side,
    /// Price in ticks; never floats on the order path.
    pub price: i64,
    pub qty: u32,
    /// Loadgen's *intended* send time (CLOCK_MONOTONIC ns), echoed back in the ack.
    pub t0_ns: u64,
}

/// Exchange -> gateway -> client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    pub client_order_id: u64,
    pub exchange_order_id: u64,
    pub status: AckStatus,
    pub reason: u8,
    /// Echo of `NewOrder::t0_ns`.
    pub t0_ns: u64,
    /// Time the exchange finished receiving the order.
    pub t1_ns: u64,
}

/// Newline-delimited JSON codec (Steps 0-2).
pub mod json {
    use serde::{Deserialize, Serialize};

    /// Appends `msg` as one JSON line (with trailing `\n`) to `out`.
    pub fn encode<T: Serialize>(msg: &T, out: &mut Vec<u8>) {
        serde_json::to_writer(&mut *out, msg).expect("writing JSON to a Vec cannot fail");
        out.push(b'\n');
    }

    /// Decodes one line; a trailing `\n` is allowed.
    pub fn decode<'a, T: Deserialize<'a>>(line: &'a [u8]) -> serde_json::Result<T> {
        serde_json::from_slice(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_validation() {
        assert_eq!(Symbol::new("INFY").unwrap().as_str(), "INFY");
        assert_eq!(Symbol::new("INFY").unwrap().as_bytes(), b"INFY    ");
        assert!(Symbol::new("").is_err());
        assert!(Symbol::new("TOOLONGSYM").is_err());
        assert!(Symbol::new("A B").is_err());
        assert!(Symbol::new("ÄB").is_err());
    }

    #[test]
    fn json_round_trip() {
        let order = NewOrder {
            client_order_id: 42,
            symbol: Symbol::new("RELIANCE").unwrap(),
            side: Side::Sell,
            price: -123_450,
            qty: 7,
            t0_ns: u64::MAX,
        };
        let mut buf = Vec::new();
        json::encode(&order, &mut buf);
        assert_eq!(buf.last(), Some(&b'\n'));
        assert_eq!(json::decode::<NewOrder>(&buf).unwrap(), order);

        let ack = Ack {
            client_order_id: 42,
            exchange_order_id: 9,
            status: AckStatus::Rejected,
            reason: reason::RANDOM,
            t0_ns: 1,
            t1_ns: 2,
        };
        buf.clear();
        json::encode(&ack, &mut buf);
        assert_eq!(json::decode::<Ack>(&buf).unwrap(), ack);
    }

    #[test]
    fn json_rejects_bad_symbol() {
        let line = br#"{"client_order_id":1,"symbol":"WAYTOOLONG","side":"Buy","price":1,"qty":1,"t0_ns":0}"#;
        assert!(json::decode::<NewOrder>(line).is_err());
    }
}
