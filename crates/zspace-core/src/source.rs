//! Reading pools and datasets from one host.

use crate::Error;
use crate::exec::{Executor, LocalExec, SshExec};
use crate::model::{Dataset, LIST_PROPS, Pool, build_tree};
use crate::names;
use crate::parse;

/// Which snapshots of one dataset to look at or destroy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapSpec {
    /// Individual snapshot names (part after `@`).
    List(Vec<String>),
    /// Everything from `from` to `to` inclusive (`zfs destroy fs@from%to`).
    Range { from: String, to: String },
}

impl SnapSpec {
    /// Parse the part after `@`: `a`, `a,b,c` or `a%b`.
    pub fn parse(s: &str) -> Result<SnapSpec, Error> {
        let spec = if let Some((from, to)) = s.split_once('%') {
            SnapSpec::Range {
                from: from.into(),
                to: to.into(),
            }
        } else {
            SnapSpec::List(s.split(',').map(String::from).collect())
        };
        spec.validate()?;
        Ok(spec)
    }

    pub fn validate(&self) -> Result<(), Error> {
        match self {
            SnapSpec::List(v) if v.is_empty() => Err(Error::InvalidName("empty snapshot list".into())),
            SnapSpec::List(v) => v.iter().try_for_each(|s| names::validate_snapname(s)),
            SnapSpec::Range { from, to } => {
                // Empty ends are allowed by zfs and mean "first"/"last".
                [from, to]
                    .iter()
                    .filter(|s| !s.is_empty())
                    .try_for_each(|s| names::validate_snapname(s))
            }
        }
    }

    /// `ds@a,b` or `ds@a%b`
    pub fn target(&self, dataset: &str) -> String {
        match self {
            SnapSpec::List(v) => format!("{dataset}@{}", v.join(",")),
            SnapSpec::Range { from, to } => format!("{dataset}@{from}%{to}"),
        }
    }
}

/// One host's ZFS, with output format chosen from its version.
pub struct ZfsSource {
    exec: Box<dyn Executor>,
    json: bool,
    version: Option<(u32, u32)>,
}

pub fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

impl ZfsSource {
    /// Detect the ZFS version; JSON output is used from OpenZFS 2.3 on.
    pub fn new(exec: Box<dyn Executor>) -> ZfsSource {
        let version = exec
            .run(&argv(&["zfs", "version"]), false)
            .ok()
            .filter(|o| o.status == 0)
            .and_then(|o| parse::zfs_version(&o.stdout));
        let json = version.is_some_and(|v| v >= (2, 3));
        ZfsSource { exec, json, version }
    }

    /// Local host, or `[user@]host` over ssh.
    pub fn connect(host: Option<&str>, sudo: bool) -> Result<ZfsSource, Error> {
        let exec: Box<dyn Executor> = match host {
            None | Some("localhost") | Some("local") => Box::new(LocalExec { sudo }),
            Some(h) => {
                names::validate_host(h)?;
                Box::new(SshExec { target: h.into(), sudo })
            }
        };
        Ok(ZfsSource::new(exec))
    }

    pub fn host(&self) -> String {
        self.exec.host()
    }

    pub fn version(&self) -> Option<(u32, u32)> {
        self.version
    }

    pub fn uses_json(&self) -> bool {
        self.json
    }

    pub fn exec(&self) -> &dyn Executor {
        self.exec.as_ref()
    }

    pub fn pools(&self) -> Result<Vec<Pool>, Error> {
        if self.json {
            let out = self.exec.run_ok(&argv(&["zpool", "list", "-j", "--json-int"]), false)?;
            parse::pools_json(&out)
        } else {
            let cols = parse::POOL_PROPS.join(",");
            let out = self.exec.run_ok(&argv(&["zpool", "list", "-Hp", "-o", &cols]), false)?;
            parse::pools_tsv(&out)
        }
    }

