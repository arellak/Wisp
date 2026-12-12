use std::{collections::BTreeMap, io, net::Ipv4Addr};
use tokio::net::UdpSocket;

pub(super) const RESOLVER: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 73);
pub(super) type Records = BTreeMap<String, Ipv4Addr>;

pub(super) async fn serve(socket: UdpSocket, records: Records) -> io::Result<()> {
    let mut buffer = [0; 1232];
    loop {
        let (size, peer) = socket.recv_from(&mut buffer).await?;
        if peer.ip().is_loopback()
            && let Some(answer) = reply(&buffer[..size], &records)
        {
            let _ = socket.send_to(&answer, peer).await;
        }
    }
}

// One uncompressed IN question. Never forward a query or reflect additional records.
fn reply(packet: &[u8], records: &Records) -> Option<Vec<u8>> {
    let header = packet.get(..12)?;
    if header[2] & 0xfa != 0 || header[4..10] != [0, 1, 0, 0, 0, 0] {
        return None;
    }
    let mut offset = 12;
    let mut labels = Vec::new();
    loop {
        let len = usize::from(*packet.get(offset)?);
        offset += 1;
        if len == 0 {
            break;
        }
        if len > 63 || labels.len() == 4 {
            return None;
        }
        let label = packet.get(offset..offset + len)?;
        if !label
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return None;
        }
        labels.push(std::str::from_utf8(label).ok()?.to_ascii_lowercase());
        offset += len;
    }
    let question = packet.get(offset..offset + 4)?;
    if question[2..] != [0, 1] {
        return None;
    }
    let name = labels.join(".");
    let alias = name.strip_suffix(".wisp.local")?;
    let address = records.get(alias);
    let mut out = packet[..offset + 4].to_vec();
    out[2] = 0x84 | (header[2] & 1);
    out[3] = if address.is_some() { 0 } else { 3 };
    out[6..12].fill(0);
    if question[..2] == [0, 1]
        && let Some(ip) = address
    {
        out[7] = 1;
        // Name pointer, A, IN, zero TTL, four octets.
        out.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4]);
        out.extend_from_slice(&ip.octets());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    const QUERY: &[u8] = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x03Web\x04demo\x04wisp\x05local\x00\x00\x01\x00\x01";

    #[tokio::test]
    async fn answers_on_loopback_and_releases_the_socket_on_stop() {
        let server = UdpSocket::bind((RESOLVER, 0)).await.unwrap();
        let address = server.local_addr().unwrap();
        let ip = wisp_core::config::domain_address("web.demo");
        let records = Records::from([("web.demo".into(), ip)]);
        let task = tokio::spawn(serve(server, records));
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        client.send_to(QUERY, address).await.unwrap();
        let mut buf = [0; 512];
        let (size, from) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client.recv_from(&mut buf),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(from, address);
        assert_eq!(&buf[size - 4..size], &ip.octets());
        task.abort();
        let _ = task.await;
        drop(UdpSocket::bind(address).await.unwrap());
    }

    #[test]
    fn only_configured_names_have_ipv4_answers() {
        let ip = Ipv4Addr::new(127, 73, 4, 5);
        let records = Records::from([("web.demo".into(), ip)]);
        let answer = reply(QUERY, &records).unwrap();
        assert_eq!(&answer[..8], &[0x12, 0x34, 0x85, 0, 0, 1, 0, 1]);
        assert_eq!(&answer[answer.len() - 4..], &ip.octets());
        assert_eq!(reply(QUERY, &Records::new()).unwrap()[3], 3);
        let mut aaaa = QUERY.to_vec();
        aaaa[QUERY.len() - 3] = 28;
        let empty = reply(&aaaa, &records).unwrap();
        assert_eq!(empty[3], 0);
        assert_eq!(empty[7], 0);
        assert_eq!(empty.len(), QUERY.len());
    }

    #[test]
    fn rejects_truncated_compressed_and_unrelated_questions() {
        for n in 0..QUERY.len() {
            assert!(reply(&QUERY[..n], &Records::new()).is_none());
        }
        for (index, value) in [(12, 0xc0), (2, 0x81), (5, 2), (22, b'x')] {
            let mut query = QUERY.to_vec();
            query[index] = value;
            assert!(reply(&query, &Records::new()).is_none());
        }
    }
}
