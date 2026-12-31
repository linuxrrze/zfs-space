//! Reading pools and datasets from one host.

use crate::Error;
use crate::exec::{Executor, LocalExec, SshExec, diagnose};
use crate::model::{Dataset, Hold, LIST_PROPS, Owner, Pool, build_tree};
use crate::names;
use crate::parse;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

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

    /// The snapshots of `d` this spec names. A range covers everything between
    /// its ends in creation order; an empty end means the oldest or newest.
    pub fn resolve<'a>(&self, d: &'a Dataset) -> Vec<&'a crate::model::Snapshot> {
        match self {
            SnapSpec::List(names) => d.snapshots.iter().filter(|s| names.contains(&s.name)).collect(),
            SnapSpec::Range { from, to } => {
                let pos = |name: &str, default: usize| {
                    if name.is_empty() {
                        Some(default)
                    } else {
                        d.snapshots.iter().position(|s| s.name == name)
                    }
                };
                match (pos(from, 0), pos(to, d.snapshots.len().saturating_sub(1))) {
                    (Some(a), Some(b)) if a <= b => d.snapshots.iter().skip(a).take(b - a + 1).collect(),
                    _ => Vec::new(),
                }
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

/// Whose space `ZfsSource::owners` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerKind {
    User,
    Group,
    Project,
}

impl OwnerKind {
    fn command(self) -> &'static str {
        match self {
            OwnerKind::User => "userspace",
            OwnerKind::Group => "groupspace",
            OwnerKind::Project => "projectspace",
        }
    }
}

/// Properties without which a listing is useless; if zfs rejects one, zspace gives up.
const ESSENTIAL: &[&str] = &["name", "type", "used", "size", "allocated", "free"];

/// One host's ZFS. The output format is chosen from the version and adapted when
/// the tools turn out to behave differently: JSON falls back to tab-separated
/// output, and properties an older zfs does not know are left out.
pub struct ZfsSource {
    exec: Box<dyn Executor>,
    json: AtomicBool,
    /// `None` until the host has answered `zfs version`.
    versions: Mutex<Option<parse::Versions>>,
    /// Properties the host's tools rejected, as `zfs:written` / `zpool:fragmentation`.
    unsupported: Mutex<Vec<String>>,
    /// (message, already handed out)
    warnings: Mutex<Vec<(String, bool)>>,
}

pub fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

/// The OpenZFS version a newer pool property came with.
fn since(prop: &str) -> Option<(u32, u32)> {
    parse::POOL_PROPS_SINCE
        .iter()
        .find(|(p, _)| *p == prop)
        .map(|(_, v)| *v)
}

/// The property name from zfs's `bad property list: invalid property 'x'`.
fn invalid_property(stderr: &str) -> Option<&str> {
    let rest = stderr.split_once("invalid property '")?.1;
    Some(rest.split_once('\'')?.0)
}

/// Whether zfs rejected the command line itself (an option it does not know).
fn is_usage_error(stderr: &str) -> bool {
    let low = stderr.to_ascii_lowercase();
    ["invalid option", "unrecognized option", "illegal option", "usage:"]
        .iter()
        .any(|p| low.contains(p))
}

impl ZfsSource {
    /// Runs nothing yet: the host is first contacted by the first query.
    pub fn new(exec: Box<dyn Executor>) -> ZfsSource {
        ZfsSource {
            exec,
            json: AtomicBool::new(false),
            versions: Mutex::default(),
            unsupported: Mutex::default(),
            warnings: Mutex::default(),
        }
    }

