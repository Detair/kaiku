//! One running app per user account.
//!
//! Every start rotates the refresh token in the OS keyring, so two running
//! copies present each other's spent tokens and the server ends the session.
//! The first copy holds a file lock (the OS releases it when the process ends,
//! however it ends); a second start asks it to show its window and exits.
//!
//! `tauri-plugin-single-instance` does the same but needs zbus 5 on Linux
//! (RUSTSEC-2026-0724, no fix in 5.x).

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tracing::warn;

const LOCK_FILE: &str = "instance.lock";
/// Port and secret of the running copy, for the "show your window" request.
const CONTACT_FILE: &str = "instance.contact";
/// How long a second start waits for the lock after asking the first one to
/// show itself. An app that restarts itself (after an update) starts the new
/// copy just before the old one ends. Waiting costs nothing: a second start
/// has no window yet, and the first one's shows at once.
const HANDOVER_WAIT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(1);

/// What this start is.
pub enum Start {
    /// The only running copy. Keep the guard for the life of the process.
    First(Instance),
    /// Another copy runs and was asked to show its window.
    Second,
}

/// The lock of the running copy.
pub struct Instance {
    /// Held open for its lock; `None` if this system could not lock.
    _lock: Option<File>,
    contact: Option<(TcpListener, String)>,
}

/// Where the lock lives: the user's own local data directory.
pub fn directory(identifier: &str) -> Option<PathBuf> {
    dirs::data_local_dir().map(|dir| dir.join(identifier))
}

/// Become the running copy in `dir`, or find that there is one. A directory
/// that cannot be locked never keeps the app from starting.
pub fn claim(dir: Option<&Path>) -> Start {
    claim_within(dir, HANDOVER_WAIT)
}

fn claim_within(dir: Option<&Path>, handover: Duration) -> Start {
    let unlocked = || {
        Start::First(Instance {
            _lock: None,
            contact: None,
        })
    };
    let Some(dir) = dir else {
        return unlocked();
    };
    let file = std::fs::create_dir_all(dir).and_then(|()| {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK_FILE))
    });
    let file = match file {
        Ok(file) => file,
        Err(e) => {
            warn!(error = %e, "Cannot open the instance lock; starting without it");
            return unlocked();
        }
    };
    let deadline = Instant::now() + handover;
    let mut asked = false;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                if !asked {
                    asked = true;
                    if let Err(e) = ask_to_show(dir) {
                        warn!(error = %e, "Could not reach the running app");
                    }
                }
                if Instant::now() >= deadline {
                    return Start::Second;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(TryLockError::Error(e)) => {
                warn!(error = %e, "Cannot lock the instance file; starting without it");
                return unlocked();
            }
        }
    }
    let contact = match publish_contact(dir) {
        Ok(contact) => Some(contact),
        Err(e) => {
            warn!(error = %e, "A second start will not be able to show this window");
            None
        }
    };
    Start::First(Instance {
        _lock: Some(file),
        contact,
    })
}

impl Instance {
    /// Run `show` whenever another start asks for the window.
    pub fn on_second_start(&mut self, show: impl Fn() + Send + 'static) {
        let Some((listener, secret)) = self.contact.take() else {
            return;
        };
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        if asks_with(stream, &secret) {
                            show();
                        }
                    }
                    // Out of descriptors, for example: do not spin.
                    Err(_) => std::thread::sleep(IO_TIMEOUT),
                }
            }
        });
    }
}

fn publish_contact(dir: &Path) -> std::io::Result<(TcpListener, String)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let secret = uuid::Uuid::new_v4().simple().to_string();
    let port = listener.local_addr()?.port();
    std::fs::write(dir.join(CONTACT_FILE), format!("{port} {secret}"))?;
    Ok((listener, secret))
}

fn ask_to_show(dir: &Path) -> std::io::Result<()> {
    let contact = std::fs::read_to_string(dir.join(CONTACT_FILE))?;
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let (port, secret) = contact.trim().split_once(' ').ok_or_else(invalid)?;
    let port: u16 = port.parse().map_err(|_| invalid())?;
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, IO_TIMEOUT)?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.write_all(secret.as_bytes())
}

/// Whether the caller knows the secret, i.e. can read this user's files.
fn asks_with(mut stream: TcpStream, secret: &str) -> bool {
    let mut got = vec![0; secret.len()];
    stream.set_read_timeout(Some(IO_TIMEOUT)).is_ok()
        && stream.read_exact(&mut got).is_ok()
        && got == secret.as_bytes()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn first(start: Start) -> Instance {
        match start {
            Start::First(instance) => instance,
            Start::Second => panic!("expected the first copy"),
        }
    }

    #[test]
    fn second_start_shows_the_first_window_and_ends() {
        let dir = tempfile::tempdir().unwrap();
        let mut running = first(claim_within(Some(dir.path()), Duration::ZERO));
        let (tx, rx) = mpsc::channel();
        running.on_second_start(move || tx.send(()).unwrap());

        let second = claim_within(Some(dir.path()), Duration::ZERO);

        assert!(matches!(second, Start::Second));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn a_restarting_app_hands_over() {
        let dir = tempfile::tempdir().unwrap();
        let old = first(claim_within(Some(dir.path()), Duration::ZERO));
        let ending = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(old);
        });

        let new = claim_within(Some(dir.path()), Duration::from_secs(10));

        ending.join().unwrap();
        assert!(first(new)._lock.is_some());
    }

    #[test]
    fn a_wrong_secret_shows_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut running = first(claim_within(Some(dir.path()), Duration::ZERO));
        let port = running.contact.as_ref().unwrap().0.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        running.on_second_start(move || tx.send(()).unwrap());

        let mut stream = TcpStream::connect(port).unwrap();
        stream.write_all(&[b'0'; 32]).unwrap();
        drop(stream);

        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
    }

    #[test]
    fn no_directory_never_blocks_the_start() {
        assert!(first(claim(None))._lock.is_none());
    }
}
