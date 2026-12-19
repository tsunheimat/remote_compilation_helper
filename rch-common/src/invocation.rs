//! Explicit command semantics shared by CLI, semantic hooks and tool shims.
//! Shell source is never inferred from the number or contents of argv entries.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
pub enum CommandSpec {
    Argv(Vec<String>),
    Shell(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    #[default]
    Mirror,
    Shared,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvocationOptions {
    pub command: CommandSpec,
    /// Absolute controller cwd, resolved before configuration lookup or admission.
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub timeout_seconds: Option<u64>,
    pub interactive: bool,
    pub workspace: WorkspaceMode,
    pub verification: bool,
    /// Result file, independent of the workload's stdout/stderr.
    pub json_result: Option<PathBuf>,
    /// Internal intent/evidence, never accepted as caller admission input.
    #[serde(skip)]
    pub selected_runtime: Option<RuntimeSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeSelection {
    Requested(RuntimeRequest),
    Worker(SelectedRuntime),
}

impl RuntimeSelection {
    pub fn worker(&self) -> anyhow::Result<&SelectedRuntime> {
        match self {
            Self::Worker(runtime) => Ok(runtime),
            Self::Requested(_) => {
                anyhow::bail!("runtime has not been resolved by the selected worker")
            }
        }
    }
}

/// Lexical caller intent. Constructing/mapping this request never consults the
/// controller's runtime files, PATH executables, packages or native libraries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeRequest {
    pub executable: PathBuf,
    pub venv: Option<PathBuf>,
    pub root: PathBuf,
}

fn absolute_runtime_path(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir)),
        "runtime path must be absolute without parent traversal"
    );
    Ok(())
}

impl RuntimeRequest {
    pub fn for_mapping(
        &self,
        mapping: &SharedWorkspaceMapping,
        worker: &str,
    ) -> anyhow::Result<Self> {
        let mut request = self.clone();
        request.root = mapping
            .map_cwd(&self.root, worker)
            .map_err(anyhow::Error::msg)?;
        if let Some(venv) = &self.venv {
            request.venv = Some(mapping.map_cwd(venv, worker).map_err(anyhow::Error::msg)?);
        }
        if self.executable.is_absolute() {
            request.executable = if self.executable.starts_with(&mapping.controller_root) {
                mapping
                    .map_cwd(&self.executable, worker)
                    .map_err(anyhow::Error::msg)?
            } else {
                anyhow::ensure!(
                    self.venv.is_none()
                        && ["/usr/bin", "/usr/local/bin", "/bin"]
                            .iter()
                            .any(|root| self.executable.parent() == Some(Path::new(root))),
                    "explicit runtime is outside the selected workspace mapping"
                );
                self.executable.clone()
            };
        }
        Ok(request)
    }

    /// Worker-only resolution. A selected environment is authoritative: a
    /// missing entry cannot fall through to the system PATH.
    pub fn resolve(&self) -> anyhow::Result<SelectedRuntime> {
        use anyhow::{Context, ensure};
        SelectedRuntime::validate_environment()?;
        absolute_runtime_path(&self.root)?;
        let root = self
            .root
            .canonicalize()
            .context("worker project root unavailable")?;
        ensure!(root.is_dir(), "worker project root is not a directory");
        let executable = if self.executable.is_absolute() {
            absolute_runtime_path(&self.executable)?;
            self.executable.clone()
        } else {
            ensure!(
                self.executable.components().count() == 1,
                "invalid bare runtime name"
            );
            if let Some(venv) = &self.venv {
                venv.join("bin").join(&self.executable)
            } else {
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                    .filter(|dir| dir.is_absolute())
                    .map(|dir| dir.join(&self.executable))
                    .find(|path| path.is_file())
                    .context("worker test runtime is unavailable on its configured PATH")?
            }
        };
        let selected = SelectedRuntime::capture(executable)?;
        if let Some(venv) = &self.venv {
            absolute_runtime_path(venv)?;
            ensure!(
                selected.venv.as_ref() == Some(venv),
                "worker runtime does not belong to the selected environment"
            );
        }
        if let Some(venv) = &selected.venv {
            let environment_root = venv.canonicalize()?;
            ensure!(
                venv.starts_with(&self.root)
                    && environment_root.starts_with(&root)
                    && venv
                        .join("pyvenv.cfg")
                        .canonicalize()?
                        .starts_with(&environment_root),
                "worker environment escapes the mapped project"
            );
            // The lexical entry must remain inside the environment, but its
            // final interpreter symlink may legitimately target a system binary.
            let bin = venv.join("bin").canonicalize()?;
            ensure!(
                bin.starts_with(&environment_root)
                    && selected
                        .executable
                        .parent()
                        .context("runtime parent")?
                        .canonicalize()?
                        == bin,
                "worker runtime entry escapes its environment"
            );
        } else {
            ensure!(
                !selected.executable.starts_with(&self.root),
                "worker project runtime has no environment configuration"
            );
        }
        Ok(selected)
    }