    /// Detect the ZFS version before the first query; JSON output is used from
    /// OpenZFS 2.3 on. Fails when the host does not answer or has no zfs, and then
    /// tries again on the next query. Anything else is left for the query to report.
    pub fn probe(&self) -> Result<(), Error> {
        // Held while asking, so that parallel queries do not all ask.
        let mut versions = self.versions.lock().unwrap();
        if versions.is_some() {
            return Ok(());
        }
        // `zfs version` exits non-zero when the kernel module is not loaded but
        // still prints the tools' version, so the exit status is not checked.
        let a = argv(&["zfs", "version"]);
        let probe = match self.exec.run(&a, false) {
            Ok(out) if out.status == 127 => return Err(diagnose(&self.host(), &a, &out)),
            Ok(out) => Some(out),
            Err(e @ (Error::Connect { .. } | Error::NotInstalled { .. })) => return Err(e),
            Err(_) => None,
        };
        let v = probe
            .as_ref()
            .map(|o| parse::zfs_versions(&o.stdout))
            .unwrap_or_default();
        self.json
            .store(v.userland.is_some_and(|v| v >= (2, 3)), Ordering::Relaxed);
        if let (Some(user), Some(kmod)) = (v.userland, v.kmod)
            && user != kmod
        {
            self.warn(format!(
                "the zfs tools and the kernel module have different versions ({}); output may be incomplete until \
                 the module is reloaded or the host is rebooted",
                v.text
            ));
        }
        if let Some(o) = probe.filter(|o| o.status == 0 && v.userland.is_none()) {
            self.warn(format!(
                "cannot read the zfs version from {:?}; assuming an old version",
                o.stdout.lines().next().unwrap_or_default()
            ));
        }
        *versions = Some(v);
        Ok(())
    }

    /// Local host, or `[user@]host` over ssh. Only checks the name; the host is
    /// contacted by the first query.
    pub fn connect(host: Option<&str>, sudo: bool) -> Result<ZfsSource, Error> {
        let exec: Box<dyn Executor> = match host {
            None | Some("localhost") | Some("local") => Box::new(LocalExec { sudo }),
            Some(h) => {
                names::validate_host(h)?;
                Box::new(SshExec::new(h, sudo))
            }
        };
        Ok(ZfsSource::new(exec))
    }

    pub fn host(&self) -> String {
        self.exec.host()
    }

    /// Version of the command-line tools, when `zfs version` reported one.
    pub fn version(&self) -> Option<(u32, u32)> {
        let _ = self.probe();
        self.versions.lock().unwrap().as_ref()?.userland
    }

    pub fn uses_json(&self) -> bool {
        let _ = self.probe();
        self.json.load(Ordering::Relaxed)
    }

    pub fn exec(&self) -> &dyn Executor {
        self.exec.as_ref()
    }

    /// Notes about degraded operation (version mismatch, fallbacks, properties
    /// left out) collected since the last call. Each is reported once.
    pub fn take_warnings(&self) -> Vec<String> {
        let mut w = self.warnings.lock().unwrap();
        let pending = w.iter().filter(|(_, shown)| !shown).map(|(m, _)| m.clone()).collect();
        w.iter_mut().for_each(|(_, shown)| *shown = true);
        pending
    }

    fn warn(&self, msg: String) {
        let msg = format!("{}: {msg}", self.host());
        let mut w = self.warnings.lock().unwrap();
        if !w.iter().any(|(m, _)| *m == msg) {
            w.push((msg, false));
        }
    }

    /// "zfs 2.4.1 on host", for error messages.
    fn describe(&self) -> String {
        match self.versions.lock().unwrap().as_ref() {
            Some(v) if !v.text.is_empty() => format!("{} on {}", v.text, self.host()),
            _ => format!("unknown zfs version on {}", self.host()),
        }
    }

    fn json_off(&self, tool: &str, why: &str) {
        self.json.store(false, Ordering::Relaxed);
        self.warn(format!(
            "`{tool} list` JSON output is not usable ({why}); using tab-separated output instead"
        ));
    }

    /// Add what we know about the host's zfs to a parse error, since the cause
    /// is most likely an output format zspace has not seen.
    fn explain(&self, e: Error) -> Error {
        match e {
            Error::Parse(msg) => Error::Parse(format!(
                "{msg} [{}; this version's output may not be supported by zspace {}]",
                self.describe(),
                env!("CARGO_PKG_VERSION")
            )),
            other => other,
        }
    }

