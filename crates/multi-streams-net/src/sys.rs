//! The calls to Windows: the one module of this crate that may hold unsafe code. Each use says why
//! it is sound.
//!
//! - What Windows points to is read while its buffer is alive, and copied out.
//! - A socket is borrowed for each call, so it can't be closed during one.
//! - `IP_UNICAST_IF` takes the interface's number in **network** byte order, `IPV6_UNICAST_IF` in
//!   the **computer's**. Both give it back in the computer's. Only this module needs to know.

pub mod certificates;

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::windows::io::{AsRawSocket, BorrowedSocket};
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, ERROR_SUCCESS, HANDLE, WIN32_ERROR,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, GetIfEntry2, IF_TYPE_SOFTWARE_LOOPBACK,
    IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
    MIB_UNICASTIPADDRESS_ROW, NotifyIpInterfaceChange, NotifyUnicastIpAddressChange,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, AF_UNSPEC, IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF,
    IpDadStateDeprecated, IpDadStatePreferred, SOCKADDR_IN, SOCKADDR_IN6, SOCKET_ADDRESS,
    getsockopt, setsockopt,
};

use crate::ChangeSender;

/// An adapter as Windows lists it, whatever its state.
pub struct RawAdapter {
    /// "Wi-Fi": what Windows shows, and what the user can change.
    pub alias: String,
    pub description: String,
    pub up: bool,
    pub loopback: bool,
    /// 0 where it doesn't have that kind of address.
    pub index_v4: u32,
    pub index_v6: u32,
    pub mac: Vec<u8>,
    /// Those a socket can be bound to now, with their prefix lengths.
    pub addresses: Vec<(IpAddr, u8)>,
}

fn check(status: WIN32_ERROR) -> io::Result<()> {
    match status {
        ERROR_SUCCESS => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}

/// In Windows' order.
pub fn adapters() -> io::Result<Vec<RawAdapter>> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut bytes: u32 = 32 * 1024;
    // The list can grow between two calls.
    for _ in 0..5 {
        // Of u64, for the alignment of 8 the structures need.
        let mut buffer = vec![0_u64; (bytes as usize).div_ceil(8)];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: `first` points to `bytes` writable, aligned bytes.
        let status = unsafe {
            GetAdaptersAddresses(u32::from(AF_UNSPEC), flags, ptr::null(), first, &mut bytes)
        };
        match status {
            // SAFETY: Windows made the list in `buffer`, which outlives the call.
            ERROR_SUCCESS => return Ok(unsafe { copy_adapters(first) }),
            ERROR_NO_DATA => return Ok(Vec::new()),
            ERROR_BUFFER_OVERFLOW => {}
            code => check(code)?,
        }
    }
    Err(io::Error::other("the list of adapters kept growing"))
}

