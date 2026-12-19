//! Linux operator helper. Run as root with SOCKET EXPECTED_MAIN_PID.
#![feature(peer_credentials_unix_socket)]
#![forbid(unsafe_code)]

use std::io::{self, BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{self, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{env, fs, net::Shutdown, path::PathBuf, thread};

const INTERVAL: Duration = Duration::from_secs(5);
const LIMIT: Duration = Duration::from_secs(300);
const GET: &str = "GET /restart-admission";
// Pass the fence and response only on stdin. jq prints a UUID and a fixed state.
const CHECK: &str = r#"
select(length == 2) | .[0] as [$pid,$token,$boot,$ticks] | .[1] |
select(.success == true and .ownership_failed == false and .shutdown_committed == false
  and has("ownership_error") and .ownership_error == null and has("maintenance_owner")) |
.daemon_incarnation as $inc |
select($inc | type == "string" and length == 36 and
  test("^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$")) |
(.active_build_ids == [] and .queued_build_ids == [] and .orphaned_build_ids == []
  and .client_lease_ids == [] and has("client_lease_scan_error")
  and .client_lease_scan_error == null) as $idle |
.maintenance_owner as $m |
if .admission_closed == false and .maintenance_closed == false and $m == null
  and .restart_permitted == false and $idle then "open"
elif .admission_closed == true and .maintenance_closed == true and $m.pid == $pid
  and $m.token == $token and $m.purpose == "restart" and $m.owner_presence == "live"
  and $m.process_identity.boot_id == $boot and $m.process_identity.start.platform == "linux"
  and $m.process_identity.start.ticks == $ticks then
  if $idle and .restart_permitted == true then "ready" else "owned" end
else empty end | $inc + " " + .
"#;

fn check(ok: bool) -> io::Result<()> {
    ok.then_some(())
        .ok_or_else(|| io::Error::other("admission check failed"))
}

fn start(pid: u32) -> io::Result<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(19)?.parse().ok())
        .ok_or_else(|| io::Error::other("invalid process identity"))
}

struct Lease {
    socket: Option<PathBuf>,
    pid: u32,
    birth: u64,
    proof: String,
    inc: String,
}

impl Lease {
    fn daemon_gone(&self) -> bool {
        match start(self.pid) {
            Ok(ticks) => ticks != self.birth,
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        }
    }

    fn ask(&mut self, request: &str) -> io::Result<String> {
        let path = self.socket.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        let mut s = UnixStream::connect(path)?;
        check(s.peer_cred()?.pid == Some(self.pid as i32) && start(self.pid)? == self.birth)?;
        s.set_write_timeout(Some(INTERVAL))?;
        writeln!(s, "{request}")?;
        s.shutdown(Shutdown::Write)?;
        let until = Instant::now() + INTERVAL;
        let mut raw = Vec::new();
        let mut buf = [0; 8192];
        loop {
            s.set_read_timeout(Some(until.saturating_duration_since(Instant::now())))?;
            let n = s.read(&mut buf)?;
            if n == 0 {
                break;
            }
            check(raw.len() + n <= 1_048_576)?;
            raw.extend_from_slice(&buf[..n]);
        }
        check(raw.starts_with(b"HTTP/1.0 200 ") || raw.starts_with(b"HTTP/1.1 200 "))?;
        let offset = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or(io::ErrorKind::InvalidData)?;
        let mut jq = Command::new("/usr/bin/jq")
            .env_clear()
            .args(["-ers", CHECK])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut input = jq.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
        let sent =
            writeln!(input, "{}", self.proof).and_then(|_| input.write_all(&raw[offset + 4..]));
        drop(input);
        let out = jq.wait_with_output()?;
        sent?;
        check(out.status.success())?;
        let answer = std::str::from_utf8(&out.stdout).map_err(io::Error::other)?;
        let (inc, state) = answer
            .trim_end()
            .split_once(' ')
            .ok_or(io::ErrorKind::InvalidData)?;
        if self.inc.is_empty() {
            self.inc = inc.into();
        }
        check(inc == self.inc)?;
        Ok(state.into())
    }

