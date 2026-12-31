//! Running `zfs`/`zpool` commands locally, over SSH, or against canned output.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::Error;

/// Captured result of one command.
#[derive(Debug, Clone, Default)]
pub struct Output {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Something that can run an argv (e.g. `["zfs", "list", ...]`) on some host.
pub trait Executor: Send + Sync {
    /// Run the argv. `privileged` asks for sudo when the executor is configured for it.
    fn run(&self, argv: &[String], privileged: bool) -> Result<Output, Error>;

    /// Short host label for display and the audit log.
    fn host(&self) -> String;

    /// Run and turn a non-zero exit into an error.
    fn run_ok(&self, argv: &[String], privileged: bool) -> Result<String, Error> {
        let out = self.run(argv, privileged)?;
        if out.status != 0 {
            return Err(diagnose(&self.host(), argv, &out));
        }
        Ok(out.stdout)
    }
}

impl<T: Executor + ?Sized> Executor for std::sync::Arc<T> {
    fn run(&self, argv: &[String], privileged: bool) -> Result<Output, Error> {
        (**self).run(argv, privileged)
    }

    fn host(&self) -> String {
        (**self).host()
    }
}

/// Turn a failed command into the most specific error: a missing program and a
/// sudo password prompt get their own message, everything else keeps zfs's stderr.
pub fn diagnose(host: &str, argv: &[String], out: &Output) -> Error {
    let stderr = out.stderr.trim();
    let low = stderr.to_ascii_lowercase();
    if low.contains("a password is required") || low.contains("a terminal is required") {
        return Error::SudoPassword { host: host.into() };
    }
    if out.status == 127 || low.contains("command not found") {
        let sudo_missing = low.contains("sudo: command not found") || low.contains("sudo: not found");
        let program = if sudo_missing { "sudo" } else { argv[0].as_str() };
        return Error::not_installed(program, host);
    }
    let mut stderr = if stderr.is_empty() {
        "no error message".to_string()
    } else {
        stderr.to_string()
    };
    if low.contains("permission denied") {
        stderr.push_str(" (needs root: use --sudo, or delegate the permission with `zfs allow`)");
    }
    Error::Command {
        argv: argv.join(" "),
        status: out.status,
        stderr,
    }
}

/// How long to wait for the pipes to close once the program itself has exited.
const PIPE_GRACE: Duration = Duration::from_secs(2);

/// Reads a pipe on its own thread, so that what arrived so far is available even
/// when the pipe never closes.
struct Capture {
    data: Arc<Mutex<Vec<u8>>>,
    closed: Receiver<()>,
}

impl Capture {
    fn start(mut pipe: impl Read + Send + 'static) -> Capture {
        let data = Arc::new(Mutex::new(Vec::new()));
        let (tx, closed) = channel();
        let sink = data.clone();
        std::thread::spawn(move || {
            let mut buf = [0; 64 * 1024];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => sink.lock().unwrap().extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = tx.send(());
        });
        Capture { data, closed }
    }

    fn contains(&self, text: &str) -> bool {
        let data = self.data.lock().unwrap();
        data.windows(text.len()).any(|w| w == text.as_bytes())
    }

    /// Everything read until the pipe closed or `deadline` passed.
    fn finish(self, deadline: Instant) -> String {
        let _ = self
            .closed
            .recv_timeout(deadline.saturating_duration_since(Instant::now()));
        String::from_utf8_lossy(&self.data.lock().unwrap()).into_owned()
    }
}

/// Run a program and collect its output. With `start`, a (marker, limit) pair, the
/// program is killed when the marker has not shown up on stdout within the limit;
/// after that it may run as long as it likes. Returns whether it was left to finish.
///
/// Unlike `Command::output`, this does not wait for processes the program left
/// behind: an ssh ControlMaster in the background can keep stderr open for hours.
fn spawn(cmd: &mut Command, program: &str, start: Option<(&str, Duration)>) -> Result<(bool, Output), Error> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::not_installed(program, "localhost"),
            _ => Error::Spawn(format!("{program}: {e}")),
        })?;
    let stdout = Capture::start(child.stdout.take().expect("stdout is piped"));
    let stderr = Capture::start(child.stderr.take().expect("stderr is piped"));
    let begin = Instant::now();
    let mut waiting_for = start;
    let mut pause = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(e) => return Err(Error::Spawn(format!("{program}: {e}"))),
        }
        if let Some((marker, limit)) = waiting_for {
            if stdout.contains(marker) {
                waiting_for = None;
            } else if begin.elapsed() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    };
    let deadline = Instant::now() + PIPE_GRACE;
    let out = Output {
        status: status.and_then(|s| s.code()).unwrap_or(-1),
        stdout: stdout.finish(deadline),
        stderr: stderr.finish(deadline),
    };
    Ok((status.is_some(), out))
}