/// # Safety
///
/// `next` must be null or the head of a valid list from `GetAdaptersAddresses`.
unsafe fn copy_adapters(mut next: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<RawAdapter> {
    let mut out = Vec::new();
    // SAFETY: every link and text of the list is null or valid. The union is read as documented,
    // and any bits make a valid number.
    while let Some(adapter) = unsafe { next.as_ref() } {
        let mut addresses = Vec::new();
        let mut unicast = adapter.FirstUnicastAddress.cast_const();
        // SAFETY: as above.
        while let Some(entry) = unsafe { unicast.as_ref() } {
            // One still being checked for a double, or found to have one, can't be bound to.
            if [IpDadStatePreferred, IpDadStateDeprecated].contains(&entry.DadState)
                // SAFETY: as above.
                && let Some(ip) = unsafe { copy_ip(&entry.Address) }
            {
                addresses.push((ip, entry.OnLinkPrefixLength));
            }
            unicast = entry.Next;
        }
        let mac_length = (adapter.PhysicalAddressLength as usize).min(8);
        out.push(RawAdapter {
            // SAFETY: as above.
            alias: unsafe { copy_wide(adapter.FriendlyName) },
            // SAFETY: as above.
            description: unsafe { copy_wide(adapter.Description) },
            up: adapter.OperStatus == IfOperStatusUp,
            loopback: adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK,
            // SAFETY: as above.
            index_v4: unsafe { adapter.Anonymous1.Anonymous.IfIndex },
            index_v6: adapter.Ipv6IfIndex,
            mac: adapter.PhysicalAddress[..mac_length].to_vec(),
            addresses,
        });
        next = adapter.Next;
    }
    out
}

/// # Safety
///
/// The address must be null, or point to `iSockaddrLength` readable bytes.
unsafe fn copy_ip(address: &SOCKET_ADDRESS) -> Option<IpAddr> {
    let length = usize::try_from(address.iSockaddrLength).ok()?;
    if address.lpSockaddr.is_null() || length < size_of::<u16>() {
        return None;
    }
    // SAFETY: the family says which structure it is, and its size is checked before it is read.
    unsafe {
        match address.lpSockaddr.cast::<u16>().read_unaligned() {
            AF_INET if length >= size_of::<SOCKADDR_IN>() => {
                let v4 = address.lpSockaddr.cast::<SOCKADDR_IN>().read_unaligned();
                Some(Ipv4Addr::from(v4.sin_addr.S_un.S_addr.to_ne_bytes()).into())
            }
            AF_INET6 if length >= size_of::<SOCKADDR_IN6>() => {
                let v6 = address.lpSockaddr.cast::<SOCKADDR_IN6>().read_unaligned();
                Some(Ipv6Addr::from(v6.sin6_addr.u.Byte).into())
            }
            _ => None,
        }
    }
}

/// # Safety
///
/// `text` must be null or a valid UTF-16 string that ends with a zero.
unsafe fn copy_wide(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut length = 0;
    // SAFETY: nothing past the zero is read.
    unsafe {
        while *text.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    }
}

/// What an adapter's signals travel through: an `NDIS_PHYSICAL_MEDIUM`.
pub fn physical_medium(index: u32) -> io::Result<i32> {
    let mut row = MIB_IF_ROW2 {
        InterfaceIndex: index,
        ..Default::default()
    };
    // SAFETY: `row` is a live structure with nothing but the number to look for set, as documented.
    check(unsafe { GetIfEntry2(&mut row) })?;
    Ok(row.PhysicalMediumType)
}

/// Ties a socket to an interface, and reads back that it is. Refuses number 0, which to Windows
/// means any interface.
pub fn pin_socket(socket: BorrowedSocket<'_>, ipv6: bool, index: u32) -> io::Result<()> {
    if index == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "interface 0 means no interface",
        ));
    }
    let (level, option) = pin_option(ipv6);
    let value = if ipv6 { index } else { index.to_be() };
    // SAFETY: the socket is open, and `value` a live number of the length given.
    let set = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            level,
            option,
            ptr::from_ref(&value).cast(),
            size_of::<u32>() as i32,
        )
    };
    if set != 0 {
        return Err(io::Error::last_os_error());
    }
    match pinned_index(socket, ipv6)? {
        Some(stored) if stored == index => Ok(()),
        stored => Err(io::Error::other(format!(
            "Windows stored interface {stored:?}, not {index}"
        ))),
    }
}

/// The interface Windows says a socket is tied to.
pub fn pinned_index(socket: BorrowedSocket<'_>, ipv6: bool) -> io::Result<Option<u32>> {
    let (level, option) = pin_option(ipv6);
    let mut stored = 0_u32;
    let mut length = size_of::<u32>() as i32;
    // SAFETY: the socket is open, and Windows writes no more than `length` bytes into `stored`.
    let got = unsafe {
        getsockopt(
            socket.as_raw_socket() as usize,
            level,
            option,
            ptr::from_mut(&mut stored).cast(),
            &mut length,
        )
    };
    if got != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((stored != 0).then_some(stored))
}

fn pin_option(ipv6: bool) -> (i32, i32) {
    if ipv6 {
        (IPPROTO_IPV6, IPV6_UNICAST_IF)
    } else {
        (IPPROTO_IP, IP_UNICAST_IF)
    }
}

/// Passes on Windows' notices that an adapter or an address changed, until it is dropped.
pub struct ChangeNotices {
    handles: Vec<HANDLE>,
    /// What the callbacks point to. Made by `Box::into_raw`.
    sender: *mut ChangeSender,
}

// SAFETY: Windows' handles may be used on any thread, and so may a `ChangeSender` (see below).
unsafe impl Send for ChangeNotices {}
// SAFETY: a shared reference can do nothing.
unsafe impl Sync for ChangeNotices {}

const _: () = {
    const fn any_thread<T: Send + Sync>() {}
    any_thread::<ChangeSender>();
};

impl ChangeNotices {
    /// `at_once` asks for a first notice of each kind right away.
    pub fn start(sender: ChangeSender, at_once: bool) -> io::Result<Self> {
        let mut notices = Self {
            handles: Vec::new(),
            sender: Box::into_raw(Box::new(sender)),
        };
        let context = notices.sender.cast_const().cast();
        let mut handle = ptr::null_mut();
        // SAFETY: `context` stays valid until the notices are cancelled, which `drop` does before
        // it frees it, also if the second call fails here. The callbacks take it as what it is.
        unsafe {
            check(NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(interface_changed),
                context,
                at_once.into(),
                &mut handle,
            ))?;
            notices.handles.push(handle);
            check(NotifyUnicastIpAddressChange(
                AF_UNSPEC,
                Some(address_changed),
                context,
                at_once.into(),
                &mut handle,
            ))?;
        }
        notices.handles.push(handle);
        Ok(notices)
    }
}

