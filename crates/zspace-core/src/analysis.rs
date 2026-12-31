//! Where a dataset's space goes, and helpers shared by all frontends.

use serde::Serialize;

use crate::model::{Dataset, Pool, Props};

/// The parts `used` is made of. Same order and colours in CLI, TUI and GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum Category {
    /// Live data of the dataset itself (`usedbydataset`).
    Real,
    /// Blocks held by exactly one snapshot: freed by deleting that snapshot.
    SnapUnique,
    /// Blocks held by several snapshots: freed only when all of them are gone.
    SnapShared,
    /// Space used by descendant datasets (`usedbychildren`).
    Children,
    /// Unused part of a refreservation (`usedbyrefreservation`).
    Reserved,
}

impl Category {
    pub const ALL: [Category; 5] = [
        Category::Real,
        Category::SnapUnique,
        Category::SnapShared,
        Category::Children,
        Category::Reserved,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::Real => "data",
            Category::SnapUnique => "snap unique",
            Category::SnapShared => "snap shared",
            Category::Children => "children",
            Category::Reserved => "refreserv",
        }
    }

    pub fn rgb(self) -> (u8, u8, u8) {
        match self {
            Category::Real => (59, 130, 246),
            Category::SnapUnique => (245, 158, 11),
            Category::SnapShared => (220, 38, 38),
            Category::Children => (148, 163, 184),
            Category::Reserved => (168, 85, 247),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Breakdown {
    pub real: u64,
    pub snap_unique: u64,
    pub snap_shared: u64,
    pub children: u64,
    pub reserved: u64,
}

impl Breakdown {
    pub fn of(d: &Dataset) -> Breakdown {
        let p = &d.props;
        let unique: u64 = d.snapshots.iter().map(|s| s.props.used).sum();
        let unique = unique.min(p.usedbysnapshots);
        Breakdown {
            real: p.usedbydataset,
            snap_unique: unique,
            snap_shared: p.usedbysnapshots - unique,
            children: p.usedbychildren,
            reserved: p.usedbyrefreservation,
        }
    }

    pub fn get(&self, c: Category) -> u64 {
        match c {
            Category::Real => self.real,
            Category::SnapUnique => self.snap_unique,
            Category::SnapShared => self.snap_shared,
            Category::Children => self.children,
            Category::Reserved => self.reserved,
        }
    }

    pub fn snapshots(&self) -> u64 {
        self.snap_unique + self.snap_shared
    }

    pub fn total(&self) -> u64 {
        Category::ALL.iter().map(|c| self.get(*c)).sum()
    }

    /// Sum over a dataset and all descendants, without the `children` part
    /// (that would count descendants twice).
    pub fn recursive(d: &Dataset) -> Breakdown {
        let mut acc = Breakdown::default();
        d.walk(&mut |x, _| {
            let b = Breakdown::of(x);
            acc.real += b.real;
            acc.snap_unique += b.snap_unique;
            acc.snap_shared += b.snap_shared;
            acc.reserved += b.reserved;
        });
        acc
    }
}

/// About how much more space the data would take without compression. Covers what
/// `compressratio` covers: the dataset with its snapshots and descendants.
pub fn compression_saved(p: &Props) -> u64 {
    if p.compressratio > 1.0 {
        (p.logicalused as f64 * (1.0 - 1.0 / p.compressratio)) as u64
    } else {
        0
    }
}

/// Compression of a dataset: the setting and what it achieves.
pub fn compression_text(p: &Props) -> String {
    let setting = if p.compression.is_empty() { "?" } else { &p.compression };
    let mut s = format!("compression {setting}   ratio {:.2}x", p.compressratio);
    if p.refcompressratio > 0.0 {
        s.push_str(&format!(" (own data {:.2}x)", p.refcompressratio));
    }
    let saved = compression_saved(p);
    if saved > 0 {
        s.push_str(&format!("   saves about {}", human(saved)));
    }
    s
}

/// Deduplication of a dataset: its setting, and the ratio, which only the pool has.
pub fn dedup_text(p: &Props, pool: Option<&Pool>) -> String {
    let setting = if p.dedup.is_empty() { "?" } else { &p.dedup };
    let ratio = pool.map_or(String::new(), |x| format!("   whole pool {:.2}x", x.dedupratio));
    format!("dedup {setting}{ratio}   copies {}", p.copies.max(1))
}

/// What a pool has to say about deduplication and block cloning beyond the ratio;
/// empty when neither is in use.
pub fn sharing_notes(p: &Pool, size: impl Fn(u64) -> String) -> Vec<String> {
    let mut notes = Vec::new();
    let limit = match p.dedup_table_quota.as_deref() {
        Some(q @ ("auto" | "none")) => format!(", limit {q}"),
        Some(q) => format!(", limit {}", q.parse().map(&size).unwrap_or_else(|_| q.into())),
        None => String::new(),
    };
    if let Some(table) = p.dedup_table_size.filter(|t| *t > 0) {
        notes.push(format!("dedup table {}{limit}", size(table)));
    }
    if let Some(saved) = p.bclonesaved.filter(|s| *s > 0) {
        notes.push(format!(
            "block cloning saves {} ({} stored)",
            size(saved),
            size(p.bcloneused.unwrap_or(0))
        ));
    }
    notes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    Name,
    #[default]
    Used,
    Snapshots,
    Real,
}

impl SortKey {
    pub fn next(self) -> SortKey {
        match self {
            SortKey::Name => SortKey::Used,
            SortKey::Used => SortKey::Snapshots,
            SortKey::Snapshots => SortKey::Real,
            SortKey::Real => SortKey::Name,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Used => "used",
            SortKey::Snapshots => "snapshots",
            SortKey::Real => "data",
        }
    }

    /// Sort largest first (names ascending).
    pub fn sort(self, list: &mut [&Dataset]) {
        match self {
            SortKey::Name => list.sort_by(|a, b| a.name.cmp(&b.name)),
            SortKey::Used => list.sort_by_key(|d| std::cmp::Reverse(d.props.used)),
            SortKey::Snapshots => list.sort_by_key(|d| std::cmp::Reverse(d.props.usedbysnapshots)),
            SortKey::Real => list.sort_by_key(|d| std::cmp::Reverse(d.props.usedbydataset)),
        }
    }
}

/// Bytes with binary suffix the way `zfs list` prints them: `512`, `1.50K`, `23.2G`.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["", "K", "M", "G", "T", "P", "E"];
    if bytes < 1024 {
        return bytes.to_string();
    }
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    let s = if v < 10.0 {
        format!("{v:.2}")
    } else if v < 100.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.0}")
    };
    format!("{s}{}", UNITS[i])
}

