//! Changes to the pool, as data: preview (dry run) first, apply after confirmation.

use serde::Serialize;

use crate::Error;
use crate::audit;
use crate::model::{self, Dataset, Snapshot};
use crate::names;
use crate::parse;
use crate::source::{SnapSpec, ZfsSource, argv};

/// Properties the tool lets you change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LimitProp {
    Quota,
    Refquota,
    Reservation,
    Refreservation,
}

impl LimitProp {
    pub const ALL: [LimitProp; 4] = [
        LimitProp::Quota,
        LimitProp::Refquota,
        LimitProp::Reservation,
        LimitProp::Refreservation,
    ];

    pub fn name(self) -> &'static str {
        match self {
            LimitProp::Quota => "quota",
            LimitProp::Refquota => "refquota",
            LimitProp::Reservation => "reservation",
            LimitProp::Refreservation => "refreservation",
        }
    }

    pub fn parse(s: &str) -> Option<LimitProp> {
        LimitProp::ALL.into_iter().find(|p| p.name() == s)
    }
}

/// `none`, `auto` (refreservation of a volume) or a size like `10G`, `1.5T`, `512M`, `1024`.
pub fn validate_size(prop: LimitProp, v: &str) -> Result<(), Error> {
    if v == "none" || (v == "auto" && prop == LimitProp::Refreservation) {
        return Ok(());
    }
    let upper = v.to_ascii_uppercase();
    let num = upper
        .trim_end_matches('B')
        .trim_end_matches(['K', 'M', 'G', 'T', 'P', 'E']);
    let suffix_ok = upper.len() - num.len() <= 2;
    if !num.is_empty() && suffix_ok && num.parse::<f64>().is_ok_and(|n| n >= 0.0) && !num.contains(['e', 'E']) {
        Ok(())
    } else {
        Err(Error::InvalidValue(format!("{}={v}", prop.name())))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    SnapCreate {
        dataset: String,
        name: String,
        recursive: bool,
    },
    SnapDestroy {
        dataset: String,
        #[serde(skip)]
        snaps: SnapSpec,
        recursive: bool,
    },
    DatasetDestroy {
        dataset: String,
        recursive: bool,
    },
    SetProp {
        dataset: String,
        prop: LimitProp,
        value: String,
    },
}

/// How careful the confirmation must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Danger {
    /// Plain yes/no.
    Normal,
    /// Live data goes away: the user must type the dataset name.
    High,
}

/// What an operation will do, gathered without changing anything.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Preview {
    pub summary: String,
    /// The exact command that `apply` will run.
    pub command: String,
    /// Datasets/snapshots that would be destroyed (from `zfs destroy -nv`).
    pub destroys: Vec<String>,
    /// Bytes freed, when zfs reports it (snapshot destroys).
    pub reclaim: Option<u64>,
    /// Reasons zfs will refuse the destroy even though its dry run succeeds:
    /// snapshots with holds or with clones.
    pub blockers: Vec<String>,
}

impl Op {
    pub fn dataset(&self) -> &str {
        match self {
            Op::SnapCreate { dataset, .. }
            | Op::SnapDestroy { dataset, .. }
            | Op::DatasetDestroy { dataset, .. }
            | Op::SetProp { dataset, .. } => dataset,
        }
    }

    pub fn validate(&self) -> Result<(), Error> {
        names::validate_dataset(self.dataset())?;
        match self {
            Op::SnapCreate { name, .. } => names::validate_snapname(name),
            Op::SnapDestroy { snaps, .. } => snaps.validate(),
            Op::DatasetDestroy { dataset, .. } => {
                if dataset.contains('/') {
                    Ok(())
                } else {
                    Err(Error::Refused(
                        "destroying a pool's root dataset is not supported".into(),
                    ))
                }
            }
            Op::SetProp { prop, value, .. } => validate_size(*prop, value),
        }
    }

    pub fn danger(&self) -> Danger {
        match self {
            Op::DatasetDestroy { .. } => Danger::High,
            _ => Danger::Normal,
        }
    }

