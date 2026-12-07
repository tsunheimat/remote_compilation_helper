//! Native Rust Linux force-stop protocol.
//!
//! Binds a kernel `pidfd` BEFORE re-consulting the configured Unix domain socket,
//! validates `SO_PEERCRED` + socket `(dev, ino, uid)` + duplicate-free `/status`
//! JSON, sends `SIGTERM` exclusively through `pidfd_send_signal` (so PID reuse can
//! never redirect the signal), and confirms both process exit and socket unlink.
//! Never removes sockets, signals raw numeric PIDs, or escalates to `SIGKILL`.

use anyhow::{Context, Result, bail, ensure};
use rch_common::process_identity::{ProcessObservation, observe_process};
use rustix::process::{Pid, PidfdFlags, Signal, geteuid, getppid, pidfd_open, pidfd_send_signal};
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use std::collections::BTreeMap;
use std::fmt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, Interest, unix::AsyncFd};
use tokio::net::UnixStream;

const MAX_REPLY: usize = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

type EndpointIdentity = (u64, u64, u32);

fn endpoint(path: &Path) -> Result<Option<EndpointIdentity>> {
    let info = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).context("inspect daemon socket metadata"),
    };
    let euid = geteuid().as_raw();
    ensure!(
        info.file_type().is_socket() && info.uid() == euid,
        "endpoint is not a socket owned by this user"
    );
    Ok(Some((info.dev(), info.ino(), info.uid())))
}

/// Strict JSON value parser that rejects duplicate object keys at any nesting depth.
#[derive(Debug)]
enum StrictJson {
    Null,
    Bool,
    UInt(u64),
    Int,
    Float,
    Str(String),
    Array,
    Object(BTreeMap<String, StrictJson>),
}

impl<'de> Deserialize<'de> for StrictJson {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StrictVisitor;

        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = StrictJson;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("valid JSON without duplicate object keys")
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson::Bool)
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                if let Ok(u) = u64::try_from(v) {
                    Ok(StrictJson::UInt(u))
                } else {
                    Ok(StrictJson::Int)
                }
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson::UInt(v))
            }

            fn visit_f64<E: de::Error>(self, _v: f64) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson::Float)
            }

            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson::Str(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson::Str(v))
            }

            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson::Null)
            }

            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(StrictJson::Null)
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<StrictJson>()?.is_some() {}
                Ok(StrictJson::Array)
            }

            fn visit_map<M>(self, mut map: M) -> std::result::Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut entries = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, StrictJson>()? {
                    if entries.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate daemon response field"));
                    }
                }
                Ok(StrictJson::Object(entries))
            }
        }

        deserializer.deserialize_any(StrictVisitor)
    }
}

fn decode_status(payload: &[u8], expected_path: &str, expected_pid: u32) -> Result<()> {
    let text = std::str::from_utf8(payload).context("daemon status response is not UTF-8")?;
    let (header, body) = if let Some(parts) = text.split_once("\r\n\r\n") {
        parts
    } else if let Some(parts) = text.split_once("\n\n") {
        parts
    } else {
        bail!("daemon status response missing header separator");
    };
    let first_line = header.lines().next().unwrap_or_default();
    let mut status_tokens = first_line.split_whitespace();
    ensure!(
        matches!(status_tokens.next(), Some("HTTP/1.1" | "HTTP/1.0"))
            && status_tokens.next() == Some("200"),
        "daemon status was not acknowledged"
    );
    let root: StrictJson =
        serde_json::from_str(body).context("invalid daemon status JSON payload")?;
    let StrictJson::Object(top) = root else {
        bail!("daemon status payload is not a JSON object");
    };
    let Some(StrictJson::Object(daemon)) = top.get("daemon") else {
        bail!("daemon status missing daemon object");
    };
    let expected = u64::from(expected_pid);
    let pid_matches = match daemon.get("pid") {
        Some(StrictJson::UInt(p)) => *p == expected,
        _ => false,
    };
    let path_matches = match daemon.get("socket_path") {
        Some(StrictJson::Str(s)) => s == expected_path,
        _ => false,
    };
    ensure!(
        pid_matches && path_matches,
        "daemon status does not match the bound peer and socket"
    );
    Ok(())
}

