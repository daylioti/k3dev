//! One running app per config file. An app whose window is closed lives on in
//! the tray, so starting k3dev again has to bring that one back rather than
//! add a second icon for the same cluster.
//!
//! The first app to start holds a lock for its whole life and listens on a
//! socket; a later one finds the lock taken, sends what it was started with,
//! and exits once that was answered.

use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::UnboundedSender;

use crate::cluster::ClusterConfig;

/// How long to wait for the running app, if it is only starting or just ending
const ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// Longer than any path and token
const MAX_REQUEST: u64 = 64 * 1024;

/// What a start asks of the app already running. Sent as the two values with
/// a NUL between them, each empty when there is none.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub config: Option<PathBuf>,
    /// The launcher's leave to take the focus, on Wayland
    pub activation_token: Option<String>,
}

impl Request {
    pub fn new(config: Option<PathBuf>) -> Self {
        Self {
            config,
            activation_token: std::env::var("XDG_ACTIVATION_TOKEN").ok(),
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = config_bytes(self.config.as_deref()).to_vec();
        bytes.push(0);
        bytes.extend(self.activation_token.iter().flat_map(|t| t.bytes()));
        bytes
    }

    fn decode(bytes: &[u8]) -> Self {
        let mut parts = bytes.splitn(2, |byte| *byte == 0);
        let mut next = || parts.next().filter(|part| !part.is_empty());
        Self {
            config: next().map(|path| PathBuf::from(OsStr::from_bytes(path))),
            activation_token: next().map(|token| String::from_utf8_lossy(token).into_owned()),
        }
    }
}

pub enum Launch {
    /// No other app runs for this config: carry on as the one that does
    First(Instance),
    /// The running app was asked to show its window
    Raised,
}

pub struct Instance {
    /// Held for as long as the app listens
    lock: File,
    listener: UnixListener,
}

/// Become the app for the request's config, or hand over to the one running.
pub fn claim(request: &Request) -> Result<Launch> {
    claim_in(&ClusterConfig::state_dir().join("desktop"), request)
}

fn claim_in(dir: &Path, request: &Request) -> Result<Launch> {
    std::fs::create_dir_all(dir).with_context(|| format!("Failed to create {}", dir.display()))?;
    let name = name(request.config.as_deref());
    let lock_path = dir.join(format!("{name}.lock"));
    let socket = dir.join(format!("{name}.sock"));
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("Failed to open {}", lock_path.display()))?;

    // The app holding the lock may be about to open its socket, or to end
    let deadline = Instant::now() + ANSWER_WITHIN;
    loop {
        match lock.try_lock() {
            Ok(()) => {
                // Left behind by an app that has ended: this one has the lock
                let _ = std::fs::remove_file(&socket);
                let listener = UnixListener::bind(&socket)
                    .with_context(|| format!("Failed to listen on {}", socket.display()))?;
                return Ok(Launch::First(Instance { lock, listener }));
            }
            Err(TryLockError::WouldBlock) => match raise(&socket, request) {
                Ok(()) => return Ok(Launch::Raised),
                Err(e) if Instant::now() >= deadline => {
                    return Err(e).context("The running k3dev app does not answer");
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            },
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("Failed to lock {}", lock_path.display()));
            }
        }
    }
}

fn raise(socket: &Path, request: &Request) -> std::io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(ANSWER_WITHIN))?;
    stream.write_all(&request.encode())?;
    stream.shutdown(Shutdown::Write)?;
    // The kernel takes a connection and what is sent on it for as long as the
    // socket is open, even if the app ends without reading it
    stream.read_exact(&mut [0])
}

fn config_bytes(config: Option<&Path>) -> &[u8] {
    config.map(|c| c.as_os_str().as_bytes()).unwrap_or_default()
}

/// Names the app's files: one per config file and display, since a window
/// can't be brought up on another display.
fn name(config: Option<&Path>) -> String {
    let mut hash = Sha256::new();
    hash.update(config_bytes(config));
    // The one GPUI opens the window on. `DISPLAY` alone can differ within a
    // Wayland session, between programs started before and after Xwayland
    let display = ["WAYLAND_DISPLAY", "DISPLAY"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|display| !display.is_empty());
    hash.update([0]);
    hash.update(display.unwrap_or_default().as_bytes());
    hash.finalize()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl Instance {
    /// Report every later start, with what it asked for.
    pub fn listen(self, launches: UnboundedSender<Request>) {
        let spawned = std::thread::Builder::new()
            .name("k3dev-instance".into())
            .spawn(move || {
                // Named, so that the thread takes the lock along: a closure
                // captures only the fields it mentions
                let Self {
                    lock: _lock,
                    listener,
                } = self;
                for stream in listener.incoming() {
                    let Ok(stream) = stream else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let mut bytes = Vec::new();
                    let mut sent = (&stream).take(MAX_REQUEST);
                    if sent.read_to_end(&mut bytes).is_err() {
                        continue;
                    }
                    if launches.send(Request::decode(&bytes)).is_err() {
                        return;
                    }
                    let _ = (&stream).write_all(&[1]);
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("Later starts won't reach this app: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Short, as a socket's path is limited to about a hundred bytes
    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("k3dev-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn request(config: &str, token: Option<&str>) -> Request {
        Request {
            config: Some(config.into()),
            activation_token: token.map(Into::into),
        }
    }

    #[test]
    fn a_second_start_reaches_the_first_and_hands_over_its_request() {
        let dir = dir("raise");
        let shop = "/projects/shop/k3dev.yml";
        let Launch::First(first) = claim_in(&dir, &request(shop, None)).unwrap() else {
            panic!("nothing else runs");
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        first.listen(tx);

        for again in [request(shop, None), request(shop, Some("token-1"))] {
            assert!(matches!(claim_in(&dir, &again).unwrap(), Launch::Raised));
            assert_eq!(rx.blocking_recv(), Some(again));
        }

        // Another config gets an app of its own
        let other = claim_in(&dir, &request("/projects/blog/k3dev.yml", None)).unwrap();
        assert!(matches!(other, Launch::First(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_start_that_reaches_an_ending_app_takes_its_place() {
        let dir = dir("ending");
        let request = Request::default();
        let Launch::First(ending) = claim_in(&dir, &request).unwrap() else {
            panic!("nothing else runs");
        };
        // Its socket still takes connections, but nothing reads them any more
        let end = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(ending);
        });
        assert!(matches!(
            claim_in(&dir, &request).unwrap(),
            Launch::First(_)
        ));
        end.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_request_may_carry_a_token_alone() {
        let request = Request {
            config: None,
            activation_token: Some("token-1".into()),
        };
        assert_eq!(Request::decode(&request.encode()), request);
        assert_eq!(Request::decode(&[]), Request::default());
    }

    #[test]
    fn a_socket_left_by_an_ended_app_does_not_block_the_next() {
        let dir = dir("stale");
        let request = Request::default();
        drop(claim_in(&dir, &request).unwrap());
        assert!(dir.join(format!("{}.sock", name(None))).exists());
        assert!(matches!(
            claim_in(&dir, &request).unwrap(),
            Launch::First(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
