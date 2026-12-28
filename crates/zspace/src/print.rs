//! Plain-text output for the CLI.

use zspace_core::analysis::{age, bar_cells, human, now};
use zspace_core::{Breakdown, Category, Dataset, Kind, Pool, Preview, SortKey, ZfsSource};

const BAR: usize = 24;

#[derive(Clone, Copy)]
pub struct Fmt {
    pub parsable: bool,
    pub color: bool,
}

impl Fmt {
    pub fn size(&self, b: u64) -> String {
        if self.parsable { b.to_string() } else { human(b) }
    }

    fn limit(&self, b: u64) -> String {
        if b == 0 { "-".into() } else { self.size(b) }
    }

    fn bar(&self, b: &Breakdown, scale: u64) -> String {
        let cells = bar_cells(b, scale, BAR);
        let used: usize = cells.iter().map(|c| c.1).sum();
        let mut s = String::new();
        for (cat, n) in cells {
            if self.color {
                let (r, g, bl) = cat.rgb();
                s.push_str(&format!("\x1b[38;2;{r};{g};{bl}m{}\x1b[0m", "█".repeat(n)));
            } else {
                s.push_str(&glyph(cat).to_string().repeat(n));
            }
        }
        s.push_str(&" ".repeat(BAR - used));
        s
    }

    fn legend(&self) -> String {
        Category::ALL
            .iter()
            .map(|c| {
                if self.color {
                    let (r, g, b) = c.rgb();
                    format!("\x1b[38;2;{r};{g};{b}m█\x1b[0m {}", c.label())
                } else {
                    format!("{} {}", glyph(*c), c.label())
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
    }
}

fn glyph(c: Category) -> char {
    match c {
        Category::Real => '#',
        Category::SnapUnique => 'u',
        Category::SnapShared => 's',
        Category::Children => '.',
        Category::Reserved => 'r',
    }
}

pub fn json(v: &serde_json::Value) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

pub fn host_header(hosts: &[String], src: &ZfsSource) {
    if hosts.len() > 1 {
        println!("== {} ==", src.host());
    }
}

pub fn pools(pools: &[Pool], f: Fmt) {
    println!(
        "{:<16} {:>8} {:>8} {:>8} {:>5} {:>4}  HEALTH",
        "POOL", "SIZE", "ALLOC", "FREE", "FRAG", "CAP"
    );
    for p in pools {
        let frag = p.fragmentation.map(|x| format!("{x}%")).unwrap_or("-".into());
        println!(
            "{:<16} {:>8} {:>8} {:>8} {:>5} {:>3}%  {}",
            p.name,
            f.size(p.size),
            f.size(p.allocated),
            f.size(p.free),
            frag,
            p.capacity,
            p.health
        );
    }
}

pub fn tree(roots: &[Dataset], max_depth: Option<usize>, sort: SortKey, f: Fmt) {
    println!(
        "{:<44} {:>8} {:>8} {:>8} {:>8} {:>8}  {:<w$}  SNAPS",
        "NAME",
        "USED",
        "DATA",
        "SNAP",
        "CHILD",
        "AVAIL",
        "",
        w = BAR
    );
    fn go(d: &Dataset, depth: usize, scale: u64, max: Option<usize>, sort: SortKey, f: Fmt) {
        let b = Breakdown::of(d);
        let name = format!(
            "{}{}{}",
            "  ".repeat(depth),
            if depth == 0 { &d.name } else { d.short_name() },
            if d.kind == Kind::Volume { " [vol]" } else { "" }
        );
        println!(
            "{:<44} {:>8} {:>8} {:>8} {:>8} {:>8}  {}  {}",
            name,
            f.size(d.props.used),
            f.size(b.real),
            f.size(b.snapshots()),
            f.size(b.children),
            f.size(d.props.available),
            f.bar(&b, scale),
            d.snapshots.len()
        );
        if max.is_some_and(|m| depth >= m) {
            return;
        }
        let mut kids: Vec<&Dataset> = d.children.iter().collect();
        sort.sort(&mut kids);
        for c in kids {
            go(c, depth + 1, scale, max, sort, f);
        }
    }
    let mut roots: Vec<&Dataset> = roots.iter().collect();
    sort.sort(&mut roots);
    for r in roots {
        // Every bar is relative to its root, so children show their share of the whole.
        go(r, 0, r.props.used, max_depth, sort, f);
    }
    println!("\n{}", f.legend());
}

/// Order of the `snaps` table.
#[derive(Clone, Copy, clap::ValueEnum)]
pub enum SnapSort {
    /// Oldest first.
    Age,
    /// Largest unique space first.
    Used,
    /// Most written since the previous snapshot first.
    Written,
}

pub fn snaps(d: &Dataset, sort: SnapSort, f: Fmt) {
    let b = Breakdown::of(d);
    println!(
        "{}: {} in snapshots ({} unique to one snapshot, {} shared by several)",
        d.name,
        f.size(b.snapshots()),
        f.size(b.snap_unique),
        f.size(b.snap_shared)
    );
    println!(
        "{:<48} {:>6} {:>8} {:>8} {:>8}",
        "SNAPSHOT", "AGE", "UNIQUE", "WRITTEN", "REFER"
    );
    let mut list: Vec<_> = d.snapshots.iter().collect();
    match sort {
        SnapSort::Age => {} // already oldest first
        SnapSort::Used => list.sort_by_key(|s| std::cmp::Reverse(s.props.used)),
        SnapSort::Written => list.sort_by_key(|s| std::cmp::Reverse(s.props.written)),
    }
    let t = now();
    for s in list {
        println!(
            "{:<48} {:>6} {:>8} {:>8} {:>8}",
            format!("@{}", s.name),
            age(s.props.creation, t),
            f.size(s.props.used),
            f.size(s.props.written),
            f.size(s.props.referenced)
        );
    }
    let p = &d.props;
    println!(
        "\nquota {}  refquota {}  reservation {}  refreservation {}",
        f.limit(p.quota),
        f.limit(p.refquota),
        f.limit(p.reservation),
        f.limit(p.refreservation)
    );
}

pub fn preview(host: &str, p: &Preview, f: Fmt) {
    println!("[{host}] {}", p.summary);
    println!("  command: {}", p.command);
    for d in &p.destroys {
        println!("  will destroy: {d}");
    }
    if let Some(r) = p.reclaim {
        println!("  frees: {}", f.size(r));
    }
}
