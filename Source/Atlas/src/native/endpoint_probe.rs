use super::profile::{list, text};
use super::{Result, socket_exhausted};
use serde_json::Value;
use std::{io, net::{SocketAddr, TcpStream, ToSocketAddrs}, os::windows::io::{FromRawSocket, OwnedSocket}};
use std::sync::{OnceLock, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};
use windows::Win32::NetworkManagement::IpHelper::{
    ICMP_ECHO_REPLY, ICMPV6_ECHO_REPLY_LH, IP_SUCCESS, Icmp6CreateFile, Icmp6SendEcho2,
    IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho2Ex, GetUnicastIpAddressTable, FreeMibTable,
};
use windows::Win32::Networking::WinSock::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Method {
    Auto,
    #[default]
    Vpn,
    Tcp,
    Icmp,
}

impl Method {
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vpn => "vpn",
            Self::Tcp => "tcp",
            Self::Icmp => "icmp",
        }
    }
}

pub(super) struct Endpoint {
    host: String,
    port: u16,
    udp_only: bool,
}

impl Endpoint {
    pub(super) fn from_node(node: &Value) -> Option<Self> {
        match text(node, "type") {
            "sing-box" => {
                if node["sing-box-detour"].is_string() { return None; }
                Self::from_fields(node,"server",matches!(text(node,"sing-box-type"),"hysteria"|"hysteria2"|"tuic"|"quic"))
            }
            "xray-profile" => {
                let config: Value = serde_json::from_str(text(node, "xray-json")).ok()?;
                let mut outbounds = list(&config, "outbounds").iter()
                    .filter(|outbound| super::runtime::xray_peer(&text(outbound, "protocol").to_ascii_lowercase()));
                let mut endpoint = Self::from_outbound(outbounds.next()?)?;
                for outbound in outbounds {
                    let other = Self::from_outbound(outbound)?;
                    if endpoint.host != other.host || endpoint.port != other.port { return None; }
                    endpoint.udp_only &= other.udp_only;
                }
                Some(endpoint)
            }
            "xray" if node.get("xray-link").is_some() => {
                let link = url::Url::parse(text(node, "xray-link")).ok()?;
                let udp_only = matches!(link.scheme(), "hysteria2" | "hy2")
                    || link.query_pairs().any(|(key, value)| key == "alpn" && value == "h3");
                Self::new(link.host_str()?, link.port().unwrap_or(443), udp_only)
            }
            "xray" => match node["xray-outbound"].as_str() {
                Some(raw) => Self::from_outbound(&serde_json::from_str(raw).ok()?),
                None => Self::from_outbound(&node["xray-outbound"]),
            },
            kind => Self::from_fields(node, "server", kind == "hysteria2"),
        }
    }

    fn from_outbound(outbound: &Value) -> Option<Self> {
        let stream = &outbound["streamSettings"];
        let settings = &outbound["settings"];
        let tls_over_udp = matches!(text(stream, "network"), "quic" | "kcp")
            || stream["tlsSettings"]["alpn"].as_array().is_some_and(|values| values.as_slice() == ["h3"]);
        let protocol = text(outbound, "protocol").to_ascii_lowercase();
        let peers = match protocol.as_str() {
            "vless" | "vmess" => "vnext",
            "http" | "socks" | "shadowsocks" | "trojan" => "servers",
            "masque" | "hysteria" => return Self::from_fields(settings, "address", true),
            "wireguard" => {
                let [peer] = list(settings, "peers") else { return None };
                let (host, port) = text(peer, "endpoint").rsplit_once(':')?;
                return Self::new(host, port.parse().ok()?, true);
            }
            _ => return None,
        };
        match list(settings, peers) {
            [] => Self::from_fields(settings, "address", tls_over_udp),
            [peer] => Self::from_fields(peer, "address", tls_over_udp),
            _ => None,
        }
    }

    fn from_fields(node: &Value, key: &str, udp_only: bool) -> Option<Self> {
        let port = node["port"].as_u64().or_else(|| node["port"].as_str()?.parse().ok())?;
        Self::new(node[key].as_str()?, u16::try_from(port).ok()?, udp_only)
    }

    fn new(host: &str, port: u16, udp_only: bool) -> Option<Self> {
        let host = host.trim_matches(['[', ']']);
        if host.is_empty() || port == 0 || host.chars().any(char::is_control) { return None; }
        Some(Self { host: host.to_owned(), port, udp_only })
    }

