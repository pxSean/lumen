//! Shared types between `lumen-icued`, `lumenctl` and `lumen-tui`.
//!
//! The daemon listens on `$XDG_RUNTIME_DIR/lumen.sock`. Each request is one line of JSON
//! ([`Request`]), answered by one line of JSON ([`Response`]).
//!
//! The socket only ever lives in a private directory (see [`socket_path`]), and both
//! ends check that the other runs as the same user ([`check_peer`]).

pub mod metrics;
pub mod model;

use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};

pub use metrics::*;
pub use model::*;

/// Where the daemon listens: `$XDG_RUNTIME_DIR`, or `/run/user/<uid>` when that's unset.
/// Fails rather than use a directory other users can get into.
pub fn socket_path() -> anyhow::Result<PathBuf> {
    let uid = euid();
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .map_or_else(|| PathBuf::from(format!("/run/user/{uid}")), PathBuf::from);
    check_private_dir(&dir, uid)?;
    Ok(dir.join("lumen.sock"))
}

fn euid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// The directory must be a real directory owned by `uid` with no access for others,
/// which is what the XDG spec requires of `XDG_RUNTIME_DIR`.
fn check_private_dir(dir: &Path, uid: u32) -> anyhow::Result<()> {
    ensure!(dir.is_absolute(), "runtime directory {} is not an absolute path", dir.display());
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("no runtime directory at {} (is XDG_RUNTIME_DIR set?)", dir.display()))?;
    ensure!(meta.is_dir(), "runtime directory {} is not a directory", dir.display());
    ensure!(meta.uid() == uid, "runtime directory {} belongs to another user", dir.display());
    ensure!(
        meta.mode() & 0o077 == 0,
        "runtime directory {} is open to other users (mode {:o}, expected 700)",
        dir.display(),
        meta.mode() & 0o777
    );
    Ok(())
}

/// Fails unless the process on the other end of `stream` runs as this user, according
/// to the kernel (`SO_PEERCRED`).
pub fn check_peer(stream: &UnixStream) -> anyhow::Result<()> {
    let uid = peer_uid(stream)?;
    ensure!(uid == euid(), "the process on the other end of the socket runs as another user (uid {uid})");
    Ok(())
}

fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes, and `len` is the size of `cred`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if rc == 0 { Ok(cred.uid) } else { Err(std::io::Error::last_os_error()) }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status,
    /// Switch to an existing profile.
    UseProfile { name: String },
    /// Copy the active profile under a new name and switch to it.
    SaveProfileAs { name: String },
    DeleteProfile { name: String },
    /// Set the lighting effect for a target (see [`model::Profile::lighting`]).
    SetLighting { target: String, effect: Effect },
    /// Remove a target's lighting override so it inherits from a broader target.
    ClearLighting { target: String },
    SetFan { target: String, fan: FanSpec },
    /// Remove a per-channel fan override so it follows its group (`fans`/`pump`) again.
    ClearFan { target: String },
    SetLcd { lcd: LcdSpec },
    /// Re-read config.toml and the Omarchy theme.
    Reload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    Ok,
    Status(Box<Status>),
    Error { message: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    pub profile: String,
    pub profiles: Vec<String>,
    pub sensors: Sensors,
    /// Current value of every available metric (see [`metrics::METRICS`]).
    #[serde(default)]
    pub metrics: std::collections::BTreeMap<String, f32>,
    /// True while the coolant safety override is forcing all fans and pumps to 100%.
    pub critical: bool,
    pub theme: ThemeInfo,
    pub devices: Vec<DeviceStatus>,
    pub lcd: Option<LcdStatus>,
    /// The active profile, fully resolved.
    pub active: Profile,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Sensors {
    pub cpu: Option<f32>,
    pub gpu: Option<f32>,
    pub coolant: Option<f32>,
    /// Utilization, 0-100%.
    #[serde(default)]
    pub cpu_load: Option<f32>,
    #[serde(default)]
    pub gpu_load: Option<f32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ThemeInfo {
    pub name: String,
    /// Named colors from the theme's colors.toml plus `keyboard` from keyboard.rgb, as #rrggbb.
    pub colors: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceStatus {
    /// Lighting/fan target prefix, e.g. `hub`, `k70`, `g502`, `mobo`.
    pub id: String,
    pub name: String,
    pub connected: bool,
    pub error: Option<String>,
    pub zones: Vec<ZoneStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZoneStatus {
    /// Full target key, e.g. `hub:ch3`.
    pub target: String,
    pub name: String,
    pub kind: String,
    pub leds: u16,
    pub rpm: Option<u16>,
    pub temp: Option<f32>,
    /// Duty cycle most recently sent, 0-100.
    pub duty: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LcdStatus {
    pub connected: bool,
    pub serial: String,
    pub error: Option<String>,
}

/// Time allowed for a whole request and reply, however the bytes are spaced out.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Far above any real reply (a status is a few KB).
const MAX_REPLY: usize = 4 << 20;

pub struct Client {
    timeout: Duration,
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Client {
    pub fn connect() -> anyhow::Result<Self> {
        let path = socket_path()?;
        let stream = UnixStream::connect(&path)
            .with_context(|| format!("cannot connect to lumen-icued at {} (is it running?)", path.display()))?;
        check_peer(&stream).with_context(|| format!("refusing to use {}", path.display()))?;
        Self::new(stream, CALL_TIMEOUT)
    }

    fn new(stream: UnixStream, timeout: Duration) -> anyhow::Result<Self> {
        Ok(Self {
            timeout,
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
        })
    }

    pub fn call(&mut self, req: &Request) -> anyhow::Result<Response> {
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        let reply = self.exchange(line.as_bytes());
        if reply.is_err() {
            // A late reply must not be read as the answer to the next request, so a
            // connection that failed partway is finished.
            let _ = self.writer.shutdown(Shutdown::Both);
        }
        Ok(serde_json::from_slice(&reply?)?)
    }

    /// Sends one line and reads one line back, all within `self.timeout`.
    fn exchange(&mut self, line: &[u8]) -> anyhow::Result<Vec<u8>> {
        let deadline = Instant::now() + self.timeout;
        let left = || {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "lumen-icued did not reply in time");
            Ok(left)
        };
        self.writer.set_write_timeout(Some(left()?))?;
        self.writer.write_all(line)?;
        let mut reply = Vec::new();
        loop {
            self.writer.set_read_timeout(Some(left()?))?;
            let chunk = match self.reader.fill_buf() {
                Ok(chunk) => chunk,
                // Timeouts come back as WouldBlock; `left` reports them above.
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if chunk.is_empty() {
                bail!("lumen-icued closed the connection");
            }
            let end = chunk.iter().position(|b| *b == b'\n');
            let n = end.map_or(chunk.len(), |i| i + 1);
            reply.extend_from_slice(&chunk[..n]);
            self.reader.consume(n);
            if end.is_some() {
                return Ok(reply);
            }
            ensure!(reply.len() <= MAX_REPLY, "lumen-icued sent an oversized reply");
        }
    }

    /// Like [`call`](Self::call) but turns `Response::Error` into `Err`.
    pub fn request(&mut self, req: &Request) -> anyhow::Result<Response> {
        match self.call(req)? {
            Response::Error { message } => bail!(message),
            r => Ok(r),
        }
    }

    pub fn status(&mut self) -> anyhow::Result<Status> {
        match self.request(&Request::Status)? {
            Response::Status(s) => Ok(*s),
            r => bail!("unexpected response: {r:?}"),
        }
    }
}

#[cfg(test)]
mod ipc_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir(name: &str, mode: u32) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lumen-ipc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(mode)).unwrap();
        d
    }

    #[test]
    fn only_a_private_directory_we_own_is_accepted() {
        let private = dir("private", 0o700);
        assert!(check_private_dir(&private, euid()).is_ok());
        assert!(check_private_dir(&private, euid() + 1).is_err(), "someone else's directory");
        let open = dir("open", 0o755);
        assert!(check_private_dir(&open, euid()).is_err(), "readable by others");
        let link = private.join("link");
        std::os::unix::fs::symlink(&private, &link).unwrap();
        assert!(check_private_dir(&link, euid()).is_err(), "symlink");
        assert!(check_private_dir(Path::new("/tmp"), euid()).is_err(), "shared /tmp");
        assert!(check_private_dir(Path::new("relative"), euid()).is_err());
        assert!(check_private_dir(&private.join("missing"), euid()).is_err());
        std::fs::remove_dir_all(private).unwrap();
        std::fs::remove_dir_all(open).unwrap();
    }

    #[test]
    fn peer_is_identified_by_the_kernel() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert_eq!(peer_uid(&a).unwrap(), euid());
        assert!(check_peer(&a).is_ok());
    }

    #[test]
    fn a_trickled_reply_hits_the_overall_deadline() {
        let (a, mut b) = UnixStream::pair().unwrap();
        // A byte every 20 ms keeps every single read well inside the timeout.
        let feeder = std::thread::spawn(move || while b.write_all(b" ").is_ok() {
            std::thread::sleep(Duration::from_millis(20));
        });
        let mut client = Client::new(a, Duration::from_millis(200)).unwrap();
        let start = Instant::now();
        assert!(client.call(&Request::Status).is_err());
        assert!(start.elapsed() < Duration::from_secs(2), "took {:?}", start.elapsed());
        // The connection is closed, so a late reply can't answer a later request.
        assert!(client.call(&Request::Status).is_err());
        feeder.join().unwrap();
    }

    #[test]
    fn a_reply_in_pieces_is_read_whole() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            b.write_all(b"{\"result\":").unwrap();
            std::thread::sleep(Duration::from_millis(50));
            b.write_all(b"\"ok\"}\n").unwrap();
            b
        });
        let mut client = Client::new(a, Duration::from_secs(5)).unwrap();
        assert!(matches!(client.call(&Request::Reload).unwrap(), Response::Ok));
        server.join().unwrap();
    }
}