    /// Run `<tool> list` and return its output with the columns that were asked
    /// for and whether it is JSON. Adapts to the host's tools: a property they
    /// reject is dropped (unless essential), and a rejected JSON option switches
    /// to tab-separated output. Both are remembered and reported as warnings.
    fn list(
        &self,
        tool: &str,
        props: &[&'static str],
        tail: &[&str],
    ) -> Result<(String, Vec<&'static str>, bool), Error> {
        self.probe()?;
        let version = self.version();
        loop {
            let cols: Vec<&'static str> = {
                let unsupported = self.unsupported.lock().unwrap();
                props
                    .iter()
                    .copied()
                    .filter(|p| !unsupported.contains(&format!("{tool}:{p}")))
                    .filter(|p| tool != "zpool" || since(p).is_none_or(|v| version.is_some_and(|have| have >= v)))
                    .collect()
            };
            let json = self.uses_json();
            let col_arg = cols.join(",");
            let mut a = vec![tool, "list"];
            if json {
                a.extend(["-j", "--json-int"]);
            } else {
                a.push("-Hp");
            }
            if tool == "zfs" {
                a.extend(["-t", "filesystem,volume,snapshot"]);
            }
            a.extend(["-o", &col_arg]);
            a.extend(tail);
            let err = match self.exec.run_ok(&argv(&a), false) {
                Ok(out) => return Ok((out, cols, json)),
                Err(e) => e,
            };
            let Error::Command { stderr, .. } = &err else {
                return Err(err);
            };
            if let Some(prop) = invalid_property(stderr).filter(|p| cols.contains(p)) {
                if ESSENTIAL.contains(&prop) {
                    return Err(Error::Incompatible(format!(
                        "`{tool} list` does not know the property {prop:?}, which zspace cannot work without ({})",
                        self.describe()
                    )));
                }
                self.unsupported.lock().unwrap().push(format!("{tool}:{prop}"));
                if tool == "zpool" && since(prop).is_some() {
                    continue;
                }
                self.warn(format!(
                    "`{tool} list` does not know the property {prop:?} ({}); it is shown as 0",
                    self.describe()
                ));
            } else if json && is_usage_error(stderr) {
                self.json_off(tool, "the options -j --json-int were rejected");
            } else {
                return Err(err);
            }
        }
    }

    pub fn pools(&self) -> Result<Vec<Pool>, Error> {
        loop {
            let (out, cols, json) = self.list("zpool", parse::POOL_PROPS, &[])?;
            if !json {
                return parse::pools_tsv(&out, &cols).map_err(|e| self.explain(e));
            }
            match parse::pools_json(&out) {
                Ok(pools) => return Ok(pools),
                Err(Error::Parse(why)) => self.json_off("zpool", &why),
                Err(e) => return Err(e),
            }
        }
    }

    /// All datasets and snapshots below `root` (or everything), as trees.
    pub fn tree(&self, root: Option<&str>) -> Result<Vec<Dataset>, Error> {
        let tail: Vec<&str> = match root {
            Some(r) => {
                names::validate_dataset(r)?;
                vec!["-r", r]
            }
            None => Vec::new(),
        };
        loop {
            let (out, cols, json) = self.list("zfs", LIST_PROPS, &tail)?;
            if !json {
                return parse::list_tsv(&out, &cols)
                    .map(build_tree)
                    .map_err(|e| self.explain(e));
            }
            match parse::list_json(&out, &cols) {
                Ok(records) => return Ok(build_tree(records)),
                Err(Error::Parse(why)) => self.json_off("zfs", &why),
                Err(e) => return Err(e),
            }
        }
    }

    /// The holds on these snapshots of one dataset, with their tags.
    pub fn holds(&self, dataset: &str, snaps: &[String]) -> Result<Vec<Hold>, Error> {
        names::validate_dataset(dataset)?;
        if snaps.is_empty() {
            return Ok(Vec::new());
        }
        let mut a = argv(&["zfs", "holds", "-H"]);
        for s in snaps {
            names::validate_snapname(s)?;
            a.push(format!("{dataset}@{s}"));
        }
        let out = self.dry_run(&a)?;
        parse::holds(&out).map_err(|e| self.explain(e))
    }

    /// Space charged to each user, group or project of one filesystem. Reading
    /// this usually needs root or a `zfs allow` delegation.
    pub fn owners(&self, dataset: &str, by: OwnerKind) -> Result<Vec<Owner>, Error> {
        names::validate_dataset(dataset)?;
        let a = argv(&["zfs", by.command(), "-Hp", "-o", "type,name,used,quota", dataset]);
        let out = self.dry_run(&a)?;
        let mut owners = parse::owners(&out).map_err(|e| self.explain(e))?;
        owners.sort_by(|a, b| b.used.cmp(&a.used).then_with(|| a.name.cmp(&b.name)));
        Ok(owners)
    }

