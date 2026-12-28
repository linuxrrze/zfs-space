//! Append-only log of every change applied through the tool.

use std::io::Write;
use std::path::PathBuf;

use crate::Error;

/// `$ZSPACE_AUDIT_LOG`, else `$XDG_STATE_HOME/zspace/audit.log`, else `~/.local/state/zspace/audit.log`.
pub fn path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("ZSPACE_AUDIT_LOG") {
        return Some(p.into());
    }
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("zspace/audit.log"))
}

/// One line per applied command: unix time, host, result, command.
/// Logging failures are reported on stderr but never block the operation.
pub fn record(host: &str, argv: &[String], result: &Result<(), Error>) {
    if cfg!(test) {
        return;
    }
    let Some(path) = path() else { return };
    let status = match result {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("error: {}", e.to_string().replace('\n', " ")),
    };
    let line = format!("{}\t{host}\t{status}\t{}\n", crate::analysis::now(), argv.join(" "));
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?
            .write_all(line.as_bytes())
    };
    if let Err(e) = write() {
        eprintln!("zspace: cannot write audit log {}: {e}", path.display());
    }
}
