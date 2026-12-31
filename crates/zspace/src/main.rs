mod print;

use std::io::{BufRead, IsTerminal, Write};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use zspace_core::{Danger, LimitProp, Op, OwnerKind, SnapSpec, SortKey, ZfsSource, findings, model, names};

/// Explore and manage ZFS space usage: datasets, snapshots, reservations.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Remote host (`[user@]host`, via ssh). Repeat for several hosts. Default: local.
    #[arg(short = 'H', long = "host", global = true)]
    hosts: Vec<String>,
    /// Run changing commands through `sudo -n`.
    #[arg(long, global = true)]
    sudo: bool,
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,
    /// Exact byte values instead of human-readable sizes.
    #[arg(short = 'p', long, global = true)]
    parsable: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum Sort {
    Name,
    Used,
    Snap,
    Data,
}

impl From<Sort> for SortKey {
    fn from(s: Sort) -> SortKey {
        match s {
            Sort::Name => SortKey::Name,
            Sort::Used => SortKey::Used,
            Sort::Snap => SortKey::Snapshots,
            Sort::Data => SortKey::Real,
        }
    }
}

#[derive(clap::Args)]
struct Confirm {
    /// Show what would happen, change nothing.
    #[arg(short = 'n', long)]
    dry_run: bool,
    /// Do not ask for confirmation.
    #[arg(short, long)]
    yes: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pools with size, allocation, deduplication ratio and health.
    Pools,
    /// Dataset tree with a breakdown of where space goes.
    Tree {
        /// Start at this dataset (default: all pools).
        dataset: Option<String>,
        /// Maximum depth below the start.
        #[arg(short, long)]
        depth: Option<usize>,
        #[arg(short, long, value_enum, default_value = "used")]
        sort: Sort,
    },
    /// Compression, deduplication and copies: the settings and what they achieve.
    /// Deduplication ratio and block cloning exist only for a whole pool.
    Ratios {
        /// Start at this dataset (default: all pools).
        dataset: Option<String>,
        /// Maximum depth below the start.
        #[arg(short, long)]
        depth: Option<usize>,
        #[arg(short, long, value_enum, default_value = "used")]
        sort: Sort,
    },
    /// Snapshots of one dataset with unique and written space.
    Snaps {
        dataset: String,
        #[arg(short, long, value_enum, default_value = "age")]
        sort: print::SnapSort,
    },
    /// Where did the space go? Snapshots, reservations, holds, clones, pool overhead and
    /// more, warnings first, then largest first.
    Why {
        /// Look only at this dataset and its descendants (default: everything).
        dataset: Option<String>,
        /// Show every finding instead of the 30 largest.
        #[arg(short, long)]
        all: bool,
    },
    /// Space used per user of one filesystem (usually needs root or --sudo).
    Users {
        dataset: String,
        /// Per group instead of per user.
        #[arg(short, long, conflicts_with = "projects")]
        groups: bool,
        /// Per project instead of per user.
        #[arg(short = 'P', long)]
        projects: bool,
    },
    /// Exact space freed by destroying snapshots: `fs@a,b,c` or `fs@first%last`.
    Reclaim { spec: String },
    /// Create or destroy snapshots.
    #[command(subcommand)]
    Snap(SnapCmd),
    /// Destroy a dataset (not a pool's root).
    Destroy {
        dataset: String,
        /// Also destroy all descendants.
        #[arg(short, long)]
        recursive: bool,
        /// Required together with --yes for a recursive destroy.
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        confirm: Confirm,
    },
    /// Set quota, refquota, reservation or refreservation (`none` clears).
    Set {
        dataset: String,
        /// `prop=value`, e.g. `quota=100G refreservation=none`
        #[arg(required = true)]
        assignments: Vec<String>,
        #[command(flatten)]
        confirm: Confirm,
    },
    /// Interactive terminal UI.
    #[cfg(feature = "tui")]
    Tui,
    /// Desktop GUI.
    #[cfg(feature = "gui")]
    Gui {
        /// Dataset to open first.
        dataset: Option<String>,
    },
}

#[derive(Subcommand)]
enum SnapCmd {
    /// `zspace snap create tank/home@before-upgrade`
    Create {
        snapshot: String,
        /// Snapshot all descendants too.
        #[arg(short, long)]
        recursive: bool,
        #[command(flatten)]
        confirm: Confirm,
    },
    /// `zspace snap destroy tank/home@a,b` or `tank/home@a%b`
    Destroy {
        spec: String,
        /// Destroy the same-named snapshots of descendants too.
        #[arg(short, long)]
        recursive: bool,
        #[command(flatten)]
        confirm: Confirm,
    },
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        eprintln!("zspace: {e:#}");
        std::process::exit(1);
    }
}

