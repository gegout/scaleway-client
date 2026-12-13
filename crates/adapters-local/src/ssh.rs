//! Guest execution over OpenSSH (SEC-04, BUILD-01).
//!
//! The system `ssh` client is started with an argument vector. Host
//! identity is always verified: either against key lines pinned in the
//! manifest, or against the key recorded at the first contact of one
//! deployment. A changed host key is never accepted.
//!
//! The remote side of SSH receives one command string, so each argument is
//! single-quoted here. Recipes still only ever supply argument vectors.

use async_trait::async_trait;
use scwc_application::ports::*;
use scwc_application::redact::sanitize;
use scwc_domain::FailureClass;
use secrecy::ExposeSecret;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_OUTPUT: u64 = 64 * 1024;
/// Longest single upload or download.
const TRANSFER_TIMEOUT_SECS: u64 = 3600;
/// How long a tunnel may take to start listening.
const TUNNEL_READY_SECS: u64 = 30;

/// Fixed remote wrapper for `GuestCommand::env`: it reads `$1` lines of
/// `NAME=VALUE` from standard input, exports them and runs the real command.
/// The values travel on standard input only.
pub const ENV_WRAPPER: &str = r#"n="$1"; shift; while [ "$n" -gt 0 ]; do IFS= read -r l || exit 125; export "$l"; n=$((n-1)); done; exec "$@""#;

pub struct OpenSshExecutor {
    ssh_path: PathBuf,
    known_hosts_dir: PathBuf,
}

/// Quote one argument for a POSIX shell on the remote side.
pub fn quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.' | '/' | '=' | ':' | ',' | '@' | '+')
        })
    {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', r"'\''"))
}

pub fn remote_command(command: &GuestCommand) -> String {
    let mut parts: Vec<String> = Vec::new();
    if command.sudo {
        parts.extend(["sudo".to_owned(), "-n".to_owned(), "--".to_owned()]);
    }
    if !command.env.is_empty() {
        // Only the number of variables is on the command line.
        parts.extend([
            "bash".to_owned(),
            "-c".to_owned(),
            quote(ENV_WRAPPER),
            "scwc-env".to_owned(),
            command.env.len().to_string(),
        ]);
    }
    parts.extend(command.argv.iter().map(|a| quote(a)));
    parts.join(" ")
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 128
}

/// What goes on the standard input of the remote command: the environment
/// lines for [`ENV_WRAPPER`], then the stdin secret.
pub fn stdin_payload(command: &GuestCommand) -> Result<Option<Vec<u8>>, GuestError> {
    if command.env.is_empty() && command.stdin_secret.is_none() {
        return Ok(None);
    }
    let mut payload = Vec::new();
    for (name, value) in &command.env {
        let value = value.expose_secret();
        if !valid_env_name(name) {
            return Err(err(
                FailureClass::Configuration,
                "invalid environment variable name for a guest command",
            ));
        }
        if value.contains(['\n', '\r', '\0']) {
            return Err(err(
                FailureClass::Configuration,
                format!("environment variable {name} holds a line break or NUL"),
            ));
        }
        payload.extend_from_slice(name.as_bytes());
        payload.push(b'=');
        payload.extend_from_slice(value.as_bytes());
        payload.push(b'\n');
    }
    if let Some(secret) = &command.stdin_secret {
        payload.extend_from_slice(secret.expose_secret().as_bytes());
        payload.push(b'\n');
    }
    Ok(Some(payload))
}

/// A remote path that is safe to hand to `install`, `head` and friends.
fn valid_remote_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.starts_with('-')
        && !path.contains(['\0', '\n', '\r'])
}

/// The guest command of an upload. The content arrives on standard input;
/// `install` creates the file with a restrictive mode before writing.
pub fn upload_command(
    remote_path: &str,
    mode: u32,
    sudo: bool,
) -> Result<GuestCommand, GuestError> {
    if !valid_remote_path(remote_path) {
        return Err(err(FailureClass::Configuration, "invalid remote path"));
    }
    if mode > 0o7777 {
        return Err(err(FailureClass::Configuration, "invalid file mode"));
    }
    let mut command = GuestCommand::new([
        "install".to_owned(),
        "-D".to_owned(),
        "-m".to_owned(),
        format!("{mode:04o}"),
        "/dev/stdin".to_owned(),
        remote_path.to_owned(),
    ])
    .timeout(TRANSFER_TIMEOUT_SECS);
    command.sudo = sudo;
    Ok(command)
}

