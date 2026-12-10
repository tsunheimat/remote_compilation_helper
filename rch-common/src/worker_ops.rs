//! Native pure-Rust worker operations shared by `rch-wkr` and local unit tests.
//!
//! Replaces legacy embedded Python and shell helper scripts on remote workers:
//! - Descriptor-relative result directory probing (`probe-result-dir`)
//! - Symlink-safe raw launch script staging (`stage-launch`)
//! - Clean-overlay SHA-256 freshness ledger & nanosecond mtime restoration (`refresh-freshness`)
//! - RTK bounded stream capture & multicall tool interception (`rtk-capture`)
//! - Multi-root `flock(2)` source authority lock holder (`source-lock`)
//! - Boot-id and `/proc` start-tick verified process-group cancellation (`cancel-group`)
//! - Out-of-source guarded Go compilation & atomic artifact publication (`go-build`)

#![forbid(unsafe_code)]

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, FlockOperation, Mode, OFlags, Timespec, Timestamps, flock, fstat,
    mkdirat, open, openat, readlinkat, statat, symlinkat, utimensat,
};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::process::{Pid, Signal, geteuid, kill_current_process_group, kill_process_group};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const MODE_0700: Mode = Mode::RUSR.union(Mode::WUSR).union(Mode::XUSR);
const MODE_0600: Mode = Mode::RUSR.union(Mode::WUSR);

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(bytes);
    let raw: [u8; 32] = digest.finalize().into();
    hex_lower(&raw)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StatInfo {
    dev: u64,
    ino: u64,
    uid: u32,
    nlink: u64,
    mode: u32,
    file_type: FileType,
    size: u64,
    atime_ns: i128,
    mtime_ns: i128,
    ctime_ns: i128,
}

impl StatInfo {
    #[allow(clippy::unnecessary_cast)]
    fn from_stat(st: &rustix::fs::Stat) -> Self {
        Self {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            uid: st.st_uid as u32,
            nlink: st.st_nlink as u64,
            mode: st.st_mode as u32,
            file_type: FileType::from_raw_mode(st.st_mode),
            size: u64::try_from(st.st_size).unwrap_or(0),
            atime_ns: (st.st_atime as i128) * 1_000_000_000 + (st.st_atime_nsec as i128),
            mtime_ns: (st.st_mtime as i128) * 1_000_000_000 + (st.st_mtime_nsec as i128),
            ctime_ns: (st.st_ctime as i128) * 1_000_000_000 + (st.st_ctime_nsec as i128),
        }
    }

    fn identity(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }

    fn imode(&self) -> u32 {
        self.mode & 0o7777
    }

    fn mutation_stamp(&self) -> (u64, u64, u32, u64, i128, i128) {
        (
            self.dev,
            self.ino,
            self.mode,
            self.size,
            self.mtime_ns,
            self.ctime_ns,
        )
    }
}

#[allow(clippy::unnecessary_cast)]
fn ns_to_timespec(ns: i128) -> Timespec {
    let secs = ns.div_euclid(1_000_000_000);
    let nsecs = ns.rem_euclid(1_000_000_000);
    Timespec {
        tv_sec: secs as rustix::fs::Secs,
        tv_nsec: nsecs as rustix::fs::Nsecs,
    }
}

fn current_realtime_ns() -> Result<i128> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("worker system clock precedes UNIX_EPOCH")?;
    i128::try_from(duration.as_nanos()).context("timestamp overflow")
}

// ============================================================================
// 1. Result Directory Probe (`probe-result-dir`)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbePresence {
    Present,
    Absent,
    NotDirectory,
    Symlink,
}

impl ProbePresence {
    #[must_use]
    pub const fn as_receipt_suffix(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Absent => "absent",
            Self::NotDirectory => "not-directory",
            Self::Symlink => "symlink",
        }
    }
}

/// Observation callback for a child path relative to its opened directory.
pub type ProbeChildHook<'a> = &'a mut dyn FnMut(&File, &str);

/// Optional deterministic fault-injection hooks for race-condition unit tests.
#[derive(Default)]
pub struct ProbeHooks<'a> {
    pub before_open_child: Option<ProbeChildHook<'a>>,
    pub before_stat_child: Option<ProbeChildHook<'a>>,
    pub after_stat_miss: Option<ProbeChildHook<'a>>,
    pub after_stat_hit: Option<ProbeChildHook<'a>>,
}

pub fn probe_result_dir(root: &Path, relative: &str) -> Result<ProbePresence> {
    let mut hooks = ProbeHooks::default();
    probe_result_dir_with_hooks(root, relative, &mut hooks)
}

