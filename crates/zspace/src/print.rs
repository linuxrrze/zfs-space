//! Plain-text output for the CLI.

use zspace_core::analysis::{age, bar_cells, compression_saved, human, now, sharing_notes};
use zspace_core::{Breakdown, Category, Dataset, Finding, Hold, Kind, Level, Owner, Pool, Preview, SortKey, ZfsSource};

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
        "{:<16} {:>8} {:>8} {:>8} {:>5} {:>4} {:>6}  HEALTH",
        "POOL", "SIZE", "ALLOC", "FREE", "FRAG", "CAP", "DEDUP"
    );
    for p in pools {
        let frag = p.fragmentation.map(|x| format!("{x}%")).unwrap_or("-".into());
        println!(
            "{:<16} {:>8} {:>8} {:>8} {:>5} {:>3}% {:>5.2}x  {}",
            p.name,
            f.size(p.size),
            f.size(p.allocated),
            f.size(p.free),
            frag,
            p.capacity,
            p.dedupratio,
            p.health
        );
        let mut notes = Vec::new();
        if p.checkpoint > 0 {
            notes.push(format!("checkpoint holds {}", f.size(p.checkpoint)));
        }
        if p.freeing > 0 {
            notes.push(format!("{} still being freed", f.size(p.freeing)));
        }
        if p.leaked > 0 {
            notes.push(format!("{} leaked", f.size(p.leaked)));
        }
        notes.extend(sharing_notes(p, |b| f.size(b)));
        if !notes.is_empty() {
            println!("  └ {}", notes.join(", "));
        }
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
            match &d.props.origin {
                Some(origin) => format!("{}  clone of {origin}", d.snapshots.len()),
                None => d.snapshots.len().to_string(),
            }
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

fn or_dash(s: &str) -> &str {
    if s.is_empty() { "-" } else { s }
}

/// A ratio, or `-` when the host did not report it.
fn ratio(r: f64) -> String {
    if r > 0.0 { format!("{r:.2}x") } else { "-".into() }
}

pub fn ratios(pools: &[Pool], roots: &[Dataset], max_depth: Option<usize>, sort: SortKey, f: Fmt) {
    for p in pools {
        let mut line = vec![format!("pool {}: dedup ratio {:.2}x", p.name, p.dedupratio)];
        line.extend(sharing_notes(p, |b| f.size(b)));
        println!("{}", line.join(", "));
    }
    println!(
        "\n{:<44} {:>8} {:>8} {:>8} {:>7} {:>7}  {:<11} {:<13} COPIES",
        "NAME", "USED", "LOGICAL", "SAVED", "RATIO", "OWN", "COMPRESSION", "DEDUP"
    );
    fn go(d: &Dataset, depth: usize, max: Option<usize>, sort: SortKey, f: Fmt) {
        let p = &d.props;
        println!(
            "{:<44} {:>8} {:>8} {:>8} {:>7} {:>7}  {:<11} {:<13} {}",
            format!(
                "{}{}{}",
                "  ".repeat(depth),
                if depth == 0 { &d.name } else { d.short_name() },
                if d.kind == Kind::Volume { " [vol]" } else { "" }
            ),
            f.size(p.used),
            f.size(p.logicalused),
            f.size(compression_saved(p)),
            ratio(p.compressratio),
            ratio(p.refcompressratio),
            or_dash(&p.compression),
            or_dash(&p.dedup),
            p.copies.max(1)
        );
        if max.is_some_and(|m| depth >= m) {
            return;
        }
        let mut kids: Vec<&Dataset> = d.children.iter().collect();
        sort.sort(&mut kids);
        for c in kids {
            go(c, depth + 1, max, sort, f);
        }
    }
    let mut roots: Vec<&Dataset> = roots.iter().collect();
    sort.sort(&mut roots);
    for r in roots {
        go(r, 0, max_depth, sort, f);
    }
    println!(
        "\nRATIO and SAVED (about) are compression only and include snapshots and descendants; OWN is the dataset's\n\
         current data alone. DEDUP is the setting; ZFS measures its effect only for the whole pool."
    );
}

pub fn ratios_json(host: &str, pools: &[Pool], roots: &[Dataset], max_depth: Option<usize>) -> serde_json::Value {
    let mut rows = Vec::new();
    for r in roots {
        r.walk(&mut |d, depth| {
            if max_depth.is_some_and(|m| depth > m) {
                return;
            }
            let p = &d.props;
            rows.push(serde_json::json!({
                "name": d.name,
                "used": p.used,
                "logicalused": p.logicalused,
                "compression_saved": compression_saved(p),
                "compressratio": p.compressratio,
                "refcompressratio": p.refcompressratio,
                "compression": p.compression,
                "dedup": p.dedup,
                "copies": p.copies,
            }));
        });
    }
    serde_json::json!({ "host": host, "pools": pools, "datasets": rows })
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

pub fn snaps(d: &Dataset, holds: &[Hold], sort: SnapSort, f: Fmt) {
    let b = Breakdown::of(d);
    println!(
        "{}: {} in snapshots ({} unique to one snapshot, {} shared by several)",
        d.name,
        f.size(b.snapshots()),
        f.size(b.snap_unique),
        f.size(b.snap_shared)
    );
    println!(
        "{:<48} {:>6} {:>8} {:>8} {:>8}  BLOCKED BY",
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
        let full = format!("{}@{}", d.name, s.name);
        let mut blocked = Vec::new();
        if s.props.userrefs > 0 {
            let tags: Vec<&str> = holds
                .iter()
                .filter(|h| h.snapshot == full)
                .map(|h| h.tag.as_str())
                .collect();
            blocked.push(if tags.is_empty() {
                format!("{} hold(s)", s.props.userrefs)
            } else {
                format!("hold {}", tags.join(","))
            });
        }
        if !s.props.clones.is_empty() {
            blocked.push(format!("clone {}", s.props.clones.join(",")));
        }
        let line = format!(
            "{:<48} {:>6} {:>8} {:>8} {:>8}  {}",
            format!("@{}", s.name),
            age(s.props.creation, t),
            f.size(s.props.used),
            f.size(s.props.written),
            f.size(s.props.referenced),
            blocked.join("; ")
        );
        println!("{}", line.trim_end());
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
    for b in &p.blockers {
        println!("  blocked: {b}");
    }
}

/// The `why` report: one line per finding, with what can be done below it.
pub fn findings(all: &[Finding], limit: usize, f: Fmt) {
    if all.is_empty() {
        println!("Nothing unusual: all space is plain data.");
        return;
    }
    println!("{:>8}  {:<36} WHAT", "SIZE", "WHERE");
    for x in all.iter().take(limit) {
        let size = if x.bytes == 0 { "-".to_string() } else { f.size(x.bytes) };
        let mark = if x.level == Level::Warning { "! " } else { "" };
        println!("{size:>8}  {:<36} {mark}{}", x.subject, x.message);
        if let Some(h) = &x.hint {
            println!("{:>8}  {:<36}   → {h}", "", "");
        }
    }
    if all.len() > limit {
        println!("\n{} more, smaller ones: use --all", all.len() - limit);
    }
}

pub fn owners(owners: &[Owner], f: Fmt) {
    println!("{:<14} {:<24} {:>8} {:>8}", "TYPE", "NAME", "USED", "QUOTA");
    for o in owners {
        println!(
            "{:<14} {:<24} {:>8} {:>8}",
            o.kind,
            o.name,
            f.size(o.used),
            f.limit(o.quota)
        );
    }
}
