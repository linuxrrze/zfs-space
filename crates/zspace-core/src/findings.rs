//! "Where did the space go?": everything that takes or pins space without being
//! plain data, found from one listing of pools and datasets.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::analysis::{Breakdown, human};
use crate::model::{Dataset, Kind, Pool};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Needs attention: something is (nearly) full or broken.
    Warning,
    /// Explains where space is.
    Info,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    PoolFull,
    QuotaNearlyFull,
    Leaked,
    /// Space held by the snapshots of one dataset.
    Snapshots,
    /// Snapshots that cannot be destroyed because of holds.
    HeldSnapshots,
    /// Snapshots that cannot be destroyed because clones depend on them.
    ClonedSnapshots,
    /// Unused part of a refreservation, typically of a volume.
    Refreservation,
    /// Unused part of a reservation.
    Reservation,
    Checkpoint,
    /// Space of destroyed data that is still on its way back to the pool.
    Freeing,
    /// Raw pool size that datasets can never use (redundancy, reserve).
    PoolOverhead,
    Copies,
    Uncompressed,
    Dedup,
    /// Deduplication is on but finds (almost) no duplicates.
    DedupUseless,
    /// The deduplication table has reached its size limit.
    DedupTableFull,
    /// Files share blocks through block cloning (`cp --reflink`).
    BlockCloning,
    /// Snapshots across datasets that share a naming scheme.
    SnapshotGroup,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Finding {
    pub level: Level,
    pub kind: FindingKind,
    /// Pool, dataset or snapshot pattern the finding is about.
    pub subject: String,
    /// Space involved; 0 when the finding has no size.
    pub bytes: u64,
    pub message: String,
    /// What can be done about it.
    pub hint: Option<String>,
}

/// Pools at or above this percentage are reported as full: ZFS slows down and
/// fragments heavily when little free space is left.
pub const POOL_FULL_PERCENT: u64 = 80;
/// Quotas used to this percentage are reported.
pub const QUOTA_PERCENT: u64 = 90;
/// Uncompressed datasets below this size are not worth mentioning.
const UNCOMPRESSED_MIN: u64 = 1 << 30;