    pub fn resolution_command(&self) -> anyhow::Result<String> {
        let json = serde_json::to_string(self)?;
        anyhow::ensure!(
            json.len() <= 32_768,
            "runtime request exceeds command bound"
        );
        Ok(format!(
            "{}rch_wkr_locate || {{ printf '%s\\n' 'RCH: matching rch-wkr required for worker runtime resolution' >&2; exit 125; }}; \"$RCH_WKR\" resolve-runtime {}",
            crate::wkr_locate::WKR_LOCATE_SHELL,
            shell_escape::escape(json.into())
        ))
    }
}

/// Worker-local evidence retained only between preparation and launch. No
/// controller runtime files or cross-host compatibility pairs are involved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedRuntime {
    pub executable: PathBuf,
    pub venv: Option<PathBuf>,
    platform: String,
    files: BTreeMap<PathBuf, RuntimeFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeFile {
    target: PathBuf,
    digest: String,
}

impl SelectedRuntime {
    pub const LOADER_ENV: [&str; 4] = [
        "LD_LIBRARY_PATH",
        "LD_PRELOAD",
        "LD_AUDIT",
        "GLIBC_TUNABLES",
    ];

    pub fn validate_environment() -> anyhow::Result<()> {
        for key in Self::LOADER_ENV {
            anyhow::ensure!(
                std::env::var_os(key).is_none_or(|value| value.is_empty()),
                "selected runtime cannot validate ambient loader override {key}"
            );
        }
        Ok(())
    }
    /// Keep the lexical entry point: resolving its final symlink here would
    /// discard a venv's identity. Canonical targets are separate evidence.
    pub fn capture(executable: PathBuf) -> anyhow::Result<Self> {
        use anyhow::{Context, ensure};
        ensure!(
            cfg!(target_os = "linux"),
            "selected runtime validation requires Linux"
        );
        ensure!(
            executable.is_absolute(),
            "selected runtime must be absolute"
        );
        ensure!(
            !executable
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir)),
            "selected runtime contains parent traversal"
        );
        let parent = executable
            .parent()
            .context("selected runtime has no directory")?;
        let root = parent.parent().context("selected runtime has no root")?;
        let config = root.join("pyvenv.cfg");
        let venv = config.is_file().then(|| root.to_path_buf());
        let mut result = Self {
            executable: executable.clone(),
            venv,
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            files: BTreeMap::new(),
        };
        if result.venv.is_some() {
            result.record(&config)?;
        }
        result.executable_files(&executable, 0, true)?;
        Ok(result)
    }

    fn record(&mut self, path: &Path) -> anyhow::Result<Vec<u8>> {
        use anyhow::{Context, ensure};
        use std::io::Read;
        ensure!(
            self.files.len() < 128,
            "selected runtime dependency limit exceeded"
        );
        #[cfg(unix)]
        let file = std::fs::File::from(
            rustix::fs::open(
                path,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .with_context(|| format!("selected runtime file unavailable: {}", path.display()))?,
        );
        #[cfg(not(unix))]
        let file = std::fs::File::open(path)
            .with_context(|| format!("selected runtime file unavailable: {}", path.display()))?;
        ensure!(
            file.metadata()?.is_file(),
            "selected runtime requires regular files"
        );
        let mut bytes = Vec::new();
        file.take(128 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= 128 * 1024 * 1024,
            "selected runtime file exceeds size bound"
        );
        self.files.insert(
            path.to_path_buf(),
            RuntimeFile {
                target: path.canonicalize()?,
                digest: blake3::hash(&bytes).to_hex().to_string(),
            },
        );
        Ok(bytes)
    }

    fn executable_files(
        &mut self,
        path: &Path,
        depth: usize,
        executable: bool,
    ) -> anyhow::Result<()> {
        use anyhow::{Context, ensure};
        use object::Object;
        if self.files.contains_key(path) {
            return Ok(());
        }
        ensure!(depth < 16, "selected runtime dependency depth exceeded");
        if executable {
            #[cfg(unix)]
            rustix::fs::access(path, rustix::fs::Access::EXEC_OK).with_context(|| {
                format!("selected runtime is not executable: {}", path.display())
            })?;
            #[cfg(not(unix))]
            anyhow::bail!("selected runtime access validation requires Unix");
        }
        let bytes = self.record(path)?;
        if bytes.starts_with(b"#!") {
            let line = std::str::from_utf8(
                bytes
                    .split(|byte| *byte == b'\n')
                    .next()
                    .unwrap_or_default(),
            )?;
            let words = line[2..].split_whitespace().collect::<Vec<_>>();
            ensure!(
                words.len() == 1 && Path::new(words[0]).is_absolute(),
                "selected runtime requires an absolute shebang without arguments"
            );
            let interpreter = Path::new(words[0]);
            ensure!(
                interpreter.file_name() != Some(std::ffi::OsStr::new("env")),
                "selected runtime cannot use env shebang resolution"
            );
            if let Some(root) = &self.venv {
                let sibling = interpreter.parent().and_then(Path::parent);
                ensure!(
                    sibling.and_then(|path| path.canonicalize().ok()) == Some(root.canonicalize()?),
                    "selected runtime shebang escapes its venv"
                );
            }
            return self.executable_files(interpreter, depth + 1, true);
        }
        let elf = object::read::elf::ElfFile64::<object::Endianness>::parse(bytes.as_slice())
            .context(
                "selected runtime requires a supported ELF64 executable or absolute shebang",
            )?;
        let architecture = elf.architecture();
        ensure!(
            matches!(
                (std::env::consts::ARCH, architecture),
                ("x86_64", object::Architecture::X86_64)
                    | ("aarch64", object::Architecture::Aarch64)
            ),
            "selected runtime architecture is incompatible"
        );
        use object::read::elf::ProgramHeader;
        for segment in elf.elf_program_headers() {
            if let Some(loader) = segment.interpreter(elf.endian(), bytes.as_slice())? {
                let loader = Path::new(std::str::from_utf8(loader)?);
                ensure!(
                    loader
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("ld-linux-")),
                    "selected runtime uses an unsupported native loader"
                );
                self.executable_files(loader, depth + 1, true)?;
            }
        }
        let dynamic = elf
            .elf_section_table()
            .dynamic_table(elf.endian(), bytes.as_slice())?;
        if !dynamic.is_empty() {
            for entry in &dynamic {
                ensure!(
                    entry.tag != object::elf::DT_FLAGS_1
                        || entry.val & object::elf::DF_1_NODEFLIB.0 == 0,
                    "selected runtime disables the supported native library search"
                );
                ensure!(
                    !matches!(
                        entry.tag,
                        object::elf::DT_RPATH
                            | object::elf::DT_RUNPATH
                            | object::elf::DT_AUDIT
                            | object::elf::DT_DEPAUDIT
                            | object::elf::DT_FILTER
                            | object::elf::DT_AUXILIARY
                    ),
                    "selected runtime uses unsupported dynamic loader policy"
                );
                if entry.tag == object::elf::DT_NEEDED {
                    let name = std::str::from_utf8(dynamic.string(entry)?)?;
                    let dependency = runtime_library(name, architecture)?;
                    self.executable_files(&dependency, depth + 1, false)?;
                }
            }
        } else {
            ensure!(
                !elf.elf_program_headers()
                    .iter()
                    .any(|segment| segment.p_type(elf.endian()) == object::elf::PT_DYNAMIC),
                "selected runtime has no inspectable dynamic table"
            );
        }
        Ok(())
    }

    pub fn verify(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            *self == Self::capture(self.executable.clone())?,
            "selected runtime identity mismatch; workload not started"
        );
        Ok(())
    }

    pub fn verification_command(&self) -> anyhow::Result<String> {
        let json = serde_json::to_string(self)?;
        anyhow::ensure!(
            json.len() <= 32_768,
            "selected runtime evidence exceeds command bound"
        );
        Ok(format!(
            "{}rch_wkr_locate || {{ printf '%s\\n' 'RCH: matching rch-wkr required for selected runtime validation' >&2; exit 125; }}; \"$RCH_WKR\" validate-runtime {}",
            crate::wkr_locate::WKR_LOCATE_SHELL,
            shell_escape::escape(json.into())
        ))
    }
}

