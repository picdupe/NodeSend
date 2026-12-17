use std::net::SocketAddr;

/// Return the transmit link speed of the interface Windows routes this peer
/// through. Other platforms use the conservative fallback in `tuning`.
#[cfg(target_os = "windows")]
pub(crate) fn transmit_bps(destination: SocketAddr) -> Option<u64> {
    use windows::Win32::{
        NetworkManagement::IpHelper::{GetBestInterfaceEx, GetIfEntry2, MIB_IF_ROW2},
        Networking::WinSock::{
            AF_INET, AF_INET6, IN6_ADDR, IN6_ADDR_0, IN_ADDR, IN_ADDR_0, SOCKADDR, SOCKADDR_IN,
            SOCKADDR_IN6, SOCKADDR_IN6_0,
        },
    };

    unsafe {
        let mut interface_index = 0;
        let route_status = match destination {
            SocketAddr::V4(address) => {
                let sockaddr = SOCKADDR_IN {
                    sin_family: AF_INET,
                    sin_port: 0,
                    sin_addr: IN_ADDR {
                        S_un: IN_ADDR_0 {
                            S_addr: u32::from_ne_bytes(address.ip().octets()),
                        },
                    },
                    sin_zero: [0; 8],
                };
                GetBestInterfaceEx(
                    (&sockaddr as *const SOCKADDR_IN).cast::<SOCKADDR>(),
                    &mut interface_index,
                )
            }
            SocketAddr::V6(address) => {
                let sockaddr = SOCKADDR_IN6 {
                    sin6_family: AF_INET6,
                    sin6_port: 0,
                    sin6_flowinfo: 0,
                    sin6_addr: IN6_ADDR {
                        u: IN6_ADDR_0 {
                            Byte: address.ip().octets(),
                        },
                    },
                    Anonymous: SOCKADDR_IN6_0 {
                        sin6_scope_id: address.scope_id(),
                    },
                };
                GetBestInterfaceEx(
                    (&sockaddr as *const SOCKADDR_IN6).cast::<SOCKADDR>(),
                    &mut interface_index,
                )
            }
        };
        if route_status != 0 {
            return None;
        }

        let mut row = MIB_IF_ROW2 {
            InterfaceIndex: interface_index,
            ..Default::default()
        };
        if GetIfEntry2(&mut row).0 != 0
            || row.TransmitLinkSpeed == 0
            || row.TransmitLinkSpeed == u64::MAX
        {
            return None;
        }
        Some(row.TransmitLinkSpeed)
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn transmit_bps(_destination: SocketAddr) -> Option<u64> {
    None
}