/// `autosnap_2026-12-28_10:00:00_hourly` → `autosnap_#-#-#_#:#:#_hourly`: the
/// naming scheme of a snapshot, with every run of digits replaced.
pub fn name_pattern(name: &str) -> String {
    let mut out = String::new();
    let mut in_digits = false;
    for c in name.chars() {
        if c.is_ascii_digit() {
            if !in_digits {
                out.push('#');
            }
            in_digits = true;
        } else {
            out.push(c);
            in_digits = false;
        }
    }
    out
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn percent(part: u64, whole: u64) -> u64 {
    if whole == 0 {
        0
    } else {
        (part as u128 * 100 / whole as u128) as u64
    }
}

fn pool_findings(p: &Pool, roots: &[Dataset], out: &mut Vec<Finding>) {
    let mut add = |level, kind, bytes, message: String, hint: Option<String>| {
        out.push(Finding {
            level,
            kind,
            subject: p.name.clone(),
            bytes,
            message,
            hint,
        })
    };
    if p.capacity >= POOL_FULL_PERCENT {
        add(
            Level::Warning,
            FindingKind::PoolFull,
            p.free,
            format!("pool is {}% full, {} free", p.capacity, human(p.free)),
            Some(format!(
                "ZFS gets slow and fragmented above {POOL_FULL_PERCENT}%; free space or add capacity"
            )),
        );
    }
    if p.leaked > 0 {
        add(
            Level::Warning,
            FindingKind::Leaked,
            p.leaked,
            format!(
                "{} is leaked: allocated but not referenced by anything",
                human(p.leaked)
            ),
            Some("this points to a past bug or damage; it is only recovered by recreating the pool".into()),
        );
    }
    if p.checkpoint > 0 {
        add(
            Level::Info,
            FindingKind::Checkpoint,
            p.checkpoint,
            format!(
                "a pool checkpoint holds {}: nothing deleted since it was taken is freed",
                human(p.checkpoint)
            ),
            Some(format!("discard it with `zpool checkpoint -d {}`", p.name)),
        );
    }
    if p.freeing > 0 {
        add(
            Level::Info,
            FindingKind::Freeing,
            p.freeing,
            format!(
                "{} of destroyed data is still being freed in the background",
                human(p.freeing)
            ),
            Some("it becomes free space by itself; nothing to do".into()),
        );
    }
    if p.dedupratio >= 1.05 {
        add(
            Level::Info,
            FindingKind::Dedup,
            0,
            format!(
                "deduplication ratio {:.2}x: datasets show more used space than the pool has allocated",
                p.dedupratio
            ),
            p.dedup_table_size
                .filter(|t| *t > 0)
                .map(|t| format!("the deduplication table takes {}", human(t))),
        );
    } else {
        let mut on: Vec<&str> = Vec::new();
        for r in roots.iter().filter(|r| r.name == p.name) {
            r.walk(&mut |d, _| {
                if d.dedup_on() {
                    on.push(&d.name);
                }
            });
        }
        if let Some(first) = on.first() {
            add(
                Level::Info,
                FindingKind::DedupUseless,
                0,
                format!(
                    "deduplication is on for {} (first: {first}) but the pool's ratio is only {:.2}x",
                    plural(on.len(), "dataset", "datasets"),
                    p.dedupratio
                ),
                Some(
                    "it costs memory and speed on every write; `zfs set dedup=off` stops it for new data, existing \
                     data stays as it is"
                        .into(),
                ),
            );
        }
    }
    if p.dedup_table_full() {
        add(
            Level::Warning,
            FindingKind::DedupTableFull,
            0,
            format!(
                "the deduplication table has reached its limit ({}): new unique blocks are not added to it",
                human(p.dedup_table_size.unwrap_or(0))
            ),
            Some(format!(
                "raise it with `zpool set dedup_table_quota=<size> {}`, or turn deduplication off",
                p.name
            )),
        );
    }
    if let Some(saved) = p.bclonesaved.filter(|s| *s > 0) {
        add(
            Level::Info,
            FindingKind::BlockCloning,
            0,
            format!(
                "block cloning saves {}: files copied with reflinks share blocks, each counted in full in its dataset",
                human(saved)
            ),
            Some("deleting one of the copies frees only what no other copy uses".into()),
        );
    }
    if let Some(root) = roots.iter().find(|r| r.name == p.name) {
        let usable = root.props.used + root.props.available;
        if p.size > usable {
            add(
                Level::Info,
                FindingKind::PoolOverhead,
                p.size - usable,
                format!(
                    "raw size is {} but datasets can use {}: the rest is raidz parity (if any) and the pool's \
                     own reserve",
                    human(p.size),
                    human(usable)
                ),
                None,
            );
        }
    }
}

fn dataset_findings(d: &Dataset, out: &mut Vec<Finding>) {
    let p = &d.props;
    let mut add = |level, kind, bytes, message: String, hint: Option<String>| {
        out.push(Finding {
            level,
            kind,
            subject: d.name.clone(),
            bytes,
            message,
            hint,
        })
    };
    let what = if d.kind == Kind::Volume { "volume" } else { "dataset" };

    for (name, limit, used) in [("quota", p.quota, p.used), ("refquota", p.refquota, p.referenced)] {
        if limit > 0 && percent(used, limit) >= QUOTA_PERCENT {
            add(
                Level::Warning,
                FindingKind::QuotaNearlyFull,
                limit.saturating_sub(used),
                format!(
                    "{} of its {name} of {} is used ({}%)",
                    human(used),
                    human(limit),
                    percent(used, limit)
                ),
                (name == "quota" && p.usedbysnapshots > 0).then(|| {
                    format!(
                        "snapshots count towards a quota: {} of it is snapshot space",
                        human(p.usedbysnapshots)
                    )
                }),
            );
        }
    }

    if p.usedbysnapshots > 0 {
        let b = Breakdown::of(d);
        add(
            Level::Info,
            FindingKind::Snapshots,
            p.usedbysnapshots,
            format!(
                "{} hold {} ({} unique to one snapshot, {} shared by several)",
                plural(d.snapshots.len(), "snapshot", "snapshots"),
                human(p.usedbysnapshots),
                human(b.snap_unique),
                human(b.snap_shared)
            ),
            Some(format!("see `zspace snaps {}`", d.name)),
        );
    }

    let held: Vec<_> = d.snapshots.iter().filter(|s| s.props.userrefs > 0).collect();
    if !held.is_empty() {
        add(
            Level::Info,
            FindingKind::HeldSnapshots,
            held.iter().map(|s| s.props.used).sum(),
            format!(
                "{} cannot be destroyed because of holds (first: @{})",
                plural(held.len(), "snapshot", "snapshots"),
                held[0].name
            ),
            Some(format!(
                "`zfs holds {}@{}` shows the tags, `zfs release <tag> <snapshot>` removes one",
                d.name, held[0].name
            )),
        );
    }

    let cloned: Vec<_> = d.snapshots.iter().filter(|s| !s.props.clones.is_empty()).collect();
    if !cloned.is_empty() {
        let mut clones: Vec<&str> = cloned
            .iter()
            .flat_map(|s| s.props.clones.iter().map(String::as_str))
            .collect();
        clones.sort_unstable();
        clones.dedup();
        add(
            Level::Info,
            FindingKind::ClonedSnapshots,
            cloned.iter().map(|s| s.props.used).sum(),
            format!(
                "{} cannot be destroyed because {} {} cloned from {}",
                plural(cloned.len(), "snapshot", "snapshots"),
                clones.join(", "),
                if clones.len() == 1 { "is" } else { "are" },
                if cloned.len() == 1 { "it" } else { "them" }
            ),
            Some("destroy the clone, or `zfs promote` it to make this dataset the dependent one".into()),
        );
    }

    if p.usedbyrefreservation > 0 {
        add(
            Level::Info,
            FindingKind::Refreservation,
            p.usedbyrefreservation,
            format!(
                "{} is reserved for this {what} but not used by it (refreservation {}, {} of data)",
                human(p.usedbyrefreservation),
                human(p.refreservation),
                human(p.usedbydataset)
            ),
            Some(format!(
                "`zspace set {} refreservation=none` returns it to the pool; the {what} can then run out of space \
                 when the pool is full",
                d.name
            )),
        );
    }

    if p.reservation > p.used {
        add(
            Level::Info,
            FindingKind::Reservation,
            p.reservation - p.used,
            format!(
                "{} is kept free for this {what} and unavailable to others (reservation {}, {} used)",
                human(p.reservation - p.used),
                human(p.reservation),
                human(p.used)
            ),
            Some(format!("`zspace set {} reservation=none` releases it", d.name)),
        );
    }

    if p.copies > 1 && p.usedbydataset > 0 {
        add(
            Level::Info,
            FindingKind::Copies,
            p.usedbydataset - p.usedbydataset / p.copies,
            format!(
                "copies={}: every block is stored {} times, about {} of the data is extra copies",
                p.copies,
                p.copies,
                human(p.usedbydataset - p.usedbydataset / p.copies)
            ),
            None,
        );
    }

    if p.compression == "off" && p.usedbydataset >= UNCOMPRESSED_MIN {
        add(
            Level::Info,
            FindingKind::Uncompressed,
            0,
            format!("compression is off for {} of data", human(p.usedbydataset)),
            Some("new writes shrink with `zfs set compression=lz4` (or zstd); existing data stays as it is".into()),
        );
    }
}

/// Snapshots that follow the same naming scheme, summed over a whole tree.
fn group_findings(root: &Dataset, out: &mut Vec<Finding>) {
    #[derive(Default)]
    struct Group {
        count: usize,
        datasets: usize,
        unique: u64,
    }
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    root.walk(&mut |d, _| {
        let mut seen: Vec<String> = Vec::new();
        for s in &d.snapshots {
            let pattern = name_pattern(&s.name);
            let g = groups.entry(pattern.clone()).or_default();
            g.count += 1;
            g.unique += s.props.used;
            if !seen.contains(&pattern) {
                g.datasets += 1;
                seen.push(pattern);
            }
        }
    });
    for (pattern, g) in groups {
        // A scheme is something with a counter or date in it, used more than once.
        if !pattern.contains('#') || g.count < 2 {
            continue;
        }
        out.push(Finding {
            level: Level::Info,
            kind: FindingKind::SnapshotGroup,
            subject: format!("{}: @{pattern}", root.name),
            bytes: g.unique,
            message: format!(
                "{} named like this in {}; {} is unique to single snapshots, more is shared between them",
                plural(g.count, "snapshot", "snapshots"),
                plural(g.datasets, "dataset", "datasets"),
                human(g.unique)
            ),
            hint: None,
        });
    }
}

/// Everything worth knowing about where space is, warnings first, then largest first.
///
/// Pass only the pools that belong to `roots`; pool-level findings are made for each.
pub fn findings(pools: &[Pool], roots: &[Dataset]) -> Vec<Finding> {
    let mut out = Vec::new();
    for p in pools {
        pool_findings(p, roots, &mut out);
    }
    for r in roots {
        r.walk(&mut |d, _| dataset_findings(d, &mut out));
        group_findings(r, &mut out);
    }
    out.sort_by(|a, b| {
        a.level
            .cmp(&b.level)
            .then_with(|| b.bytes.cmp(&a.bytes))
            .then_with(|| a.subject.cmp(&b.subject))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LIST_PROPS, build_tree};
    use crate::parse::{POOL_PROPS, list_tsv, pools_tsv};

    const G: u64 = 1 << 30;

    fn pond() -> (Vec<Pool>, Vec<Dataset>) {
        let roots = build_tree(list_tsv(include_str!("../tests/fixtures/findings_list.tsv"), LIST_PROPS).unwrap());
        // 600G raw, 85% full, a 5G checkpoint, 2G still being freed.
        let line = format!(
            "pond\t{}\t{}\t{}\t12\t85\tONLINE\t{}\t{}\t0\t1.00\t0\tauto\t0\t0\n",
            600 * G,
            510 * G,
            90 * G,
            5 * G,
            2 * G
        );
        (pools_tsv(&line, POOL_PROPS).unwrap(), roots)
    }

    fn one<'a>(all: &'a [Finding], kind: FindingKind, subject: &str) -> &'a Finding {
        let hits: Vec<_> = all.iter().filter(|f| f.kind == kind && f.subject == subject).collect();
        assert_eq!(hits.len(), 1, "{kind:?} for {subject}: {hits:?}");
        hits[0]
    }

    #[test]
    fn fixture_obeys_the_space_model() {
        for r in &pond().1 {
            r.walk(&mut |d, _| assert_eq!(Breakdown::of(d).total(), d.props.used, "{}", d.name));
        }
    }

    #[test]
    fn reservations_that_take_space_without_data() {
        let (pools, roots) = pond();
        let all = findings(&pools, &roots);
        let vm = one(&all, FindingKind::Refreservation, "pond/vm");
        assert_eq!(vm.bytes, 83 * G);
        assert!(vm.message.contains("volume") && vm.hint.as_ref().unwrap().contains("refreservation=none"));
        let db = one(&all, FindingKind::Reservation, "pond/db");
        assert_eq!(db.bytes, 40 * G);
    }

    #[test]
    fn snapshots_blocked_by_holds_and_clones() {
        let (pools, roots) = pond();
        let all = findings(&pools, &roots);
        let held = one(&all, FindingKind::HeldSnapshots, "pond/home");
        assert_eq!(held.bytes, G);
        assert!(held.message.contains("1 snapshot cannot"), "{}", held.message);
        let cloned = one(&all, FindingKind::ClonedSnapshots, "pond/home");
        assert_eq!(cloned.bytes, 2 * G);
        assert!(
            cloned.message.contains("pond/restore is cloned from it"),
            "{}",
            cloned.message
        );
        let snaps = one(&all, FindingKind::Snapshots, "pond/home");
        assert_eq!(snaps.bytes, 12 * G);
        assert!(snaps.message.contains("7.00G unique") && snaps.message.contains("5.00G shared"));
    }

    #[test]
    fn pool_level_space() {
        let (pools, roots) = pond();
        let all = findings(&pools, &roots);
        assert_eq!(one(&all, FindingKind::Checkpoint, "pond").bytes, 5 * G);
        assert_eq!(one(&all, FindingKind::Freeing, "pond").bytes, 2 * G);
        // 197G used + 300G available = 497G usable of 600G raw.
        assert_eq!(one(&all, FindingKind::PoolOverhead, "pond").bytes, 103 * G);
        assert_eq!(one(&all, FindingKind::PoolFull, "pond").level, Level::Warning);
        assert!(
            !all.iter()
                .any(|f| matches!(f.kind, FindingKind::Leaked | FindingKind::Dedup))
        );
    }

    #[test]
    fn dedup_and_block_cloning() {
        let (mut pools, mut roots) = pond();
        let kinds = |pools: &[Pool], roots: &[Dataset]| -> Vec<Finding> {
            let mut all = findings(pools, roots);
            all.retain(|f| {
                use FindingKind::*;
                matches!(f.kind, Dedup | DedupUseless | DedupTableFull | BlockCloning)
            });
            all
        };
        assert!(kinds(&pools, &roots).is_empty());

        let db = roots[0].children.iter_mut().find(|d| d.name == "pond/db").unwrap();
        db.props.dedup = "sha256,verify".into();
        let all = kinds(&pools, &roots);
        let f = one(&all, FindingKind::DedupUseless, "pond");
        assert!(f.message.contains("1 dataset (first: pond/db)") && f.message.contains("1.00x"));

        pools[0].dedupratio = 1.5;
        pools[0].dedup_table_size = Some(2 * G);
        pools[0].dedup_table_quota = Some((2 * G).to_string());
        pools[0].bclonesaved = Some(7 * G);
        let all = kinds(&pools, &roots);
        assert_eq!(all.len(), 3, "{all:?}");
        assert_eq!(one(&all, FindingKind::DedupTableFull, "pond").level, Level::Warning);
        assert!(
            one(&all, FindingKind::Dedup, "pond")
                .hint
                .as_ref()
                .unwrap()
                .contains("2.00G")
        );
        assert!(one(&all, FindingKind::BlockCloning, "pond").message.contains("7.00G"));
    }

    #[test]
    fn quota_copies_compression_and_groups() {
        let (pools, roots) = pond();
        let all = findings(&pools, &roots);
        let quota = one(&all, FindingKind::QuotaNearlyFull, "pond/home");
        assert_eq!((quota.level, quota.bytes), (Level::Warning, 3 * G));
        assert!(quota.message.contains("93%") && quota.hint.as_ref().unwrap().contains("12.0G"));
        assert_eq!(one(&all, FindingKind::Copies, "pond/db").bytes, 5 * G);
        one(&all, FindingKind::Uncompressed, "pond/db");
        let group = one(&all, FindingKind::SnapshotGroup, "pond: @autosnap_#-#-#_daily");
        assert_eq!(group.bytes, 6 * G);
        assert!(group.message.starts_with("3 snapshots named like this in 1 dataset"));
        assert!(!all.iter().any(|f| f.subject.contains("before-upgrade")));
    }

    #[test]
    fn warnings_first_then_largest() {
        let (pools, roots) = pond();
        let all = findings(&pools, &roots);
        let first_info = all.iter().position(|f| f.level == Level::Info).unwrap();
        assert!(all[..first_info].iter().all(|f| f.level == Level::Warning));
        assert_eq!(first_info, 2);
        let info = &all[first_info..];
        assert!(info.windows(2).all(|w| w[0].bytes >= w[1].bytes));
        assert_eq!(info[0].kind, FindingKind::PoolOverhead);
    }

    #[test]
    fn a_plain_pool_has_nothing_to_report_but_its_snapshots() {
        let roots = build_tree(list_tsv(include_str!("../tests/fixtures/synthetic_list.tsv"), LIST_PROPS).unwrap());
        let kinds: Vec<_> = findings(&[], &roots).iter().map(|f| f.kind).collect();
        assert_eq!(
            kinds,
            [
                FindingKind::Refreservation,
                FindingKind::Snapshots,
                FindingKind::SnapshotGroup
            ]
        );
    }

    #[test]
    fn patterns() {
        assert_eq!(
            name_pattern("autosnap_2026-12-28_10:00:00_hourly"),
            "autosnap_#-#-#_#:#:#_hourly"
        );
        assert_eq!(name_pattern("before-upgrade"), "before-upgrade");
        assert_eq!(name_pattern("s12"), "s#");
    }
}
