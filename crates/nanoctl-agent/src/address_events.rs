//! Reports when this computer gains or loses a network address, so nanoctl can
//! check Tailscale then instead of starting its CLI every few seconds.

use std::sync::Arc;

use tokio::sync::Notify;

/// Notifies until it is dropped.
pub struct AddressEvents {
    _watch: imp::Watch,
}

impl AddressEvents {
    /// None when the system can't report changes. The caller must then poll.
    pub fn watch(changed: Arc<Notify>) -> Option<Self> {
        match imp::watch(changed) {
            Ok(watch) => Some(Self { _watch: watch }),
            Err(error) => {
                tracing::warn!(%error, "no network address events; checking Tailscale on a timer");
                None
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::{
        ffi::c_void,
        io,
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
        sync::Arc,
    };

    use tokio::sync::Notify;
    use windows_sys::Win32::{
        Foundation::{HANDLE, NO_ERROR},
        NetworkManagement::IpHelper::{
            CancelMibChangeNotify2, MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW,
            NotifyUnicastIpAddressChange,
        },
        Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC},
    };

    pub struct Watch {
        handle: HANDLE,
        context: *const Notify,
    }

    // SAFETY: the handle is not tied to a thread, and Notify is Send and Sync.
    unsafe impl Send for Watch {}
    unsafe impl Sync for Watch {}

    impl Drop for Watch {
        fn drop(&mut self) {
            // SAFETY: cancelling waits for running callbacks, so nothing uses
            // the context after it returns. If it fails, keep the context alive.
            unsafe {
                if CancelMibChangeNotify2(self.handle) == NO_ERROR {
                    drop(Arc::from_raw(self.context));
                }
            }
        }
    }

    unsafe extern "system" fn on_change(
        context: *const c_void,
        row: *const MIB_UNICASTIPADDRESS_ROW,
        _: MIB_NOTIFICATION_TYPE,
    ) {
        // SAFETY: Windows passes a valid row, and Watch keeps the context alive.
        unsafe {
            let Some(row) = row.as_ref() else { return };
            let ip = match row.Address.si_family {
                AF_INET => IpAddr::V4(Ipv4Addr::from(
                    row.Address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes(),
                )),
                AF_INET6 => IpAddr::V6(Ipv6Addr::from(row.Address.Ipv6.sin6_addr.u.Byte)),
                _ => return,
            };
            if crate::tailnet::is_tailnet_ip(ip) {
                (*context.cast::<Notify>()).notify_one();
            }
        }
    }

    pub fn watch(changed: Arc<Notify>) -> io::Result<Watch> {
        let context = Arc::into_raw(changed);
        let mut handle: HANDLE = std::ptr::null_mut();
        // SAFETY: the context outlives the registration, see Watch::drop.
        let result = unsafe {
            NotifyUnicastIpAddressChange(
                AF_UNSPEC,
                Some(on_change),
                context.cast(),
                false,
                &mut handle,
            )
        };
        if result != NO_ERROR {
            // SAFETY: registration failed, so nothing else holds the context.
            drop(unsafe { Arc::from_raw(context) });
            return Err(io::Error::from_raw_os_error(result as i32));
        }
        Ok(Watch { handle, context })
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::{
        io::{self, Read},
        sync::Arc,
        time::Duration,
    };

    use tokio::{io::unix::AsyncFd, sync::Notify, task::JoinHandle};

    pub struct Watch(JoinHandle<()>);

    impl Drop for Watch {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    /// The type byte follows the message's length and version.
    fn is_address_change(message: &[u8]) -> bool {
        message.get(3).is_some_and(|kind| {
            [libc::RTM_NEWADDR, libc::RTM_DELADDR].contains(&libc::c_int::from(*kind))
        })
    }

    pub fn watch(changed: Arc<Notify>) -> io::Result<Watch> {
        let socket = socket2::Socket::new(
            socket2::Domain::from(libc::PF_ROUTE),
            socket2::Type::from(libc::SOCK_RAW),
            None,
        )?;
        socket.set_nonblocking(true)?;
        let socket = AsyncFd::new(socket)?;
        Ok(Watch(tokio::spawn(async move {
            let mut message = [0; 2048];
            loop {
                let read = async {
                    socket
                        .readable()
                        .await?
                        .try_io(|socket| socket.get_ref().read(&mut message))
                        .unwrap_or_else(|_| Err(io::ErrorKind::WouldBlock.into()))
                }
                .await;
                match read {
                    Ok(length) if is_address_change(&message[..length]) => changed.notify_one(),
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) => {
                        // Messages may be lost, so check now and keep a slow
                        // timer going for as long as reading fails.
                        tracing::warn!(%error, "could not read network address events");
                        changed.notify_one();
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                }
            }
        })))
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use std::{io, sync::Arc};

    pub struct Watch;

    pub fn watch(_: Arc<tokio::sync::Notify>) -> io::Result<Watch> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests {
    use std::{process::Command, time::Duration};

    use super::*;

    const ADDRESS: &str = "100.64.99.99";

    fn set_address(present: bool) {
        #[cfg(windows)]
        let (program, args) = (
            "netsh",
            if present {
                format!(
                    "interface ipv4 add address name=1 address={ADDRESS} mask=255.255.255.255 store=active"
                )
            } else {
                format!("interface ipv4 delete address name=1 address={ADDRESS} store=active")
            },
        );
        #[cfg(target_os = "macos")]
        let (program, args) = (
            "sudo",
            if present {
                format!("-n ifconfig lo0 alias {ADDRESS} 255.255.255.255")
            } else {
                format!("-n ifconfig lo0 -alias {ADDRESS}")
            },
        );
        let output = Command::new(program)
            .args(args.split(' '))
            .output()
            .unwrap();
        assert!(output.status.success(), "{program} {args}: {output:?}");
    }

    /// Adds a real address to the loopback interface, so it needs administrator
    /// rights and only runs in CI.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "changes this computer's network addresses"]
    async fn reports_a_tailscale_address_coming_and_going() {
        let changed = Arc::new(Notify::new());
        let _events = AddressEvents::watch(changed.clone()).expect("events are supported");
        for present in [true, false] {
            // Let the previous change finish reporting before counting a new one.
            while tokio::time::timeout(Duration::from_secs(4), changed.notified())
                .await
                .is_ok()
            {}
            let started = std::time::Instant::now();
            set_address(present);
            let reported = tokio::time::timeout(Duration::from_secs(5), changed.notified()).await;
            println!("present={present} reported after {:?}", started.elapsed());
            if reported.is_err() && present {
                set_address(false);
            }
            assert!(reported.is_ok(), "no event for present={present}");
        }
    }
}