    /// The command that performs the change.
    pub fn argv(&self) -> Vec<String> {
        match self {
            Op::SnapCreate {
                dataset,
                name,
                recursive,
            } => {
                let target = format!("{dataset}@{name}");
                let mut a = vec!["zfs", "snapshot"];
                if *recursive {
                    a.push("-r");
                }
                a.push(&target);
                argv(&a)
            }
            Op::SnapDestroy {
                dataset,
                snaps,
                recursive,
            } => {
                let target = snaps.target(dataset);
                let mut a = vec!["zfs", "destroy"];
                if *recursive {
                    a.push("-r");
                }
                a.push(&target);
                argv(&a)
            }
            Op::DatasetDestroy { dataset, recursive } => {
                let mut a = vec!["zfs", "destroy"];
                if *recursive {
                    a.push("-r");
                }
                a.push(dataset);
                argv(&a)
            }
            Op::SetProp { dataset, prop, value } => {
                let kv = format!("{}={value}", prop.name());
                argv(&["zfs", "set", &kv, dataset])
            }
        }
    }

    /// Same as `argv` with `-nvp` for destroys; `None` when zfs has no dry run.
    fn dry_run_argv(&self) -> Option<Vec<String>> {
        let mut a = self.argv();
        (a[1] == "destroy").then(|| {
            a.insert(2, "-nvp".into());
            a
        })
    }

    pub fn summary(&self) -> String {
        match self {
            Op::SnapCreate {
                dataset,
                name,
                recursive,
            } => format!(
                "create snapshot {dataset}@{name}{}",
                if *recursive { " (and of every descendant)" } else { "" }
            ),
            Op::SnapDestroy {
                dataset,
                snaps,
                recursive,
            } => format!(
                "destroy snapshot(s) {}{}",
                snaps.target(dataset),
                if *recursive { " (also in descendants)" } else { "" }
            ),
            Op::DatasetDestroy { dataset, recursive } => format!(
                "DESTROY dataset {dataset}{} including all its data and snapshots",
                if *recursive { " and ALL descendants" } else { "" }
            ),
            Op::SetProp { dataset, prop, value } => format!("set {}={value} on {dataset}", prop.name()),
        }
    }

    /// Collect what will happen without changing anything.
    pub fn preview(&self, src: &ZfsSource) -> Result<Preview, Error> {
        self.validate()?;
        let mut p = Preview {
            summary: self.summary(),
            command: self.argv().join(" "),
            ..Preview::default()
        };
        if let Some(a) = self.dry_run_argv() {
            let out = src.dry_run(&a)?;
            p.destroys = out
                .lines()
                .filter_map(|l| l.strip_prefix("destroy\t"))
                .map(String::from)
                .collect();
            p.reclaim = parse::reclaim(&out);
            p.blockers = self.blockers(src);
        }
        Ok(p)
    }