/// A connected host. When it goes out of scope, also through an error, the
/// warnings its source collected (version mismatch, fallbacks) go to stderr.
struct Host(Arc<ZfsSource>);

impl std::ops::Deref for Host {
    type Target = ZfsSource;
    fn deref(&self) -> &ZfsSource {
        &self.0
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        for w in self.0.take_warnings() {
            eprintln!("zspace: warning: {w}");
        }
    }
}

fn connect(cli: &Cli) -> Result<Vec<Host>> {
    if cli.hosts.is_empty() {
        return Ok(vec![Host(Arc::new(ZfsSource::connect(None, cli.sudo)?))]);
    }
    cli.hosts
        .iter()
        .map(|h| Ok(Host(Arc::new(ZfsSource::connect(Some(h), cli.sudo)?))))
        .collect()
}

fn sources(hosts: &[Host]) -> Vec<Arc<ZfsSource>> {
    hosts.iter().map(|h| h.0.clone()).collect()
}

fn single(cli: &Cli) -> Result<Host> {
    let mut v = connect(cli)?;
    if v.len() > 1 {
        bail!("changes can only be made on one host at a time");
    }
    Ok(v.remove(0))
}

fn split_snapshot(s: &str) -> Result<(&str, &str)> {
    s.split_once('@')
        .with_context(|| format!("{s:?} is not a snapshot (expected dataset@name)"))
}

