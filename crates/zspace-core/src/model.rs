//! Pools, datasets and snapshots as a tree.

use std::collections::HashMap;

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Filesystem,
    Volume,
    Snapshot,
    Bookmark,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        match s.to_ascii_lowercase().as_str() {
            "filesystem" => Some(Kind::Filesystem),
            "volume" => Some(Kind::Volume),
            "snapshot" => Some(Kind::Snapshot),
            "bookmark" => Some(Kind::Bookmark),
            _ => None,
        }
    }
}

/// Numeric properties of one dataset or snapshot. Properties that do not
/// apply (`-`) are 0, except `volsize` which is `None` for filesystems.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Props {
    pub createtxg: u64,
    pub creation: i64,
    pub used: u64,
    pub available: u64,
    pub referenced: u64,
    pub usedbydataset: u64,
    pub usedbysnapshots: u64,
    pub usedbychildren: u64,
    pub usedbyrefreservation: u64,
    pub logicalused: u64,
    pub written: u64,
    pub compressratio: f64,
    pub quota: u64,
    pub refquota: u64,
    pub reservation: u64,
    pub refreservation: u64,
    pub volsize: Option<u64>,
    /// Snapshot this dataset was cloned from.
    pub origin: Option<String>,
    /// Datasets cloned from this snapshot; it cannot be destroyed while they exist.
    pub clones: Vec<String>,
    /// Number of holds on this snapshot; it cannot be destroyed while there are any.
    pub userrefs: u64,
    pub logicalreferenced: u64,
    /// Compression setting (`off`, `lz4`, ...); empty when unknown.
    pub compression: String,
    /// Copies kept of every block; 0 when unknown.
    pub copies: u64,
    /// Like `compressratio`, but only for the data this dataset references itself:
    /// without descendants and older snapshots. 0 when unknown.
    pub refcompressratio: f64,
    /// Deduplication setting (`off`, `on`, `sha256,verify`, ...); empty when unknown.
    /// What it achieves is only known for the whole pool: `Pool::dedupratio`.
    pub dedup: String,
}

/// Properties requested from `zfs list`, in the column order of the `-H` output.
pub const LIST_PROPS: &[&str] = &[
    "name",
    "type",
    "createtxg",
    "creation",
    "used",
    "available",
    "referenced",
    "usedbydataset",
    "usedbysnapshots",
    "usedbychildren",
    "usedbyrefreservation",
    "logicalused",
    "written",
    "compressratio",
    "quota",
    "refquota",
    "reservation",
    "refreservation",
    "volsize",
    "origin",
    "clones",
    "userrefs",
    "logicalreferenced",
    "compression",
    "copies",
    "refcompressratio",
    "dedup",
];

/// The first properties of `LIST_PROPS`: what zspace asked for before it looked at
/// clones, holds and compression. Fixtures captured back then have only these.
pub const BASE_PROPS: usize = 19;

/// One row of `zfs list`, before it is put into a tree.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub name: String,
    pub kind: Kind,
    pub props: Props,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Snapshot {
    /// Part after the `@`.
    pub name: String,
    pub props: Props,
}

impl Snapshot {
    /// Why `zfs destroy` would refuse this snapshot, if it would.
    pub fn blocked(&self) -> bool {
        self.props.userrefs > 0 || !self.props.clones.is_empty()
    }
}

/// One hold on a snapshot (`zfs holds`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hold {
    /// Full snapshot name, `dataset@snap`.
    pub snapshot: String,
    pub tag: String,
    /// Time the hold was placed, as zfs prints it.
    pub when: String,
}

/// Space charged to one user, group or project (`zfs userspace` and friends).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Owner {
    /// `POSIX User`, `POSIX Group`, ... as zfs prints it.
    pub kind: String,
    pub name: String,
    pub used: u64,
    /// 0 when there is no quota.
    pub quota: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Dataset {
    pub name: String,
    pub kind: Kind,
    pub props: Props,
    pub children: Vec<Dataset>,
    /// Oldest first (by createtxg).
    pub snapshots: Vec<Snapshot>,
}

impl Dataset {
    /// Last path component.
    pub fn short_name(&self) -> &str {
        self.name.rsplit('/').next().unwrap_or(&self.name)
    }

    /// Whether new blocks are deduplicated.
    pub fn dedup_on(&self) -> bool {
        !matches!(self.props.dedup.as_str(), "" | "off")
    }

