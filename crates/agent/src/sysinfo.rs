//! Сведения о машине для `hello`.

use homectl_proto::msg::NetIf;
use std::{collections::BTreeMap, time::Duration};

const MAX_NET: usize = 32;

pub fn meta(config_sha256: String) -> BTreeMap<String, String> {
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    #[cfg(windows)]
    let (user, domain) = (env("USERNAME"), env("USERDOMAIN"));
    #[cfg(not(windows))]
    let (user, domain) = (env("USER"), String::new());
    let path = std::env::current_exe().map_or(String::new(), |p| p.to_string_lossy().into_owned());
    [
        ("user", user),
        ("domain", domain),
        ("uptime_s", uptime_s().to_string()),
        ("install_path", path),
        ("config_sha256", config_sha256),
    ]
    .into_iter()
    .filter(|(_, v)| !v.is_empty())
    .map(|(k, v)| (k.to_owned(), v.chars().take(256).collect()))
    .collect()
}

fn mac_text(mac: &[u8]) -> String {
    let parts: Vec<String> = mac.iter().map(|b| format!("{b:02x}")).collect();
    parts.join(":")
}

#[cfg(unix)]
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map_or(String::new(), |s| s.trim().to_owned())
}

#[cfg(unix)]
fn uptime_s() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split('.').next()?.parse().ok())
        .unwrap_or(0)
}

/// Время с включения вместе со сном. `Instant` на Linux и Android сна не считает.
#[cfg(unix)]
pub fn boottime() -> Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: указатель живёт весь вызов; при отказе остаются нули.
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

#[cfg(windows)]
pub fn boottime() -> Duration {
    // SAFETY: без аргументов.
    Duration::from_millis(unsafe {
        windows_sys::Win32::System::SystemInformation::GetTickCount64()
    })
}

#[cfg(unix)]
pub fn privileged() -> bool {
    // SAFETY: без аргументов и побочных эффектов.
    unsafe { libc::geteuid() == 0 }
}

/// Только IPv4: адреса нужны для Wake-on-LAN.
#[cfg(unix)]
pub fn net() -> Vec<NetIf> {
    use std::{collections::HashMap, ffi::CStr, net::Ipv4Addr};
    let mut macs = HashMap::new();
    let mut ips = Vec::new();
    // SAFETY: список обходится до freeifaddrs, тип адреса определяется по sa_family.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return Vec::new();
        }
        let mut p = list;
        while let Some(i) = p.as_ref() {
            p = i.ifa_next;
            if i.ifa_addr.is_null() || i.ifa_flags & libc::IFF_LOOPBACK as libc::c_uint != 0 {
                continue;
            }
            let name = CStr::from_ptr(i.ifa_name).to_owned();
            match i32::from((*i.ifa_addr).sa_family) {
                libc::AF_PACKET => {
                    let a = i.ifa_addr.cast::<libc::sockaddr_ll>().read_unaligned();
                    if a.sll_halen == 6 {
                        macs.insert(name, mac_text(&a.sll_addr[..6]));
                    }
                }
                libc::AF_INET if !i.ifa_netmask.is_null() => {
                    let v4 = |s: *mut libc::sockaddr| {
                        s.cast::<libc::sockaddr_in>()
                            .read_unaligned()
                            .sin_addr
                            .s_addr
                    };
                    let ip = Ipv4Addr::from(v4(i.ifa_addr).to_ne_bytes());
                    ips.push((name, ip, v4(i.ifa_netmask).count_ones() as u8));
                }
                _ => {}
            }
        }
        libc::freeifaddrs(list);
    }
    ips.into_iter()
        .filter_map(|(name, ip, prefix)| {
            Some(NetIf {
                mac: macs.get(&name)?.clone(),
                ip: ip.to_string(),
                prefix,
            })
        })
        .take(MAX_NET)
        .collect()
}

#[cfg(windows)]
pub fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

#[cfg(windows)]
fn uptime_s() -> u64 {
    // SAFETY: без аргументов.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() / 1000 }
}

/// Процесс с полными правами администратора (или SYSTEM).
#[cfg(windows)]
pub fn privileged() -> bool {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    // SAFETY: размер буфера совпадает с типом, токен закрывается.
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let size = size_of::<TOKEN_ELEVATION>() as u32;
        let mut got = 0;
        let ptr = (&raw mut e).cast();
        let ok = GetTokenInformation(token, TokenElevation, ptr, size, &mut got);
        CloseHandle(token);
        ok != 0 && e.TokenIsElevated != 0
    }
}

/// Только IPv4: адреса нужны для Wake-on-LAN.
#[cfg(windows)]
pub fn net() -> Vec<NetIf> {
    use std::net::Ipv4Addr;
    use windows_sys::Win32::{
        NetworkManagement::IpHelper::{
            GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
            GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
        },
        Networking::WinSock::{AF_INET, SOCKADDR_IN},
    };
    const UP: i32 = 1;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 32 * 1024u32;
    let mut out = Vec::new();
    for _ in 0..3 {
        // u64: структуры требуют выравнивания на 8.
        let mut buf = vec![0u64; size as usize / 8 + 1];
        let first: *mut IP_ADAPTER_ADDRESSES_LH = buf.as_mut_ptr().cast();
        let family = u32::from(AF_INET);
        // SAFETY: буфер не меньше size; указатели списка ведут внутрь живого буфера.
        unsafe {
            match GetAdaptersAddresses(family, flags, std::ptr::null(), first, &mut size) {
                0 => {}
                // ERROR_BUFFER_OVERFLOW: нужный размер уже в size.
                111 if size < 1024 * 1024 => continue,
                _ => return out,
            }
            let mut p = first.cast_const();
            while let Some(a) = p.as_ref() {
                p = a.Next;
                if a.OperStatus != UP || a.PhysicalAddressLength != 6 {
                    continue;
                }
                let mut u = a.FirstUnicastAddress.cast_const();
                while let Some(addr) = u.as_ref() {
                    u = addr.Next;
                    let sa = addr.Address.lpSockaddr;
                    if sa.is_null() || (*sa).sa_family != AF_INET || out.len() >= MAX_NET {
                        continue;
                    }
                    let v4 = sa
                        .cast::<SOCKADDR_IN>()
                        .read_unaligned()
                        .sin_addr
                        .S_un
                        .S_addr;
                    out.push(NetIf {
                        mac: mac_text(&a.PhysicalAddress[..6]),
                        ip: Ipv4Addr::from(v4.to_ne_bytes()).to_string(),
                        prefix: addr.OnLinkPrefixLength,
                    });
                }
            }
        }
        return out;
    }
    out
}