    /// Holds and clones that make zfs refuse this destroy. Its dry run does not
    /// report them. Best effort: when the listing fails, nothing is reported.
    fn blockers(&self, src: &ZfsSource) -> Vec<String> {
        let dataset = self.dataset();
        let Ok(roots) = src.tree(Some(dataset)) else {
            return Vec::new();
        };
        let Some(d) = model::find(&roots, dataset) else {
            return Vec::new();
        };
        let (recursive, names): (bool, Option<Vec<&str>>) = match self {
            Op::SnapDestroy { snaps, recursive, .. } => (
                *recursive,
                Some(snaps.resolve(d).iter().map(|s| s.name.as_str()).collect()),
            ),
            Op::DatasetDestroy { recursive, .. } => (*recursive, None),
            _ => return Vec::new(),
        };
        let mut scope: Vec<&Dataset> = Vec::new();
        if recursive {
            d.walk(&mut |x, _| scope.push(x));
        } else {
            scope.push(d);
        }
        // Every snapshot that would go away, with its dataset.
        let doomed: Vec<(&Dataset, &Snapshot)> = scope
            .iter()
            .flat_map(|x| x.snapshots.iter().map(move |s| (*x, s)))
            .filter(|(_, s)| names.as_ref().is_none_or(|n| n.contains(&s.name.as_str())))
            .collect();
        let inside = |name: &str| name == dataset || name.starts_with(&format!("{dataset}/"));
        let whole_subtree = matches!(self, Op::DatasetDestroy { recursive: true, .. });
        let mut out = Vec::new();
        for (ds, s) in doomed {
            let full = format!("{}@{}", ds.name, s.name);
            if s.props.userrefs > 0 {
                let tags = src
                    .holds(&ds.name, std::slice::from_ref(&s.name))
                    .map(|h| h.into_iter().map(|h| h.tag).collect::<Vec<_>>())
                    .unwrap_or_default();
                out.push(if tags.is_empty() {
                    format!(
                        "{full} has {} hold(s); release them with `zfs release <tag> {full}`",
                        s.props.userrefs
                    )
                } else {
                    format!(
                        "{full} is held by {}; release with `zfs release <tag> {full}`",
                        tags.join(", ")
                    )
                });
            }
            // Clones inside a recursively destroyed subtree go away with it.
            let clones: Vec<&str> = s
                .props
                .clones
                .iter()
                .map(String::as_str)
                .filter(|c| !(whole_subtree && inside(c)))
                .collect();
            if !clones.is_empty() {
                out.push(format!(
                    "{full} is the origin of {}; destroy that clone first or `zfs promote` it",
                    clones.join(", ")
                ));
            }
        }
        out
    }