    pub fn find(&self, name: &str) -> Option<&Dataset> {
        if self.name == name {
            return Some(self);
        }
        let prefix = format!("{}/", self.name);
        if !name.starts_with(&prefix) {
            return None;
        }
        self.children.iter().find_map(|c| c.find(name))
    }

    /// Depth-first walk, parent before children.
    pub fn walk<'a>(&'a self, f: &mut impl FnMut(&'a Dataset, usize)) {
        fn go<'a>(d: &'a Dataset, depth: usize, f: &mut impl FnMut(&'a Dataset, usize)) {
            f(d, depth);
            for c in &d.children {
                go(c, depth + 1, f);
            }
        }
        go(self, 0, f);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Pool {
    pub name: String,
    pub size: u64,
    pub allocated: u64,
    pub free: u64,
    pub fragmentation: Option<u64>,
    pub capacity: u64,
    pub health: String,
    /// Space a pool checkpoint keeps from being freed.
    pub checkpoint: u64,
    /// Space of destroyed datasets and snapshots that is still being freed in the background.
    pub freeing: u64,
    pub leaked: u64,
    /// Achieved by the deduplicated blocks of all datasets together; ZFS does not
    /// keep this per dataset.
    pub dedupratio: f64,
    /// On-disk size of the deduplication table; `None` before OpenZFS 2.3.
    pub dedup_table_size: Option<u64>,
    /// `auto`, `none` or a number of bytes; `None` before OpenZFS 2.3.
    pub dedup_table_quota: Option<String>,
    /// Space taken by cloned blocks (`cp --reflink`); `None` before OpenZFS 2.2.
    pub bcloneused: Option<u64>,
    /// Space the cloned blocks would take in addition without block cloning.
    pub bclonesaved: Option<u64>,
}

impl Pool {
    /// Whether the deduplication table has reached the size set for it.
    pub fn dedup_table_full(&self) -> bool {
        let quota = self.dedup_table_quota.as_ref().and_then(|q| q.parse::<u64>().ok());
        matches!((self.dedup_table_size, quota), (Some(size), Some(quota)) if size >= quota)
    }
}

/// The pool a dataset belongs to.
pub fn pool_of<'a>(pools: &'a [Pool], dataset: &str) -> Option<&'a Pool> {
    let name = dataset.split(['/', '@']).next()?;
    pools.iter().find(|p| p.name == name)
}

/// Find a dataset by name in a forest of roots.
pub fn find<'a>(roots: &'a [Dataset], name: &str) -> Option<&'a Dataset> {
    roots.iter().find_map(|r| r.find(name))
}

/// Turn flat `zfs list` rows into one tree per top-level dataset. Rows whose
/// parent is not in the list (e.g. `zfs list -r tank/home`) become roots.
pub fn build_tree(records: Vec<Record>) -> Vec<Dataset> {
    let mut datasets: HashMap<String, Dataset> = HashMap::new();
    let mut snaps: Vec<(String, Snapshot)> = Vec::new();
    for r in records {
        match r.kind {
            Kind::Filesystem | Kind::Volume => {
                datasets.insert(
                    r.name.clone(),
                    Dataset {
                        name: r.name,
                        kind: r.kind,
                        props: r.props,
                        children: Vec::new(),
                        snapshots: Vec::new(),
                    },
                );
            }
            Kind::Snapshot => {
                if let Some((ds, snap)) = r.name.split_once('@') {
                    snaps.push((
                        ds.to_string(),
                        Snapshot {
                            name: snap.to_string(),
                            props: r.props,
                        },
                    ));
                }
            }
            Kind::Bookmark => {}
        }
    }
    for (ds, snap) in snaps {
        if let Some(d) = datasets.get_mut(&ds) {
            d.snapshots.push(snap);
        }
    }

    // Attach deepest datasets first so every child is complete when it moves.
    let mut names: Vec<String> = datasets.keys().cloned().collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.matches('/').count()));
    for name in names {
        let Some((parent, _)) = name.rsplit_once('/') else {
            continue;
        };
        if datasets.contains_key(parent) {
            let child = datasets.remove(&name).unwrap();
            datasets.get_mut(parent).unwrap().children.push(child);
        }
    }

    let mut roots: Vec<Dataset> = datasets.into_values().collect();
    fn sort(d: &mut Dataset) {
        d.children.sort_by(|a, b| a.name.cmp(&b.name));
        d.snapshots.sort_by_key(|s| (s.props.createtxg, s.props.creation));
        d.children.iter_mut().for_each(sort);
    }
    roots.iter_mut().for_each(sort);
    roots.sort_by(|a, b| a.name.cmp(&b.name));
    roots
}
