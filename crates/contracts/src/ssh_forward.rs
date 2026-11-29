//! Shared wire format for multiplexed SSH TCP forwarding.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

pub const MAX_DATA: usize = 64 * 1024;
pub const MAX_ERROR: usize = 256;
pub const MAX_STREAMS: usize = 16;
pub const MAX_TUNNELS_PER_SESSION: usize = 4;
/// Native forwarding handshakes keep bearer grants out of request URLs.
pub const FORWARD_TICKET_HEADER: &str = "x-piping-forward-ticket";

/// A destination resolved by the SSH server, never by the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardTarget {
    pub host: String,
    pub port: u16,
}

impl ForwardTarget {
    /// Validate before using a deserialized target or passing it to SSH.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.port == 0 {
            return Err("port must be nonzero");
        }
        let host = self.host.as_str();
        if host.parse::<IpAddr>().is_ok() {
            return Ok(());
        }
        if host.is_empty() || host.len() > 253 || !host.is_ascii() {
            return Err("invalid host");
        }
        if !host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }) {
            return Err("invalid host");
        }
        Ok(())
    }

    /// Format the validated target as an OpenSSH `-W` destination.
    pub fn ssh_destination(&self) -> Result<String, &'static str> {
        self.validate()?;
        if matches!(self.host.parse::<IpAddr>(), Ok(IpAddr::V6(_))) {
            Ok(format!("[{}]:{}", self.host, self.port))
        } else {
            Ok(format!("{}:{}", self.host, self.port))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    ClientToServer,
    ServerToClient,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    Open,
    Data(Vec<u8>),
    Fin,
    Close,
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub stream_id: u32,
    pub payload: Payload,
}

impl Frame {
    /// Parse one complete WebSocket binary message, including its direction.
    pub fn decode(bytes: &[u8], direction: Direction) -> Result<Self, &'static str> {
        if bytes.len() < 5 {
            return Err("short frame");
        }
        let stream_id = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        if stream_id == 0 {
            return Err("zero stream id");
        }
        let data = &bytes[5..];
        let payload = match bytes[0] {
            1 if data.is_empty() && direction == Direction::ClientToServer => Payload::Open,
            2 if !data.is_empty() && data.len() <= MAX_DATA => Payload::Data(data.to_vec()),
            3 if data.is_empty() => Payload::Fin,
            4 if data.is_empty() => Payload::Close,
            5 if direction == Direction::ServerToClient
                && !data.is_empty()
                && data.len() <= MAX_ERROR =>
            {
                let text = std::str::from_utf8(data).map_err(|_| "invalid error text")?;
                if text.chars().any(char::is_control) {
                    return Err("invalid error text");
                }
                Payload::Error(text.to_owned())
            }
            _ => return Err("invalid frame"),
        };
        Ok(Self { stream_id, payload })
    }

    /// Serialize only frames legal in the supplied direction.
    pub fn encode(&self, direction: Direction) -> Result<Vec<u8>, &'static str> {
        let (opcode, data): (u8, &[u8]) = match &self.payload {
            Payload::Open => (1, &[]),
            Payload::Data(data) => (2, data),
            Payload::Fin => (3, &[]),
            Payload::Close => (4, &[]),
            Payload::Error(message) => (5, message.as_bytes()),
        };
        if data.len() > MAX_DATA {
            return Err("frame too large");
        }
        let mut bytes = Vec::with_capacity(5 + data.len());
        bytes.push(opcode);
        bytes.extend_from_slice(&self.stream_id.to_be_bytes());
        bytes.extend_from_slice(data);
        Self::decode(&bytes, direction)?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_rejects_injection_and_accepts_bare_hosts() {
        for host in ["localhost", "example.com", "127.0.0.1", "::1"] {
            assert!(
                ForwardTarget {
                    host: host.into(),
                    port: 80
                }
                .validate()
                .is_ok()
            );
        }
        for host in [
            "",
            "-x",
            "a b",
            "user@host",
            "http://host",
            "host/path",
            "host\nX",
            "[::1]",
            "a..b",
        ] {
            assert!(
                ForwardTarget {
                    host: host.into(),
                    port: 80
                }
                .validate()
                .is_err(),
                "{host:?}"
            );
        }
        assert!(
            ForwardTarget {
                host: "localhost".into(),
                port: 0
            }
            .validate()
            .is_err()
        );
        assert_eq!(
            ForwardTarget {
                host: "::1".into(),
                port: 80
            }
            .ssh_destination(),
            Ok("[::1]:80".into())
        );
    }

    #[test]
    fn frames_enforce_direction_size_and_shape() {
        let open = Frame {
            stream_id: 1,
            payload: Payload::Open,
        };
        let encoded = open.encode(Direction::ClientToServer).unwrap();
        assert_eq!(Frame::decode(&encoded, Direction::ClientToServer), Ok(open));
        assert!(Frame::decode(&encoded, Direction::ServerToClient).is_err());
        assert!(Frame::decode(&[1, 0, 0, 0, 0], Direction::ClientToServer).is_err());
        assert!(Frame::decode(&[3, 0, 0, 0, 1, 1], Direction::ClientToServer).is_err());
        assert!(
            Frame {
                stream_id: 1,
                payload: Payload::Data(vec![])
            }
            .encode(Direction::ClientToServer)
            .is_err()
        );
        assert!(
            Frame {
                stream_id: 1,
                payload: Payload::Data(vec![0; MAX_DATA + 1])
            }
            .encode(Direction::ClientToServer)
            .is_err()
        );
        let error = Frame {
            stream_id: 1,
            payload: Payload::Error("failed".into()),
        };
        assert!(error.encode(Direction::ClientToServer).is_err());
        assert!(error.encode(Direction::ServerToClient).is_ok());
        assert!(
            Frame {
                stream_id: 1,
                payload: Payload::Error("bad\ntext".into())
            }
            .encode(Direction::ServerToClient)
            .is_err()
        );
    }
}