/// Runs commands on this machine, without a shell.
#[derive(Debug, Clone, Default)]
pub struct LocalExec {
    pub sudo: bool,
}

impl Executor for LocalExec {
    fn run(&self, argv: &[String], privileged: bool) -> Result<Output, Error> {
        let mut cmd = if privileged && self.sudo {
            let mut c = Command::new("sudo");
            c.arg("-n").args(argv);
            c
        } else {
            let mut c = Command::new(&argv[0]);
            c.args(&argv[1..]);
            c
        };
        cmd.env("LC_ALL", "C");
        let program = if privileged && self.sudo { "sudo" } else { &argv[0] };
        spawn(&mut cmd, program, None).map(|(_, out)| out)
    }

    fn host(&self) -> String {
        "localhost".into()
    }
}

/// Runs commands on a remote host through the system `ssh` binary, so the
/// user's `~/.ssh/config`, agent and known_hosts apply.
///
/// ssh's own `ConnectTimeout` ends with the key exchange. It does not cover a key
/// agent waiting for a PIN or a stuck shared connection, so ssh is killed when the
/// remote command has not started within `start_limit`. There is no limit for the
/// command itself: `zfs list` on a busy host with many snapshots takes minutes.
/// If the connection dies meanwhile, ssh's keepalives notice.
#[derive(Debug, Clone)]
pub struct SshExec {
    pub target: String,
    pub sudo: bool,
    pub start_limit: Duration,
    program: String,
}

/// Printed by the remote shell right before it runs the command.
const STARTED: &str = "zspace-command-starts\n";

const SSH_OPTIONS: [&str; 5] = [
    "BatchMode=yes",
    "ConnectTimeout=20",
    "ConnectionAttempts=1",
    // Give up on a connection that has been dead for two minutes.
    "ServerAliveInterval=30",
    "ServerAliveCountMax=4",
];

/// Whether this zfs/zpool command leaves the pool as it is.
fn only_reads(argv: &[String]) -> bool {
    match argv.get(1).map(String::as_str) {
        Some("destroy") => argv.get(2).is_some_and(|a| a.starts_with("-n")),
        Some("snapshot" | "set") => false,
        _ => true,
    }
}

impl SshExec {
    pub fn new(target: &str, sudo: bool) -> SshExec {
        SshExec {
            target: target.into(),
            sudo,
            start_limit: Duration::from_secs(60),
            program: "ssh".into(),
        }
    }

    /// The single command string handed to the remote shell; every argument is quoted.
    pub fn remote_command(&self, argv: &[String], privileged: bool) -> String {
        let mut parts: Vec<String> = vec!["LC_ALL=C".into()];
        if privileged && self.sudo {
            parts.push("sudo".into());
            parts.push("-n".into());
        }
        parts.extend(
            argv.iter()
                .map(|a| shell_escape::unix::escape(a.as_str().into()).into_owned()),
        );
        parts.join(" ")
    }
}

