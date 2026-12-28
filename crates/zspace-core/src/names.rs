//! Validation of ZFS names before they are put into any command line.

use crate::Error;

fn valid_component(c: &str) -> bool {
    !c.is_empty()
        && c != "."
        && c != ".."
        && c.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':' | ' '))
        && !c.starts_with('-')
        && !c.starts_with(' ')
        && !c.ends_with(' ')
}

/// `pool/fs/child`
pub fn validate_dataset(name: &str) -> Result<(), Error> {
    let ok = name.len() < 256
        && name.split('/').all(valid_component)
        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
    if ok && !name.contains(' ') {
        Ok(())
    } else {
        Err(Error::InvalidName(name.into()))
    }
}

/// Snapshot short name (the part after `@`).
pub fn validate_snapname(name: &str) -> Result<(), Error> {
    if valid_component(name) && !name.contains(' ') {
        Ok(())
    } else {
        Err(Error::InvalidName(name.into()))
    }
}

/// `pool/fs@snap`
pub fn validate_snapshot(full: &str) -> Result<(), Error> {
    let (ds, snap) = full.split_once('@').ok_or_else(|| Error::InvalidName(full.into()))?;
    validate_dataset(ds)?;
    validate_snapname(snap)
}

/// Host for `--host`: `[user@]host`, no options smuggled into ssh.
pub fn validate_host(host: &str) -> Result<(), Error> {
    let ok = !host.is_empty()
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '-' | '_' | ':' | '[' | ']'));
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidName(host.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_names() {
        validate_dataset("rpool/USERDATA/home_48grh7").unwrap();
        validate_dataset("tank/vm-disks/win10.raw").unwrap();
        validate_snapshot("tank/a@zfs-auto-snap_daily-2026-12-01-0000").unwrap();
        validate_snapshot("tank@autosnap_2026-12-01_00:00:00_hourly").unwrap();
        validate_host("root@nas.example.org").unwrap();
    }

    #[test]
    fn rejects_shell_metacharacters() {
        for bad in [
            "tank;rm",
            "tank/a b",
            "tank/$(id)",
            "tank/`id`",
            "-o/x",
            "tank//x",
            "tank/../x",
            "",
            "1tank",
            "tank/a|b",
        ] {
            assert!(validate_dataset(bad).is_err(), "{bad}");
        }
        assert!(validate_snapshot("tank").is_err());
        assert!(validate_snapshot("tank@a@b").is_err());
        assert!(validate_snapshot("tank@-x").is_err());
        assert!(validate_host("-oProxyCommand=x").is_err());
        assert!(validate_host("a b").is_err());
    }
}