    pub(super) fn unsupported(&self, method: Method) -> Option<&'static str> {
        (method == Method::Tcp && self.udp_only).then_some("Профиль использует UDP. Для адреса выбери ICMP.")
    }

    pub(super) fn quick_method(&self) -> Method {
        if self.udp_only { Method::Icmp } else { Method::Tcp }
    }

    pub(super) fn is_loopback(&self) -> bool {
        self.host.parse::<std::net::IpAddr>().is_ok_and(|address| address.is_loopback())
    }

    pub(super) fn probe_key(&self, method: Method) -> (&str, u16) {
        (self.host.as_str(), if method == Method::Tcp { self.port } else { 0 })
    }

    pub(super) fn measure(&self, method: Method, interface: Option<u32>, stop: &AtomicBool) -> Result<Option<i64>> {
        let addresses = match (self.host.as_str(), self.port).to_socket_addrs() {
            Ok(addresses) => addresses,
            Err(error) if socket_exhausted(&error) => return Err(error.into()),
            Err(_) => return Ok(None),
        };
        for addr in addresses.take(2) {
            if stop.load(Ordering::Acquire) { break; }
            match method {
                Method::Tcp => {
                    let start = Instant::now();
                    match connect_address(addr, interface, stop) {
                        Ok(_) => return Ok(Some((start.elapsed().as_millis() as i64).max(1))),
                        Err(error) if socket_exhausted(&error) => return Err(error.into()),
                        Err(_) => {}
                    }
                }
                Method::Icmp => {
                    if let Some(delay) = echo(addr, interface)? { return Ok(Some(delay)); }
                }
                Method::Vpn | Method::Auto => unreachable!("select a concrete measurement method"),
            }
        }
        Ok(None)
    }
}

fn connect_address(address: SocketAddr, interface: Option<u32>, stop: &AtomicBool) -> io::Result<TcpStream> {
    if stop.load(Ordering::Acquire) { return Err(io::ErrorKind::Interrupted.into()); }
    let Some(index) = interface else { return TcpStream::connect_timeout(&address, Duration::from_millis(1500)); };
    static STARTED: OnceLock<i32> = OnceLock::new();
    let startup = *STARTED.get_or_init(|| unsafe { WSAStartup(0x0202,&mut WSADATA::default()) });
    if startup != 0 { return Err(io::Error::from_raw_os_error(startup)); }
    let last_error = || io::Error::from_raw_os_error(unsafe { WSAGetLastError().0 });
    unsafe {
        let family = if address.is_ipv4() { AF_INET } else { AF_INET6 };
        let raw = socket(family.0 as i32,SOCK_STREAM,IPPROTO_TCP.0).map_err(io::Error::other)?;
        let owned = OwnedSocket::from_raw_socket(raw.0 as _);
        let (level, option, bytes) = if address.is_ipv4() {
            (IPPROTO_IP.0,IP_UNICAST_IF,index.to_be_bytes())
        } else { (IPPROTO_IPV6.0,IPV6_UNICAST_IF,index.to_ne_bytes()) };
        if setsockopt(raw,level,option,Some(&bytes)) != 0 { return Err(last_error()); }
        if ioctlsocket(raw,FIONBIO,&mut 1) != 0 { return Err(last_error()); }
        let mut destination = SOCKADDR_INET::default();
        let size = match address {
            SocketAddr::V4(address) => {
                destination.Ipv4.sin_family = AF_INET;
                destination.Ipv4.sin_port = address.port().to_be();
                destination.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(address.ip().octets());
                std::mem::size_of::<SOCKADDR_IN>()
            }
            SocketAddr::V6(address) => {
                destination.Ipv6.sin6_family = AF_INET6;
                destination.Ipv6.sin6_port = address.port().to_be();
                destination.Ipv6.sin6_addr.u.Byte = address.ip().octets();
                destination.Ipv6.Anonymous.sin6_scope_id = address.scope_id();
                std::mem::size_of::<SOCKADDR_IN6>()
            }
        };
        if connect(raw,(&destination as *const SOCKADDR_INET).cast(),size as i32) != 0 {
            if WSAGetLastError() != WSAEWOULDBLOCK { return Err(last_error()); }
            let deadline = Instant::now()+Duration::from_millis(1500);
            loop {
                if stop.load(Ordering::Acquire) { return Err(io::ErrorKind::Interrupted.into()); }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() { return Err(io::ErrorKind::TimedOut.into()); }
                let mut pending = WSAPOLLFD { fd:raw,events:POLLWRNORM,revents:WSAPOLL_EVENT_FLAGS(0) };
                let ready = WSAPoll(&mut pending,1,left.as_millis().min(50) as i32);
                if ready < 0 { return Err(last_error()); }
                if ready == 0 { continue; }
                let mut error = 0i32;
                let mut length = std::mem::size_of_val(&error) as i32;
                if getsockopt(raw,SOL_SOCKET,SO_ERROR,windows::core::PSTR((&mut error as *mut i32).cast()),&mut length) != 0 {
                    return Err(last_error());
                }
                if error != 0 { return Err(io::Error::from_raw_os_error(error)); }
                break;
            }
        }
        let stream = TcpStream::from(owned);
        stream.set_nonblocking(false)?;
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_probe_uses_the_requested_interface_and_honors_cancellation() {
        let listener = std::net::TcpListener::bind(("127.0.0.1",0)).unwrap();
        let address = listener.local_addr().unwrap();
        let name = super::super::loopback().unwrap();
        let index = super::super::adapters().into_iter().find(|row| row.name==name).unwrap().index;
        let stream = connect_address(address,Some(index),&AtomicBool::new(false)).unwrap();
        assert!(stream.local_addr().unwrap().ip().is_loopback());
        let _accepted = listener.accept().unwrap();
        assert!(connect_address(address,Some(u32::MAX),&AtomicBool::new(false)).is_err());
        assert_eq!(connect_address(address,Some(index),&AtomicBool::new(true)).unwrap_err().kind(),io::ErrorKind::Interrupted);
    }

    #[test]
    fn profiles_with_the_same_address_share_a_direct_probe() {
        let config = serde_json::json!({"outbounds":[
            {"protocol":"vless","settings":{"vnext":[{"address":"example.test","port":443}]}},
            {"protocol":"vless","settings":{"vnext":[{"address":"example.test","port":443}]}}
        ]});
        let node = serde_json::json!({"type":"xray-profile","xray-json":config.to_string()});
        assert_eq!(Endpoint::from_node(&node).unwrap().quick_method(),Method::Tcp);
        let mut other = config;
        other["outbounds"][1]["settings"]["vnext"][0]["address"] = serde_json::json!("other.test");
        let node = serde_json::json!({"type":"xray-profile","xray-json":other.to_string()});
        assert!(Endpoint::from_node(&node).is_none());
    }
}

fn echo_source(address: SocketAddr, interface: Option<u32>) -> Option<SOCKADDR_INET> {
    let index = interface?;
    let mut table = std::ptr::null_mut();
    unsafe {
        let family = if address.is_ipv4() { AF_INET } else { AF_INET6 };
        if GetUnicastIpAddressTable(family,&mut table).0 != 0 || table.is_null() { return None; }
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(),(*table).NumEntries as usize);
        let source = rows.iter().find(|row| row.InterfaceIndex == index && !row.SkipAsSource).map(|row| row.Address);
        FreeMibTable(table.cast());
        source
    }
}