impl Executor for SshExec {
    fn run(&self, argv: &[String], privileged: bool) -> Result<Output, Error> {
        let mut cmd = Command::new(&self.program);
        for option in SSH_OPTIONS {
            cmd.args(["-o", option]);
        }
        cmd.arg("--").arg(&self.target).arg(format!(
            "echo {}; {}",
            STARTED.trim_end(),
            self.remote_command(argv, privileged)
        ));
        let (finished, mut out) = spawn(&mut cmd, "ssh", Some((STARTED, self.start_limit)))?;
        // Drop the marker and whatever the login shell printed before it.
        let started = out.stdout.find(STARTED);
        if let Some(i) = started {
            out.stdout.drain(..i + STARTED.len());
        }
        // ssh puts the reason for a failure last.
        let said = out.stderr.lines().map(str::trim).rfind(|l| !l.is_empty());
        let detail = if !finished {
            format!(
                "no login within {} seconds{}. ssh may be waiting for a passphrase, PIN or security key, or be using \
                 a stuck shared connection (ControlMaster). Check that `ssh {} true` works in a terminal without \
                 asking for anything",
                self.start_limit.as_secs(),
                said.map(|l| format!(" (ssh said: {l})")).unwrap_or_default(),
                self.target
            )
        } else if out.status == 255 {
            // ssh reserves 255 for its own failures (unreachable host, refused key, ...).
            let said = said.unwrap_or("ssh exited with status 255");
            if started.is_some() && !only_reads(argv) {
                format!(
                    "{said}. The connection was lost while `{}` was running: check whether it was carried out",
                    argv.join(" ")
                )
            } else {
                said.to_string()
            }
        } else {
            return Ok(out);
        };
        Err(Error::Connect {
            host: self.target.clone(),
            detail,
        })
    }

    fn host(&self) -> String {
        self.target.clone()
    }
}

/// Test executor: answers from a list of (argv prefix, output) pairs and records every call.
/// The first matching response wins.
#[derive(Default)]
pub struct MockExec {
    /// (argv prefix, text some argument must contain, output)
    pub responses: Vec<(Vec<String>, Option<String>, Output)>,
    pub calls: Mutex<Vec<(Vec<String>, bool)>>,
}

impl MockExec {
    pub fn new() -> Self {
        Self::default()
    }

    /// Answer any argv starting with `prefix` with `stdout` and exit status 0.
    pub fn on(mut self, prefix: &[&str], stdout: &str) -> Self {
        self.responses.push((
            prefix.iter().map(|s| s.to_string()).collect(),
            None,
            Output {
                status: 0,
                stdout: stdout.into(),
                stderr: String::new(),
            },
        ));
        self
    }

    /// Fail any argv starting with `prefix` with this exit status and stderr. With
    /// `containing`, only when some argument contains that text.
    pub fn fail(mut self, prefix: &[&str], containing: Option<&str>, status: i32, stderr: &str) -> Self {
        self.responses.push((
            prefix.iter().map(|s| s.to_string()).collect(),
            containing.map(String::from),
            Output {
                status,
                stdout: String::new(),
                stderr: stderr.into(),
            },
        ));
        self
    }

    pub fn calls(&self) -> Vec<(Vec<String>, bool)> {
        self.calls.lock().unwrap().clone()
    }
}

impl Executor for MockExec {
    fn run(&self, argv: &[String], privileged: bool) -> Result<Output, Error> {
        self.calls.lock().unwrap().push((argv.to_vec(), privileged));
        self.responses
            .iter()
            .find(|(p, c, _)| argv.starts_with(p) && c.as_ref().is_none_or(|c| argv.iter().any(|a| a.contains(c))))
            .map(|(_, _, o)| o.clone())
            .ok_or_else(|| Error::Spawn(format!("mock: no response for {}", argv.join(" "))))
    }

