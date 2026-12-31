//! Core of zspace: reading ZFS space usage from local or remote hosts and
//! applying changes. No UI code lives here.

pub mod analysis;
pub mod audit;
pub mod exec;
pub mod findings;
pub mod model;
pub mod names;
pub mod ops;
pub mod parse;
pub mod source;

pub use analysis::{Breakdown, Category, SortKey};
pub use findings::{Finding, FindingKind, Level, findings};
pub use model::{Dataset, Hold, Kind, Owner, Pool, Snapshot};
pub use ops::{Danger, LimitProp, Op, Preview};
pub use source::{OwnerKind, SnapSpec, ZfsSource};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot run {0}")]
    Spawn(String),
    /// The program does not exist on the host.
    #[error("`{program}` was not found on {host}{hint}")]
    NotInstalled {
        program: String,
        host: String,
        hint: &'static str,
    },
    /// ssh itself failed (exit status 255), before any zfs command ran.
    #[error("cannot reach {host} over ssh: {detail}")]
    Connect { host: String, detail: String },
    #[error(
        "sudo on {host} asks for a password, but zspace runs `sudo -n`: allow passwordless sudo for zfs and zpool there, or run zspace as root"
    )]
    SudoPassword { host: String },
    #[error("`{argv}` failed (exit {status}): {stderr}")]
    Command { argv: String, status: i32, stderr: String },
    #[error("cannot parse zfs output: {0}")]
    Parse(String),
    /// The zfs tools on the host lack something zspace cannot work without.
    #[error("incompatible zfs: {0}")]
    Incompatible(String),
    #[error("invalid name: {0:?}")]
    InvalidName(String),
    #[error("invalid value: {0}")]
    InvalidValue(String),
    #[error("refused: {0}")]
    Refused(String),
}

impl Error {
    /// The host did not answer, so asking it again right away is pointless.
    pub fn is_unreachable(&self) -> bool {
        matches!(self, Error::Connect { .. })
    }

    pub fn not_installed(program: &str, host: &str) -> Error {
        let hint = match program {
            "zfs" | "zpool" => ": is OpenZFS installed there and in PATH? (Debian/Ubuntu: package zfsutils-linux)",
            "sudo" => ": it is needed for --sudo; run zspace as root instead",
            "ssh" => ": it is needed to reach remote hosts (Debian/Ubuntu: package openssh-client)",
            _ => "",
        };
        Error::NotInstalled {
            program: program.into(),
            host: host.into(),
            hint,
        }
    }
}