    /// Perform the change (with sudo if configured) and record it in the audit log.
    pub fn apply(&self, src: &ZfsSource) -> Result<(), Error> {
        self.validate()?;
        let a = self.argv();
        let result = src.exec().run_ok(&a, true).map(|_| ());
        audit::record(&src.host(), &a, &result);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::MockExec;
    use std::sync::Arc;

    fn src(mock: &Arc<MockExec>) -> ZfsSource {
        ZfsSource::new(Box::new(mock.clone()))
    }

    #[test]
    fn argv_for_each_op() {
        let cases = [
            (
                Op::SnapCreate {
                    dataset: "tank/a".into(),
                    name: "now".into(),
                    recursive: true,
                },
                "zfs snapshot -r tank/a@now",
            ),
            (
                Op::SnapDestroy {
                    dataset: "tank/a".into(),
                    snaps: SnapSpec::List(vec!["s1".into(), "s3".into()]),
                    recursive: false,
                },
                "zfs destroy tank/a@s1,s3",
            ),
            (
                Op::DatasetDestroy {
                    dataset: "tank/a".into(),
                    recursive: true,
                },
                "zfs destroy -r tank/a",
            ),
            (
                Op::SetProp {
                    dataset: "tank/a".into(),
                    prop: LimitProp::Quota,
                    value: "10G".into(),
                },
                "zfs set quota=10G tank/a",
            ),
        ];
        for (op, want) in cases {
            op.validate().unwrap();
            assert_eq!(op.argv().join(" "), want);
        }
    }

    #[test]
    fn preview_uses_dry_run_and_never_applies() {
        let mock = Arc::new(MockExec::new().on(&["zfs", "version"], "zfs-2.4.1\n").on(
            &["zfs", "destroy", "-nvp"],
            "destroy\ttank/a@s1\ndestroy\ttank/a@s2\nreclaim\t2048\n",
        ));
        let op = Op::SnapDestroy {
            dataset: "tank/a".into(),
            snaps: SnapSpec::Range {
                from: "s1".into(),
                to: "s2".into(),
            },
            recursive: false,
        };
        let p = op.preview(&src(&mock)).unwrap();
        assert_eq!(p.destroys, ["tank/a@s1", "tank/a@s2"]);
        assert_eq!(p.reclaim, Some(2048));
        assert_eq!(p.command, "zfs destroy tank/a@s1%s2");
        assert!(mock.calls().iter().all(|(a, _)| a[1] != "destroy" || a[2] == "-nvp"));
    }

    #[test]
    fn apply_is_privileged() {
        let mock = Arc::new(MockExec::new().on(&["zfs"], ""));
        let op = Op::SetProp {
            dataset: "tank/a".into(),
            prop: LimitProp::Refquota,
            value: "none".into(),
        };
        op.apply(&src(&mock)).unwrap();
        assert_eq!(
            mock.calls().last().unwrap(),
            &(argv(&["zfs", "set", "refquota=none", "tank/a"]), true)
        );
    }

    #[test]
    fn rejects_bad_values_and_pool_destroy() {
        for v in ["10G", "1.5T", "512m", "1024", "none", "20GB"] {
            validate_size(LimitProp::Quota, v).unwrap();
        }
        validate_size(LimitProp::Refreservation, "auto").unwrap();
        for v in ["", "auto", "-1G", "10X", "1e9", "10G;reboot", "G"] {
            assert!(validate_size(LimitProp::Quota, v).is_err(), "{v}");
        }
        assert!(
            Op::DatasetDestroy {
                dataset: "tank".into(),
                recursive: true
            }
            .validate()
            .is_err()
        );
    }

    const POND: &str = include_str!("../tests/fixtures/findings_list.tsv");

    fn pond() -> Arc<MockExec> {
        Arc::new(
            MockExec::new()
                .on(&["zfs", "version"], "zfs-2.1.5\n")
                .on(&["zfs", "destroy"], "destroy\tx\nreclaim\t1\n")
                .on(
                    &["zfs", "holds"],
                    "pond/home@autosnap_2026-01-01_daily\tkeep\tMon Dec 28 2026\n",
                )
                .on(&["zfs", "list"], POND),
        )
    }

    #[test]
    fn preview_reports_holds_and_clones_as_blockers() {
        let mock = pond();
        let op = Op::SnapDestroy {
            dataset: "pond/home".into(),
            snaps: SnapSpec::parse("autosnap_2026-01-01_daily%autosnap_2026-01-03_daily").unwrap(),
            recursive: false,
        };
        let p = op.preview(&src(&mock)).unwrap();
        assert_eq!(p.blockers.len(), 2, "{:?}", p.blockers);
        assert!(p.blockers[0].contains("is held by keep"), "{:?}", p.blockers);
        assert!(p.blockers[1].contains("origin of pond/restore"), "{:?}", p.blockers);

        let free = Op::SnapDestroy {
            dataset: "pond/home".into(),
            snaps: SnapSpec::parse("before-upgrade").unwrap(),
            recursive: false,
        };
        assert!(free.preview(&src(&mock)).unwrap().blockers.is_empty());
    }

    #[test]
    fn clone_inside_a_recursive_destroy_is_no_blocker() {
        let mock = pond();
        let home = Op::DatasetDestroy {
            dataset: "pond/home".into(),
            recursive: true,
        };
        // pond/restore lives outside pond/home, so the clone blocks; so does the hold.
        assert_eq!(home.preview(&src(&mock)).unwrap().blockers.len(), 2);
    }

    #[test]
    fn ranges_resolve_in_creation_order() {
        let roots = crate::model::build_tree(crate::parse::list_tsv(POND, crate::model::LIST_PROPS).unwrap());
        let home = crate::model::find(&roots, "pond/home").unwrap();
        let names = |spec: &str| -> Vec<String> {
            let spec = SnapSpec::parse(spec).unwrap();
            spec.resolve(home).iter().map(|s| s.name.clone()).collect()
        };
        assert_eq!(names("%autosnap_2026-01-02_daily").len(), 2);
        assert_eq!(
            names("autosnap_2026-01-03_daily%"),
            ["autosnap_2026-01-03_daily", "before-upgrade"]
        );
        assert_eq!(names("before-upgrade,nope"), ["before-upgrade"]);
        assert!(names("before-upgrade%autosnap_2026-01-01_daily").is_empty());
    }
}