    fn hold(&mut self, fence: &str, identity: &str) -> io::Result<bool> {
        let until = Instant::now() + LIMIT;
        let acquire =
            format!("POST /restart-admission{fence}&purpose=restart&owner_identity={identity}");
        check(self.ask(&acquire)? == "ready")?;
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut input = io::stdin().lock();
            loop {
                let mut line = String::new();
                let event = match (&mut input).take(16).read_line(&mut line) {
                    Ok(0) => "RELEASE\n".into(),
                    Ok(_) => line,
                    Err(_) => String::new(),
                };
                let more = matches!(event.as_str(), "PING\n" | "HANDOFF\n");
                if tx.send(event).is_err() || !more {
                    break;
                }
            }
        });
        let mut reply = true;
        let mut handoff = false;
        let renew = format!("POST /restart-admission/renew{fence}");
        loop {
            check(Instant::now() < until)?;
            if reply {
                writeln!(io::stdout(), "READY")?;
                io::stdout().flush()?;
            }
            let wait = until
                .saturating_duration_since(Instant::now())
                .min(INTERVAL);
            let command = rx.recv_timeout(wait);
            check(Instant::now() < until)?;
            reply = match command.as_deref() {
                Ok("RELEASE\n") => return Ok(false),
                Ok("DONE\n") => {
                    check(self.daemon_gone())?;
                    return Ok(true);
                }
                Ok("PING\n" | "HANDOFF\n") if !handoff => true,
                Err(RecvTimeoutError::Timeout) => false,
                _ => return Err(io::ErrorKind::InvalidInput.into()),
            };
            if handoff {
                // Only an idle timer can reach here after HANDOFF. On loss of
                // contact, retire the socket permanently, including for cleanup.
                if self.daemon_gone() || !matches!(self.ask(&renew).as_deref(), Ok("ready")) {
                    self.socket = None;
                    let left = until.saturating_duration_since(Instant::now());
                    let done = rx.recv_timeout(left);
                    check(matches!(done.as_deref(), Ok("DONE\n")) && Instant::now() < until)?;
                    check(self.daemon_gone())?;
                    return Ok(true);
                }
            } else {
                check(self.ask(&renew)? == "ready")?;
                handoff = matches!(command.as_deref(), Ok("HANDOFF\n"));
            }
        }
    }

    fn release(&mut self, fence: &str) -> io::Result<()> {
        check(matches!(self.ask(GET)?.as_str(), "ready" | "owned"))?;
        check(self.ask(&format!("POST /restart-admission/release{fence}"))? == "open")?;
        check(self.ask(GET)? == "open")
    }
}

fn run() -> io::Result<()> {
    let args: Vec<_> = env::args_os().collect();
    let status = fs::read_to_string("/proc/self/status")?;
    check(
        args.len() == 3
            && status
                .lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2))
                == Some("0"),
    )?;
    let pid: u32 = args[2]
        .to_str()
        .ok_or(io::ErrorKind::InvalidInput)?
        .parse()
        .map_err(io::Error::other)?;
    check(pid > 0 && pid <= i32::MAX as u32)?;
    let token = fs::read_to_string("/proc/sys/kernel/random/uuid")?
        .trim()
        .to_owned();
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned();
    let me = process::id();
    let ticks = start(me)?;
    let proof = format!(r#"[{me},"{token}","{boot}",{ticks}]"#);
    let mut lease = Lease {
        socket: Some(args[1].clone().into()),
        pid,
        birth: start(pid)?,
        proof,
        inc: String::new(),
    };
    check(lease.ask(GET)? == "open")?;
    let fence = format!("?daemon_incarnation={}&token={token}", lease.inc);
    let held = lease.hold(&fence, &format!("{boot}:{ticks}"));
    if matches!(held, Ok(true)) {
        return Ok(());
    }
    // Even a failed acquire can have closed admission before the reply was lost.
    let released = lease.release(&fence);
    held.and(released)
}

fn main() {
    if run().is_err() {
        eprintln!("fleet-lease: admission or ownership unconfirmed");
        process::exit(1);
    }
}
