use std::net::{Ipv4Addr, SocketAddr};
use thiserror::Error;

pub async fn send_wake_packet(mac: &str) -> Result<(), WakeError> {
    let bytes = parse_mac(mac)?;
    let mut packet = [0xffu8; 102];
    for chunk in packet[6..].chunks_exact_mut(6) {
        chunk.copy_from_slice(&bytes);
    }
    let socket = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.set_broadcast(true)?;
    socket
        .send_to(&packet, SocketAddr::from((Ipv4Addr::BROADCAST, 9)))
        .await?;
    Ok(())
}

pub fn parse_mac(mac: &str) -> Result<[u8; 6], WakeError> {
    let parts = mac.split(':').collect::<Vec<_>>();
    if parts.len() != 6 {
        return Err(WakeError::InvalidMacAddress);
    }
    let mut bytes = [0u8; 6];
    for (output, part) in bytes.iter_mut().zip(parts) {
        if part.len() != 2 || !part.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(WakeError::InvalidMacAddress);
        }
        *output = u8::from_str_radix(part, 16).map_err(|_| WakeError::InvalidMacAddress)?;
    }
    Ok(bytes)
}

#[derive(Debug, Error)]
pub enum WakeError {
    #[error("invalid Wake-on-LAN MAC address")]
    InvalidMacAddress,
    #[error("Wake-on-LAN I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_colon_separated_mac() {
        assert_eq!(
            parse_mac("01:23:45:67:89:ab").unwrap(),
            [0x01, 0x23, 0x45, 0x67, 0x89, 0xab]
        );
        assert_eq!(
            parse_mac("AA:BB:CC:DD:EE:FF").unwrap(),
            [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]
        );
    }

    #[test]
    fn rejects_malformed_macs() {
        for invalid in [
            "",
            "01:23:45",
            "01:23:45:67:89:ab:cd",
            "01-23-45-67-89-ab",
            "1:23:45:67:89:ab",
            "+1:23:45:67:89:ab",
            "gg:23:45:67:89:ab",
        ] {
            assert!(
                matches!(parse_mac(invalid), Err(WakeError::InvalidMacAddress)),
                "expected invalid MAC for {invalid:?}"
            );
        }
    }
}
