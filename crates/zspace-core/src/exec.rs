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
            return Err(Error::Command {
                argv: argv.join(" "),
                status: out.status,
                stderr: out.stderr.trim().to_string(),
            });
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

fn spawn(cmd: &mut Command, label: &str) -> Result<Output, Error> {
    let out = cmd.output().map_err(|e| Error::Spawn(format!("{label}: {e}")))?;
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
        spawn(&mut cmd, &argv[0])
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
        cmd.args(["-o", "BatchMode=yes", "--"])
            .arg(&self.target)
            .arg(self.remote_command(argv, privileged));
        spawn(&mut cmd, "ssh")
    }

    fn host(&self) -> String {
        self.target.clone()
    }
}

/// Test executor: answers from a list of (argv prefix, output) pairs and records every call.
#[derive(Default)]
pub struct MockExec {
    pub responses: Vec<(Vec<String>, Output)>,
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
            Output {
                status: 0,
                stdout: stdout.into(),
                stderr: String::new(),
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
            .find(|(p, _)| argv.starts_with(p))
            .map(|(_, o)| o.clone())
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
}