/// The guest command of a download: at most one byte more than the cap is
/// ever sent, which is how an oversized file is detected.
pub fn download_command(
    remote_path: &str,
    max_bytes: u64,
    sudo: bool,
) -> Result<GuestCommand, GuestError> {
    if !valid_remote_path(remote_path) {
        return Err(err(FailureClass::Configuration, "invalid remote path"));
    }
    let mut command = GuestCommand::new([
        "head".to_owned(),
        "-c".to_owned(),
        max_bytes.saturating_add(1).to_string(),
        "--".to_owned(),
        remote_path.to_owned(),
    ])
    .timeout(TRANSFER_TIMEOUT_SECS);
    command.sudo = sudo;
    Ok(command)
}

fn valid_forward_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
}

fn err(class: FailureClass, message: impl Into<String>) -> GuestError {
    GuestError {
        class,
        message: sanitize(&message.into()),
    }
}

/// Standard input of the ssh child.
enum Input {
    None,
    Bytes(Vec<u8>),
    File(tokio::fs::File),
}

/// What one finished ssh child produced.
struct Finished {
    code: i32,
    /// Captured standard output (empty when it went to a file).
    stdout: String,
    stderr: String,
    /// Bytes written to the local file of a download.
    written: u64,
    /// The download sent more than its cap.
    overflow: bool,
}