fn echo(address: SocketAddr, interface: Option<u32>) -> Result<Option<i64>> {
    let source = echo_source(address,interface);
    if interface.is_some() && source.is_none() { return Ok(None); }
    let packet = b"MORPH";
    let mut reply = [0u64; 32];
    let pointer = reply.as_mut_ptr().cast();
    let size = std::mem::size_of_val(&reply) as u32;
    // Both calls are synchronous. The aligned buffer holds a native echo reply and its payload.
    let delay = unsafe {
        match address {
            SocketAddr::V4(addr) => {
                let handle = IcmpCreateFile()?;
                let source = source.map_or(0,|source| source.Ipv4.sin_addr.S_un.S_addr);
                let count = IcmpSendEcho2Ex(handle,None,None,None,source,u32::from_ne_bytes(addr.ip().octets()),
                    packet.as_ptr().cast(),packet.len() as u16,None,pointer,size,1500);
                let error = (count == 0).then(std::io::Error::last_os_error);
                let _ = IcmpCloseHandle(handle);
                if let Some(error) = error.filter(|error| socket_exhausted(error)) { return Err(error.into()); }
                let response = &*pointer.cast::<ICMP_ECHO_REPLY>();
                (count != 0 && response.Status == IP_SUCCESS).then_some(response.RoundTripTime)
            }
            SocketAddr::V6(addr) => {
                let source = source.map_or(SOCKADDR_IN6 { sin6_family: AF_INET6, ..Default::default() },|source| source.Ipv6);
                let mut destination = source;
                destination.sin6_addr.u.Byte = addr.ip().octets();
                destination.Anonymous.sin6_scope_id = addr.scope_id();
                let handle = Icmp6CreateFile()?;
                let count = Icmp6SendEcho2(handle, None, None, None, &source, &destination,
                    packet.as_ptr().cast(), packet.len() as u16, None, pointer, size, 1500);
                let error = (count == 0).then(std::io::Error::last_os_error);
                let _ = IcmpCloseHandle(handle);
                if let Some(error) = error.filter(|error| socket_exhausted(error)) { return Err(error.into()); }
                let response = &*pointer.cast::<ICMPV6_ECHO_REPLY_LH>();
                (count != 0 && response.Status == IP_SUCCESS).then_some(response.RoundTripTime)
            }
        }
    };
    Ok(delay.map(|ms| i64::from(ms.max(1))))
}
