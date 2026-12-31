//! Only send to directly attached private IPv4 networks. Neither the interface
//! nor the destination IP/port is supplied by the contents of a beacon.

use std::io;
use std::net::{Ipv4Addr, UdpSocket};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Link {
    pub local: Ipv4Addr,
    prefix: u8,
    index: u32,
}

impl Link {
    pub(super) fn new(local: Ipv4Addr, prefix: u8, index: u32) -> Option<Self> {
        let min = match local.octets() {
            [10, ..] => 8,
            [172, 16..=31, ..] => 12,
            [192, 168, ..] => 16,
            _ => return None,
        };
        if !(min..=30).contains(&prefix) || index == 0 {
            return None;
        }
        let link = Self {
            local,
            prefix,
            index,
        };
        link.host(local).then_some(link)
    }

    fn mask(self) -> u32 {
        u32::MAX << (32 - self.prefix)
    }

    fn host(self, ip: Ipv4Addr) -> bool {
        let mask = self.mask();
        let host = u32::from(ip) & !mask;
        host != 0 && host != !mask && u32::from(ip) & mask == u32::from(self.local) & mask
    }

    pub(super) fn allows(self, ip: Ipv4Addr) -> bool {
        ip != self.local && self.host(ip)
    }

    pub(super) fn subnet_broadcast_addr(self) -> Ipv4Addr {
        (u32::from(self.local) | !self.mask()).into()
    }
}

#[cfg(windows)]
pub(super) use win::{direct, interfaces, restrict};

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::{
        NetworkManagement::{
            IpHelper::{
                FreeMibTable, GetBestInterface, GetBestRoute2, GetIfEntry2,
                GetUnicastIpAddressTable, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, MIB_IF_ROW2,
                MIB_IPFORWARD_ROW2, MIB_UNICASTIPADDRESS_ROW, MIB_UNICASTIPADDRESS_TABLE,
            },
            Ndis::IfOperStatusUp,
        },
        Networking::WinSock::{
            AF_INET, AF_UNSPEC, IP_ADD_IFLIST, IP_IFLIST, IPPROTO_IP, IpDadStatePreferred,
            SOCKADDR_IN, SOCKADDR_INET, setsockopt,
        },
    };

    struct Addresses(*mut MIB_UNICASTIPADDRESS_TABLE);
    impl Drop for Addresses {
        fn drop(&mut self) {
            // SAFETY: Successful GetUnicastIpAddressTable result, owned exactly once.
            unsafe { FreeMibTable(self.0.cast()) }
        }
    }

    pub(in super::super) fn interfaces() -> Vec<Link> {
        let mut ptr = std::ptr::null_mut();
        let mut links = Vec::new();
        // SAFETY: Windows allocates the table including NumEntries IPv4 rows.
        // The guard keeps it alive throughout the iteration. No pointers escape.
        unsafe {
            if GetUnicastIpAddressTable(AF_INET, &mut ptr) != 0 || ptr.is_null() {
                return links;
            }
            let table = Addresses(ptr);
            let rows = std::slice::from_raw_parts(
                std::ptr::addr_of!((*table.0).Table).cast::<MIB_UNICASTIPADDRESS_ROW>(),
                (*table.0).NumEntries as usize,
            );
            for row in rows {
                if row.SkipAsSource
                    || row.DadState != IpDadStatePreferred
                    || row.Address.si_family != AF_INET
                {
                    continue;
                }
                let ip = Ipv4Addr::from(row.Address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes());
                let Some(link) = Link::new(ip, row.OnLinkPrefixLength, row.InterfaceIndex) else {
                    continue;
                };
                let mut info = MIB_IF_ROW2 {
                    InterfaceIndex: row.InterfaceIndex,
                    ..Default::default()
                };
                if GetIfEntry2(&mut info) == 0
                    && info.OperStatus == IfOperStatusUp
                    && matches!(info.Type, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211)
                {
                    links.push(link);
                    if links.len() == 16 {
                        break;
                    }
                }
            }
        }
        links.sort_by_key(|link| (link.index, link.local));
        links
    }

    // A private prefix can overlap a more specific VPN or gateway route.
    // Check what an unbound TCP connection would actually use before connecting.
    pub(in super::super) fn direct(link: Link, remote: Ipv4Addr) -> bool {
        let mut addr = SOCKADDR_IN {
            sin_family: AF_INET,
            ..Default::default()
        };
        let dest = u32::from_ne_bytes(remote.octets());
        addr.sin_addr.S_un.S_addr = dest;
        let mut index = 0;
        let mut route = MIB_IPFORWARD_ROW2::default();
        let mut src = SOCKADDR_INET::default();
        // SAFETY: Input is initialized AF_INET; inspect only successful IPv4 results.
        unsafe {
            GetBestInterface(dest, &mut index) == 0
                && index == link.index
                && GetBestRoute2(
                    std::ptr::null(),
                    index,
                    std::ptr::null(),
                    &SOCKADDR_INET { Ipv4: addr },
                    0,
                    &mut route,
                    &mut src,
                ) == 0
                && !route.Loopback
                && route.InterfaceIndex == link.index
                && src.si_family == AF_INET
                && src.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes() == link.local.octets()
                && route.DestinationPrefix.Prefix.si_family == AF_INET
                && route.DestinationPrefix.PrefixLength >= link.prefix
                // On-link next hops may be an entirely zeroed SOCKADDR_INET.
                && matches!(route.NextHop.si_family, AF_INET | AF_UNSPEC)
                && route.NextHop.Ipv4.sin_addr.S_un.S_addr == 0
        }
    }

    // IPv4 directed broadcast needs an INADDR_ANY receive socket on Windows.
    // Limit the kernel receive list to the same approved interfaces as the sender.
    pub(in super::super) fn restrict(socket: &UdpSocket, links: &[Link]) -> io::Result<()> {
        let set = |option, value: u32| {
            // SAFETY: Borrow the live socket and pass a DWORD for this synchronous call.
            if unsafe {
                setsockopt(
                    socket.as_raw_socket() as _,
                    IPPROTO_IP,
                    option,
                    (&value as *const u32).cast(),
                    size_of::<u32>() as _,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        };
        set(IP_IFLIST, 1)?;
        let mut last = None;
        for link in links {
            if last != Some(link.index) {
                set(IP_ADD_IFLIST, link.index)?;
                last = Some(link.index);
            }
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub(super) fn interfaces() -> Vec<Link> {
    Vec::new()
}

#[cfg(not(windows))]
pub(super) fn direct(_: Link, _: Ipv4Addr) -> bool {
    false
}

#[cfg(not(windows))]
pub(super) fn restrict(_: &UdpSocket, _: &[Link]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
