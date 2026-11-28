use anyhow::{bail, Context, Result};
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::Duration;

const STUN_SERVERS: &[&str] = &[
    "stun.l.google.com:19302",
    "stun1.l.google.com:19302",
    "stun.cloudflare.com:3478",
];

const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_RESPONSE: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

pub fn build_stun_binding_request(tx_id: &[u8; 12]) -> [u8; 20] {
    let mut pkt = [0u8; 20];
    pkt[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    pkt[2..4].copy_from_slice(&0u16.to_be_bytes());
    pkt[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt[8..20].copy_from_slice(tx_id);
    pkt
}

pub fn parse_stun_binding_response(buf: &[u8], expected_tx_id: &[u8; 12]) -> Result<SocketAddr> {
    if buf.len() < 20 {
        bail!("STUN response too short");
    }
    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    if msg_type != BINDING_RESPONSE {
        bail!("unexpected STUN message type {msg_type:#06x}");
    }
    let msg_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let cookie = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if cookie != STUN_MAGIC_COOKIE {
        bail!("invalid STUN magic cookie");
    }
    if &buf[8..20] != expected_tx_id {
        bail!("STUN transaction ID mismatch");
    }
    let end = (20 + msg_len).min(buf.len());
    let mut offset = 20;
    let mut mapped_fallback = None;

    while offset + 4 <= end {
        let attr_type = u16::from_be_bytes([buf[offset], buf[offset + 1]]);
        let attr_len = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
        let val_start = offset + 4;
        let val_end = val_start + attr_len;
        if val_end > end {
            break;
        }
        let val = &buf[val_start..val_end];
        if attr_type == ATTR_XOR_MAPPED_ADDRESS && val.len() >= 8 && val[1] == 0x01 {
            let xport = u16::from_be_bytes([val[2], val[3]]) ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            let xip = u32::from_be_bytes([val[4], val[5], val[6], val[7]]) ^ STUN_MAGIC_COOKIE;
            let ip = Ipv4Addr::from(xip);
            return Ok(SocketAddr::new(ip.into(), xport));
        } else if attr_type == ATTR_MAPPED_ADDRESS && val.len() >= 8 && val[1] == 0x01 {
            let port = u16::from_be_bytes([val[2], val[3]]);
            let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
            mapped_fallback = Some(SocketAddr::new(ip.into(), port));
        }
        let padded_len = (attr_len + 3) & !3;
        offset = val_start + padded_len;
    }

    mapped_fallback.context("no IPv4 MAPPED-ADDRESS found in STUN response")
}

/// Discovers our public ("white") IPv4 address using UDP STUN servers.
pub fn discover_public_ipv4() -> Result<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").context("failed to bind UDP socket for STUN")?;
    sock.set_read_timeout(Some(Duration::from_millis(1200)))?;

    let mut tx_id = [0u8; 12];
    let _ = crate::crypto::fill_random(&mut tx_id);
    let req = build_stun_binding_request(&tx_id);

    let mut last_err = anyhow::anyhow!("no STUN servers reachable");
    let mut buf = [0u8; 512];

    for server in STUN_SERVERS {
        let Ok(addrs) = server.to_socket_addrs() else {
            continue;
        };
        for addr in addrs.filter(|a| a.is_ipv4()) {
            if let Err(e) = sock.send_to(&req, addr) {
                last_err = e.into();
                continue;
            }
            match sock.recv_from(&mut buf) {
                Ok((n, _)) => match parse_stun_binding_response(&buf[..n], &tx_id) {
                    Ok(SocketAddr::V4(v4)) => return Ok(*v4.ip()),
                    Ok(_) => {}
                    Err(e) => last_err = e,
                },
                Err(e) => last_err = e.into(),
            }
        }
    }

    Err(last_err)
}

/// Discovers our preferred local LAN IPv4 address without sending packets.
pub fn discover_local_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V4(v4) => Some(*v4.ip()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_xor_mapped_ipv4() {
        let tx = [0xAA; 12];
        let mut resp = Vec::new();
        resp.extend_from_slice(&BINDING_RESPONSE.to_be_bytes());
        resp.extend_from_slice(&12u16.to_be_bytes());
        resp.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        resp.extend_from_slice(&tx);

        // XOR-MAPPED-ADDRESS for 203.0.113.45:29876
        resp.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        resp.extend_from_slice(&8u16.to_be_bytes());
        resp.push(0);
        resp.push(1); // IPv4
        let xport = 29876u16 ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
        resp.extend_from_slice(&xport.to_be_bytes());
        let ip_u32 = u32::from(Ipv4Addr::new(203, 0, 113, 45)) ^ STUN_MAGIC_COOKIE;
        resp.extend_from_slice(&ip_u32.to_be_bytes());

        let parsed = parse_stun_binding_response(&resp, &tx).unwrap();
        assert_eq!(parsed, "203.0.113.45:29876".parse().unwrap());
    }
}