/// Read at most `MAX_OUTPUT` bytes, then discard the rest so that the child
/// never blocks on a full pipe.
async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(pipe: Option<R>) -> String {
    let mut buf = Vec::new();
    if let Some(mut p) = pipe {
        let _ = (&mut p).take(MAX_OUTPUT).read_to_end(&mut buf).await;
        let _ = tokio::io::copy(&mut p, &mut tokio::io::sink()).await;
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Copy the pipe to `file`, at most `cap` bytes. Returns the bytes written
/// and whether the source held more.
async fn copy_capped<R: tokio::io::AsyncRead + Unpin>(
    pipe: Option<R>,
    file: &mut tokio::fs::File,
    cap: u64,
) -> std::io::Result<(u64, bool)> {
    let Some(mut pipe) = pipe else {
        return Ok((0, false));
    };
    let mut written: u64 = 0;
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = pipe.read(&mut chunk).await?;
        if n == 0 {
            file.flush().await?;
            return Ok((written, false));
        }
        let room = usize::try_from(cap - written).unwrap_or(usize::MAX);
        if n > room {
            // Stop here. The rest is discarded so the child can finish.
            let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
            return Ok((written, true));
        }
        file.write_all(&chunk[..n]).await?;
        written += n as u64;
    }
}

/// 255 is ssh's own failure, not the remote command's.
fn ssh_failure(stderr: &str) -> GuestError {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("host identification has changed")
        || lower.contains("host key verification failed")
    {
        return err(
            FailureClass::Authentication,
            "SSH host key verification failed; a changed host key is never accepted automatically",
        );
    }
    if lower.contains("permission denied") {
        return err(
            FailureClass::Authentication,
            "SSH authentication was refused",
        );
    }
    err(
        FailureClass::Network,
        format!("SSH connection failed: {stderr}"),
    )
}

impl OpenSshExecutor {
    pub fn new(ssh_path: impl Into<PathBuf>, known_hosts_dir: impl Into<PathBuf>) -> Self {
        Self {
            ssh_path: ssh_path.into(),
            known_hosts_dir: known_hosts_dir.into(),
        }
    }

    fn host_label(target: &GuestTarget) -> String {
        if target.port == 22 {
            target.host.to_string()
        } else {
            format!("[{}]:{}", target.host, target.port)
        }
    }

    /// Prepare the known-hosts file and the strictness for this target.
    fn known_hosts(&self, target: &GuestTarget) -> Result<(PathBuf, &'static str), GuestError> {
        std::fs::create_dir_all(&self.known_hosts_dir)
            .map_err(|e| err(FailureClass::Configuration, format!("known_hosts dir: {e}")))?;
        match &target.host_key {
            HostKeyPolicy::Pinned(keys) => {
                let label = Self::host_label(target);
                let mut content = String::new();
                for line in keys.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    let fields: Vec<&str> = line.split_whitespace().collect();
                    // Accept "<type> <key>" or a full "<host> <type> <key>" line.
                    let (kind, key) = match fields.as_slice() {
                        [kind, key] | [kind, key, _]
                            if kind.starts_with("ssh-") || kind.starts_with("ecdsa-") =>
                        {
                            (kind, key)
                        }
                        [_, kind, key, ..] => (kind, key),
                        _ => {
                            return Err(err(
                                FailureClass::Configuration,
                                "pinned_host_key is not a public host key line",
                            ));
                        }
                    };
                    content.push_str(&format!("{label} {kind} {key}\n"));
                }
                if content.is_empty() {
                    return Err(err(FailureClass::Configuration, "pinned_host_key is empty"));
                }
                let digest = Sha256::digest(content.as_bytes());
                let name: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
                let path = self.known_hosts_dir.join(format!("pinned-{name}"));
                std::fs::write(&path, content)
                    .map_err(|e| err(FailureClass::Configuration, format!("known_hosts: {e}")))?;
                Ok((path, "yes"))
            }
            HostKeyPolicy::RecordForDeployment(id) => {
                // First contact records the key in a file that belongs to
                // this deployment only; any later change is refused by ssh.
                Ok((
                    self.known_hosts_dir.join(format!("{id}.known_hosts")),
                    "accept-new",
                ))
            }
        }
    }

    /// The options every ssh child gets: host key verification, the
    /// identity, the port and the user. `run`, transfers and tunnels all
    /// start from here, so none of them can skip the verification.
    fn connection_args(target: &GuestTarget, known_hosts: &Path, strict: &str) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        for opt in [
            "BatchMode=yes".to_owned(),
            format!("StrictHostKeyChecking={strict}"),
            format!("UserKnownHostsFile={}", known_hosts.display()),
            "GlobalKnownHostsFile=/dev/null".to_owned(),
            "UpdateHostKeys=no".to_owned(),
            "IdentitiesOnly=yes".to_owned(),
            "PasswordAuthentication=no".to_owned(),
            "KbdInteractiveAuthentication=no".to_owned(),
            "ConnectTimeout=15".to_owned(),
            "ForwardAgent=no".to_owned(),
        ] {
            args.push("-o".to_owned());
            args.push(opt);
        }
        if target.key_ref != "agent" {
            args.push("-i".to_owned());
            args.push(target.key_ref.clone());
        }
        args.push("-p".to_owned());
        args.push(target.port.to_string());
        args.push("-l".to_owned());
        args.push(target.user.clone());
        args
    }

    pub fn build_args(
        &self,
        target: &GuestTarget,
        command: &GuestCommand,
        known_hosts: &Path,
        strict: &str,
    ) -> Vec<String> {
        let mut args = Self::connection_args(target, known_hosts, strict);
        args.push("--".to_owned());
        args.push(target.host.to_string());
        args.push(remote_command(command));
        args
    }

    /// Arguments of a tunnel child: no remote command, one local forward
    /// bound to the loopback address, and failure when the forward cannot
    /// be set up.
    pub fn build_tunnel_args(
        &self,
        target: &GuestTarget,
        spec: &TunnelSpec,
        local_port: u16,
        known_hosts: &Path,
        strict: &str,
    ) -> Vec<String> {
        let mut args = Self::connection_args(target, known_hosts, strict);
        for opt in [
            "ExitOnForwardFailure=yes",
            "ServerAliveInterval=30",
            "ServerAliveCountMax=3",
        ] {
            args.push("-o".to_owned());
            args.push(opt.to_owned());
        }
        args.push("-N".to_owned());
        args.push("-L".to_owned());
        args.push(format!(
            "127.0.0.1:{local_port}:{}:{}",
            spec.remote_host, spec.remote_port
        ));
        args.push("--".to_owned());
        args.push(target.host.to_string());
        args
    }

    /// Validate the target and prepare host key verification.
    fn prepare(&self, target: &GuestTarget) -> Result<(PathBuf, &'static str), GuestError> {
        if !valid_user(&target.user) {
            return Err(err(FailureClass::Configuration, "invalid SSH user name"));
        }
        if target.key_ref.starts_with('-') {
            return Err(err(FailureClass::Configuration, "invalid SSH key path"));
        }
        self.known_hosts(target)
    }

    /// Start one ssh child with an argument vector and wait for it.
    async fn execute(
        &self,
        args: &[String],
        input: Input,
        sink: Option<(&mut tokio::fs::File, u64)>,
        timeout_secs: u64,
    ) -> Result<Finished, GuestError> {
        let mut child = tokio::process::Command::new(&self.ssh_path)
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(if matches!(input, Input::None) {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                err(
                    FailureClass::Configuration,
                    format!("cannot start ssh: {e}"),
                )
            })?;

        let stdin = child.stdin.take();
        let feed = async move {
            let Some(mut stdin) = stdin else {
                return Ok(());
            };
            let result = match input {
                Input::None => Ok(()),
                Input::Bytes(bytes) => stdin.write_all(&bytes).await,
                Input::File(mut file) => tokio::io::copy(&mut file, &mut stdin).await.map(|_| ()),
            };
            let _ = stdin.shutdown().await;
            result
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let out = async move {
            match sink {
                None => Ok((read_bounded(stdout).await, 0, false)),
                Some((file, cap)) => copy_capped(stdout, file, cap)
                    .await
                    .map(|(written, overflow)| (String::new(), written, overflow)),
            }
        };
        let work = async { tokio::join!(feed, out, read_bounded(stderr), child.wait()) };
        let (fed, out, errs, status) =
            match tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), work).await {
                Ok(v) => v,
                Err(_) => {
                    return Err(err(
                        FailureClass::Timeout,
                        format!("guest command exceeded {timeout_secs}s"),
                    ));
                }
            };
        let status = status.map_err(|e| err(FailureClass::Network, format!("ssh failed: {e}")))?;
        let code = status.code().unwrap_or(-1);
        if code == 255 {
            return Err(ssh_failure(&errs));
        }
        let (stdout, written, overflow) = out.map_err(|e| {
            err(
                FailureClass::Configuration,
                format!("cannot write the local file: {e}"),
            )
        })?;
        // A command that succeeds without reading all of its input did not
        // need it (broken pipe). Any other input error with exit code 0
        // means the content sent is incomplete.
        if let Err(e) = fed
            && code == 0
            && e.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(err(
                FailureClass::Network,
                format!("sending data to the guest failed: {e}"),
            ));
        }
        Ok(Finished {
            code,
            stdout,
            stderr: errs,
            written,
            overflow,
        })
    }
}

fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 32
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !user.starts_with('-')
}

/// Remove a local file this process created for a failed download.
async fn discard(path: &Path) {
    let _ = tokio::fs::remove_file(path).await;
}

#[async_trait]
impl GuestExecutor for OpenSshExecutor {
    async fn run(
        &self,
        target: &GuestTarget,
        command: &GuestCommand,
    ) -> Result<GuestOutput, GuestError> {
        if command.argv.is_empty() {
            return Err(err(FailureClass::Configuration, "empty guest command"));
        }
        let (known_hosts, strict) = self.prepare(target)?;
        let input = match stdin_payload(command)? {
            Some(bytes) => Input::Bytes(bytes),
            None => Input::None,
        };
        let args = self.build_args(target, command, &known_hosts, strict);
        let done = self
            .execute(&args, input, None, command.timeout_secs)
            .await?;
        Ok(GuestOutput {
            exit_code: done.code,
            stdout: if command.machine_output {
                machine_text(&done.stdout)
            } else {
                sanitize_keep_lines(&done.stdout)
            },
            stderr: sanitize_keep_lines(&done.stderr),
        })
    }

    async fn upload(
        &self,
        target: &GuestTarget,
        content: GuestContent,
        remote_path: &str,
        mode: u32,
        sudo: bool,
    ) -> Result<(), GuestError> {
        let command = upload_command(remote_path, mode, sudo)?;
        let (known_hosts, strict) = self.prepare(target)?;
        // The local file is opened before anything reaches the guest, so a
        // missing file cannot produce an empty remote file.
        let input = match content {
            GuestContent::Bytes(bytes) => Input::Bytes(bytes),
            GuestContent::LocalFile(path) => {
                let file = tokio::fs::File::open(&path).await.map_err(|e| {
                    err(
                        FailureClass::Configuration,
                        format!("local file cannot be read: {e}"),
                    )
                })?;
                let meta = file.metadata().await.map_err(|e| {
                    err(
                        FailureClass::Configuration,
                        format!("local file cannot be read: {e}"),
                    )
                })?;
                if !meta.is_file() {
                    return Err(err(
                        FailureClass::Configuration,
                        "the upload source is not a regular file",
                    ));
                }
                Input::File(file)
            }
        };
        let args = self.build_args(target, &command, &known_hosts, strict);
        let done = self
            .execute(&args, input, None, command.timeout_secs)
            .await?;
        if done.code != 0 {
            return Err(err(
                FailureClass::Configuration,
                format!(
                    "upload failed on the guest (exit code {}): {}",
                    done.code,
                    sanitize_keep_lines(&done.stderr)
                ),
            ));
        }
        Ok(())
    }