    fn host(&self) -> String {
        "mock".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_quotes_every_argument() {
        let ssh = SshExec::new("root@nas", true);
        let argv: Vec<String> = ["zfs", "destroy", "tank/a b@x;rm -rf /"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            ssh.remote_command(&argv, true),
            "LC_ALL=C sudo -n zfs destroy 'tank/a b@x;rm -rf /'"
        );
        assert_eq!(ssh.remote_command(&argv[..1], false), "LC_ALL=C zfs");
    }

    fn failed(status: i32, stderr: &str) -> Error {
        let out = Output {
            status,
            stdout: String::new(),
            stderr: stderr.into(),
        };
        diagnose("nas", &["zfs".to_string(), "list".to_string()], &out)
    }

    #[test]
    fn failures_get_specific_errors() {
        let e = failed(127, "bash: line 1: zfs: command not found\n");
        assert!(
            matches!(&e, Error::NotInstalled { program, .. } if program == "zfs"),
            "{e}"
        );
        assert!(e.to_string().contains("is OpenZFS installed"), "{e}");
        let e = failed(127, "bash: line 1: sudo: command not found\n");
        assert!(
            matches!(&e, Error::NotInstalled { program, .. } if program == "sudo"),
            "{e}"
        );
        let e = failed(1, "sudo: zfs: command not found\n");
        assert!(
            matches!(&e, Error::NotInstalled { program, .. } if program == "zfs"),
            "{e}"
        );
        assert!(matches!(
            failed(1, "sudo: a password is required\n"),
            Error::SudoPassword { .. }
        ));
        let e = failed(1, "cannot destroy 'tank/a@s': permission denied\n").to_string();
        assert!(e.contains("permission denied") && e.contains("--sudo"), "{e}");
        let e = failed(1, "cannot open 'tank/x': dataset does not exist\n").to_string();
        assert_eq!(
            e,
            "`zfs list` failed (exit 1): cannot open 'tank/x': dataset does not exist"
        );
    }

    #[test]
    fn missing_local_program_is_reported_as_not_installed() {
        let e = LocalExec { sudo: false }
            .run(&["zspace-no-such-program".to_string()], false)
            .unwrap_err();
        assert!(matches!(e, Error::NotInstalled { .. }), "{e}");
    }

    /// An executor whose `ssh` is `sh -c <script>`; `$remote` is the remote command.
    fn fake_ssh(name: &str, script: &str) -> SshExec {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("zspace-fake-ssh-{}-{name}", std::process::id()));
        std::fs::write(&path, format!("#!/bin/sh\nfor remote; do :; done\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        SshExec {
            start_limit: Duration::from_millis(700),
            program: path.display().to_string(),
            ..SshExec::new("nas", false)
        }
    }

    fn run(ssh: &SshExec, cmd: &str) -> (Duration, Result<Output, Error>) {
        let argv: Vec<String> = cmd.split(' ').map(String::from).collect();
        let t = Instant::now();
        let mut result = ssh.run(&argv, false);
        // Another test thread may fork while the script is still open for writing.
        while matches!(&result, Err(Error::Spawn(e)) if e.contains("busy")) {
            std::thread::sleep(Duration::from_millis(10));
            result = ssh.run(&argv, false);
        }
        let _ = std::fs::remove_file(&ssh.program);
        (t.elapsed(), result)
    }

    #[test]
    fn ssh_that_never_logs_in_is_given_up() {
        let ssh = fake_ssh("hang", "echo 'Confirm user presence for key' >&2; exec sleep 60");
        let (t, r) = run(&ssh, "zfs list");
        let e = r.unwrap_err();
        assert!(t < Duration::from_secs(10), "{t:?}");
        assert!(e.is_unreachable(), "{e}");
        assert!(e.to_string().contains("ssh said: Confirm user presence"), "{e}");
    }

    #[test]
    fn slow_remote_command_is_not_cut_off() {
        // Twice the start limit, after the shell printed a greeting and the marker.
        let ssh = fake_ssh("slow", "echo hello; echo zspace-command-starts; sleep 1.4; echo tank");
        let (_, r) = run(&ssh, "zfs list");
        assert_eq!(r.unwrap().stdout, "tank\n");
    }

    #[test]
    fn background_process_holding_the_pipes_does_not_block() {
        let ssh = fake_ssh("master", "sleep 60 & eval \"$remote\"");
        let (t, r) = run(&ssh, "echo tank");
        assert_eq!(r.unwrap().stdout, "tank\n");
        assert!(t < Duration::from_secs(20), "{t:?}");
    }

    #[test]
    fn large_output_arrives_complete() {
        let ssh = fake_ssh("large", "eval \"$remote\"");
        let (_, r) = run(&ssh, "seq 1 500000");
        let out = r.unwrap().stdout;
        assert!(out.starts_with("1\n2\n") && out.ends_with("\n500000\n"));
        assert_eq!(out.lines().count(), 500000);
    }

    #[test]
    fn connection_lost_during_a_change_says_so() {
        let script = "echo zspace-command-starts; echo 'Timeout, server nas not responding.' >&2; exit 255";
        let (_, r) = run(&fake_ssh("lost1", script), "zfs destroy tank/a@s");
        let e = r.unwrap_err().to_string();
        assert!(e.contains("not responding") && e.contains("check whether"), "{e}");
        let (_, r) = run(&fake_ssh("lost2", script), "zfs destroy -nvp tank/a@s");
        assert!(!r.unwrap_err().to_string().contains("check whether"));
    }
}
