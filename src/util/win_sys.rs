//! Windows versions of the few system queries zm-api makes through `nix` on
//! Unix: filesystem space (`statvfs`), the host name (`gethostname`) and the
//! interface addresses (`getifaddrs`).

use std::io;
use std::net::IpAddr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
};
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};

/// `(total, free, available)` bytes on the volume holding `path`. `available`
/// is what this account may still use (quotas), `free` what the volume has.
pub fn disk_space(path: &Path) -> io::Result<(u64, u64, u64)> {
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: valid NUL-terminated path and out-pointers.
    if unsafe { GetDiskFreeSpaceExW(name.as_ptr(), &mut available, &mut total, &mut free) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((total, free, available))
}

/// This machine's DNS host name (what `hostname` prints).
pub fn hostname() -> io::Result<String> {
    let mut len = 0u32;
    // SAFETY: the first call only reports the length needed.
    unsafe { GetComputerNameExW(ComputerNameDnsHostname, null_mut(), &mut len) };
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` holds `len` UTF-16 units.
    if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(String::from_utf16_lossy(&buf[..len as usize]))
}

/// Every unicast address on this machine's interfaces, loopback included.
pub fn interface_addresses() -> io::Result<Vec<IpAddr>> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut len = 16 * 1024u32;
    loop {
        // u64 elements keep the buffer aligned for IP_ADAPTER_ADDRESSES_LH.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        let head = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        // SAFETY: `buf` is `len` bytes, aligned, and outlives the walk below.
        let rc =
            unsafe { GetAdaptersAddresses(AF_UNSPEC as u32, flags, null_mut(), head, &mut len) };
        if rc == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if rc != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        let mut out = Vec::new();
        let mut adapter = head as *const IP_ADAPTER_ADDRESSES_LH;
        // SAFETY: the lists are linked by GetAdaptersAddresses within `buf`;
        // each sockaddr is as long as its family says.
        unsafe {
            while !adapter.is_null() {
                let mut unicast = (*adapter).FirstUnicastAddress;
                while !unicast.is_null() {
                    let sa = (*unicast).Address.lpSockaddr;
                    if !sa.is_null() {
                        match (*sa).sa_family {
                            AF_INET => {
                                let v4 = &*(sa as *const SOCKADDR_IN);
                                let octets = v4.sin_addr.S_un.S_addr.to_ne_bytes();
                                out.push(IpAddr::from(octets));
                            }
                            AF_INET6 => {
                                let v6 = &*(sa as *const SOCKADDR_IN6);
                                out.push(IpAddr::from(v6.sin6_addr.u.Byte));
                            }
                            _ => {}
                        }
                    }
                    unicast = (*unicast).Next;
                }
                adapter = (*adapter).Next;
            }
        }
        return Ok(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_volume_has_space() {
        let (total, free, available) = disk_space(Path::new("C:\\")).unwrap();
        assert!(total > 0 && free <= total && available <= total);
    }

    #[test]
    fn hostname_matches_hostname_exe() {
        // COMPUTERNAME is the NetBIOS name, which can differ from the DNS
        // host name (it does on GitHub's runners); hostname.exe prints the
        // DNS one.
        let out = std::process::Command::new("hostname").output().unwrap();
        let expected = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(
            hostname().unwrap().eq_ignore_ascii_case(&expected),
            "{expected}"
        );
    }

    #[test]
    fn loopback_is_among_the_interface_addresses() {
        let addrs = interface_addresses().unwrap();
        assert!(addrs.iter().any(|a| a.is_loopback()), "{addrs:?}");
    }
}
