//! Running `zfs`/`zpool` commands locally, over SSH, or against canned output.

use std::process::Command;
use std::sync::Mutex;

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

fn spawn(cmd: &mut Command, program: &str) -> Result<Output, Error> {
    let out = cmd.output().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Error::not_installed(program, "localhost"),
        _ => Error::Spawn(format!("{program}: {e}")),
    })?;
    Ok(Output {
        status: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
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
        spawn(&mut cmd, program)
    }

    fn host(&self) -> String {
        "localhost".into()
    }
}

/// Runs commands on a remote host through the system `ssh` binary, so the
/// user's `~/.ssh/config`, agent and known_hosts apply.
#[derive(Debug, Clone)]
pub struct SshExec {
    pub target: String,
    pub sudo: bool,
}

impl SshExec {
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
        let mut cmd = Command::new("ssh");
        cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--"])
            .arg(&self.target)
            .arg(self.remote_command(argv, privileged));
        let out = spawn(&mut cmd, "ssh")?;
        // ssh reserves 255 for its own failures (unreachable host, refused key, ...).
        if out.status == 255 {
            let detail = out.stderr.lines().map(str::trim).rfind(|l| !l.is_empty());
            return Err(Error::Connect {
                host: self.target.clone(),
                detail: detail.unwrap_or("ssh exited with status 255").to_string(),
            });
        }
        Ok(out)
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
        let ssh = SshExec {
            target: "root@nas".into(),
            sudo: true,
        };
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
}
