//! One synchronous NETLINK_ROUTE request and kernel acknowledgement at a time.

use std::{
    fs::File,
    io,
    os::fd::{AsRawFd, OwnedFd},
    time::Duration,
};

use rustix::io::retry_on_intr;
use rustix::net::{
    self, AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, netdevice,
    netlink::SocketAddrNetlink,
    sockopt::{Timeout, set_socket_timeout},
};

use super::{BRIDGE, PORT, TASK};

const KERNEL: SocketAddrNetlink = SocketAddrNetlink::new(0, 0);
const CREATE: i32 = libc::NLM_F_CREATE | libc::NLM_F_EXCL;
const VETH_INFO_PEER: u16 = 1; // linux/veth.h
const GROUP: u32 = 1;

pub(super) struct Route {
    fd: OwnedFd,
    sequence: u32,
}

impl Route {
    pub(super) fn open() -> io::Result<Self> {
        let fd = net::socket_with(
            AddressFamily::NETLINK,
            SocketType::RAW,
            SocketFlags::CLOEXEC,
            None,
        )?;
        set_socket_timeout(&fd, Timeout::Recv, Some(Duration::from_secs(2)))?;
        Ok(Self { fd, sequence: 0 })
    }

    fn apply(&mut self, mut message: Message) -> io::Result<()> {
        self.sequence += 1;
        let request = message.finish(self.sequence);
        let sent = retry_on_intr(|| net::sendto(&self.fd, request, SendFlags::empty(), &KERNEL))?;
        if sent != request.len() {
            return Err(io::Error::other("short route netlink write"));
        }
        let mut reply = [0; 512];
        let (len, total, source) =
            retry_on_intr(|| net::recvfrom(&self.fd, &mut reply[..], RecvFlags::TRUNC))?;
        if len != total || source.map(SocketAddrNetlink::try_from).transpose()? != Some(KERNEL) {
            return Err(io::Error::other("unexpected route netlink datagram"));
        }
        check_ack(&reply[..len], request)
    }

    pub(super) fn up(&mut self, name: &str) -> io::Result<u32> {
        let index = netdevice::name_to_index(&self.fd, name)?;
        let mut link = Message::new(libc::RTM_NEWLINK, 0);
        link.ifinfo(index, true);
        self.apply(link)?;
        Ok(index)
    }

    pub(super) fn bridge(&mut self) -> io::Result<u32> {
        let mut link = Message::new_link(BRIDGE);
        link.nested(libc::IFLA_LINKINFO, |info| {
            info.attr(libc::IFLA_INFO_KIND, b"bridge\0");
        });
        self.apply(link)?;
        Ok(netdevice::name_to_index(&self.fd, BRIDGE)?)
    }

    pub(super) fn port(&mut self, bridge: u32, task: &File) -> io::Result<u32> {
        self.apply(Message::port(bridge, task))?;
        Ok(netdevice::name_to_index(&self.fd, PORT)?)
    }

    pub(super) fn address(
        &mut self,
        index: u32,
        ip: [u8; 4],
        prefix: u8,
        scope: u8,
    ) -> io::Result<()> {
        let mut address = Message::new(libc::RTM_NEWADDR, CREATE);
        address.0.extend([libc::AF_INET as u8, prefix, 0, scope]);
        address.0.extend(index.to_ne_bytes());
        address.attr(libc::IFA_LOCAL, &ip);
        address.attr(libc::IFA_ADDRESS, &ip);
        self.apply(address)
    }

    pub(super) fn delete_links(&mut self) -> io::Result<()> {
        // The private peer has exactly two links in this nonzero group.
        // Linux unregisters them together, including the other end of the veth.
        let mut delete = Message::new(libc::RTM_DELLINK, 0);
        delete.ifinfo(0, false);
        delete.attr(libc::IFLA_GROUP, &GROUP.to_ne_bytes());
        self.apply(delete)
    }

