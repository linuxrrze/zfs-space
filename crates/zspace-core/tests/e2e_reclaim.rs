//! End-to-end check of the reclaim numbers against a real, throwaway pool.
//!
//! Needs OpenZFS and root (or passwordless sudo), so it is ignored by default:
//!
//! ```sh
//! cargo test -p zspace-core --test e2e_reclaim -- --ignored --nocapture
//! ```
//!
//! It creates a 512 MiB file-backed pool named `zspace-e2e-<pid>` below the
//! temp directory, and destroys it again at the end (also when it fails).

use std::path::{Path, PathBuf};
use std::process::Command;

use zspace_core::exec::LocalExec;
use zspace_core::{Breakdown, Op, SnapSpec, ZfsSource, model};

const MIB: u64 = 1024 * 1024;

fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
}

/// Run a command as root (directly, or through `sudo -n`) and return stdout.
fn root(argv: &[&str]) -> String {
    let mut cmd = if is_root() {
        let mut c = Command::new(argv[0]);
        c.args(&argv[1..]);
        c
    } else {
        let mut c = Command::new("sudo");
        c.arg("-n").args(argv);
        c
    };
    let out = cmd
        .env("LC_ALL", "C")
        .output()
        .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
    assert!(
        out.status.success(),
        "{argv:?} failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Destroys the pool and its backing directory when the test ends, pass or fail.
struct TestPool {
    name: String,
    dir: PathBuf,
}

impl Drop for TestPool {
    fn drop(&mut self) {
        let sudo = !is_root();
        let mut cmd = Command::new(if sudo { "sudo" } else { "zpool" });
        if sudo {
            cmd.args(["-n", "zpool"]);
        }
        let _ = cmd.args(["destroy", "-f", &self.name]).output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write_random(path: &Path, mib: u64) {
    let of = format!("of={}", path.display());
    let count = format!("count={mib}");
    root(&[
        "dd",
        "if=/dev/urandom",
        &of,
        "bs=1M",
        &count,
        "conv=fsync",
        "status=none",
    ]);
}

/// Wait until everything written or freed so far shows up in the space accounting.
fn settle(pool: &str) {
    root(&["zpool", "sync", pool]);
    root(&["zpool", "wait", "-t", "free", pool]);
    root(&["zpool", "sync", pool]);
}

fn snapshot_space(src: &ZfsSource, ds: &str) -> u64 {
    let roots = src.tree(Some(ds)).unwrap();
    let d = model::find(&roots, ds).unwrap();
    let p = &d.props;
    assert_eq!(
        p.used,
        p.usedbydataset + p.usedbysnapshots + p.usedbychildren + p.usedbyrefreservation,
        "space model does not add up for {ds}"
    );
    let b = Breakdown::of(d);
    assert_eq!(b.snap_unique + b.snap_shared, p.usedbysnapshots);
    p.usedbysnapshots
}

#[test]
#[ignore = "needs OpenZFS and root; creates and destroys a file-backed pool"]
fn reclaim_matches_space_actually_freed() {
    let dir = std::env::temp_dir().join(format!("zspace-e2e-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("mnt")).unwrap();
    // Integration tests link the normal library build, where the audit log is active.
    // SAFETY: this is the only test in this binary; no other thread reads the environment yet.
    unsafe { std::env::set_var("ZSPACE_AUDIT_LOG", dir.join("audit.log")) };

    let img = dir.join("pool.img");
    std::fs::File::create(&img).unwrap().set_len(512 * MIB).unwrap();
    let pool = TestPool {
        name: format!("zspace-e2e-{}", std::process::id()),
        dir: dir.clone(),
    };
    let mnt = dir.join("mnt");
    root(&[
        "zpool",
        "create",
        "-O",
        "compression=off",
        "-O",
        "atime=off",
        "-m",
        mnt.to_str().unwrap(),
        &pool.name,
        img.to_str().unwrap(),
    ]);
    let ds = format!("{}/data", pool.name);
    root(&["zfs", "create", &ds]);
    let data = mnt.join("data");

    let src = ZfsSource::new(Box::new(LocalExec { sudo: !is_root() }));
    let snap = |name: &str| {
        Op::SnapCreate {
            dataset: ds.clone(),
            name: name.into(),
            recursive: false,
        }
        .apply(&src)
        .unwrap();
    };

    // s1 holds the first version of `a`; s2 the second `a` and the first `b`;
    // s3 the second `b`; s4 a `c` that is overwritten afterwards. `a` is deleted
    // after s3, so its second version is shared by s2 and s3 only.
    write_random(&data.join("a"), 16);
    snap("s1");
    write_random(&data.join("a"), 16);
    write_random(&data.join("b"), 8);
    snap("s2");
    write_random(&data.join("b"), 8);
    snap("s3");
    root(&["rm", data.join("a").to_str().unwrap()]);
    write_random(&data.join("c"), 8);
    snap("s4");
    write_random(&data.join("c"), 8);
    settle(&pool.name);

    let roots = src.tree(Some(&ds)).unwrap();
    let names: Vec<_> = model::find(&roots, &ds)
        .unwrap()
        .snapshots
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(names, ["s1", "s2", "s3", "s4"], "snapshots must come back oldest first");

    // A non-adjacent list first, then a range over what is left.
    let specs = [
        SnapSpec::List(vec!["s1".into(), "s3".into()]),
        SnapSpec::Range {
            from: "s2".into(),
            to: "s4".into(),
        },
    ];
    for spec in specs {
        let before = snapshot_space(&src, &ds);
        let predicted = src.reclaim(&ds, &spec).unwrap();
        Op::SnapDestroy {
            dataset: ds.clone(),
            snaps: spec.clone(),
            recursive: false,
        }
        .apply(&src)
        .unwrap();
        settle(&pool.name);
        let after = snapshot_space(&src, &ds);
        let freed = before - after;
        println!(
            "{}: predicted {predicted}, freed {freed} (usedbysnapshots {before} -> {after})",
            spec.target(&ds)
        );
        assert!(
            predicted >= 8 * MIB,
            "prediction for {spec:?} is implausibly small: {predicted}"
        );
        // The dry run counts data blocks exactly; a little metadata may differ.
        let tolerance = (predicted / 100).max(256 * 1024);
        assert!(
            predicted.abs_diff(freed) <= tolerance,
            "{spec:?}: predicted {predicted} but usedbysnapshots dropped by {freed}"
        );
    }
    assert_eq!(
        snapshot_space(&src, &ds),
        0,
        "no snapshots left, so nothing may be held by them"
    );
}