/// Inspect native loader candidates without executing ldd or the workload.
/// Multiple distinct native candidates (including hwcaps variants) are refused
/// rather than guessing which loader policy applies on a different host.
fn runtime_library(name: &str, architecture: object::Architecture) -> anyhow::Result<PathBuf> {
    use anyhow::{Context, ensure};
    use object::Object;
    ensure!(
        !name.is_empty() && !name.contains('/'),
        "unsupported runtime library name"
    );
    let mut candidates = std::collections::BTreeSet::new();
    if let Ok(cache) = std::fs::read("/etc/ld.so.cache") {
        ensure!(
            cache.len() <= 16 * 1024 * 1024,
            "runtime loader cache exceeds bound"
        );
        for entry in cache.split(|byte| *byte == 0) {
            if let Ok(text) = std::str::from_utf8(entry) {
                let path = Path::new(text);
                if path.is_absolute() && path.file_name() == Some(std::ffi::OsStr::new(name)) {
                    candidates.insert(path.to_path_buf());
                }
            }
        }
    }
    for root in [
        "/lib",
        "/lib64",
        "/usr/lib",
        "/usr/lib64",
        "/lib/x86_64-linux-gnu",
        "/usr/lib/x86_64-linux-gnu",
        "/lib/aarch64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
    ] {
        candidates.insert(Path::new(root).join(name));
    }
    let mut matching = std::collections::BTreeSet::new();
    for path in candidates {
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(file) = object::File::parse(bytes.as_slice())
            && file.architecture() == architecture
        {
            matching.insert(path.canonicalize()?);
        }
    }
    ensure!(
        matching.len() <= 1,
        "ambiguous native runtime library: {name}"
    );
    matching
        .into_iter()
        .next()
        .with_context(|| format!("missing native runtime library: {name}"))
}