    /// All datasets and snapshots below `root` (or everything), as trees.
    pub fn tree(&self, root: Option<&str>) -> Result<Vec<Dataset>, Error> {
        let cols = LIST_PROPS.join(",");
        let mut a = vec!["zfs", "list"];
        if self.json {
            a.extend(["-j", "--json-int"]);
        } else {
            a.push("-Hp");
        }
        a.extend(["-t", "filesystem,volume,snapshot", "-o", &cols]);
        if let Some(r) = root {
            names::validate_dataset(r)?;
            a.extend(["-r", r]);
        }
        let out = self.exec.run_ok(&argv(&a), false)?;
        let records = if self.json {
            parse::list_json(&out)?
        } else {
            parse::list_tsv(&out)?
        };
        Ok(build_tree(records))
    }

    /// Run a read-only dry run; retry with sudo when plain access is denied.
    pub fn dry_run(&self, a: &[String]) -> Result<String, Error> {
        match self.exec.run_ok(a, false) {
            Ok(out) => Ok(out),
            Err(e) => self.exec.run_ok(a, true).map_err(|_| e),
        }
    }

    /// Exact bytes freed by destroying these snapshots together.
    pub fn reclaim(&self, dataset: &str, snaps: &SnapSpec) -> Result<u64, Error> {
        names::validate_dataset(dataset)?;
        snaps.validate()?;
        let out = self.dry_run(&argv(&["zfs", "destroy", "-nvp", &snaps.target(dataset)]))?;
        parse::reclaim(&out).ok_or_else(|| Error::Parse("no reclaim line in zfs destroy -nvp output".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::MockExec;
    use std::sync::Arc;

    #[test]
    fn json_used_for_new_zfs_tsv_for_old() {
        let new = ZfsSource::new(Box::new(MockExec::new().on(&["zfs", "version"], "zfs-2.4.1-1\n")));
        assert!(new.uses_json());
        let old = ZfsSource::new(Box::new(MockExec::new().on(&["zfs", "version"], "zfs-2.1.5-1\n")));
        assert!(!old.uses_json());
    }

    #[test]
    fn tree_from_old_host_uses_tsv() {
        let mock = Arc::new(
            MockExec::new()
                .on(&["zfs", "version"], "zfs-2.1.5-1\n")
                .on(&["zfs", "list"], include_str!("../tests/fixtures/synthetic_list.tsv")),
        );
        let src = ZfsSource::new(Box::new(mock.clone()));
        let roots = src.tree(Some("tank")).unwrap();
        assert_eq!(roots[0].children.len(), 2);
        let call = &mock.calls()[1].0;
        assert_eq!(&call[..3], &argv(&["zfs", "list", "-Hp"])[..]);
        assert_eq!(call.last().unwrap(), "tank");
    }

    #[test]
    fn reclaim_runs_dry_run_destroy() {
        let mock = Arc::new(
            MockExec::new()
                .on(&["zfs", "version"], "zfs-2.4.1\n")
                .on(&["zfs", "destroy"], "destroy\ttank/home@s1\nreclaim\t42\n"),
        );
        let src = ZfsSource::new(Box::new(mock.clone()));
        let spec = SnapSpec::parse("s1%s2").unwrap();
        assert_eq!(src.reclaim("tank/home", &spec).unwrap(), 42);
        assert_eq!(
            mock.calls()[1],
            (argv(&["zfs", "destroy", "-nvp", "tank/home@s1%s2"]), false)
        );
    }

    #[test]
    fn snapspec_parsing() {
        assert_eq!(
            SnapSpec::parse("a,b").unwrap(),
            SnapSpec::List(vec!["a".into(), "b".into()])
        );
        assert_eq!(SnapSpec::parse("%b").unwrap().target("t"), "t@%b");
        assert!(SnapSpec::parse("a;b").is_err());
        assert!(SnapSpec::parse("a,,b").is_err());
    }
}