    async fn download(
        &self,
        target: &GuestTarget,
        remote_path: &str,
        local_path: &Path,
        max_bytes: u64,
        sudo: bool,
    ) -> Result<u64, GuestError> {
        let command = download_command(remote_path, max_bytes, sudo)?;
        let (known_hosts, strict) = self.prepare(target)?;
        // `create_new` never follows or replaces an existing file.
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(local_path)
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    err(
                        FailureClass::Configuration,
                        "the local file already exists; it is never overwritten",
                    )
                } else {
                    err(
                        FailureClass::Configuration,
                        format!("cannot create the local file: {e}"),
                    )
                }
            })?;
        let args = self.build_args(target, &command, &known_hosts, strict);
        let result = self
            .execute(
                &args,
                Input::None,
                Some((&mut file, max_bytes)),
                command.timeout_secs,
            )
            .await;
        drop(file);
        let done = match result {
            Ok(done) => done,
            Err(e) => {
                discard(local_path).await;
                return Err(e);
            }
        };
        if done.overflow {
            discard(local_path).await;
            return Err(err(
                FailureClass::Configuration,
                format!("the remote file is larger than the limit of {max_bytes} bytes"),
            ));
        }
        if done.code != 0 {
            discard(local_path).await;
            return Err(err(
                FailureClass::Configuration,
                format!(
                    "download failed on the guest (exit code {}): {}",
                    done.code,
                    sanitize_keep_lines(&done.stderr)
                ),
            ));
        }
        Ok(done.written)
    }

    async fn open_tunnel(
        &self,
        target: &GuestTarget,
        spec: &TunnelSpec,
    ) -> Result<Box<dyn Tunnel>, GuestError> {
        if !valid_forward_host(&spec.remote_host) {
            return Err(err(
                FailureClass::Configuration,
                "invalid tunnel remote host",
            ));
        }
        if spec.remote_port == 0 {
            return Err(err(
                FailureClass::Configuration,
                "invalid tunnel remote port",
            ));
        }
        let (known_hosts, strict) = self.prepare(target)?;
        let local_port = if spec.local_port == 0 {
            free_local_port().await?
        } else {
            spec.local_port
        };
        let args = self.build_tunnel_args(target, spec, local_port, &known_hosts, strict);
        let mut child = tokio::process::Command::new(&self.ssh_path)
            .args(&args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                err(
                    FailureClass::Configuration,
                    format!("cannot start ssh: {e}"),
                )
            })?;
        // Bounded: the first 64 KiB are kept, the rest is discarded.
        let stderr = tokio::spawn(read_bounded(child.stderr.take()));
        let mut tunnel = SshTunnel {
            child,
            stderr: Some(stderr),
            local_port,
            closed: false,
        };
        tunnel.wait_ready().await?;
        Ok(Box::new(tunnel))
    }
}

/// Ask the kernel for a free loopback port. The listener is closed before
/// ssh binds the port; `ExitOnForwardFailure` covers the small race.
async fn free_local_port() -> Result<u16, GuestError> {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|e| {
            err(
                FailureClass::Configuration,
                format!("no free local port: {e}"),
            )
        })?;
    listener.local_addr().map(|a| a.port()).map_err(|e| {
        err(
            FailureClass::Configuration,
            format!("no free local port: {e}"),
        )
    })
}

/// One `ssh -N -L` child. It is killed on `close` and on drop.
pub struct SshTunnel {
    child: tokio::process::Child,
    stderr: Option<tokio::task::JoinHandle<String>>,
    local_port: u16,
    closed: bool,
}

impl SshTunnel {
    async fn stderr_text(&mut self) -> String {
        match self.stderr.take() {
            Some(handle) => handle.await.unwrap_or_default(),
            None => String::new(),
        }
    }

    async fn ended(&mut self, status: std::io::Result<std::process::ExitStatus>) -> GuestError {
        self.closed = true;
        let text = self.stderr_text().await;
        match status {
            Ok(s) if s.code() == Some(255) => ssh_failure(&text),
            Ok(s) => err(
                FailureClass::Network,
                format!("the SSH tunnel ended ({s}): {text}"),
            ),
            Err(e) => err(FailureClass::Network, format!("ssh failed: {e}")),
        }
    }