fn run(cli: Cli) -> Result<()> {
    let fmt = print::Fmt {
        parsable: cli.parsable,
        color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
    };
    match &cli.cmd {
        Cmd::Pools => {
            for src in connect(&cli)? {
                let pools = src.pools()?;
                if cli.json {
                    print::json(&serde_json::json!({ "host": src.host(), "pools": pools }))?;
                } else {
                    print::host_header(&cli.hosts, &src);
                    print::pools(&pools, fmt);
                }
            }
        }
        Cmd::Tree { dataset, depth, sort } => {
            for src in connect(&cli)? {
                let roots = src.tree(dataset.as_deref())?;
                if cli.json {
                    print::json(&serde_json::json!({ "host": src.host(), "datasets": roots }))?;
                } else {
                    print::host_header(&cli.hosts, &src);
                    print::tree(&roots, *depth, (*sort).into(), fmt);
                }
            }
        }
        Cmd::Ratios { dataset, depth, sort } => {
            for src in connect(&cli)? {
                let roots = src.tree(dataset.as_deref())?;
                let mut pools = src.pools()?;
                pools.retain(|p| {
                    roots
                        .iter()
                        .any(|r| model::pool_of(std::slice::from_ref(p), &r.name).is_some())
                });
                if cli.json {
                    print::json(&print::ratios_json(&src.host(), &pools, &roots, *depth))?;
                } else {
                    print::host_header(&cli.hosts, &src);
                    print::ratios(&pools, &roots, *depth, (*sort).into(), fmt);
                }
            }
        }
        Cmd::Snaps { dataset, sort } => {
            for src in connect(&cli)? {
                let roots = src.tree(Some(dataset))?;
                let ds = model::find(&roots, dataset).context("dataset not found")?;
                if cli.json {
                    print::json(
                        &serde_json::json!({ "host": src.host(), "dataset": ds.name, "snapshots": ds.snapshots }),
                    )?;
                } else {
                    // Only ask for the tags when there are holds at all.
                    let held: Vec<String> = ds
                        .snapshots
                        .iter()
                        .filter(|s| s.props.userrefs > 0)
                        .map(|s| s.name.clone())
                        .collect();
                    let holds = src.holds(dataset, &held).unwrap_or_default();
                    print::host_header(&cli.hosts, &src);
                    print::snaps(ds, &holds, *sort, fmt);
                }
            }
        }
        Cmd::Why { dataset, all } => {
            for src in connect(&cli)? {
                let roots = src.tree(dataset.as_deref())?;
                // Pool-level findings only for pools whose root dataset is being looked at.
                let mut pools = src.pools()?;
                pools.retain(|p| roots.iter().any(|r| r.name == p.name));
                let found = findings(&pools, &roots);
                if cli.json {
                    print::json(&serde_json::json!({ "host": src.host(), "findings": found }))?;
                } else {
                    print::host_header(&cli.hosts, &src);
                    print::findings(&found, if *all { usize::MAX } else { 30 }, fmt);
                }
            }
        }
        Cmd::Users {
            dataset,
            groups,
            projects,
        } => {
            let by = match (groups, projects) {
                (true, _) => OwnerKind::Group,
                (_, true) => OwnerKind::Project,
                _ => OwnerKind::User,
            };
            for src in connect(&cli)? {
                let owners = src.owners(dataset, by)?;
                if cli.json {
                    print::json(&serde_json::json!({ "host": src.host(), "dataset": dataset, "owners": owners }))?;
                } else {
                    print::host_header(&cli.hosts, &src);
                    print::owners(&owners, fmt);
                }
            }
        }
        Cmd::Reclaim { spec } => {
            let (ds, snaps) = split_snapshot(spec)?;
            let snaps = SnapSpec::parse(snaps)?;
            for src in connect(&cli)? {
                let bytes = src.reclaim(ds, &snaps)?;
                if cli.json {
                    print::json(
                        &serde_json::json!({ "host": src.host(), "target": snaps.target(ds), "reclaim": bytes }),
                    )?;
                } else {
                    print::host_header(&cli.hosts, &src);
                    println!("{}\t{}", fmt.size(bytes), snaps.target(ds));
                }
            }
        }
        Cmd::Snap(SnapCmd::Create {
            snapshot,
            recursive,
            confirm,
        }) => {
            let (ds, name) = split_snapshot(snapshot)?;
            let op = Op::SnapCreate {
                dataset: ds.into(),
                name: name.into(),
                recursive: *recursive,
            };
            change(&*single(&cli)?, &[op], confirm, false, fmt)?;
        }
        Cmd::Snap(SnapCmd::Destroy {
            spec,
            recursive,
            confirm,
        }) => {
            let (ds, snaps) = split_snapshot(spec)?;
            let op = Op::SnapDestroy {
                dataset: ds.into(),
                snaps: SnapSpec::parse(snaps)?,
                recursive: *recursive,
            };
            change(&*single(&cli)?, &[op], confirm, false, fmt)?;
        }
        Cmd::Destroy {
            dataset,
            recursive,
            force,
            confirm,
        } => {
            if *recursive && confirm.yes && !*force {
                bail!("a recursive destroy with --yes also needs --force");
            }
            let op = Op::DatasetDestroy {
                dataset: dataset.clone(),
                recursive: *recursive,
            };
            change(&*single(&cli)?, &[op], confirm, *force, fmt)?;
        }
        Cmd::Set {
            dataset,
            assignments,
            confirm,
        } => {
            let ops = assignments
                .iter()
                .map(|a| {
                    let (k, v) = a
                        .split_once('=')
                        .with_context(|| format!("{a:?}: expected prop=value"))?;
                    let prop = LimitProp::parse(k).with_context(|| {
                        format!("{k:?}: only quota, refquota, reservation, refreservation can be set")
                    })?;
                    Ok(Op::SetProp {
                        dataset: dataset.clone(),
                        prop,
                        value: v.into(),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            change(&*single(&cli)?, &ops, confirm, false, fmt)?;
        }
        #[cfg(feature = "tui")]
        Cmd::Tui => zspace_tui::run(sources(&connect(&cli)?))?,
        #[cfg(feature = "gui")]
        Cmd::Gui { dataset } => {
            zspace_gui::run(sources(&connect(&cli)?), cli.sudo, dataset.clone()).map_err(|e| anyhow::anyhow!("{e}"))?
        }
    }
    Ok(())
}

/// Preview every op, ask once, then apply them in order.
fn change(src: &ZfsSource, ops: &[Op], confirm: &Confirm, force: bool, fmt: print::Fmt) -> Result<()> {
    for op in ops {
        names::validate_dataset(op.dataset())?;
    }
    let mut danger = Danger::Normal;
    let mut blocked = false;
    for op in ops {
        let p = op.preview(src)?;
        print::preview(&src.host(), &p, fmt);
        danger = danger.max(op.danger());
        blocked |= !p.blockers.is_empty();
    }
    if blocked && !confirm.dry_run {
        bail!("zfs would refuse this (see \"blocked\" above); nothing changed");
    }
    if confirm.dry_run {
        println!("dry run: nothing changed");
        return Ok(());
    }
    let skip_prompt = confirm.yes && (danger == Danger::Normal || force);
    if !skip_prompt {
        let ok = if danger == Danger::High {
            let name = ops[0].dataset();
            ask(&format!("Type the dataset name ({name}) to confirm: "))? == name
        } else {
            matches!(ask("Proceed? [y/N] ")?.as_str(), "y" | "Y" | "yes")
        };
        if !ok {
            bail!("aborted, nothing changed");
        }
    }
    for op in ops {
        op.apply(src).with_context(|| op.summary())?;
        println!("done: {}", op.summary());
    }
    Ok(())
}

fn ask(prompt: &str) -> Result<String> {
    if !std::io::stdin().is_terminal() {
        bail!("confirmation needed but stdin is not a terminal (use --yes)");
    }
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}