pub fn probe_result_dir_with_hooks(
    root: &Path,
    relative: &str,
    hooks: &mut ProbeHooks<'_>,
) -> Result<ProbePresence> {
    let root_str = root.to_str().context("result root must be UTF-8")?;
    let parts: Vec<&str> = relative.split('/').collect();
    ensure!(
        root_str.starts_with('/')
            && !relative.is_empty()
            && !parts.is_empty()
            && !parts.iter().any(|p| matches!(*p, "" | "." | "..")),
        "invalid admitted result path"
    );

    let root_fd = File::from(
        open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("open result source root")?,
    );
    let root_identity = StatInfo::from_stat(&fstat(&root_fd)?).identity();

    let mut held: Vec<File> = vec![root_fd];
    let mut edges: Vec<(usize, String, (u64, u64))> = Vec::new();

    let verify_unchanged_chain =
        |held: &[File], edges: &[(usize, String, (u64, u64))]| -> Result<()> {
            // Follow root alias (like os.stat(root) in Python) and verify identity matches root_fd.
            let current_root = StatInfo::from_stat(&statat(CWD, root, AtFlags::empty())?);
            ensure!(
                current_root.file_type == FileType::Directory
                    && current_root.identity() == root_identity,
                "result source root changed during probe"
            );
            for (parent_idx, name, expected_id) in edges {
                let current = StatInfo::from_stat(&statat(
                    &held[*parent_idx],
                    name.as_str(),
                    AtFlags::SYMLINK_NOFOLLOW,
                )?);
                ensure!(
                    current.file_type == FileType::Directory && current.identity() == *expected_id,
                    "result parent changed during probe"
                );
            }
            Ok(())
        };

    for (index, part) in parts.iter().copied().enumerate() {
        let parent_idx = held.len() - 1;
        if let Some(hook) = hooks.before_stat_child.as_deref_mut() {
            hook(&held[parent_idx], part);
        }
        let metadata = match statat(&held[parent_idx], part, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => {
                let info = StatInfo::from_stat(&st);
                if let Some(hook) = hooks.after_stat_hit.as_deref_mut() {
                    hook(&held[parent_idx], part);
                }
                info
            }
            Err(Errno::NOENT) => {
                if let Some(hook) = hooks.after_stat_miss.as_deref_mut() {
                    hook(&held[parent_idx], part);
                }
                verify_unchanged_chain(&held, &edges)?;
                match statat(&held[parent_idx], part, AtFlags::SYMLINK_NOFOLLOW) {
                    Err(Errno::NOENT) => return Ok(ProbePresence::Absent),
                    Ok(_) => bail!("result path appeared during absence probe"),
                    Err(err) => return Err(err.into()),
                }
            }
            Err(err) => return Err(err.into()),
        };

        if metadata.file_type != FileType::Directory || index == parts.len() - 1 {
            verify_unchanged_chain(&held, &edges)?;
            let current =
                StatInfo::from_stat(&statat(&held[parent_idx], part, AtFlags::SYMLINK_NOFOLLOW)?);
            ensure!(
                current.identity() == metadata.identity()
                    && current.file_type == metadata.file_type,
                "result entry changed during type probe"
            );
            return Ok(if current.file_type == FileType::Symlink {
                ProbePresence::Symlink
            } else if current.file_type != FileType::Directory {
                ProbePresence::NotDirectory
            } else {
                ProbePresence::Present
            });
        }

        if let Some(hook) = hooks.before_open_child.as_deref_mut() {
            hook(&held[parent_idx], part);
        }
        let child = File::from(openat(
            &held[parent_idx],
            part,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let opened = StatInfo::from_stat(&fstat(&child)?);
        ensure!(
            opened.file_type == FileType::Directory && opened.identity() == metadata.identity(),
            "result parent replaced between inspection and open"
        );
        edges.push((parent_idx, part.to_owned(), opened.identity()));
        held.push(child);
    }

    bail!("empty result probe path")
}

pub fn run_probe_result_dir_cli(root: &Path, relative: &str, token: &str) -> Result<()> {
    let presence = probe_result_dir(root, relative)?;
    println!("{token}:{}", presence.as_receipt_suffix());
    Ok(())
}

// ============================================================================
// 2. Raw Launch Stager (`stage-launch`)
// ============================================================================

pub fn stage_launch_file<R: Read>(path: &str, mut reader: R) -> Result<()> {
    let parts: Vec<&str> = path.split('/').collect();
    ensure!(
        path.starts_with('/')
            && parts.len() >= 2
            && !parts.iter().any(|p| matches!(*p, "." | "..")),
        "stage-launch requires a normalized absolute Unix path"
    );
    let leaf = *parts.last().context("missing launch filename")?;
    ensure!(!leaf.is_empty(), "launch path cannot end with '/'");

    let mut fd = File::from(
        open(
            "/",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("open root directory")?,
    );

    for part in &parts[1..parts.len() - 1] {
        if part.is_empty() {
            continue;
        }
        match mkdirat(&fd, *part, MODE_0700) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(err) => return Err(err).with_context(|| format!("mkdir {part}")),
        }
        let child = File::from(
            openat(
                &fd,
                *part,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .with_context(|| format!("open directory component {part}"))?,
        );
        fd = child;
    }

    let mut out = File::from(
        openat(
            &fd,
            leaf,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            MODE_0600,
        )
        .with_context(|| format!("create exclusive launch file {leaf}"))?,
    );

    let mut buf = [0_u8; 65_536];
    loop {
        let n = reader.read(&mut buf).context("read launch payload")?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).context("write launch payload")?;
    }
    out.flush().context("flush launch file")?;
    out.sync_all().context("fsync launch file")?;
    Ok(())
}

pub fn stage_launch_from_stdin(path: &str) -> Result<()> {
    let stdin = std::io::stdin();
    stage_launch_file(path, stdin.lock())
}

// ============================================================================
// 3. Clean-Overlay Freshness Ledger (`refresh-freshness`)
// ============================================================================

const FRESHNESS_MAX_ENTRIES: usize = 200_000;
const FRESHNESS_MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const FRESHNESS_MAX_LEDGER: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LedgerEntry {
    fingerprint: String,
    mtime_ns: i128,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LedgerPayload {
    entries: BTreeMap<String, LedgerEntry>,
    epoch_ns: i128,
    identity: String,
    schema: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LedgerEnvelope {
    payload: LedgerPayload,
    sha256: String,
}

fn require_freshness(condition: bool, reason: &str) -> Result<()> {
    if !condition {
        bail!("RCH: source freshness unproved: {reason}");
    }
    Ok(())
}

fn canonical_digest<T: Serialize>(value: &T) -> Result<String> {
    let bytes = serde_json::to_vec(value).context("serialize freshness value")?;
    Ok(sha256_hex(&bytes))
}

fn regular_control_stat(path: &Path) -> Result<Option<StatInfo>> {
    match statat(CWD, path, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            let info = StatInfo::from_stat(&st);
            require_freshness(
                info.file_type == FileType::RegularFile,
                "nonregular freshness control",
            )?;
            Ok(Some(info))
        }
        Err(Errno::NOENT) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn open_parent_fd(root_fd: &File, relative: &str) -> Result<(File, String)> {
    let mut descriptor = root_fd.try_clone().context("dup root_fd")?;
    if relative.is_empty() {
        return Ok((descriptor, ".".to_owned()));
    }
    let parts: Vec<&str> = relative.split('/').collect();
    for part in &parts[..parts.len() - 1] {
        let next = File::from(openat(
            &descriptor,
            *part,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        descriptor = next;
    }
    Ok((descriptor, (*parts.last().unwrap()).to_owned()))
}

fn valid_ledger_rel_path(path: &str) -> bool {
    path.is_empty()
        || (!path.starts_with('/') && path.split('/').all(|part| !matches!(part, "" | "." | "..")))
}

fn valid_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_previous_ledger(
    epoch_path: &Path,
    ledger_path: &Path,
    epoch_info: Option<StatInfo>,
    ledger_info: Option<StatInfo>,
) -> Result<BTreeMap<String, LedgerEntry>> {
    let (Some(epoch_info), Some(ledger_info)) = (epoch_info, ledger_info) else {
        return Ok(BTreeMap::new());
    };
    if ledger_info.size > FRESHNESS_MAX_LEDGER as u64 {
        return Ok(BTreeMap::new());
    }
    let mut ledger_file = File::from(open(
        ledger_path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let mut encoded = Vec::new();
    (&mut ledger_file)
        .take((FRESHNESS_MAX_LEDGER + 1) as u64)
        .read_to_end(&mut encoded)?;
    require_freshness(
        encoded.len() <= FRESHNESS_MAX_LEDGER,
        "freshness ledger grew beyond cap",
    )?;
    let Ok(stored) = serde_json::from_slice::<LedgerEnvelope>(&encoded) else {
        return Ok(BTreeMap::new());
    };
    let mut epoch_file = File::from(open(
        epoch_path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let mut marker = Vec::new();
    (&mut epoch_file).take(66).read_to_end(&mut marker)?;

    let expected_digest = canonical_digest(&stored.payload)?;
    let expected_marker = format!("{}\n", stored.payload.identity);
    let mut valid = stored.sha256 == expected_digest
        && stored.payload.schema == 2
        && valid_hex_64(&stored.payload.identity)
        && marker == expected_marker.as_bytes()
        && epoch_info.mtime_ns == stored.payload.epoch_ns
        && stored.payload.entries.len() <= FRESHNESS_MAX_ENTRIES;

    if valid {
        for (path, entry) in &stored.payload.entries {
            if !valid_ledger_rel_path(path)
                || !valid_hex_64(&entry.fingerprint)
                || entry.mtime_ns < 0
                || entry.mtime_ns > stored.payload.epoch_ns
            {
                valid = false;
                break;
            }
        }
    }
    Ok(if valid {
        stored.payload.entries
    } else {
        BTreeMap::new()
    })
}

fn scan_source_inventory(
    root_path: &Path,
    root_fd: &File,
    root_identity: (u64, u64),
) -> Result<BTreeMap<String, String>> {
    struct State<'a> {
        root_fd: &'a File,
        entries: BTreeMap<String, Option<String>>,
        total_bytes: u64,
    }

    impl State<'_> {
        fn visit(&mut self, relative: &str, depth: usize) -> Result<String> {
            require_freshness(
                depth <= 128 && self.entries.len() < FRESHNESS_MAX_ENTRIES,
                "source inventory cap exceeded",
            )?;
            let (directory_fd, name) = open_parent_fd(self.root_fd, relative)?;
            let before = StatInfo::from_stat(&statat(
                &directory_fd,
                name.as_str(),
                AtFlags::SYMLINK_NOFOLLOW,
            )?);
            let mode = before.imode();
            self.entries.insert(relative.to_owned(), None);

            let fingerprint = match before.file_type {
                FileType::RegularFile => {
                    self.total_bytes = self
                        .total_bytes
                        .checked_add(before.size)
                        .context("source byte count overflow")?;
                    require_freshness(
                        self.total_bytes <= FRESHNESS_MAX_BYTES,
                        "source byte cap exceeded",
                    )?;
                    let mut stream = File::from(openat(
                        &directory_fd,
                        name.as_str(),
                        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )?);
                    let opened = StatInfo::from_stat(&fstat(&stream)?);
                    require_freshness(
                        opened.identity() == before.identity(),
                        "source replaced while hashing",
                    )?;
                    let mut hasher = Sha256::new();
                    let mut read_bytes = 0_u64;
                    let mut buf = vec![0_u8; 64 * 1024];
                    loop {
                        let n = stream.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        read_bytes += n as u64;
                        require_freshness(read_bytes <= before.size, "source grew while hashing")?;
                        hasher.update(&buf[..n]);
                    }
                    let content_hex = hex_lower(&<[u8; 32]>::from(hasher.finalize()));
                    canonical_digest(&("file", mode, before.size, content_hex))?
                }
                FileType::Symlink => {
                    let target = readlinkat(&directory_fd, name.as_str(), Vec::new())?;
                    canonical_digest(&("symlink", mode, target.to_bytes()))?
                }
                FileType::Directory => {
                    let child_fd = File::from(openat(
                        &directory_fd,
                        name.as_str(),
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )?);
                    let mut children = Vec::new();
                    for item in Dir::read_from(&child_fd)? {
                        let item = item?;
                        let raw = item.file_name();
                        if matches!(raw.to_bytes(), b"." | b"..") {
                            continue;
                        }
                        require_freshness(
                            children.len() + self.entries.len() < FRESHNESS_MAX_ENTRIES,
                            "source directory cap exceeded",
                        )?;
                        let child_name = raw
                            .to_str()
                            .context("RCH: source freshness unproved: non-UTF-8 source filename")?
                            .to_owned();
                        children.push(child_name);
                    }
                    drop(child_fd);
                    children.sort();
                    let mut child_digests = Vec::with_capacity(children.len());
                    for child_name in children {
                        let child_rel = if relative.is_empty() {
                            child_name.clone()
                        } else {
                            format!("{relative}/{child_name}")
                        };
                        let child_fp = self.visit(&child_rel, depth + 1)?;
                        child_digests.push((child_name, child_fp));
                    }
                    canonical_digest(&("directory", mode, child_digests))?
                }
                _ => bail!("RCH: unsupported source entry type"),
            };

            let after = StatInfo::from_stat(&statat(
                &directory_fd,
                name.as_str(),
                AtFlags::SYMLINK_NOFOLLOW,
            )?);
            drop(directory_fd);
            require_freshness(
                before.mutation_stamp() == after.mutation_stamp(),
                "source changed while hashing",
            )?;
            self.entries
                .insert(relative.to_owned(), Some(fingerprint.clone()));
            Ok(fingerprint)
        }
    }

    let mut state = State {
        root_fd,
        entries: BTreeMap::new(),
        total_bytes: 0,
    };
    state.visit("", 0)?;
    let named_root = StatInfo::from_stat(&statat(CWD, root_path, AtFlags::SYMLINK_NOFOLLOW)?);
    require_freshness(
        named_root.identity() == root_identity,
        "source root replaced",
    )?;

    state
        .entries
        .into_iter()
        .map(|(k, v)| Ok((k, v.context("incomplete inventory entry")?)))
        .collect()
}

/// Directory observation callback used by freshness race tests.
pub type PoolDirectoryHook<'a> = &'a mut dyn FnMut(&Path) -> Result<()>;

fn max_pool_artifact_mtime_ns(
    pool: &Path,
    mut on_dir: Option<PoolDirectoryHook<'_>>,
) -> Result<i128> {
    let mut max_ns = 0_i128;
    let mut stack = vec![pool.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Some(hook) = on_dir.as_deref_mut() {
            hook(&dir)?;
        }
        for entry in std::fs::read_dir(&dir)
            .with_context(|| format!("read artifact pool directory {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let info = StatInfo::from_stat(&statat(CWD, &path, AtFlags::SYMLINK_NOFOLLOW)?);
            match info.file_type {
                FileType::Directory => stack.push(path),
                FileType::RegularFile => max_ns = max_ns.max(info.mtime_ns),
                _ => {}
            }
        }
    }
    Ok(max_ns)
}

pub fn refresh_clean_overlay_freshness(
    root: &Path,
    pool: &Path,
    epoch: &Path,
    identity: &str,
) -> Result<(usize, usize)> {
    refresh_clean_overlay_freshness_with_pool_hook(root, pool, epoch, identity, None)
}

pub fn refresh_clean_overlay_freshness_with_pool_hook(
    root: &Path,
    pool: &Path,
    epoch: &Path,
    identity: &str,
    pool_dir_hook: Option<PoolDirectoryHook<'_>>,
) -> Result<(usize, usize)> {
    require_freshness(valid_hex_64(identity), "invalid source freshness identity")?;

    let root_stat = StatInfo::from_stat(
        &statat(CWD, root, AtFlags::SYMLINK_NOFOLLOW).context("stat source root")?,
    );
    require_freshness(
        root_stat.file_type == FileType::Directory,
        "source root is not a real directory",
    )?;

    let pool_exists = match statat(CWD, pool, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            let info = StatInfo::from_stat(&st);
            require_freshness(
                info.file_type == FileType::Directory,
                "target pool is not a real directory",
            )?;
            true
        }
        Err(Errno::NOENT) => false,
        Err(err) => return Err(err.into()),
    };

    let root_fd = File::from(open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let root_identity = StatInfo::from_stat(&fstat(&root_fd)?).identity();

    let mut ledger_os = epoch.as_os_str().to_os_string();
    ledger_os.push(".files-v2");
    let ledger = PathBuf::from(ledger_os);

    let epoch_info = regular_control_stat(epoch)?;
    let ledger_info = regular_control_stat(&ledger)?;
    let previous = read_previous_ledger(epoch, &ledger, epoch_info, ledger_info)?;

    let current_fps = scan_source_inventory(root, &root_fd, root_identity)?;
    let changed: Vec<&String> = current_fps
        .iter()
        .filter_map(|(path, fp)| {
            let same = previous
                .get(path)
                .is_some_and(|prior| prior.fingerprint == *fp);
            (!same).then_some(path)
        })
        .collect();
    let changed_count = changed.len();
    let total_count = current_fps.len();

    let mut anchor_ns = previous
        .values()
        .map(|entry| entry.mtime_ns)
        .max()
        .unwrap_or(0);
    if !changed.is_empty() && pool_exists {
        let pool_max = max_pool_artifact_mtime_ns(pool, pool_dir_hook)?;
        if pool_max > anchor_ns {
            anchor_ns = pool_max;
        }
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stamp_ns = current_realtime_ns()?;
    while stamp_ns <= anchor_ns {
        require_freshness(
            Instant::now() < deadline,
            "worker clock cannot advance beyond cached artifacts",
        )?;
        std::thread::sleep(Duration::from_millis(10));
        stamp_ns = current_realtime_ns()?;
    }

    let mut ordered_paths: Vec<&String> = current_fps.keys().collect();
    ordered_paths.sort_by(|a, b| {
        let depth_a = if a.is_empty() {
            0
        } else {
            a.matches('/').count() + 1
        };
        let depth_b = if b.is_empty() {
            0
        } else {
            b.matches('/').count() + 1
        };
        depth_b.cmp(&depth_a).then_with(|| a.cmp(b))
    });

    let mut next_entries = BTreeMap::new();
    for relative in ordered_paths {
        let fp = &current_fps[relative];
        let modified = match previous.get(relative) {
            Some(prior) if prior.fingerprint == *fp => prior.mtime_ns,
            _ => stamp_ns,
        };
        let (directory_fd, name) = open_parent_fd(&root_fd, relative)?;
        let info = StatInfo::from_stat(&statat(
            &directory_fd,
            name.as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        )?);
        let timestamps = Timestamps {
            last_access: ns_to_timespec(info.atime_ns),
            last_modification: ns_to_timespec(modified),
        };
        utimensat(
            &directory_fd,
            name.as_str(),
            &timestamps,
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        let updated = StatInfo::from_stat(&statat(
            &directory_fd,
            name.as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        )?);
        require_freshness(
            updated.mtime_ns == modified,
            "source timestamp precision changed",
        )?;
        next_entries.insert(
            relative.clone(),
            LedgerEntry {
                fingerprint: fp.clone(),
                mtime_ns: modified,
            },
        );
    }

    let verified_fps = scan_source_inventory(root, &root_fd, root_identity)?;
    require_freshness(
        current_fps == verified_fps,
        "source changed during freshness refresh",
    )?;

    let payload = LedgerPayload {
        entries: next_entries,
        epoch_ns: stamp_ns,
        identity: identity.to_owned(),
        schema: 2,
    };
    let envelope = LedgerEnvelope {
        sha256: canonical_digest(&payload)?,
        payload,
    };
    let encoded = serde_json::to_vec(&envelope).context("encode freshness ledger")?;
    require_freshness(
        encoded.len() <= FRESHNESS_MAX_LEDGER,
        "freshness ledger cap exceeded",
    )?;

    let epoch_parent = epoch
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let ledger_prefix = format!(
        "{}.pending.",
        ledger
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ledger")
    );
    let epoch_prefix = format!(
        "{}.pending.",
        epoch
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("epoch")
    );

    let mut pending_ledger = tempfile::Builder::new()
        .prefix(&ledger_prefix)
        .tempfile_in(epoch_parent)
        .context("stage pending freshness ledger")?;
    pending_ledger.write_all(&encoded)?;
    pending_ledger.flush()?;
    pending_ledger.as_file().sync_all()?;

    let mut pending_epoch = tempfile::Builder::new()
        .prefix(&epoch_prefix)
        .tempfile_in(epoch_parent)
        .context("stage pending freshness epoch")?;
    pending_epoch.write_all(format!("{identity}\n").as_bytes())?;
    pending_epoch.flush()?;
    pending_epoch.as_file().sync_all()?;

    let epoch_times = Timestamps {
        last_access: ns_to_timespec(stamp_ns),
        last_modification: ns_to_timespec(stamp_ns),
    };
    utimensat(
        CWD,
        pending_epoch.path(),
        &epoch_times,
        AtFlags::SYMLINK_NOFOLLOW,
    )?;
    let staged_epoch_stat = StatInfo::from_stat(&statat(
        CWD,
        pending_epoch.path(),
        AtFlags::SYMLINK_NOFOLLOW,
    )?);
    require_freshness(
        staged_epoch_stat.mtime_ns == stamp_ns,
        "epoch timestamp precision changed",
    )?;

    pending_ledger
        .persist(&ledger)
        .map_err(|e| e.error)
        .context("publish freshness ledger")?;
    pending_epoch
        .persist(epoch)
        .map_err(|e| e.error)
        .context("publish freshness epoch")?;

    let parent_dir = File::from(open(
        epoch_parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    parent_dir.sync_all()?;

    Ok((total_count - changed_count, changed_count))
}

pub fn run_refresh_freshness_cli(
    root: &Path,
    pool: &Path,
    epoch: &Path,
    identity: &str,
) -> Result<()> {
    let (unchanged, changed) = refresh_clean_overlay_freshness(root, pool, epoch, identity)?;
    println!("RCH_SOURCE_FRESHNESS_V2 unchanged={unchanged} changed={changed}");
    Ok(())
}

// ============================================================================
// 4. RTK Stream Capture (`rtk-capture` + multicall symlink interception)
// ============================================================================

const RTK_BYTE_LIMIT: u64 = 64 * 1024 * 1024;
const RTK_FILE_LIMIT: usize = 256;
pub const RTK_ENV_ROOT: &str = "RCH_RTK_CAPTURE_ROOT";
pub const RTK_ENV_IDENTITY: &str = "RCH_RTK_CAPTURE_IDENTITY";
pub const RTK_ENV_LAUNCHER: &str = "RCH_RTK_CAPTURE_LAUNCHER";

const RTK_INTERCEPTED_TOOLS: &[&str] = &[
    "rtk",
    "go",
    "cargo",
    "cargo-clippy",
    "bun",
    "node",
    "pytest",
    "swift",
    "npm",
    "pnpm",
    "npx",
];

fn is_valid_rtk_capture_name(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if !matches!(ext, "stdout" | "stderr" | "json") {
        return false;
    }
    if stem == "outer" {
        return true;
    }
    stem.len() == 36
        && stem
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}

fn open_private_capture_dir(path: &Path, create: bool) -> Result<File> {
    let raw = path.to_str().context("capture path must be UTF-8")?;
    ensure!(
        path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir)),
        "capture directory must be normalized absolute: {raw}"
    );
    let mut fd = File::from(open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    for component in path.components().skip(1) {
        let Component::Normal(part) = component else {
            continue;
        };
        if create {
            match mkdirat(&fd, part, MODE_0700) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(err) => return Err(err.into()),
            }
        }
        let child = File::from(openat(
            &fd,
            part,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        fd = child;
    }
    let info = StatInfo::from_stat(&fstat(&fd)?);
    ensure!(
        info.uid == geteuid().as_raw() && (info.mode & 0o077) == 0,
        "unowned or non-private capture directory"
    );
    Ok(fd)
}

fn rtk_read_file(dir_fd: &File, name: &str, maximum: usize) -> Result<Vec<u8>> {
    let mut child = File::from(openat(
        dir_fd,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let info = StatInfo::from_stat(&fstat(&child)?);
    ensure!(
        info.file_type == FileType::RegularFile
            && info.nlink == 1
            && info.uid == geteuid().as_raw()
            && info.size <= maximum as u64,
        "unsafe or oversized capture file: {name}"
    );
    let mut data = Vec::new();
    (&mut child)
        .take((maximum + 1) as u64)
        .read_to_end(&mut data)?;
    ensure!(data.len() <= maximum, "capture file grew past cap: {name}");
    Ok(data)
}

fn rtk_write_new(dir_fd: &File, name: &str, data: &[u8], mode: Mode) -> Result<()> {
    let mut child = File::from(openat(
        dir_fd,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        mode,
    )?);
    child.write_all(data)?;
    child.flush()?;
    child.sync_all()?;
    Ok(())
}

fn rtk_checked_root(root: &Path, identity: &str) -> Result<File> {
    let fd = open_private_capture_dir(root, false)?;
    let owner = String::from_utf8(rtk_read_file(&fd, ".owner", 128)?)?;
    ensure!(owner == identity, "capture ownership changed");
    Ok(fd)
}

fn rtk_list_names(dir_fd: &File) -> Result<Vec<String>> {
    let dup = dir_fd.try_clone()?;
    let mut out = Vec::new();
    for entry in Dir::read_from(&dup)? {
        let entry = entry?;
        let raw = entry.file_name();
        if matches!(raw.to_bytes(), b"." | b"..") {
            continue;
        }
        if let Ok(s) = raw.to_str() {
            out.push(s.to_owned());
        }
    }
    Ok(out)
}

fn rtk_resolve_tool(name: &str, path_env: &str) -> Option<String> {
    for dir in std::env::split_paths(path_env) {
        let base = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        let candidate = base.join(name);
        let Ok(meta) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() || (meta.permissions().mode() & 0o111) == 0 {
            continue;
        }
        let Ok(resolved) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        let resolved_str = resolved.to_string_lossy();
        if [
            "/.rch/shims/",
            "/remote-test/shims/",
            "/remote_test/shims/",
            "/remote-test-tool-bin/",
            "/remote-test-go-bin/",
        ]
        .iter()
        .any(|needle| resolved_str.contains(needle))
        {
            continue;
        }
        let Ok(mut file) = File::open(&candidate) else {
            continue;
        };
        let mut prefix = [0_u8; 1024];
        let Ok(n) = file.read(&mut prefix) else {
            continue;
        };
        let head = &prefix[..n];
        if head.windows(12).any(|w| w == b"rch generic ")
            || head.windows(14).any(|w| w == b"rch cargo shim")
            || head.windows(21).any(|w| w == b"remote-test-tool-shim")
        {
            continue;
        }
        let abs = if candidate.is_absolute() {
            candidate
        } else {
            std::env::current_dir().ok()?.join(candidate)
        };
        return abs.to_str().map(str::to_owned);
    }
    None
}

fn rtk_install_wrapper(
    bin_fd: &File,
    name: &str,
    root: &Path,
    identity: &str,
    direct_target: Option<&str>,
) -> Result<()> {
    // When running under a custom test launcher (such as `cargo test -p rch --lib`),
    // emit a tiny `/bin/sh` exec shim into the test launcher; in production `rch-wkr`,
    // emit a zero-overhead symlink directly to `current_exe()`.
    if let Ok(launcher) = std::env::var(RTK_ENV_LAUNCHER)
        && !launcher.is_empty()
    {
        let root_q = shell_escape::escape(root.to_string_lossy());
        let id_q = shell_escape::escape(identity.into());
        let body = if let Some(tool) = direct_target {
            let tool_q = shell_escape::escape(tool.into());
            format!("#!/bin/sh\nexec {launcher} direct {root_q} {id_q} {tool_q} \"$@\"\n")
        } else {
            let name_q = shell_escape::escape(name.into());
            format!("#!/bin/sh\nexec {launcher} tool {root_q} {id_q} {name_q} \"$@\"\n")
        };
        return rtk_write_new(bin_fd, name, body.as_bytes(), MODE_0700);
    }

    let exe = std::env::current_exe().context("resolve current rch-wkr binary")?;
    symlinkat(exe.as_os_str(), bin_fd, name).with_context(|| format!("symlink tool {name}"))?;
    Ok(())
}

fn rtk_instrument_filter(
    root_fd: &File,
    bin_fd: &File,
    root: &Path,
    identity: &str,
    mapping: &mut BTreeMap<String, String>,
    mut argv: Vec<String>,
) -> Result<(Vec<String>, bool)> {
    let mut changed_mapping = false;
    if argv.is_empty() {
        return Ok((argv, false));
    }
    let mut index = 1;
    while index < argv.len()
        && matches!(
            argv[index].as_str(),
            "-v" | "-vv" | "-vvv" | "--verbose" | "--ultra-compact" | "--skip-env"
        )
    {
        index += 1;
    }
    let is_rtk = Path::new(&argv[0]).file_name().and_then(|n| n.to_str()) == Some("rtk");
    if is_rtk && index < argv.len() && matches!(argv[index].as_str(), "test" | "err" | "summary") {
        let mut target = index + 1;
        while target < argv.len()
            && matches!(
                argv[target].as_str(),
                "--" | "--ultra-compact" | "--skip-env"
            )
        {
            target += 1;
        }
        if target < argv.len() && argv[target].contains('/') {
            let alias = format!("absolute-{}", Uuid::new_v4());
            let target_path = Path::new(&argv[target]);
            let abs_tool = if target_path.is_absolute() {
                target_path.to_path_buf()
            } else {
                std::env::current_dir()?.join(target_path)
            };
            let abs_tool_str = abs_tool
                .to_str()
                .context("non-UTF-8 absolute RTK target")?
                .to_owned();
            rtk_install_wrapper(bin_fd, &alias, root, identity, Some(&abs_tool_str))?;
            mapping.insert(alias.clone(), abs_tool_str);
            changed_mapping = true;
            let _ = root_fd;
            argv[target] = root.join("bin").join(&alias).to_string_lossy().into_owned();
        }
    }
    Ok((argv, changed_mapping))
}

#[derive(Serialize)]
struct RtkInvocationRecord<'a> {
    argv: &'a [String],
    cwd: String,
    exit: Option<i32>,
}

fn rtk_capture_exec(
    dir_fd: &File,
    name: &str,
    argv: &[String],
    env_map: &HashMap<String, String>,
) -> Result<i32> {
    ensure!(!argv.is_empty(), "empty RTK capture command");
    let budget = File::from(openat(
        dir_fd,
        ".budget",
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);

    flock(&budget, FlockOperation::LockExclusive)?;
    let existing_matching = rtk_list_names(dir_fd)?
        .into_iter()
        .filter(|entry| is_valid_rtk_capture_name(entry))
        .count();
    if existing_matching + 3 > RTK_FILE_LIMIT {
        let _ = rtk_write_new(
            dir_fd,
            "capture.error",
            b"RTK output exceeded the 256-file job budget; logs are incomplete",
            MODE_0600,
        );
        let _ = flock(&budget, FlockOperation::Unlock);
        bail!("output file budget exceeded");
    }

    let stdout_file = File::from(openat(
        dir_fd,
        format!("{name}.stdout"),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        MODE_0600,
    )?);
    let stderr_file = File::from(openat(
        dir_fd,
        format!("{name}.stderr"),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        MODE_0600,
    )?);
    let mut metadata_file = File::from(openat(
        dir_fd,
        format!("{name}.json"),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        MODE_0600,
    )?);
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned());
    let initial_meta = serde_json::to_vec(&RtkInvocationRecord {
        argv,
        cwd: cwd.clone(),
        exit: None,
    })?;
    metadata_file.write_all(&initial_meta)?;
    flock(&budget, FlockOperation::Unlock)?;

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(env_map)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("spawn {}", argv[0]))?;
    let mut child_out = child.stdout.take().context("child stdout pipe")?;
    let mut child_err = child.stderr.take().context("child stderr pipe")?;

    let budget_lock = Mutex::new(budget);
    let budget_exceeded = std::sync::atomic::AtomicBool::new(false);

    let charge_budget = |len: usize| -> Result<()> {
        let mut guard = budget_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        flock(&*guard, FlockOperation::LockExclusive)?;
        let res = (|| -> Result<()> {
            guard.seek(SeekFrom::Start(0))?;
            let mut raw = [0_u8; 32];
            let n = guard.read(&mut raw)?;
            let text = std::str::from_utf8(&raw[..n]).unwrap_or("0").trim();
            let used = text.parse::<u64>().unwrap_or(0).saturating_add(len as u64);
            if used > RTK_BYTE_LIMIT {
                let _ = rtk_write_new(
                    dir_fd,
                    "capture.error",
                    b"RTK output exceeded the 64 MiB job budget; logs are incomplete",
                    MODE_0600,
                );
                budget_exceeded.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = kill_current_process_group(Signal::TERM);
                bail!("output budget exceeded");
            }
            guard.seek(SeekFrom::Start(0))?;
            guard.set_len(0)?;
            guard.write_all(used.to_string().as_bytes())?;
            Ok(())
        })();
        let _ = flock(&*guard, FlockOperation::Unlock);
        res
    };

    let (out_res, err_res) = std::thread::scope(|scope| {
        let out_handle = scope.spawn(|| -> Result<()> {
            let mut out_sink = stdout_file.try_clone().context("dup capture stdout")?;
            let mut buf = [0_u8; 65_536];
            let mut real_out = std::io::stdout();
            loop {
                let n = child_out.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                charge_budget(n)?;
                out_sink.write_all(&buf[..n])?;
                let _ = real_out.write_all(&buf[..n]);
                let _ = real_out.flush();
            }
            Ok(())
        });

        let err_handle = scope.spawn(|| -> Result<()> {
            let mut err_sink = stderr_file.try_clone().context("dup capture stderr")?;
            let mut buf = [0_u8; 65_536];
            let mut real_err = std::io::stderr();
            loop {
                let n = child_err.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                charge_budget(n)?;
                err_sink.write_all(&buf[..n])?;
                let _ = real_err.write_all(&buf[..n]);
                let _ = real_err.flush();
            }
            Ok(())
        });

        (
            out_handle
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("stdout capture thread panicked"))),
            err_handle
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("stderr capture thread panicked"))),
        )
    });

    if budget_exceeded.load(std::sync::atomic::Ordering::SeqCst) {
        let _ = child.kill();
        let _ = child.wait();
        bail!("output budget exceeded");
    }
    out_res?;
    err_res?;

    let status = child.wait()?;
    stdout_file.sync_all()?;
    stderr_file.sync_all()?;

    let raw_exit = if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        -sig
    } else {
        1
    };

    metadata_file.seek(SeekFrom::Start(0))?;
    metadata_file.set_len(0)?;
    let final_meta = serde_json::to_vec(&RtkInvocationRecord {
        argv,
        cwd,
        exit: Some(raw_exit),
    })?;
    metadata_file.write_all(&final_meta)?;
    metadata_file.flush()?;
    metadata_file.sync_all()?;

    Ok(if raw_exit < 0 {
        128 - raw_exit
    } else {
        raw_exit
    })
}

#[derive(Serialize, Deserialize)]
struct RtkManifestEntry {
    name: String,
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
struct RtkRunRequest {
    mode: String,
    value: serde_json::Value,
}

/// Fast-path multicall entrypoint for `<capture_root>/bin/<tool>` symlinks to `rch-wkr`.
pub fn rtk_multicall_entrypoint() -> Option<i32> {
    let root_raw = std::env::var_os(RTK_ENV_ROOT)?;
    let identity = std::env::var(RTK_ENV_IDENTITY).ok()?;
    let mut args = std::env::args();
    let argv0 = args.next()?;
    let argv0_path = Path::new(&argv0);
    let expected_bin_dir = Path::new(&root_raw).join("bin");
    if argv0_path.parent() != Some(expected_bin_dir.as_path()) {
        return None;
    }
    let tool_name = argv0_path.file_name()?.to_str()?.to_owned();
    let forwarded: Vec<String> = args.collect();
    let root = PathBuf::from(root_raw);
    match rtk_run_tool_mode(&root, &identity, &tool_name, &forwarded) {
        Ok(code) => Some(code),
        Err(err) => {
            eprintln!("RCH RTK tool capture failed: {err:#}");
            Some(1)
        }
    }
}

fn rtk_run_tool_mode(
    root: &Path,
    identity: &str,
    tool_name: &str,
    trailing_args: &[String],
) -> Result<i32> {
    let fd = rtk_checked_root(root, identity)?;
    let mut mapping: BTreeMap<String, String> =
        serde_json::from_slice(&rtk_read_file(&fd, ".tools", 65_536)?)?;
    let resolved = mapping
        .get(tool_name)
        .cloned()
        .with_context(|| format!("unmapped RTK tool: {tool_name}"))?;
    let mut argv = Vec::with_capacity(1 + trailing_args.len());
    argv.push(resolved);
    argv.extend_from_slice(trailing_args);
    if tool_name == "rtk" {
        let bin_fd = File::from(openat(
            &fd,
            "bin",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let (instrumented, updated) =
            rtk_instrument_filter(&fd, &bin_fd, root, identity, &mut mapping, argv)?;
        argv = instrumented;
        if updated {
            rtk_rewrite_tools(&fd, &mapping)?;
        }
    }
    let env_map: HashMap<String, String> = std::env::vars().collect();
    rtk_capture_exec(&fd, &Uuid::new_v4().to_string(), &argv, &env_map)
}

fn rtk_rewrite_tools(dir_fd: &File, mapping: &BTreeMap<String, String>) -> Result<()> {
    let tmp_name = format!(".tools.{}", Uuid::new_v4());
    let data = serde_json::to_vec(mapping)?;
    rtk_write_new(dir_fd, &tmp_name, &data, MODE_0600)?;
    rustix::fs::renameat(dir_fd, &tmp_name, dir_fd, ".tools")?;
    Ok(())
}

/// Execute `rtk-capture <mode> <root> <identity> [args...]`, returning process exit code.
pub fn run_rtk_capture_cli(
    mode: &str,
    root: &Path,
    identity: &str,
    extra: &[String],
) -> Result<i32> {
    if mode == "prepare" {
        let parent_path = root.parent().context("RTK root requires a parent")?;
        let leaf = root
            .file_name()
            .and_then(|n| n.to_str())
            .context("RTK root requires a UTF-8 basename")?;
        let parent_fd = open_private_capture_dir(parent_path, true)?;
        mkdirat(&parent_fd, leaf, MODE_0700).context("create fresh RTK job directory")?;
        let fd = open_private_capture_dir(root, false)?;
        rtk_write_new(&fd, ".owner", identity.as_bytes(), MODE_0600)?;
        rtk_write_new(&fd, ".budget", b"0", MODE_0600)?;
        if let Ok(exe) = std::env::current_exe() {
            let _ = symlinkat(exe.as_os_str(), &fd, ".rch-wkr");
        }
        let info = StatInfo::from_stat(&fstat(&fd)?);
        println!("{}", serde_json::to_string(&(info.dev, info.ino))?);
        return Ok(0);
    }

    let fd = rtk_checked_root(root, identity)?;
    match mode {
        "manifest" => {
            let expected_raw = extra
                .first()
                .context("manifest requires directory identity")?;
            let expected: (u64, u64) = serde_json::from_str(expected_raw)?;
            let info = StatInfo::from_stat(&fstat(&fd)?);
            ensure!(expected == info.identity(), "capture directory replaced");
            let all_entries = rtk_list_names(&fd)?;
            if all_entries.iter().any(|n| n == "capture.error") {
                let msg = String::from_utf8_lossy(&rtk_read_file(&fd, "capture.error", 1024)?)
                    .into_owned();
                bail!("{msg}");
            }
            let mut names: Vec<String> = all_entries
                .into_iter()
                .filter(|n| is_valid_rtk_capture_name(n))
                .collect();
            ensure!(names.len() <= RTK_FILE_LIMIT, "RTK file limit exceeded");
            names.sort();
            ensure!(
                names.iter().any(|n| n == "outer.stdout")
                    && names.iter().any(|n| n == "outer.stderr"),
                "capture did not start"
            );
            let mut files = Vec::with_capacity(names.len());
            let mut total = 0_u64;
            for name in names {
                let data = rtk_read_file(&fd, &name, RTK_BYTE_LIMIT as usize)?;
                total += data.len() as u64;
                ensure!(
                    total <= RTK_BYTE_LIMIT + 1024 * 1024,
                    "RTK total manifest bytes exceeded budget"
                );
                files.push(RtkManifestEntry {
                    name,
                    size: data.len() as u64,
                    sha256: sha256_hex(&data),
                });
            }
            println!("{}", serde_json::to_string(&files)?);
            Ok(0)
        }
        "read" => {
            ensure!(
                extra.len() >= 3,
                "read requires <name> <offset> <expected_dir>"
            );
            let name = &extra[0];
            let offset: usize = extra[1].parse().context("invalid read offset")?;
            let expected: (u64, u64) = serde_json::from_str(&extra[2])?;
            let info = StatInfo::from_stat(&fstat(&fd)?);
            ensure!(expected == info.identity(), "capture directory replaced");
            ensure!(is_valid_rtk_capture_name(name), "invalid capture file name");
            let data = rtk_read_file(&fd, name, RTK_BYTE_LIMIT as usize)?;
            ensure!(offset <= data.len(), "read offset out of bounds");
            let end = (offset + 1024 * 1024).min(data.len());
            println!("{}", hex_lower(&data[offset..end]));
            Ok(0)
        }
        "tool" => {
            let tool_name = extra.first().context("tool mode requires tool name")?;
            rtk_run_tool_mode(root, identity, tool_name, &extra[1..])
        }
        "direct" => {
            ensure!(!extra.is_empty(), "direct mode requires target argv");
            let env_map: HashMap<String, String> = std::env::vars().collect();
            rtk_capture_exec(&fd, &Uuid::new_v4().to_string(), extra, &env_map)
        }
        "run" => {
            let request_raw = extra.first().context("run requires request JSON")?;
            let request: RtkRunRequest = serde_json::from_str(request_raw)?;
            let mut env_map: HashMap<String, String> = std::env::vars().collect();
            let root_str = root.to_str().context("RTK root must be UTF-8")?;
            env_map.insert("RTK_TEE_DIR".to_owned(), format!("{root_str}/tee"));
            env_map.insert("RTK_TEE".to_owned(), "0".to_owned());
            env_map.insert("XDG_DATA_HOME".to_owned(), format!("{root_str}/data"));
            env_map.insert(RTK_ENV_ROOT.to_owned(), root_str.to_owned());
            env_map.insert(RTK_ENV_IDENTITY.to_owned(), identity.to_owned());

            let path_env = env_map
                .get("PATH")
                .cloned()
                .unwrap_or_else(|| "/usr/bin:/bin".to_owned());
            let mut mapping = BTreeMap::new();
            for tool in RTK_INTERCEPTED_TOOLS {
                if let Some(resolved) = rtk_resolve_tool(tool, &path_env) {
                    mapping.insert((*tool).to_owned(), resolved);
                }
            }

            let mut argv: Vec<String> = if request.mode == "argv" {
                serde_json::from_value(request.value).context("invalid argv request")?
            } else {
                let cmd = request
                    .value
                    .as_str()
                    .context("invalid shell command string")?
                    .to_owned();
                vec![
                    "bash".to_owned(),
                    "--noprofile".to_owned(),
                    "--norc".to_owned(),
                    "-c".to_owned(),
                    cmd,
                ]
            };

            mkdirat(&fd, "bin", MODE_0700).context("create RTK wrapper bin dir")?;
            let bin_fd = File::from(openat(
                &fd,
                "bin",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?);

            for tool in mapping.keys() {
                rtk_install_wrapper(&bin_fd, tool, root, identity, None)?;
            }

            let (instrumented, _) =
                rtk_instrument_filter(&fd, &bin_fd, root, identity, &mut mapping, argv)?;
            argv = instrumented;
            if argv.first().map(String::as_str) == Some("rtk")
                && let Some(real_rtk) = mapping.get("rtk")
            {
                argv[0] = real_rtk.clone();
            }
            rtk_write_new(&fd, ".tools", &serde_json::to_vec(&mapping)?, MODE_0600)?;

            env_map.insert("PATH".to_owned(), format!("{root_str}/bin:{path_env}"));
            rtk_capture_exec(&fd, "outer", &argv, &env_map)
        }
        _ => bail!("unknown capture operation: {mode}"),
    }
}

// ============================================================================
// 5. Source Authority Lock Holder (`source-lock`)
// ============================================================================

/// Fast-path synchronous entrypoint for `rch-wkr source-lock <count> <ready> [terminal [args...]]`.
///
/// Runs before Clap or Tokio initialization so leading hyphens in `<ready>` are
/// never intercepted as CLI flags and any invocation error exits `73`. Also
/// works when `rch` is symlinked as `rch-wkr` in local integration tests.
pub fn source_lock_fast_entrypoint() {
    let mut args = std::env::args();
    let Some(argv0) = args.next() else {
        return;
    };
    let is_wkr = Path::new(&argv0).file_name().and_then(|n| n.to_str()) == Some("rch-wkr");
    let first = args.next();
    let matched = (is_wkr && first.as_deref() == Some("source-lock"))
        || first.as_deref() == Some("--rch-source-lock-v1");
    if !matched {
        return;
    }
    let Some(count) = args.next().and_then(|s| s.parse::<usize>().ok()) else {
        eprintln!("RCH: native source lock acquisition failed: invalid lock count");
        std::process::exit(73);
    };
    let Some(ready) = args.next() else {
        eprintln!("RCH: native source lock acquisition failed: missing ready token");
        std::process::exit(73);
    };
    let rest: Vec<String> = args.collect();
    run_source_lock_cli(count, &ready, &rest);
}

/// Acquire `count` `flock(2)` locks read from `/dev/fd/3` in canonical order,
/// clear `FD_CLOEXEC` so locks remain held by the terminal process, and `exec`
/// either `sh -c "$terminal"` or `cat >/dev/null`. Exits 73 on lock errors.
fn check_source_lock_requester_open(wait_ms: u16) -> Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let stdin = std::io::stdin();
    // Verify descriptor 0 is valid and observe EOF/early input without consuming bytes.
    let _ = fstat(&stdin).context("source lock requester ended or sent input before readiness")?;
    let mut fds = [PollFd::new(
        &stdin,
        PollFlags::IN | PollFlags::HUP | PollFlags::ERR,
    )];
    let timeout = Timespec {
        tv_sec: i64::from(wait_ms / 1000),
        tv_nsec: i64::from(wait_ms % 1000) * 1_000_000,
    };
    let ready = poll(&mut fds, Some(&timeout)).context("poll source lock requester stdin")?;
    ensure!(
        ready == 0 && fds[0].revents().is_empty(),
        "source lock requester ended or sent input before readiness"
    );
    Ok(())
}

fn verify_source_lock_path(path: &Path, expected_identity: (u64, u64)) -> Result<()> {
    let current = StatInfo::from_stat(
        &statat(CWD, path, AtFlags::SYMLINK_NOFOLLOW)
            .context("source lock path changed during acquisition")?,
    );
    ensure!(
        current.file_type == FileType::RegularFile && current.identity() == expected_identity,
        "source lock path changed during acquisition"
    );
    Ok(())
}

pub fn run_source_lock_cli(count: usize, ready: &str, terminal_and_args: &[String]) -> ! {
    use std::os::unix::ffi::OsStrExt;
    let outcome = (|| -> Result<()> {
        ensure!(
            count >= 1
                && !ready.is_empty()
                && ready.len() < 4096
                && !ready.bytes().any(|b| matches!(b, 0 | b'\n' | b'\r')),
            "invalid source lock count or ready marker"
        );
        check_source_lock_requester_open(0)?;
        let plan_file = File::open("/dev/fd/3").context("open source lock plan fd 3")?;
        let mut reader = BufReader::new(plan_file);
        let mut seen: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut inodes: BTreeSet<(u64, u64)> = BTreeSet::new();
        let mut held: Vec<(File, PathBuf, (u64, u64), bool)> = Vec::with_capacity(count);

        for _ in 0..count {
            let mut record = Vec::new();
            (&mut reader)
                .take(1024 * 1024 + 2)
                .read_until(b'\n', &mut record)?;
            ensure!(
                record.len() <= 1024 * 1024
                    && record.ends_with(b"\n")
                    && (record.starts_with(b"x /") || record.starts_with(b"s /"))
                    && !record[..record.len() - 1]
                        .iter()
                        .any(|b| matches!(*b, 0 | b'\r')),
                "invalid or incomplete source lock plan"
            );
            let exclusive = record[0] == b'x';
            let raw_path = &record[2..record.len() - 1];
            ensure!(seen.insert(raw_path.to_vec()), "duplicate source lock path");
            check_source_lock_requester_open(0)?;
            let path = PathBuf::from(std::ffi::OsStr::from_bytes(raw_path));
            let fd = File::from(open(
                &path,
                OFlags::RDWR
                    | OFlags::CREATE
                    | OFlags::NOFOLLOW
                    | OFlags::NONBLOCK
                    | OFlags::CLOEXEC,
                MODE_0600,
            )?);
            let before = StatInfo::from_stat(&fstat(&fd)?);
            ensure!(
                before.file_type == FileType::RegularFile,
                "source lock is not a regular file"
            );
            let identity = before.identity();
            ensure!(inodes.insert(identity), "duplicate source lock inode");
            verify_source_lock_path(&path, identity)?;
            held.push((fd, path, identity, exclusive));
        }

        let mut trailing = [0_u8; 1];
        ensure!(
            reader.read(&mut trailing)? == 0,
            "source lock count does not match the plan"
        );
        drop(reader);

        // Acquire the whole closure without monopolizing a prefix on contention.
        loop {
            let mut acquired = 0usize;
            let mut contended = false;
            for (fd, path, identity, exclusive) in &held {
                check_source_lock_requester_open(0)?;
                verify_source_lock_path(path, *identity)?;
                let op = if *exclusive {
                    FlockOperation::NonBlockingLockExclusive
                } else {
                    FlockOperation::NonBlockingLockShared
                };
                match flock(fd, op) {
                    Ok(()) => acquired += 1,
                    Err(Errno::WOULDBLOCK | Errno::ACCESS) => {
                        contended = true;
                        break;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            if !contended {
                break;
            }
            for (fd, _, _, _) in held[..acquired].iter().rev() {
                flock(fd, FlockOperation::Unlock)?;
            }
            check_source_lock_requester_open(50)?;
        }

        for (fd, path, identity, _) in &held {
            verify_source_lock_path(path, *identity)?;
            fcntl_setfd(fd, FdFlags::empty()).context("make source lock fd inheritable")?;
        }
        check_source_lock_requester_open(0)?;

        // Keep acquired lock descriptors open across execvp.
        std::mem::forget(held);

        if let Some((terminal, extra_args)) = terminal_and_args.split_first() {
            let script = format!("exec 3<&-\n{terminal}");
            let err = Command::new("sh")
                .arg("-c")
                .arg(&script)
                .arg(terminal)
                .arg(ready)
                .args(extra_args)
                .exec();
            return Err(err).context("exec terminal source-lock command");
        }

        println!("{ready}");
        std::io::stdout().flush()?;
        let err = Command::new("cat").stdout(Stdio::null()).exec();
        Err(err).context("exec cat lock holder")
    })();

    if let Err(err) = outcome {
        eprintln!("RCH: native source lock acquisition failed: {err:#}");
    }
    std::process::exit(73);
}

// ============================================================================
// 6. Process Group Cancellation (`cancel-group`)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelSignalMode {
    TermThenKill,
    KillOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReceiptStyle {
    Daemon,
    E104,
}

fn valid_pgid_text(text: &str) -> Option<u32> {
    if text.is_empty()
        || text.len() > 10
        || text.starts_with('0')
        || !text.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let val = text.parse::<u32>().ok()?;
    (val > 1 && val <= i32::MAX as u32).then_some(val)
}

fn valid_boot_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

#[derive(Clone, Debug)]
struct ParsedRemoteRecord {
    pgid: u32,
    identified: Option<(String, String)>, // (boot_id, start_ticks)
}

fn read_remote_process_record(
    path: &Path,
    expected_build_id: u64,
) -> std::result::Result<ParsedRemoteRecord, i32> {
    let Some(path_str) = path.to_str() else {
        return Err(42);
    };
    if !path_str.starts_with('/') {
        return Err(42);
    }
    let Ok(st) = statat(CWD, path, AtFlags::SYMLINK_NOFOLLOW) else {
        return Err(42);
    };
    let info = StatInfo::from_stat(&st);
    if info.file_type != FileType::RegularFile || info.size == 0 || info.size > 4096 {
        return Err(42);
    }
    let Ok(mut file) = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| 42)?,
    )
    .try_clone() else {
        return Err(42);
    };
    let mut raw = Vec::new();
    if file.read_to_end(&mut raw).is_err() || raw.contains(&0) {
        return Err(42);
    }
    let Ok(text) = std::str::from_utf8(&raw) else {
        return Err(42);
    };
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(42);
    }

    if let Some(rest) = trimmed.strip_prefix("RCH_REMOTE_PROCESS_V1:") {
        // Require exact single trailing newline on V1 records, matching remote_process.sh.
        if !text.ends_with('\n') {
            return Err(42);
        }
        let parts: Vec<&str> = rest.split(':').collect();
        if parts.len() != 4 {
            return Err(42);
        }
        let expected_build_str = expected_build_id.to_string();
        if parts[0] != expected_build_str {
            return Err(43);
        }
        let boot = parts[1];
        let pgid_str = parts[2];
        let start = parts[3];
        if !valid_boot_uuid(boot)
            || start.is_empty()
            || start.len() > 20
            || start.starts_with('0')
            || !start.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(42);
        }
        let Some(pgid) = valid_pgid_text(pgid_str) else {
            return Err(42);
        };
        Ok(ParsedRemoteRecord {
            pgid,
            identified: Some((boot.to_owned(), start.to_owned())),
        })
    } else {
        let Some(pgid) = valid_pgid_text(trimmed) else {
            return Err(42);
        };
        Ok(ParsedRemoteRecord {
            pgid,
            identified: None,
        })
    }
}

/// Parse `/proc/<pid>/stat` returning `(state_char, pgrp, start_ticks_str)`.
fn read_proc_stat(pid: u32) -> Option<(char, u32, String)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let prefix = format!("{pid} (");
    if !stat.starts_with(&prefix) {
        return None;
    }
    let (_, after_comm) = stat.rsplit_once(") ")?;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    if fields.len() < 20 {
        return None;
    }
    let state = fields[0].chars().next()?;
    let pgrp = fields[2].parse::<u32>().ok()?;
    let start = fields[19];
    if start.is_empty()
        || start.len() > 20
        || start.starts_with('0')
        || !start.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((state, pgrp, start.to_owned()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupState {
    Empty,
    Live,
    Unavailable,
}

fn observe_linux_group_state(target_pgid: u32) -> GroupState {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return GroupState::Unavailable;
    };
    let observer_pid = std::process::id();
    let mut seen_observer = false;
    let mut live = false;

    for entry in entries {
        let Ok(entry) = entry else {
            return GroupState::Unavailable;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        let Some((state, pgrp, _)) = read_proc_stat(pid) else {
            // Process exited concurrently while scanning `/proc`.
            continue;
        };
        if pid == observer_pid {
            seen_observer = true;
            if pgrp == target_pgid {
                return GroupState::Unavailable;
            }
        }
        if pgrp == target_pgid && !matches!(state, 'Z' | 'X') {
            live = true;
        }
    }

    if !seen_observer {
        GroupState::Unavailable
    } else if live {
        GroupState::Live
    } else {
        GroupState::Empty
    }
}

fn remote_leader_matches(pgid: u32, expected_boot: &str, expected_start: &str) -> bool {
    let Ok(observed_boot) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id") else {
        return false;
    };
    let observed_boot = observed_boot.trim();
    if !valid_boot_uuid(observed_boot) || observed_boot != expected_boot {
        return false;
    }
    let Some((state, pgrp, observed_start)) = read_proc_stat(pgid) else {
        return false;
    };
    pgrp == pgid && !matches!(state, 'Z' | 'X') && observed_start == expected_start
}

fn signal_verified_group(record: &ParsedRemoteRecord, sig: Signal) -> std::result::Result<(), i32> {
    let Some((ref boot, ref start)) = record.identified else {
        return Err(43);
    };
    if !remote_leader_matches(record.pgid, boot, start) {
        return Err(43);
    }
    let Some(pid) = Pid::from_raw(record.pgid as i32) else {
        return Err(42);
    };
    let _ = kill_process_group(pid, sig);
    Ok(())
}

pub fn cancel_remote_process_group(
    record_path: &Path,
    build_id: u64,
    mode: CancelSignalMode,
) -> std::result::Result<(), i32> {
    let record = read_remote_process_record(record_path, build_id)?;
    match observe_linux_group_state(record.pgid) {
        GroupState::Empty => return Ok(()),
        GroupState::Live => {}
        GroupState::Unavailable => return Err(44),
    }

    if mode == CancelSignalMode::TermThenKill {
        signal_verified_group(&record, Signal::TERM)?;
        std::thread::sleep(Duration::from_secs(1));
        match observe_linux_group_state(record.pgid) {
            GroupState::Empty => return Ok(()),
            GroupState::Live => {}
            GroupState::Unavailable => return Err(44),
        }
    }

    signal_verified_group(&record, Signal::KILL)?;
    for _ in 0..20 {
        match observe_linux_group_state(record.pgid) {
            GroupState::Empty => return Ok(()),
            GroupState::Live => std::thread::sleep(Duration::from_millis(100)),
            GroupState::Unavailable => return Err(44),
        }
    }
    Err(45)
}

pub fn run_cancel_group_cli(
    record_path: &Path,
    build_id: u64,
    mode: CancelSignalMode,
    receipt: CancelReceiptStyle,
) -> i32 {
    match receipt {
        CancelReceiptStyle::Daemon => {
            if matches!(
                statat(CWD, record_path, AtFlags::SYMLINK_NOFOLLOW),
                Err(Errno::NOENT)
            ) {
                println!("RCH_REMOTE_RECORD_ABSENT_V1:{build_id}");
                return 42;
            }
            match cancel_remote_process_group(record_path, build_id, mode) {
                Ok(()) => {
                    println!("RCH_REMOTE_CANCELLED_V1:{build_id}");
                    0
                }
                Err(code) => code,
            }
        }
        CancelReceiptStyle::E104 => {
            match cancel_remote_process_group(record_path, build_id, mode) {
                Ok(()) => println!("RCH_E104_KILL=verified_dead"),
                Err(_) => println!("RCH_E104_KILL=still_alive"),
            }
            0
        }
    }
}

// ============================================================================
// 7. Guarded Go Build (`go-build`)
// ============================================================================

pub const GO_BUILD_ENVIRONMENT_KEYS: &[&str] = &[
    "GOFLAGS",
    "GOOS",
    "GOARCH",
    "GOVERSION",
    "CGO_ENABLED",
    "GOEXPERIMENT",
    "GODEBUG",
    "GO386",
    "GOAMD64",
    "GOARM",
    "GOARM64",
    "GOMIPS",
    "GOMIPS64",
    "GOPPC64",
    "GORISCV64",
    "GOWASM",
    "GOFIPS140",
    "CC",
    "CXX",
    "FC",
    "AR",
    "PKG_CONFIG",
    "CGO_CFLAGS",
    "CGO_CPPFLAGS",
    "CGO_CXXFLAGS",
    "CGO_FFLAGS",
    "CGO_LDFLAGS",
];

pub fn verify_go_output_ancestry(
    base_dir: &Path,
    relative_output: &Path,
) -> std::result::Result<(), String> {
    if relative_output.is_absolute()
        || relative_output.as_os_str().is_empty()
        || relative_output
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err("RCH: invalid Go output path".to_owned());
    }
    for ancestor in relative_output
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
    {
        let full = base_dir.join(ancestor);
        match std::fs::symlink_metadata(&full) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err("RCH: Go output parents must be real directories".to_owned());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err("RCH: Go output parents must be real directories".to_owned());
            }
        }
    }
    let target = base_dir.join(relative_output);
    match std::fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(
                    "RCH: Go -o must name a regular file, not a directory or symlink".to_owned(),
                );
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(
                "RCH: Go -o must name a regular file, not a directory or symlink".to_owned(),
            );
        }
    }
    Ok(())
}

/// Run guarded Go probe (`expected_env == None`) or guarded out-of-source Go build
/// (`expected_env == Some(...)`), returning the exact process exit code (113 on
/// contract/safety violations).
pub fn run_guarded_go_build_cli(
    relative_output: &Path,
    expected_env: Option<&str>,
    go_binary: &str,
    build_args: &[String],
) -> i32 {
    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(_) => return 113,
    };
    if let Err(msg) = verify_go_output_ancestry(&cwd, relative_output) {
        eprintln!("{msg}");
        return 113;
    }

    let env_out = match Command::new(go_binary)
        .arg("env")
        .arg("-json")
        .args(GO_BUILD_ENVIRONMENT_KEYS)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(err) => {
            eprintln!("RCH: failed to query Go build environment: {err}");
            return 113;
        }
    };

    let Some(expected) = expected_env else {
        let _ = std::io::stdout().write_all(&env_out.stdout);
        let _ = std::io::stderr().write_all(&env_out.stderr);
        return env_out.status.code().unwrap_or(113);
    };

    if !env_out.status.success() {
        let _ = std::io::stderr().write_all(&env_out.stderr);
        return 113;
    }
    let Ok(settings_raw) = std::str::from_utf8(&env_out.stdout) else {
        return 113;
    };
    if settings_raw.trim_end_matches('\n') != expected {
        eprintln!("RCH: worker Go compiler/code-generation settings differ from the dispatcher");
        return 113;
    }

    let Ok(canonical_root) = cwd.canonicalize() else {
        return 113;
    };
    let Ok(temp_build) = tempfile::Builder::new().prefix("rch-go-build.").tempdir() else {
        return 113;
    };
    let Ok(canonical_build) = temp_build.path().canonicalize() else {
        return 113;
    };
    if canonical_build.starts_with(&canonical_root) {
        eprintln!("RCH: Go build temporary directory must be outside the source root");
        return 113;
    }

    let built_output = temp_build.path().join("output");
    let status = match Command::new(go_binary)
        .arg("build")
        .arg("-o")
        .arg(&built_output)
        .args(build_args)
        .status()
    {
        Ok(st) => st,
        Err(err) => {
            eprintln!("RCH: failed to invoke Go compiler: {err}");
            return 113;
        }
    };
    if !status.success() {
        return status
            .code()
            .or_else(|| status.signal().map(|s| 128 + s))
            .unwrap_or(1);
    }

    match std::fs::symlink_metadata(&built_output) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {}
        _ => {
            eprintln!("RCH: Go build succeeded without its required output file");
            return 113;
        }
    }

    if let Err(msg) = verify_go_output_ancestry(&cwd, relative_output) {
        eprintln!("{msg}");
        return 113;
    }
    let parent_rel = relative_output.parent().unwrap_or_else(|| Path::new(""));
    let parent_dir = if parent_rel.as_os_str().is_empty() {
        cwd.clone()
    } else {
        let p = cwd.join(parent_rel);
        if std::fs::create_dir_all(&p).is_err() {
            return 113;
        }
        p
    };
    if let Err(msg) = verify_go_output_ancestry(&cwd, relative_output) {
        eprintln!("{msg}");
        return 113;
    }

    let Ok(stage_dir) = tempfile::Builder::new()
        .prefix(".rch-go-output.")
        .tempdir_in(&parent_dir)
    else {
        return 113;
    };
    let staged_output = stage_dir.path().join("output");
    if std::fs::copy(&built_output, &staged_output).is_err() {
        return 113;
    }
    if let Ok(meta) = std::fs::metadata(&built_output) {
        let _ = std::fs::set_permissions(&staged_output, meta.permissions());
    }
    if let Ok(f) = File::open(&staged_output) {
        let _ = f.sync_all();
    }
    if let Err(msg) = verify_go_output_ancestry(&cwd, relative_output) {
        eprintln!("{msg}");
        return 113;
    }
    let destination = cwd.join(relative_output);
    if std::fs::rename(&staged_output, &destination).is_err() {
        return 113;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_result_dir_classifies_absent_present_not_dir_and_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(root.join("reports")).unwrap();
        std::fs::write(root.join("reports/file"), b"x").unwrap();
        std::os::unix::fs::symlink(root.join("reports"), root.join("alias")).unwrap();

        assert_eq!(
            probe_result_dir(&root, "reports").unwrap(),
            ProbePresence::Present
        );
        assert_eq!(
            probe_result_dir(&root, "reports/missing").unwrap(),
            ProbePresence::Absent
        );
        assert_eq!(
            probe_result_dir(&root, "reports/file").unwrap(),
            ProbePresence::NotDirectory
        );
        assert_eq!(
            probe_result_dir(&root, "alias").unwrap(),
            ProbePresence::Symlink
        );
    }

    #[test]
    fn stage_launch_file_creates_private_hierarchy_and_refuses_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let target = root.join("nested/dir/job.launch");
        let target_str = target.to_str().unwrap();
        stage_launch_file(target_str, &b"#!/bin/sh\necho ok\n"[..]).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"#!/bin/sh\necho ok\n");
        let meta = std::fs::symlink_metadata(&target).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        // Exclusive creation must refuse overwriting an existing launch file.
        assert!(stage_launch_file(target_str, &b"second"[..]).is_err());
    }

    #[test]
    fn freshness_ledger_preserves_unchanged_mtimes_and_advances_changed_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("src_root");
        let pool = tmp.path().join("pool");
        let epoch = tmp.path().join("src_root.freshness-epoch-v1");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.rs"), b"const A: i32 = 1;\n").unwrap();
        std::fs::write(root.join("b.rs"), b"const B: i32 = 1;\n").unwrap();

        let id1 = "a".repeat(64);
        let (unchanged, changed) =
            refresh_clean_overlay_freshness(&root, &pool, &epoch, &id1).unwrap();
        assert_eq!(unchanged, 0);
        assert_eq!(changed, 3); // "", "a.rs", "b.rs"
        let a_mtime = std::fs::metadata(root.join("a.rs"))
            .unwrap()
            .modified()
            .unwrap();

        std::fs::write(root.join("b.rs"), b"const B: i32 = 2;\n").unwrap();
        let id2 = "b".repeat(64);
        let (unchanged2, changed2) =
            refresh_clean_overlay_freshness(&root, &pool, &epoch, &id2).unwrap();
        assert_eq!(unchanged2, 1); // "a.rs"
        assert_eq!(changed2, 2); // "", "b.rs"
        assert_eq!(
            std::fs::metadata(root.join("a.rs"))
                .unwrap()
                .modified()
                .unwrap(),
            a_mtime
        );
    }
}