impl InvocationOptions {
    pub fn validate(&self) -> Result<(), String> {
        if !self.cwd.is_absolute() {
            return Err("invocation cwd must be absolute".into());
        }
        match &self.command {
            CommandSpec::Argv(args) if args.is_empty() || args[0].is_empty() => {
                return Err("invocation argv requires an executable".into());
            }
            CommandSpec::Argv(args) if args.iter().any(|arg| arg.contains('\0')) => {
                return Err("invocation argv contains NUL".into());
            }
            CommandSpec::Shell(source) if source.trim().is_empty() || source.contains('\0') => {
                return Err("invocation shell source must be nonempty and NUL-free".into());
            }
            _ => {}
        }
        if self.timeout_seconds == Some(0) {
            return Err("invocation timeout must be positive".into());
        }
        if self.env.len() > 128 {
            return Err("at most 128 explicit environment variables are supported".into());
        }
        for (key, value) in &self.env {
            validate_env_pair(key, value)?;
        }
        Ok(())
    }

    /// Render only at an explicit POSIX-shell transport boundary. Do not split
    /// a lone argv element: e.g. a filename with spaces remains one argument.
    pub fn shell_command(&self) -> String {
        match &self.command {
            CommandSpec::Shell(source) => source.clone(),
            CommandSpec::Argv(args) => args
                .iter()
                .map(|arg| shell_escape::escape(arg.as_str().into()).into_owned())
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

pub fn parse_env_assignment(value: &str) -> Result<(String, String), String> {
    let (key, value) = value.split_once('=').ok_or("expected KEY=VALUE")?;
    validate_env_pair(key, value)?;
    Ok((key.into(), value.into()))
}

fn validate_env_pair(key: &str, value: &str) -> Result<(), String> {
    let mut bytes = key.bytes();
    if !bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || value.contains('\0')
    {
        return Err("invalid environment name or NUL in value".into());
    }
    Ok(())
}

/// Configured correspondence, not by itself proof that the backing tree is shared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SharedWorkspaceMapping {
    pub controller_root: PathBuf,
    pub worker_root: PathBuf,
    /// Worker id; mappings never silently authorize another worker.
    pub worker: String,
}

impl SharedWorkspaceMapping {
    pub fn map_cwd(&self, cwd: &Path, worker: &str) -> Result<PathBuf, String> {
        if worker != self.worker || self.worker.is_empty() {
            return Err("shared workspace mapping does not authorize this worker".into());
        }
        for path in [&self.controller_root, &self.worker_root, cwd] {
            if !path.is_absolute()
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err(
                    "shared workspace paths must be absolute without parent traversal".into(),
                );
            }
        }
        let relative = cwd
            .strip_prefix(&self.controller_root)
            .map_err(|_| "cwd is outside the configured shared workspace")?;
        Ok(self.worker_root.join(relative))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn worker_environment_subprocess(test: &str) -> bool {
        const CHILD: &str = "RCH_RUNTIME_UNIT_TEST_CHILD";
        if std::env::var(CHILD).as_deref() == Ok(test) {
            return false;
        }
        // Cargo injects loader search paths for test binaries. Model the
        // worker's clean launch environment without changing process-global
        // variables or weakening the production loader policy.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, test);
        for key in SelectedRuntime::LOADER_ENV {
            child.env_remove(key);
        }
        let output = child.output().unwrap();
        assert!(output.status.success(), "worker environment: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "worker test did not execute: {output:?}"
        );
        true
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn selected_runtime_keeps_lexical_venv_and_validates_targets_and_mapping() {
        if worker_environment_subprocess(
            "invocation::tests::selected_runtime_keeps_lexical_venv_and_validates_targets_and_mapping",
        ) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let venv = root.path().join("venv");
        std::fs::create_dir_all(venv.join("bin")).unwrap();
        std::fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        let executable = venv.join("bin/runtime");
        std::os::unix::fs::symlink("/bin/sh", &executable).unwrap();
        let selected = SelectedRuntime::capture(executable.clone()).unwrap();
        assert_eq!(selected.executable, executable);
        assert_eq!(selected.venv, Some(venv.clone()));
        assert_eq!(
            selected.files[&executable].target,
            Path::new("/bin/sh").canonicalize().unwrap()
        );
        assert!(selected.verify().is_ok());
        let mapping = SharedWorkspaceMapping {
            controller_root: root.path().into(),
            worker_root: root.path().into(),
            worker: "worker".into(),
        };
        let request = RuntimeRequest {
            executable,
            venv: Some(venv.clone()),
            root: root.path().into(),
        };
        assert_eq!(
            request
                .for_mapping(&mapping, "worker")
                .unwrap()
                .resolve()
                .unwrap(),
            selected
        );
        assert!(request.for_mapping(&mapping, "other").is_err());
        std::fs::write(venv.join("pyvenv.cfg"), "home = /other\n").unwrap();
        assert!(selected.verify().is_err());
        assert!(SelectedRuntime::capture(venv.join("bin/missing")).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_only_environment_maps_without_controller_files_and_rejects_escape() {
        if worker_environment_subprocess(
            "invocation::tests::worker_only_environment_maps_without_controller_files_and_rejects_escape",
        ) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let controller = temp.path().join("absent-controller-project");
        let worker = temp.path().join("worker-project");
        let venv = worker.join(".venv");
        std::fs::create_dir_all(venv.join("bin")).unwrap();
        std::fs::write(venv.join("pyvenv.cfg"), "home = /worker-only\n").unwrap();
        std::os::unix::fs::symlink("/bin/sh", venv.join("bin/runtime")).unwrap();
        let mapping = SharedWorkspaceMapping {
            controller_root: controller.clone(),
            worker_root: worker.clone(),
            worker: "test-owner".into(),
        };
        let intent = RuntimeRequest {
            executable: controller.join(".venv/bin/runtime"),
            venv: Some(controller.join(".venv")),
            root: controller.clone(),
        };
        assert!(!controller.exists());
        let mapped = intent.for_mapping(&mapping, "test-owner").unwrap();
        let selected = mapped.resolve().unwrap();
        assert_eq!(selected.executable, venv.join("bin/runtime"));
        assert_eq!(selected.venv, Some(venv.clone()));
        // Changing nonexistent/different controller bytes has no bearing on
        // the worker snapshot; only this worker's identity is rechecked.
        std::fs::create_dir_all(controller.join(".venv/bin")).unwrap();
        std::fs::write(&intent.executable, "incompatible controller bytes").unwrap();
        assert_eq!(mapped.resolve().unwrap(), selected);
        assert!(selected.verify().is_ok());
        let bare = RuntimeRequest {
            executable: "runtime".into(),
            ..mapped.clone()
        };
        assert_eq!(bare.resolve().unwrap(), selected);
        let missing = RuntimeRequest {
            executable: "missing".into(),
            ..bare.clone()
        };
        assert!(missing.resolve().is_err());
        let wrong = RuntimeRequest {
            venv: Some(worker.join("other")),
            ..mapped.clone()
        };
        assert!(wrong.resolve().is_err());
        std::fs::rename(venv.join("pyvenv.cfg"), venv.join("retained.cfg")).unwrap();
        assert!(mapped.resolve().is_err());
        std::fs::rename(venv.join("retained.cfg"), venv.join("pyvenv.cfg")).unwrap();
        let escaped = temp.path().join("escaped");
        std::fs::rename(&venv, &escaped).unwrap();
        std::os::unix::fs::symlink(&escaped, &venv).unwrap();
        assert!(mapped.resolve().is_err());
        assert!(intent.for_mapping(&mapping, "another-owner").is_err());
        let traversal = RuntimeRequest {
            executable: controller.join("../outside/bin/runtime"),
            ..intent
        };
        assert!(traversal.for_mapping(&mapping, "test-owner").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn selected_runtime_rejects_nonexecutables_and_dynamic_shebangs() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        for (name, bytes, mode) in [
            ("denied", "#!/bin/sh\nexit 0\n", 0o600),
            ("dynamic", "#!/usr/bin/env sh\nexit 0\n", 0o700),
            ("missing", "#!/absent/runtime\nexit 0\n", 0o700),
            ("invalid", "not a runtime\n", 0o700),
        ] {
            let path = root.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(SelectedRuntime::capture(path).is_err(), "{name}");
        }
    }

    #[test]
    fn literal_argv_is_not_inferred_shell_source() {
        let request = InvocationOptions {
            command: CommandSpec::Argv(vec![
                "printf".into(),
                "%s".into(),
                "a b; $(printf expanded)".into(),
            ]),
            cwd: PathBuf::from("/project"),
            env: BTreeMap::new(),
            timeout_seconds: None,
            interactive: false,
            workspace: WorkspaceMode::Shared,
            verification: true,
            json_result: None,
            selected_runtime: None,
        };
        assert!(request.validate().is_ok());
        let rendered = request.shell_command();
        assert_eq!(rendered, "printf '%s' 'a b; $(printf expanded)'");
        #[cfg(unix)]
        {
            let output = std::process::Command::new("/bin/sh")
                .args(["-c", &rendered])
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, b"a b; $(printf expanded)");
            assert!(output.stderr.is_empty());
        }
        assert_eq!(
            serde_json::from_str::<InvocationOptions>(&serde_json::to_string(&request).unwrap())
                .unwrap(),
            request
        );
    }

    #[test]
    fn invocation_validation_rejects_invalid_boundaries() {
        let request = InvocationOptions {
            command: CommandSpec::Argv(vec!["true".into()]),
            cwd: PathBuf::from("/project"),
            env: BTreeMap::new(),
            timeout_seconds: Some(1),
            interactive: false,
            workspace: WorkspaceMode::Shared,
            verification: true,
            json_result: None,
            selected_runtime: None,
        };
        assert!(request.validate().is_ok());
        for command in [
            CommandSpec::Argv(vec![]),
            CommandSpec::Argv(vec![String::new()]),
            CommandSpec::Argv(vec!["true".into(), "bad\0argument".into()]),
            CommandSpec::Shell(" \n\t".into()),
            CommandSpec::Shell("true\0false".into()),
        ] {
            let mut invalid = request.clone();
            invalid.command = command;
            assert!(invalid.validate().is_err());
        }
        let mut invalid = request.clone();
        invalid.cwd = PathBuf::from("relative");
        assert!(invalid.validate().is_err());
        invalid = request.clone();
        invalid.timeout_seconds = Some(0);
        assert!(invalid.validate().is_err());
        invalid = request.clone();
        invalid.env = (0..128)
            .map(|index| (format!("KEY_{index}"), String::new()))
            .collect();
        assert!(invalid.validate().is_ok());
        invalid.env.insert("OVER_LIMIT".into(), String::new());
        assert!(invalid.validate().is_err());
        invalid = request;
        invalid.env.insert("BAD-NAME".into(), String::new());
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn environment_values_preserve_equals_and_empty_values() {
        assert_eq!(
            parse_env_assignment("A=a=b").unwrap(),
            ("A".into(), "a=b".into())
        );
        assert_eq!(parse_env_assignment("A=").unwrap(), ("A".into(), "".into()));
        for value in ["A", "=x", "1A=x", "A-B=x", "A=x\0"] {
            assert!(parse_env_assignment(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn mapping_rejects_other_workers_and_sibling_paths() {
        let mapping = SharedWorkspaceMapping {
            controller_root: PathBuf::from("/share/project"),
            worker_root: PathBuf::from("/worker/project"),
            worker: "builder".into(),
        };
        assert_eq!(
            mapping
                .map_cwd(Path::new("/share/project/sub"), "builder")
                .unwrap(),
            PathBuf::from("/worker/project/sub")
        );
        assert!(
            mapping
                .map_cwd(Path::new("/share/project2"), "builder")
                .is_err()
        );
        assert!(
            mapping
                .map_cwd(Path::new("/share/project/../other"), "builder")
                .is_err()
        );
        assert!(
            mapping
                .map_cwd(Path::new("/share/project"), "other")
                .is_err()
        );
    }
}
