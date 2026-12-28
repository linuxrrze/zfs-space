//! Core of zspace: reading ZFS space usage from local or remote hosts and
//! applying changes. No UI code lives here.

pub mod analysis;
pub mod audit;
pub mod exec;
pub mod model;
pub mod names;
pub mod ops;
pub mod parse;
pub mod source;

pub use analysis::{Breakdown, Category, SortKey};
pub use model::{Dataset, Kind, Pool, Snapshot};
pub use ops::{Danger, LimitProp, Op, Preview};
pub use source::{SnapSpec, ZfsSource};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot run {0}")]
    Spawn(String),
    #[error("`{argv}` failed (exit {status}): {stderr}")]
    Command { argv: String, status: i32, stderr: String },
    #[error("cannot parse zfs output: {0}")]
    Parse(String),
    #[error("invalid name: {0:?}")]
    InvalidName(String),
    #[error("invalid value: {0}")]
    InvalidValue(String),
    #[error("refused: {0}")]
    Refused(String),
}
