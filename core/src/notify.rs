// SPDX-License-Identifier: GPL-2.0-or-later
//! systemd's readiness notification (sd_notify, without libsystemd): the
//! core says READY=1 once it advertises what the backends offer, so a unit
//! ordered after it (Kodi) starts only when the engine's device is the
//! engine's. Before that a player opening the device gets the AML card's own
//! PCM (the plugin's fallback), and Kodi names its device from that card.

use std::io;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::atomic::{AtomicBool, Ordering};

static SENT: AtomicBool = AtomicBool::new(false);

/// one datagram to a notify socket: a path, or an abstract name ('@')
pub fn notify_to(socket: &str, msg: &str) -> io::Result<()> {
    let s = UnixDatagram::unbound()?;
    if let Some(name) = socket.strip_prefix('@') {
        use std::os::linux::net::SocketAddrExt;
        let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
        s.send_to_addr(msg.as_bytes(), &addr)?;
    } else {
        s.send_to(msg.as_bytes(), socket)?;
    }
    Ok(())
}

/// READY=1 to $NOTIFY_SOCKET, once per process; nothing when not under systemd
pub fn ready() {
    if SENT.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Some(sock) = std::env::var_os("NOTIFY_SOCKET").and_then(|s| s.into_string().ok())
        && let Err(e) = notify_to(&sock, "READY=1")
    {
        crate::log::line(format!("core: readiness to systemd ({sock}): {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_socket_gets_the_message() {
        let dir = std::env::temp_dir().join(format!("yse-notify-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("n.sock");
        let _ = std::fs::remove_file(&p);
        let r = UnixDatagram::bind(&p).unwrap();
        notify_to(p.to_str().unwrap(), "READY=1").unwrap();
        let mut b = [0u8; 64];
        let n = r.recv(&mut b).unwrap();
        assert_eq!(&b[..n], b"READY=1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_abstract_socket_gets_the_message() {
        use std::os::linux::net::SocketAddrExt;
        let name = format!("yse-notify-test-{}", std::process::id());
        let r = UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap()).unwrap();
        notify_to(&format!("@{name}"), "READY=1").unwrap();
        let mut b = [0u8; 64];
        let n = r.recv(&mut b).unwrap();
        assert_eq!(&b[..n], b"READY=1");
    }
}