    pub(super) fn verify_absent(&self, index: u32) -> io::Result<()> {
        // Looking up a missing device by name can trigger kernel module loading.
        match netdevice::index_to_name_inlined(&self.fd, index) {
            Err(rustix::io::Errno::NODEV) => Ok(()),
            Err(e) => Err(e.into()),
            Ok(name) => Err(io::Error::other(format!(
                "private link {name} still exists",
            ))),
        }
    }
}

fn check_ack(reply: &[u8], request: &[u8]) -> io::Result<()> {
    // nlmsghdr, signed kernel status, then a copy of the request header.
    if reply.len() < 36
        || reply[..4] != (reply.len() as u32).to_ne_bytes()
        || reply[4..6] != (libc::NLMSG_ERROR as u16).to_ne_bytes()
        || reply[8..12] != request[8..12]
        || reply[20..36] != request[..16]
    {
        return Err(io::Error::other("invalid route netlink acknowledgement"));
    }
    match i32::from_ne_bytes([reply[16], reply[17], reply[18], reply[19]]) {
        0 => Ok(()),
        status @ -4095..=-1 => Err(io::Error::from_raw_os_error(-status)),
        _ => Err(io::Error::other("invalid route netlink status")),
    }
}

// Encode the Linux UAPI headers in native byte order, without casting padded
// structs to bytes. Only the IPv4 address attributes use network byte order.
struct Message(Vec<u8>);

impl Message {
    fn new(kind: u16, flags: i32) -> Self {
        let mut bytes = Vec::with_capacity(128);
        bytes.extend([0; 4]);
        bytes.extend(kind.to_ne_bytes());
        bytes.extend(((libc::NLM_F_REQUEST | libc::NLM_F_ACK | flags) as u16).to_ne_bytes());
        bytes.extend([0; 8]);
        Self(bytes)
    }

    fn finish(&mut self, sequence: u32) -> &[u8] {
        let len = self.0.len() as u32;
        self.0[..4].copy_from_slice(&len.to_ne_bytes());
        self.0[8..12].copy_from_slice(&sequence.to_ne_bytes());
        &self.0
    }

    fn new_link(name: &str) -> Self {
        let mut link = Self::new(libc::RTM_NEWLINK, CREATE);
        link.ifinfo(0, true);
        link.name(name);
        link.attr(libc::IFLA_GROUP, &GROUP.to_ne_bytes());
        link
    }

    fn port(bridge: u32, task: &File) -> Self {
        let mut link = Self::new_link(PORT);
        link.attr(libc::IFLA_MASTER, &bridge.to_ne_bytes());
        link.nested(libc::IFLA_LINKINFO, |info| {
            info.attr(libc::IFLA_INFO_KIND, b"veth\0");
            info.nested(libc::IFLA_INFO_DATA, |data| {
                data.nested(VETH_INFO_PEER, |peer| {
                    // The kernel registers this end before linking the pair.
                    // Bring it up separately once both ends exist.
                    peer.ifinfo(0, false);
                    peer.name(TASK);
                    peer.attr(libc::IFLA_NET_NS_FD, &task.as_raw_fd().to_ne_bytes());
                });
            });
        });
        link
    }

    fn ifinfo(&mut self, index: u32, up: bool) {
        let flags = if up { libc::IFF_UP } else { 0 };
        self.0.extend([0; 4]);
        self.0.extend(index.to_ne_bytes());
        self.0.extend(flags.to_ne_bytes());
        self.0.extend(flags.to_ne_bytes());
    }

    fn name(&mut self, name: &str) {
        self.field(libc::IFLA_IFNAME, |msg| {
            msg.0.extend_from_slice(name.as_bytes());
            msg.0.push(0);
        });
    }

    fn attr(&mut self, kind: u16, bytes: &[u8]) {
        self.field(kind, |msg| msg.0.extend_from_slice(bytes));
    }

    fn nested(&mut self, kind: u16, write: impl FnOnce(&mut Self)) {
        self.field(kind | libc::NLA_F_NESTED as u16, write);
    }