    /// The tunnel is ready when the local port accepts a connection. A
    /// child that exits first reports why.
    async fn wait_ready(&mut self) -> Result<(), GuestError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(TUNNEL_READY_SECS);
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(self.ended(Ok(status)).await);
            }
            if tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, self.local_port))
                .await
                .is_ok()
            {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                let _ = self.close().await;
                return Err(err(
                    FailureClass::Timeout,
                    format!("the SSH tunnel was not ready after {TUNNEL_READY_SECS}s"),
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[async_trait]
impl Tunnel for SshTunnel {
    fn local_port(&self) -> u16 {
        self.local_port
    }

    async fn wait(&mut self) -> Result<(), GuestError> {
        if self.closed {
            return Ok(());
        }
        let status = self.child.wait().await;
        // A tunnel never ends by itself in normal operation.
        Err(self.ended(status).await)
    }

    async fn close(&mut self) -> Result<(), GuestError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        if let Some(handle) = self.stderr.take() {
            handle.abort();
        }
        Ok(())
    }
}

/// Guest output is data (SEC-05): redact line by line, keep it bounded.
/// Output that a caller parses: kept whole (it is already capped at
/// `MAX_OUTPUT` bytes), without control characters.
fn machine_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && !matches!(c, '\n' | '\r' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn sanitize_keep_lines(text: &str) -> String {
    text.lines()
        .take(400)
        .map(sanitize)
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use scwc_domain::DeploymentId;
    use std::net::Ipv4Addr;

    fn target(policy: HostKeyPolicy) -> GuestTarget {
        GuestTarget {
            host: Ipv4Addr::new(203, 0, 113, 7),
            port: 22,
            user: "ubuntu".into(),
            key_ref: "/home/op/.ssh/id_ed25519".into(),
            host_key: policy,
        }
    }

    #[test]
    fn quoting_neutralizes_shell_metacharacters() {
        assert_eq!(quote("snap"), "snap");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("$(reboot)"), "'$(reboot)'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("x;rm -rf /"), "'x;rm -rf /'");
        let cmd = GuestCommand::new(["snap", "install", "x; reboot"]).sudo();
        assert_eq!(remote_command(&cmd), "sudo -n -- snap install 'x; reboot'");
    }

    #[test]
    fn host_identity_is_always_verified() {
        let dir = tempfile::tempdir().unwrap();
        let exec = OpenSshExecutor::new("/usr/bin/ssh", dir.path());
        let t = target(HostKeyPolicy::Pinned("ssh-ed25519 AAAAC3Nza".into()));
        let (file, strict) = exec.known_hosts(&t).unwrap();
        assert_eq!(strict, "yes");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "203.0.113.7 ssh-ed25519 AAAAC3Nza\n"
        );
        let args = exec.build_args(&t, &GuestCommand::new(["true"]), &file, strict);
        assert!(args.contains(&"StrictHostKeyChecking=yes".to_owned()));
        assert!(args.contains(&"GlobalKnownHostsFile=/dev/null".to_owned()));
        assert!(args.contains(&"BatchMode=yes".to_owned()));
        assert!(!args.iter().any(|a| a.contains("StrictHostKeyChecking=no")));

        let id = DeploymentId::generate();
        let t = target(HostKeyPolicy::RecordForDeployment(id));
        let (file, strict) = exec.known_hosts(&t).unwrap();
        // First contact is recorded per deployment; changes are refused.
        assert_eq!(strict, "accept-new");
        assert!(file.to_string_lossy().contains(&id.to_string()));
    }

    #[test]
    fn malformed_pinned_key_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let exec = OpenSshExecutor::new("/usr/bin/ssh", dir.path());
        let t = target(HostKeyPolicy::Pinned("garbage".into()));
        assert!(exec.known_hosts(&t).is_err());
    }

    #[tokio::test]
    async fn invalid_user_and_empty_command_never_reach_ssh() {
        let dir = tempfile::tempdir().unwrap();
        let exec = OpenSshExecutor::new("/nonexistent/ssh", dir.path());
        let mut t = target(HostKeyPolicy::Pinned("ssh-ed25519 AAAA".into()));
        t.user = "-oProxyCommand=x".into();
        let e = exec
            .run(&t, &GuestCommand::new(["true"]))
            .await
            .unwrap_err();
        assert_eq!(e.class, FailureClass::Configuration);
        let t = target(HostKeyPolicy::Pinned("ssh-ed25519 AAAA".into()));
        let e = exec
            .run(&t, &GuestCommand::new(Vec::<String>::new()))
            .await
            .unwrap_err();
        assert_eq!(e.class, FailureClass::Configuration);
    }

    // --- transfers, environment and tunnels (design-v2 section 6) -----------

    use secrecy::SecretString;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in for `ssh` that never opens a connection: it runs the
    /// remote command string (its last argument) with the local `sh`.
    fn local_stub(dir: &Path) -> PathBuf {
        let path = dir.join("fake-ssh");
        std::fs::write(
            &path,
            "#!/bin/sh\nfor a in \"$@\"; do last=\"$a\"; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn pinned() -> GuestTarget {
        target(HostKeyPolicy::Pinned("ssh-ed25519 AAAAC3Nza".into()))
    }

    #[test]
    fn upload_and_download_commands_are_quoted_argument_vectors() {
        let up = upload_command("/var/lib/scaleway-client/jobs/x/env", 0o600, true).unwrap();
        assert_eq!(
            remote_command(&up),
            "sudo -n -- install -D -m 0600 /dev/stdin /var/lib/scaleway-client/jobs/x/env"
        );
        let up = upload_command("/srv/my data/$(reboot).txt", 0o644, false).unwrap();
        assert_eq!(
            remote_command(&up),
            "install -D -m 0644 /dev/stdin '/srv/my data/$(reboot).txt'"
        );
        let down = download_command("/srv/out; rm -rf /", 1000, true).unwrap();
        assert_eq!(
            remote_command(&down),
            "sudo -n -- head -c 1001 -- '/srv/out; rm -rf /'"
        );
        // Paths that could be read as options or split a line are refused.
        for bad in ["", "-rf", "/a\nb", "/a\0b"] {
            assert!(upload_command(bad, 0o600, false).is_err(), "{bad:?}");
            assert!(download_command(bad, 10, false).is_err(), "{bad:?}");
        }
        assert!(upload_command("/x", 0o10000, false).is_err());
    }

    #[test]
    fn environment_values_travel_on_stdin_never_in_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let exec = OpenSshExecutor::new("/usr/bin/ssh", dir.path());
        let cmd = GuestCommand::new(["printenv", "HF_TOKEN"])
            .sudo()
            .env("HF_TOKEN", SecretString::from("hf-VALUE-123".to_owned()))
            .stdin_secret(SecretString::from("stdin-SECRET".to_owned()));
        let t = pinned();
        let (file, strict) = exec.known_hosts(&t).unwrap();
        let args = exec.build_args(&t, &cmd, &file, strict);
        assert!(!args.iter().any(|a| a.contains("hf-VALUE-123")));
        assert!(!args.iter().any(|a| a.contains("stdin-SECRET")));
        let remote = args.last().unwrap();
        assert!(remote.starts_with("sudo -n -- bash -c '"), "{remote}");
        assert!(
            remote.ends_with(" scwc-env 1 printenv HF_TOKEN"),
            "{remote}"
        );
        assert_eq!(
            stdin_payload(&cmd).unwrap().unwrap(),
            b"HF_TOKEN=hf-VALUE-123\nstdin-SECRET\n"
        );
        // Names and values that could break the line protocol are refused.
        let bad_name = GuestCommand::new(["true"]).env("A B", SecretString::from("v".to_owned()));
        assert!(stdin_payload(&bad_name).is_err());
        let bad_value = GuestCommand::new(["true"]).env("A", SecretString::from("x\ny".to_owned()));
        let e = stdin_payload(&bad_value).unwrap_err();
        assert!(!e.message.contains("x\ny"));
        assert_eq!(stdin_payload(&GuestCommand::new(["true"])).unwrap(), None);
    }

    #[test]
    fn tunnel_arguments_verify_the_host_and_bind_loopback_only() {
        let dir = tempfile::tempdir().unwrap();
        let exec = OpenSshExecutor::new("/usr/bin/ssh", dir.path());
        let t = pinned();
        let (file, strict) = exec.known_hosts(&t).unwrap();
        let spec = TunnelSpec::new(18080, 8000);
        let args = exec.build_tunnel_args(&t, &spec, 18080, &file, strict);
        // Same verification arguments as `run`.
        let run_args = exec.build_args(&t, &GuestCommand::new(["true"]), &file, strict);
        let shared = run_args.len() - 3;
        assert_eq!(args[..shared], run_args[..shared]);
        assert!(args.contains(&"StrictHostKeyChecking=yes".to_owned()));
        assert!(args.contains(&"ExitOnForwardFailure=yes".to_owned()));
        assert!(!args.iter().any(|a| a.contains("StrictHostKeyChecking=no")));
        let tail: Vec<&str> = args[args.len() - 5..].iter().map(String::as_str).collect();
        assert_eq!(
            tail,
            [
                "-N",
                "-L",
                "127.0.0.1:18080:127.0.0.1:8000",
                "--",
                "203.0.113.7"
            ]
        );
        let spec = TunnelSpec::new(0, 5432).remote_host("db.internal");
        let args = exec.build_tunnel_args(&t, &spec, 40001, &file, strict);
        assert!(args.contains(&"127.0.0.1:40001:db.internal:5432".to_owned()));
    }

    #[tokio::test]
    async fn invalid_transfer_and_tunnel_requests_never_reach_ssh() {
        let dir = tempfile::tempdir().unwrap();
        // A missing ssh binary would also fail, with another message.
        let exec = OpenSshExecutor::new("/nonexistent/ssh", dir.path());
        let t = pinned();
        let e = exec
            .upload(
                &t,
                GuestContent::Bytes(b"x".to_vec()),
                "-oops",
                0o600,
                false,
            )
            .await
            .unwrap_err();
        assert_eq!(e.message, "invalid remote path");
        let e = exec
            .upload(
                &t,
                GuestContent::LocalFile(dir.path().join("missing")),
                "/srv/x",
                0o600,
                false,
            )
            .await
            .unwrap_err();
        assert!(e.message.starts_with("local file cannot be read"), "{e}");
        // An existing local file is never overwritten.
        let existing = dir.path().join("existing");
        std::fs::write(&existing, "keep").unwrap();
        let e = exec
            .download(&t, "/srv/x", &existing, 10, false)
            .await
            .unwrap_err();
        assert!(e.message.contains("already exists"), "{e}");
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "keep");
        for host in ["", "-oProxyCommand=x", "a b", "h;reboot"] {
            let spec = TunnelSpec::new(18080, 80).remote_host(host);
            let e = exec.open_tunnel(&t, &spec).await.err().unwrap();
            assert_eq!(e.message, "invalid tunnel remote host", "{host:?}");
        }
        let mut bad_user = pinned();
        bad_user.user = "-oProxyCommand=x".into();
        let e = exec
            .open_tunnel(&bad_user, &TunnelSpec::new(18080, 80))
            .await
            .err()
            .unwrap();
        assert_eq!(e.message, "invalid SSH user name");
    }

    #[tokio::test]
    async fn transfers_stream_through_the_child_with_mode_and_byte_cap() {
        let dir = tempfile::tempdir().unwrap();
        let exec = OpenSshExecutor::new(local_stub(dir.path()), dir.path().join("kh"));
        let t = pinned();

        // Upload from memory: parents are created, the mode is applied.
        let remote = dir.path().join("guest dir").join("env");
        let remote_s = remote.to_str().unwrap();
        exec.upload(
            &t,
            GuestContent::Bytes(b"A=1\nB=two words\n".to_vec()),
            remote_s,
            0o600,
            false,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&remote).unwrap(), b"A=1\nB=two words\n");
        let mode = std::fs::metadata(&remote).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // Upload from a local file larger than one pipe buffer.
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let local = dir.path().join("local.bin");
        std::fs::write(&local, &big).unwrap();
        let remote_big = dir.path().join("big.bin");
        exec.upload(
            &t,
            GuestContent::LocalFile(local),
            remote_big.to_str().unwrap(),
            0o644,
            false,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&remote_big).unwrap(), big);

        // Download within the cap.
        let copy = dir.path().join("copy.bin");
        let n = exec
            .download(&t, remote_big.to_str().unwrap(), &copy, 300_000, false)
            .await
            .unwrap();
        assert_eq!(n, 300_000);
        assert_eq!(std::fs::read(&copy).unwrap(), big);
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // One byte over the cap fails and leaves nothing behind.
        let over = dir.path().join("over.bin");
        let e = exec
            .download(&t, remote_big.to_str().unwrap(), &over, 299_999, false)
            .await
            .unwrap_err();
        assert!(e.message.contains("larger than the limit"), "{e}");
        assert!(!over.exists());

        // A missing remote file fails and leaves nothing behind.
        let none = dir.path().join("none.bin");
        let e = exec
            .download(&t, "/nonexistent/scwc-test-file", &none, 10, false)
            .await
            .unwrap_err();
        assert!(e.message.contains("download failed"), "{e}");
        assert!(!none.exists());
    }

    #[tokio::test]
    async fn environment_wrapper_exports_values_and_keeps_the_rest_of_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let exec = OpenSshExecutor::new(local_stub(dir.path()), dir.path().join("kh"));
        let cmd = GuestCommand::new([
            "bash",
            "-c",
            "printf '%s|%s|' \"$SCWC_T_A\" \"$SCWC_T_B\"; cat",
        ])
        .env("SCWC_T_A", SecretString::from("plain".to_owned()))
        .env(
            "SCWC_T_B",
            SecretString::from("it's $(not run) \"q\" *".to_owned()),
        )
        .stdin_secret(SecretString::from("rest of stdin".to_owned()));
        let out = exec.run(&pinned(), &cmd).await.unwrap();
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert_eq!(out.stdout, "plain|it's $(not run) \"q\" *|rest of stdin");
    }

    #[tokio::test]
    async fn output_beyond_the_bound_is_discarded_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let exec = OpenSshExecutor::new(local_stub(dir.path()), dir.path().join("kh"));
        let cmd = GuestCommand::new(["bash", "-c", "yes line | head -c 300000; exit 3"]);
        let out = exec.run(&pinned(), &cmd).await.unwrap();
        assert_eq!(out.exit_code, 3);
        assert!(out.stdout.len() <= 64 * 1024);
    }

    #[test]
    fn machine_output_is_kept_whole_and_display_output_is_shortened() {
        // A JSON body on one long line, as an inference server sends it.
        let body = format!(
            "{{\"pad\":\"{}\",\"data\":[{{\"id\":\"m\"}}]}}",
            "x".repeat(900)
        );
        assert_eq!(machine_text(&body), body);
        assert!(sanitize_keep_lines(&body).len() < body.len());
        assert_eq!(machine_text("a\u{1b}[31mb\n"), "a [31mb\n");
    }
}