    /// Run a read-only dry run; retry with sudo when plain access is denied.
    pub fn dry_run(&self, a: &[String]) -> Result<String, Error> {
        self.probe()?;
        match self.exec.run_ok(a, false) {
            Ok(out) => Ok(out),
            Err(e) if e.is_unreachable() => Err(e),
            Err(e) => self.exec.run_ok(a, true).map_err(|_| e),
        }
    }

    /// Exact bytes freed by destroying these snapshots together.
    pub fn reclaim(&self, dataset: &str, snaps: &SnapSpec) -> Result<u64, Error> {
        names::validate_dataset(dataset)?;
        snaps.validate()?;
        let out = self.dry_run(&argv(&["zfs", "destroy", "-nvp", &snaps.target(dataset)]))?;
        parse::reclaim(&out).ok_or_else(|| {
            self.explain(Error::Parse(format!(
                "`zfs destroy -nvp` printed no \"reclaim\" line; its output was {:?}",
                out.lines().take(3).collect::<Vec<_>>().join(" | ")
            )))
        })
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

    const SYN_TSV: &str = include_str!("../tests/fixtures/synthetic_list.tsv");
    const SYN_JSON: &str = include_str!("../tests/fixtures/synthetic_list.json");

    fn list_calls(mock: &MockExec) -> Vec<String> {
        mock.calls()
            .iter()
            .filter(|(a, _)| a[1] == "list")
            .map(|(a, _)| a.join(" "))
            .collect()
    }

    #[test]
    fn json_rejected_falls_back_to_tsv_and_stays_there() {
        let mock = Arc::new(
            MockExec::new()
                .on(&["zfs", "version"], "zfs-2.4.1-1\nzfs-kmod-2.4.1-1\n")
                .fail(
                    &["zfs", "list", "-j"],
                    None,
                    2,
                    "invalid option 'j'\nusage:\n\tlist ...\n",
                )
                .on(&["zfs", "list", "-Hp"], SYN_TSV),
        );
        let src = ZfsSource::new(Box::new(mock.clone()));
        assert!(src.uses_json());
        assert_eq!(src.tree(None).unwrap()[0].name, "tank");
        assert!(!src.uses_json());
        let w = src.take_warnings();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("tab-separated"), "{w:?}");
        assert!(src.take_warnings().is_empty(), "warnings are reported once");
        src.tree(None).unwrap();
        let calls = list_calls(&mock);
        assert_eq!(calls.len(), 3, "second listing must not try JSON again: {calls:?}");
        assert!(calls[2].starts_with("zfs list -Hp"));
    }

    #[test]
    fn unusable_json_falls_back_to_tsv() {
        let mock = Arc::new(
            MockExec::new()
                .on(&["zfs", "version"], "zfs-2.9.0\n")
                .on(
                    &["zfs", "list", "-j"],
                    r#"{"output_version":{"vers_major":3},"datasets":{}}"#,
                )
                .on(&["zfs", "list", "-Hp"], SYN_TSV),
        );
        let src = ZfsSource::new(Box::new(mock.clone()));
        assert_eq!(src.tree(None).unwrap()[0].children.len(), 2);
        let w = src.take_warnings();
        assert!(w[0].contains("JSON layout version 3"), "{w:?}");
    }

    #[test]
    fn unknown_property_is_dropped_and_reported() {
        let written = LIST_PROPS.iter().position(|p| *p == "written").unwrap();
        let without: String = SYN_TSV
            .lines()
            .map(|l| {
                let mut f: Vec<&str> = l.split('\t').collect();
                f.remove(written);
                f.join("\t") + "\n"
            })
            .collect();
        let mock = Arc::new(
            MockExec::new()
                .on(&["zfs", "version"], "zfs-0.6.5.11-1\n")
                .fail(
                    &["zfs", "list"],
                    Some(",written,"),
                    2,
                    "bad property list: invalid property 'written'\nusage:\n",
                )
                .on(&["zfs", "list"], &without),
        );
        let src = ZfsSource::new(Box::new(mock.clone()));
        let roots = src.tree(None).unwrap();
        let home = model_find(&roots, "tank/home");
        assert_eq!(home.props.written, 0);
        assert_eq!(home.props.usedbysnapshots, 4294967296);
        assert_eq!(home.snapshots.len(), 3);
        let w = src.take_warnings();
        assert!(w[0].contains("\"written\"") && w[0].contains("zfs-0.6.5.11-1"), "{w:?}");
        src.tree(None).unwrap();
        assert_eq!(list_calls(&mock).len(), 3, "the property is not asked for again");
    }