impl Drop for ChangeNotices {
    fn drop(&mut self) {
        let mut all_cancelled = true;
        for handle in &self.handles {
            // SAFETY: a handle from `start`, cancelled once. This waits for callbacks under way,
            // and is never called from one: they only wake tasks.
            all_cancelled &= unsafe { CancelMibChangeNotify2(*handle) } == ERROR_SUCCESS;
        }
        // Otherwise a callback may still come, so it has to stay.
        if all_cancelled {
            // SAFETY: made by `Box::into_raw`, freed only here, and no callback is left to use it.
            drop(unsafe { Box::from_raw(self.sender) });
        }
    }
}

/// # Safety
///
/// Only for Windows to call, with the `context` given in [`ChangeNotices::start`].
unsafe extern "system" fn interface_changed(
    context: *const core::ffi::c_void,
    _: *const MIB_IPINTERFACE_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    // SAFETY: it is a `ChangeSender` that lives until the notices are cancelled.
    unsafe { &*context.cast::<ChangeSender>() }.notify();
}

/// # Safety
///
/// As for [`interface_changed`].
unsafe extern "system" fn address_changed(
    context: *const core::ffi::c_void,
    _: *const MIB_UNICASTIPADDRESS_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    // SAFETY: it is a `ChangeSender` that lives until the notices are cancelled.
    unsafe { &*context.cast::<ChangeSender>() }.notify();
}

/// How many handles this process has open, sockets among them.
#[cfg(test)]
pub fn open_handles() -> u32 {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut count = 0;
    // SAFETY: the process's own handle is always valid, and `count` is a live number.
    let done = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
    assert_ne!(done, 0);
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::AsSocket;
    use std::time::Duration;
    use tokio::net::TcpSocket;
    use tokio::time::timeout;

    fn socket(ipv6: bool) -> TcpSocket {
        if ipv6 {
            TcpSocket::new_v6().unwrap()
        } else {
            TcpSocket::new_v4().unwrap()
        }
    }

    #[tokio::test]
    async fn a_socket_is_tied_to_every_adapter_there_is_by_both_kinds_of_address() {
        let list = adapters().unwrap();
        assert!(list.iter().any(|adapter| adapter.loopback));
        for adapter in list.iter().filter(|adapter| adapter.up) {
            for (ipv6, index) in [(false, adapter.index_v4), (true, adapter.index_v6)] {
                if index == 0 {
                    continue;
                }
                let socket = socket(ipv6);
                assert_eq!(pinned_index(socket.as_socket(), ipv6).unwrap(), None);
                pin_socket(socket.as_socket(), ipv6, index).unwrap();
                assert_eq!(pinned_index(socket.as_socket(), ipv6).unwrap(), Some(index));
            }
        }
    }

    #[tokio::test]
    async fn no_interface_and_one_that_is_not_there_are_refused() {
        for ipv6 in [false, true] {
            let socket = socket(ipv6);
            let error = pin_socket(socket.as_socket(), ipv6, 0).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            let error = pin_socket(socket.as_socket(), ipv6, 0x00ab_cdef).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(10022));
        }
    }

    #[tokio::test]
    async fn both_kinds_of_notice_are_passed_on() {
        let sender = ChangeSender::default();
        let mut stream = sender.subscribe();
        let context = ptr::from_ref(&sender).cast();
        // SAFETY: `context` points to a live `ChangeSender`, and the rest isn't read.
        let calls: [&dyn Fn(); 2] = [
            &|| unsafe { interface_changed(context, ptr::null(), 0) },
            &|| unsafe { address_changed(context, ptr::null(), 0) },
        ];
        for call in calls {
            call();
            let heard = timeout(Duration::from_secs(1), stream.changed()).await;
            assert!(heard.is_ok());
        }
    }

    #[tokio::test]
    async fn windows_calls_back_until_the_notices_are_dropped() {
        let sender = ChangeSender::default();
        let mut stream = sender.subscribe();
        for _ in 0..20 {
            let notices = ChangeNotices::start(sender.clone(), true).unwrap();
            let heard = timeout(Duration::from_secs(5), stream.changed()).await;
            assert!(heard.is_ok());
            drop(notices);
            // The other first notice may have come meanwhile.
            let _ = timeout(Duration::from_millis(1), stream.changed()).await;
        }
    }
}