pub(super) async fn stop(socket_path: &Path, pid: u32) -> Result<()> {
    stop_with_timeouts(socket_path, pid, REQUEST_TIMEOUT, EXIT_TIMEOUT).await
}

async fn stop_with_timeouts(
    socket_path: &Path,
    pid: u32,
    request_timeout: Duration,
    exit_timeout: Duration,
) -> Result<()> {
    ensure!(
        pid > 1 && pid != std::process::id(),
        "refusing an unsafe daemon PID"
    );
    let raw_pid = i32::try_from(pid).context("refusing an unsafe daemon PID")?;
    if let Some(ppid) = getppid() {
        ensure!(
            ppid.as_raw_nonzero().get() != raw_pid,
            "refusing an unsafe daemon PID"
        );
    }
    let path_str = socket_path
        .to_str()
        .context("invalid force-stop socket path encoding")?;
    let has_ctrl = path_str.bytes().any(|b| b < 32 || b == 127);
    ensure!(
        socket_path.is_absolute() && !has_ctrl,
        "invalid force-stop path with control characters or relative form"
    );
    ensure!(
        !request_timeout.is_zero() && !exit_timeout.is_zero(),
        "invalid force-stop request or process retirement timeout"
    );

    let identity =
        endpoint(socket_path)?.context("daemon endpoint disappeared before force-stop binding")?;
    let target_pid = Pid::from_raw(raw_pid).context("refusing an unsafe daemon PID")?;

    // Bind the kernel pidfd BEFORE opening a new status exchange. Any subsequent
    // exit or PID reuse cannot redirect pidfd_send_signal to another process.
    let handle = pidfd_open(target_pid, PidfdFlags::empty())
        .context("cannot open Linux pidfd for daemon force-stop; use --drain")?;
    let initial_proc = observe_process(pid);
    ensure!(
        matches!(initial_proc, ProcessObservation::Present(_)),
        "bound daemon already exited; no signal sent"
    );
    #[allow(deprecated)]
    let async_fd = AsyncFd::with_interest(handle, Interest::READABLE)
        .context("register daemon pidfd readiness monitor")?;
    if tokio::time::timeout(Duration::from_millis(1), async_fd.readable())
        .await
        .is_ok()
    {
        bail!("bound daemon already exited; no signal sent");
    }

    let request_deadline = tokio::time::Instant::now() + request_timeout;
    {
        let connect_fut = UnixStream::connect(socket_path);
        let mut peer = tokio::time::timeout_at(request_deadline, connect_fut)
            .await
            .context("daemon status connect deadline expired; no signal sent")?
            .context("connect daemon socket for force-stop verification")?;

        let cred = peer
            .peer_cred()
            .context("inspect daemon socket peer credentials")?;
        let euid = geteuid().as_raw();
        ensure!(
            cred.pid() == Some(raw_pid) && cred.uid() == euid,
            "configured endpoint belongs to another process or user"
        );
        ensure!(
            endpoint(socket_path)? == Some(identity),
            "endpoint changed during force-stop verification binding"
        );

        tokio::time::timeout_at(request_deadline, async {
            peer.write_all(b"GET /status\n").await?;
            peer.shutdown().await?;
            Ok::<_, std::io::Error>(())
        })
        .await
        .context("daemon status write deadline expired; no signal sent")?
        .context("send daemon status request")?;

        let mut payload = Vec::new();
        tokio::time::timeout_at(request_deadline, async {
            (&mut peer)
                .take((MAX_REPLY + 1) as u64)
                .read_to_end(&mut payload)
                .await
        })
        .await
        .context("daemon status deadline expired; no signal sent")?
        .context("read daemon status response")?;
        ensure!(
            payload.len() <= MAX_REPLY,
            "oversized daemon status response; no signal sent"
        );

        decode_status(&payload, path_str, pid)?;

        let already_exited = observe_process(pid) != initial_proc
            || tokio::time::timeout(Duration::from_millis(1), async_fd.readable())
                .await
                .is_ok();
        ensure!(
            endpoint(socket_path)? == Some(identity) && !already_exited,
            "daemon identity changed before TERM; no signal sent"
        );

        pidfd_send_signal(async_fd.get_ref(), Signal::TERM)
            .context("send SIGTERM to bound daemon pidfd")?;
    }

    let exit_deadline = Instant::now() + exit_timeout;
    loop {
        let current = endpoint(socket_path)?;
        if current.is_some() && current != Some(identity) {
            bail!("replacement endpoint appeared; retained without modification");
        }
        let exited = observe_process(pid) != initial_proc
            || tokio::time::timeout(Duration::from_millis(25), async_fd.readable())
                .await
                .is_ok();
        let current = endpoint(socket_path)?;
        if current.is_some() && current != Some(identity) {
            bail!("replacement endpoint appeared; retained without modification");
        }
        if exited && current.is_none() {
            return Ok(());
        }
        if Instant::now() >= exit_deadline {
            bail!("TERM sent but process exit and socket retirement unconfirmed; retained");
        }
        let remaining = exit_deadline.saturating_duration_since(Instant::now());
        let pause = remaining.min(Duration::from_millis(25));
        tokio::time::sleep(pause).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SOCK: &str = "/tmp/rch.sock";

    fn status_reply(code: &str, body: &str) -> Vec<u8> {
        let text = format!("HTTP/1.1 {code}\r\n\r\n{body}");
        text.into_bytes()
    }

    #[test]
    fn decode_status_validates_http_duplicates_and_identity() {
        let ok = status_reply(
            "200 OK",
            r#"{"daemon":{"pid":4242,"socket_path":"/tmp/rch.sock"}}"#,
        );
        assert!(decode_status(&ok, TEST_SOCK, 4242).is_ok());

        let dup = status_reply(
            "200 OK",
            r#"{"daemon":{"pid":4242,"pid":4242,"socket_path":"/tmp/rch.sock"}}"#,
        );
        assert!(decode_status(&dup, TEST_SOCK, 4242).is_err());

        let bool_pid = status_reply(
            "200 OK",
            r#"{"daemon":{"pid":true,"socket_path":"/tmp/rch.sock"}}"#,
        );
        assert!(decode_status(&bool_pid, TEST_SOCK, 1).is_err());

        let wrong_sock = status_reply(
            "200 OK",
            r#"{"daemon":{"pid":4242,"socket_path":"/tmp/other.sock"}}"#,
        );
        assert!(decode_status(&wrong_sock, TEST_SOCK, 4242).is_err());

        let bad_http = status_reply(
            "503 Busy",
            r#"{"daemon":{"pid":4242,"socket_path":"/tmp/rch.sock"}}"#,
        );
        assert!(decode_status(&bad_http, TEST_SOCK, 4242).is_err());
    }

    #[tokio::test]
    async fn unsafe_pids_and_invalid_paths_fail_before_socket_contact() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("daemon.sock");
        let fast = Duration::from_millis(100);
        for bad_pid in [0, 1, std::process::id()] {
            let res = stop_with_timeouts(&sock, bad_pid, fast, fast).await;
            assert!(res.is_err());
        }
        let rel = Path::new("relative.sock");
        let res = stop_with_timeouts(rel, 999_999, fast, fast).await;
        assert!(res.is_err());
        let newline = dir.path().join("bad\nsock");
        let res = stop_with_timeouts(&newline, 999_999, fast, fast).await;
        assert!(res.is_err());
    }
}