    fn model_find<'a>(roots: &'a [Dataset], name: &str) -> &'a Dataset {
        crate::model::find(roots, name).unwrap()
    }

    #[test]
    fn essential_property_missing_is_incompatible() {
        let mock = MockExec::new().on(&["zfs", "version"], "zfs-0.6.0\n").fail(
            &["zfs", "list"],
            None,
            2,
            "bad property list: invalid property 'used'\n",
        );
        let e = ZfsSource::new(Box::new(mock)).tree(None).unwrap_err();
        assert!(matches!(e, Error::Incompatible(_)), "{e}");
        assert!(e.to_string().contains("zfs-0.6.0"), "{e}");
    }

    #[test]
    fn version_mismatch_and_unreadable_version_warn() {
        let src = ZfsSource::new(Box::new(
            MockExec::new().on(&["zfs", "version"], "zfs-2.4.1-1\nzfs-kmod-2.2.6-1\n"),
        ));
        src.probe().unwrap();
        let w = src.take_warnings();
        assert!(
            w[0].contains("different versions") && w[0].contains("zfs-kmod-2.2.6-1"),
            "{w:?}"
        );

        let src = ZfsSource::new(Box::new(MockExec::new().on(&["zfs", "version"], "ZFS Storage 9\n")));
        assert!(!src.uses_json());
        assert!(src.take_warnings()[0].contains("cannot read the zfs version"));

        // Same version, or no `zfs version` command at all (before 0.8): nothing to say.
        let src = ZfsSource::new(Box::new(
            MockExec::new().on(&["zfs", "version"], "zfs-2.4.1-1\nzfs-kmod-2.4.1-1\n"),
        ));
        src.probe().unwrap();
        assert!(src.take_warnings().is_empty());
        let src = ZfsSource::new(Box::new(MockExec::new().fail(
            &["zfs", "version"],
            None,
            2,
            "unrecognized command 'version'\n",
        )));
        assert!(!src.uses_json() && src.take_warnings().is_empty());
    }

    #[test]
    fn other_failures_pass_through_unchanged() {
        let mock = MockExec::new().on(&["zfs", "version"], "zfs-2.4.1\n").fail(
            &["zfs", "list"],
            None,
            1,
            "cannot open 'tank/nope': dataset does not exist\n",
        );
        let src = ZfsSource::new(Box::new(mock));
        let e = src.tree(Some("tank/nope")).unwrap_err().to_string();
        assert!(e.contains("dataset does not exist"), "{e}");
        assert!(src.uses_json() && src.take_warnings().is_empty());
    }

    #[test]
    fn tsv_parse_error_names_the_zfs_version() {
        let mock = MockExec::new()
            .on(&["zfs", "version"], "zfs-2.1.5-1\n")
            .on(&["zfs", "list"], "tank\tfilesystem\tgarbage\n");
        let e = ZfsSource::new(Box::new(mock)).tree(None).unwrap_err().to_string();
        assert!(
            e.contains("expected 27 tab-separated columns") && e.contains("zfs-2.1.5-1 on mock"),
            "{e}"
        );
    }

    #[test]
    fn missing_reclaim_line_shows_what_zfs_printed() {
        let mock = MockExec::new()
            .on(&["zfs", "version"], "zfs-2.4.1\n")
            .on(&["zfs", "destroy"], "would destroy tank/home@s1\n");
        let src = ZfsSource::new(Box::new(mock));
        let e = src
            .reclaim("tank/home", &SnapSpec::parse("s1").unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("no \"reclaim\" line") && e.contains("would destroy tank/home@s1"),
            "{e}"
        );
    }

    #[test]
    fn newer_pool_properties_are_only_asked_where_known() {
        let row = "tank\t1000\t250\t750\t-\t25\tONLINE\t-\t0\t0\t1.00";
        for (version, tail, asked, not) in [
            ("zfs-2.1.5-1\n", "", "dedupratio", "bclone"),
            ("zfs-2.2.6-1\n", "\t10\t20", "bclonesaved", "dedup_table"),
        ] {
            let mock = Arc::new(
                MockExec::new()
                    .on(&["zfs", "version"], version)
                    .on(&["zpool", "list"], &format!("{row}{tail}\n")),
            );
            let src = ZfsSource::new(Box::new(mock.clone()));
            let p = src.pools().unwrap().remove(0);
            assert_eq!(p.bclonesaved, (!tail.is_empty()).then_some(20));
            assert_eq!(p.dedup_table_size, None);
            let calls = list_calls(&mock);
            assert_eq!(calls.len(), 1, "{calls:?}");
            assert!(calls[0].contains(asked) && !calls[0].contains(not), "{calls:?}");
            assert!(src.take_warnings().is_empty());
        }
    }

    #[test]
    fn json_listing_still_works() {
        let mock = MockExec::new()
            .on(&["zfs", "version"], "zfs-2.4.1\n")
            .on(&["zfs", "list", "-j"], SYN_JSON);
        let src = ZfsSource::new(Box::new(mock));
        assert_eq!(src.tree(None).unwrap()[0].children.len(), 2);
        assert!(src.take_warnings().is_empty());
    }

    #[test]
    fn holds_and_owners() {
        let mock = Arc::new(
            MockExec::new()
                .on(&["zfs", "version"], "zfs-2.4.1\n")
                .on(
                    &["zfs", "holds"],
                    "tank/home@s1\tkeep\tMon Dec 28 10:00 2026\ntank/home@s1\tsyncoid\tMon Dec 28 11:00 2026\n",
                )
                .on(
                    &["zfs", "userspace"],
                    "POSIX User\troot\t1024\t0\nPOSIX User\talice\t4096\t8192\n",
                ),
        );
        let src = ZfsSource::new(Box::new(mock.clone()));
        let holds = src.holds("tank/home", &["s1".into(), "s2".into()]).unwrap();
        assert_eq!(holds.len(), 2);
        assert_eq!(
            (holds[1].tag.as_str(), holds[1].snapshot.as_str()),
            ("syncoid", "tank/home@s1")
        );
        assert_eq!(
            mock.calls()[1].0,
            argv(&["zfs", "holds", "-H", "tank/home@s1", "tank/home@s2"])
        );
        assert!(src.holds("tank/home", &[]).unwrap().is_empty());
        assert!(src.holds("tank/home", &["a;b".into()]).is_err());

        let owners = src.owners("tank/home", OwnerKind::User).unwrap();
        assert_eq!(owners[0].name, "alice", "largest first");
        assert_eq!((owners[0].used, owners[0].quota, owners[1].quota), (4096, 8192, 0));
    }

    /// Unreachable until `up` is set.
    #[derive(Default)]
    struct Flaky {
        up: AtomicBool,
        calls: Mutex<u32>,
    }

    impl Executor for Flaky {
        fn run(&self, argv: &[String], _: bool) -> Result<crate::exec::Output, Error> {
            *self.calls.lock().unwrap() += 1;
            if !self.up.load(Ordering::Relaxed) {
                return Err(Error::Connect {
                    host: self.host(),
                    detail: "no route to host".into(),
                });
            }
            MockExec::new()
                .on(&["zfs", "version"], "zfs-2.1.5-1\n")
                .on(&["zfs", "list"], SYN_TSV)
                .run(argv, false)
        }

        fn host(&self) -> String {
            "nas".into()
        }
    }

    #[test]
    fn unreachable_host_is_asked_once_per_query_and_can_come_back() {
        let exec = Arc::new(Flaky::default());
        let src = ZfsSource::new(Box::new(exec.clone()));
        assert_eq!(*exec.calls.lock().unwrap(), 0, "nothing runs before the first query");
        assert!(src.tree(None).unwrap_err().is_unreachable());
        assert_eq!(*exec.calls.lock().unwrap(), 1);
        let spec = SnapSpec::parse("s1").unwrap();
        assert!(src.reclaim("tank/home", &spec).unwrap_err().is_unreachable());
        assert_eq!(*exec.calls.lock().unwrap(), 2, "no second try with sudo");
        exec.up.store(true, Ordering::Relaxed);
        assert_eq!(src.tree(None).unwrap()[0].name, "tank");
        assert_eq!(src.version(), Some((2, 1)));
    }
}