/// `42s` or `3m05s`: how long something has been running.
pub fn elapsed(d: std::time::Duration) -> String {
    match d.as_secs() {
        s @ 0..60 => format!("{s}s"),
        s => format!("{}m{:02}s", s / 60, s % 60),
    }
}

/// Coarse age like `3d`, `5h`, `2mo`, `1y` from a unix timestamp.
pub fn age(creation: i64, now: i64) -> String {
    let s = (now - creation).max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        86400..2_592_000 => format!("{}d", s / 86400),
        2_592_000..31_536_000 => format!("{}mo", s / 2_592_000),
        _ => format!("{}y", s / 31_536_000),
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// UTC timestamp for default snapshot names: `20261228-170512`.
pub fn utc_stamp(epoch: i64) -> String {
    let days = epoch.div_euclid(86400);
    let secs = epoch.rem_euclid(86400);
    // Civil-from-days (Howard Hinnant), proleptic Gregorian calendar.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

/// Split `width` cells into per-category lengths proportional to `b`,
/// scaled against `scale` bytes (usually the largest sibling's `used`).
pub fn bar_cells(b: &Breakdown, scale: u64, width: usize) -> Vec<(Category, usize)> {
    if scale == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut acc = 0u64;
    let mut drawn = 0usize;
    for c in Category::ALL {
        acc += b.get(c);
        let end = ((acc as f64 / scale as f64) * width as f64).round() as usize;
        let end = end.min(width);
        if end > drawn {
            out.push((c, end - drawn));
            drawn = end;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::build_tree;
    use crate::parse::list_tsv;

    const G: u64 = 1 << 30;

    fn tank() -> Dataset {
        let roots = build_tree(
            list_tsv(
                include_str!("../tests/fixtures/synthetic_list.tsv"),
                crate::model::LIST_PROPS,
            )
            .unwrap(),
        );
        assert_eq!(roots.len(), 1);
        roots.into_iter().next().unwrap()
    }

    #[test]
    fn unique_and_shared_snapshot_space() {
        let t = tank();
        let home = t.find("tank/home").unwrap();
        let b = Breakdown::of(home);
        assert_eq!(b.real, 10 * G);
        assert_eq!(b.snap_unique, 2 * G);
        assert_eq!(b.snap_shared, 2 * G);
        assert_eq!(b.total(), home.props.used);
    }

    #[test]
    fn breakdown_adds_up_for_every_dataset() {
        tank().walk(&mut |d, _| assert_eq!(Breakdown::of(d).total(), d.props.used, "{}", d.name));
        let r = Breakdown::recursive(&tank());
        assert_eq!(r.real + r.snapshots() + r.reserved, tank().props.used);
    }

    #[test]
    fn unique_is_capped_at_usedbysnapshots() {
        let mut home = tank().find("tank/home").unwrap().clone();
        home.props.usedbysnapshots = G;
        let b = Breakdown::of(&home);
        assert_eq!((b.snap_unique, b.snap_shared), (G, 0));
    }

    #[test]
    fn tree_shape_and_snapshot_order() {
        let t = tank();
        let names: Vec<_> = t.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["tank/home", "tank/vol"]);
        let snaps: Vec<_> = t.children[0].snapshots.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(snaps, ["s1", "s2", "s3"]);
    }

    #[test]
    fn utc_stamps() {
        assert_eq!(utc_stamp(0), "19700101-000000");
        assert_eq!(utc_stamp(1_798_473_905), "20261228-160505");
        assert_eq!(utc_stamp(951_782_400), "20000229-000000");
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(512), "512");
        assert_eq!(human(1536), "1.50K");
        assert_eq!(human(23 * G + G / 4), "23.2G");
        assert_eq!(human(922738192384), "859G");
    }

    #[test]
    fn bar_fills_proportionally() {
        let b = Breakdown {
            real: 50,
            snap_unique: 25,
            snap_shared: 0,
            children: 25,
            reserved: 0,
        };
        assert_eq!(
            bar_cells(&b, 100, 20),
            vec![(Category::Real, 10), (Category::SnapUnique, 5), (Category::Children, 5)]
        );
        assert_eq!(bar_cells(&b, 200, 20).iter().map(|x| x.1).sum::<usize>(), 10);
    }
}