    fn field(&mut self, kind: u16, write: impl FnOnce(&mut Self)) {
        let start = self.0.len();
        self.0.extend([0; 2]);
        self.0.extend(kind.to_ne_bytes());
        write(self);
        let len = (self.0.len() - start) as u16;
        self.0[start..start + 2].copy_from_slice(&len.to_ne_bytes());
        self.0.resize(self.0.len().next_multiple_of(4), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_matching_acknowledgement_can_succeed() {
        let mut message = Message::new_link(BRIDGE);
        let request = message.finish(42);
        let mut ack = [0; 36];
        ack[..4].copy_from_slice(&36_u32.to_ne_bytes());
        ack[4..6].copy_from_slice(&(libc::NLMSG_ERROR as u16).to_ne_bytes());
        ack[8..12].copy_from_slice(&42_u32.to_ne_bytes());
        ack[20..].copy_from_slice(&request[..16]);
        check_ack(&ack, request).unwrap();
        for end in 0..ack.len() {
            assert!(check_ack(&ack[..end], request).is_err());
        }
        for offset in [0, 4, 8, 24] {
            let mut wrong = ack;
            wrong[offset] ^= 1;
            assert!(check_ack(&wrong, request).is_err());
        }
        ack[16..20].copy_from_slice(&(-libc::EPERM).to_ne_bytes());
        let error = check_ack(&ack, request).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }

    #[test]
    fn nested_fields_include_child_padding_but_string_lengths_exclude_it() {
        let mut message = Message::new(libc::RTM_NEWLINK, CREATE);
        message.nested(libc::IFLA_LINKINFO, |info| {
            info.attr(libc::IFLA_INFO_KIND, b"veth\0");
        });
        let bytes = message.finish(7);
        assert_eq!(bytes.len(), 32);
        assert_eq!(bytes[..4], 32_u32.to_ne_bytes());
        assert_eq!(bytes[16..18], 16_u16.to_ne_bytes());
        assert_eq!(bytes[20..22], 9_u16.to_ne_bytes());
        assert_eq!(&bytes[24..], b"veth\0\0\0\0");
    }

    fn field(mut attrs: &[u8], kind: u16) -> Option<&[u8]> {
        while !attrs.is_empty() {
            let len = u16::from_ne_bytes([attrs[0], attrs[1]]) as usize;
            assert!((4..=attrs.len()).contains(&len));
            let tag = u16::from_ne_bytes([attrs[2], attrs[3]]);
            if tag & libc::NLA_TYPE_MASK as u16 == kind {
                return Some(&attrs[4..len]);
            }
            attrs = &attrs[len.next_multiple_of(4)..];
        }
        None
    }

    #[test]
    fn only_the_nested_eth0_end_targets_the_task_namespace() {
        let task = File::open("/dev/null").unwrap();
        let mut request = Message::port(7, &task);
        let attrs = &request.finish(1)[32..];
        assert_eq!(field(attrs, libc::IFLA_IFNAME).unwrap(), b"wisp-port\0");
        assert_eq!(
            field(attrs, libc::IFLA_MASTER).unwrap(),
            7_u32.to_ne_bytes(),
        );
        assert_eq!(field(attrs, libc::IFLA_GROUP).unwrap(), GROUP.to_ne_bytes());
        assert!(field(attrs, libc::IFLA_NET_NS_FD).is_none());
        let info = field(attrs, libc::IFLA_LINKINFO).unwrap();
        assert_eq!(field(info, libc::IFLA_INFO_KIND).unwrap(), b"veth\0");
        let data = field(info, libc::IFLA_INFO_DATA).unwrap();
        let peer = field(data, VETH_INFO_PEER).unwrap();
        assert_eq!(peer[..16], [0; 16]);
        let attrs = &peer[16..];
        assert_eq!(field(attrs, libc::IFLA_IFNAME).unwrap(), b"eth0\0");
        assert_eq!(
            field(attrs, libc::IFLA_NET_NS_FD).unwrap(),
            task.as_raw_fd().to_ne_bytes(),
        );
    }
}
