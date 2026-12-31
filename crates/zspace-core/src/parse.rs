//! Parsers for `zfs list` / `zpool list` output, JSON (OpenZFS >= 2.3) and `-Hp` TSV.
//!
//! Parsing is strict: a value that is not what zspace expects is an error that
//! names the dataset, the property and the value, never a silent 0. Only the
//! "not set" markers of zfs (`-`, `none`) count as 0.

use serde_json::Value;

use crate::Error;
use crate::model::{Hold, Kind, Owner, Pool, Props, Record};

/// Properties requested from `zpool list`, in `-H` column order.
pub const POOL_PROPS: &[&str] = &[
    "name",
    "size",
    "allocated",
    "free",
    "fragmentation",
    "capacity",
    "health",
    "checkpoint",
    "freeing",
    "leaked",
    "dedupratio",
    "dedup_table_size",
    "dedup_table_quota",
    "bcloneused",
    "bclonesaved",
];

/// Pool properties that came with a later OpenZFS version. Older hosts are not asked
/// for them, and their absence is normal.
pub const POOL_PROPS_SINCE: &[(&str, (u32, u32))] = &[
    ("dedup_table_size", (2, 3)),
    ("dedup_table_quota", (2, 3)),
    ("bcloneused", (2, 2)),
    ("bclonesaved", (2, 2)),
];

/// Major version of the JSON layout (`output_version.vers_major`) these parsers know.
const JSON_MAJOR: u64 = 0;

fn unset(raw: &str) -> bool {
    matches!(raw, "" | "-" | "none")
}

fn bad(key: &str, raw: &str, expected: &str) -> String {
    format!("property {key:?} has the value {raw:?}, expected {expected}")
}

/// A byte count or other whole number; `7%` is accepted for percentages.
fn num(key: &str, raw: &str) -> Result<u64, String> {
    if unset(raw) {
        return Ok(0);
    }
    raw.trim_end_matches('%')
        .parse()
        .map_err(|_| bad(key, raw, "a whole number (was the output produced without -p?)"))
}

/// A ratio such as `1.25` or `1.25x`; 1 when not set.
fn ratio(key: &str, raw: &str) -> Result<f64, String> {
    if unset(raw) {
        return Ok(1.0);
    }
    raw.trim_end_matches('x')
        .parse()
        .map_err(|_| bad(key, raw, "a ratio like 1.25"))
}

/// A setting with a word as value; empty when it does not apply.
fn setting(raw: &str) -> String {
    if unset(raw) { String::new() } else { raw.to_string() }
}

fn set_prop(p: &mut Props, key: &str, raw: &str) -> Result<(), String> {
    match key {
        "createtxg" => p.createtxg = num(key, raw)?,
        "creation" => {
            p.creation = if unset(raw) {
                0
            } else {
                raw.parse().map_err(|_| bad(key, raw, "seconds since 1970"))?
            }
        }
        "used" => p.used = num(key, raw)?,
        "available" => p.available = num(key, raw)?,
        "referenced" => p.referenced = num(key, raw)?,
        "usedbydataset" => p.usedbydataset = num(key, raw)?,
        "usedbysnapshots" => p.usedbysnapshots = num(key, raw)?,
        "usedbychildren" => p.usedbychildren = num(key, raw)?,
        "usedbyrefreservation" => p.usedbyrefreservation = num(key, raw)?,
        "logicalused" => p.logicalused = num(key, raw)?,
        "written" => p.written = num(key, raw)?,
        "compressratio" => p.compressratio = ratio(key, raw)?,
        "refcompressratio" => p.refcompressratio = ratio(key, raw)?,
        "quota" => p.quota = num(key, raw)?,
        "refquota" => p.refquota = num(key, raw)?,
        "reservation" => p.reservation = num(key, raw)?,
        "refreservation" => p.refreservation = num(key, raw)?,
        "volsize" => p.volsize = if unset(raw) { None } else { Some(num(key, raw)?) },
        "origin" => p.origin = (!unset(raw)).then(|| raw.to_string()),
        "clones" => {
            p.clones = if unset(raw) {
                Vec::new()
            } else {
                raw.split(',').filter(|c| !c.is_empty()).map(String::from).collect()
            }
        }
        "userrefs" => p.userrefs = num(key, raw)?,
        "logicalreferenced" => p.logicalreferenced = num(key, raw)?,
        "compression" => p.compression = setting(raw),
        "dedup" => p.dedup = setting(raw),
        "copies" => p.copies = num(key, raw)?,
        _ => {}
    }
    Ok(())
}

fn value_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        // A list (such as `clones`) in the form the tab-separated output uses.
        Value::Array(items) => items.iter().map(value_str).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

fn shorten(line: &str) -> String {
    if line.chars().count() > 80 {
        format!("{}…", line.chars().take(80).collect::<String>())
    } else {
        line.to_string()
    }
}

/// Parse a JSON document and check that its layout version is one we know.
fn json_root(out: &str, what: &str) -> Result<Value, Error> {
    let root: Value = serde_json::from_str(out).map_err(|e| Error::Parse(format!("{what}: not valid JSON ({e})")))?;
    if let Some(major) = root
        .get("output_version")
        .and_then(|v| v.get("vers_major"))
        .and_then(Value::as_u64)
        && major != JSON_MAJOR
    {
        return Err(Error::Parse(format!(
            "{what}: JSON layout version {major} is newer than the version {JSON_MAJOR} zspace understands"
        )));
    }
    Ok(root)
}

/// `zfs list -Hp -o <cols>`. `cols` are the requested properties, starting with `name`, `type`.
pub fn list_tsv(out: &str, cols: &[&str]) -> Result<Vec<Record>, Error> {
    let mut records = Vec::new();
    for (lineno, line) in out.lines().enumerate().filter(|(_, l)| !l.is_empty()) {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() != cols.len() {
            return Err(Error::Parse(format!(
                "zfs list line {}: expected {} tab-separated columns, got {}: {:?}",
                lineno + 1,
                cols.len(),
                fields.len(),
                shorten(line)
            )));
        }
        let name = fields[0];
        // A type zspace does not know cannot be shown; skip it instead of failing the whole list.
        let Some(kind) = Kind::parse(fields[1]) else { continue };
        let mut props = Props::default();
        for (key, raw) in cols.iter().zip(&fields).skip(2) {
            set_prop(&mut props, key, raw).map_err(|e| Error::Parse(format!("zfs list: {name}: {e}")))?;
        }
        records.push(Record {
            name: name.to_string(),
            kind,
            props,
        });
    }
    Ok(records)
}

/// `zfs list -j --json-int -o <cols>`. Every property in `cols` must be present.
pub fn list_json(out: &str, cols: &[&str]) -> Result<Vec<Record>, Error> {
    let root = json_root(out, "zfs list")?;
    let datasets = root
        .get("datasets")
        .and_then(Value::as_object)
        .ok_or_else(|| Error::Parse("zfs list: JSON has no \"datasets\" object".into()))?;
    let mut records = Vec::new();
    for (name, d) in datasets {
        let err = |e: String| Error::Parse(format!("zfs list: {name}: {e}"));
        let kind = d
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| err("JSON entry has no \"type\"".into()))?;
        let Some(kind) = Kind::parse(kind) else { continue };
        let map = d
            .get("properties")
            .and_then(Value::as_object)
            .ok_or_else(|| err("JSON entry has no \"properties\"".into()))?;
        let mut props = Props::default();
        for key in cols.iter().filter(|k| !matches!(**k, "name" | "type")) {
            // createtxg is also a top-level field of each entry.
            let value = map
                .get(*key)
                .and_then(|p| p.get("value"))
                .or_else(|| d.get(*key))
                .ok_or_else(|| err(format!("property {key:?} is missing from the JSON output")))?;
            set_prop(&mut props, key, &value_str(value)).map_err(err)?;
        }
        records.push(Record {
            name: name.clone(),
            kind,
            props,
        });
    }
    records.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(records)
}

/// Build a pool from property lookups. `size`, `allocated` and `free` must be there;
/// the rest is optional because older zpool versions do not have it.
fn pool_from(name: &str, get: impl Fn(&str) -> Option<String>) -> Result<Pool, Error> {
    let err = |e: String| Error::Parse(format!("zpool list: {name}: {e}"));
    let need = |key: &str| -> Result<u64, Error> {
        let raw = get(key).ok_or_else(|| err(format!("property {key:?} is missing")))?;
        num(key, &raw).map_err(err)
    };
    let size = need("size")?;
    let allocated = need("allocated")?;
    let free = need("free")?;
    let fragmentation = match get("fragmentation") {
        Some(raw) if !unset(&raw) => Some(num("fragmentation", &raw).map_err(err)?),
        _ => None,
    };
    let capacity = match get("capacity") {
        Some(raw) if !unset(&raw) => num("capacity", &raw).map_err(err)?,
        // Not reported: derive it.
        _ if size > 0 => (allocated as u128 * 100 / size as u128) as u64,
        _ => 0,
    };
    let optional = |key: &str| -> Result<u64, Error> {
        match get(key) {
            Some(raw) => num(key, &raw).map_err(err),
            None => Ok(0),
        }
    };
    let dedupratio = match get("dedupratio") {
        Some(raw) => ratio("dedupratio", &raw).map_err(err)?,
        None => 1.0,
    };
    let newer = |key: &str| -> Result<Option<u64>, Error> {
        match get(key) {
            Some(raw) if raw != "-" => num(key, &raw).map(Some).map_err(err),
            _ => Ok(None),
        }
    };
    let dedup_table_quota = match get("dedup_table_quota").as_deref() {
        None | Some("" | "-") => None,
        Some("none" | "0") => Some("none".to_string()),
        Some("auto") => Some("auto".to_string()),
        // `auto` is stored as the largest possible number.
        Some(raw) => Some(match num("dedup_table_quota", raw).map_err(err)? {
            u64::MAX => "auto".to_string(),
            n => n.to_string(),
        }),
    };
    Ok(Pool {
        name: name.to_string(),
        size,
        allocated,
        free,
        fragmentation,
        capacity,
        health: get("health").filter(|h| !unset(h)).unwrap_or_else(|| "UNKNOWN".into()),
        checkpoint: optional("checkpoint")?,
        freeing: optional("freeing")?,
        leaked: optional("leaked")?,
        dedupratio,
        dedup_table_size: newer("dedup_table_size")?,
        dedup_table_quota,
        bcloneused: newer("bcloneused")?,
        bclonesaved: newer("bclonesaved")?,
    })
}

/// `zpool list -Hp -o <cols>`. `cols` are the requested properties, starting with `name`.
pub fn pools_tsv(out: &str, cols: &[&str]) -> Result<Vec<Pool>, Error> {
    out.lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() != cols.len() {
                return Err(Error::Parse(format!(
                    "zpool list: expected {} tab-separated columns, got {}: {:?}",
                    cols.len(),
                    fields.len(),
                    shorten(line)
                )));
            }
            pool_from(fields[0], |k| {
                cols.iter().position(|c| *c == k).map(|i| fields[i].to_string())
            })
        })
        .collect()
}

/// `zpool list -j --json-int`
pub fn pools_json(out: &str) -> Result<Vec<Pool>, Error> {
    let root = json_root(out, "zpool list")?;
    let pools = root
        .get("pools")
        .and_then(Value::as_object)
        .ok_or_else(|| Error::Parse("zpool list: JSON has no \"pools\" object".into()))?;
    let mut list = pools
        .iter()
        .map(|(name, p)| {
            pool_from(name, |k| {
                p.get("properties")
                    .and_then(|props| props.get(k))
                    .and_then(|v| v.get("value"))
                    // The pool state is also a top-level field of each entry.
                    .or_else(|| (k == "health").then(|| p.get("state")).flatten())
                    .map(value_str)
            })
        })
        .collect::<Result<Vec<Pool>, Error>>()?;
    list.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(list)
}

/// Bytes from the `reclaim` line of `zfs destroy -nvp`.
pub fn reclaim(out: &str) -> Option<u64> {
    out.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        (it.next() == Some("reclaim"))
            .then(|| it.next()?.parse().ok())
            .flatten()
    })
}

/// `zfs holds -H <snapshots>`: snapshot, tag and time, tab-separated.
pub fn holds(out: &str) -> Result<Vec<Hold>, Error> {
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let mut f = line.split('\t');
            match (f.next(), f.next()) {
                (Some(snapshot), Some(tag)) if snapshot.contains('@') => Ok(Hold {
                    snapshot: snapshot.to_string(),
                    tag: tag.to_string(),
                    when: f.next().unwrap_or_default().trim().to_string(),
                }),
                _ => Err(Error::Parse(format!(
                    "zfs holds: expected snapshot, tag and time separated by tabs, got {:?}",
                    shorten(line)
                ))),
            }
        })
        .collect()
}

/// `zfs userspace -Hp -o type,name,used,quota` (also groupspace and projectspace).
pub fn owners(out: &str) -> Result<Vec<Owner>, Error> {
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            let [kind, name, used, quota] = f[..] else {
                return Err(Error::Parse(format!(
                    "zfs userspace: expected 4 tab-separated columns, got {}: {:?}",
                    f.len(),
                    shorten(line)
                )));
            };
            let err = |e: String| Error::Parse(format!("zfs userspace: {name}: {e}"));
            Ok(Owner {
                kind: kind.to_string(),
                name: name.to_string(),
                used: num("used", used).map_err(err)?,
                quota: num("quota", quota).map_err(err)?,
            })
        })
        .collect()
}

/// `2.4.1-1ubuntu5.1`, `v2.2.99-1_g123`, `0.8.3` → (major, minor)
fn version_numbers(v: &str) -> Option<(u32, u32)> {
    let mut it = v.trim_start_matches('v').split(['.', '-', '_']);
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

/// What `zfs version` reports: the command-line tools and the kernel module.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Versions {
    pub userland: Option<(u32, u32)>,
    pub kmod: Option<(u32, u32)>,
    /// The version lines as printed, for messages.
    pub text: String,
}

/// Parse the output of `zfs version`: a `zfs-<version>` line for the tools and a
/// `zfs-kmod-<version>` line for the kernel module. Other lines are ignored.
pub fn zfs_versions(out: &str) -> Versions {
    let mut v = Versions::default();
    let mut lines = Vec::new();
    for line in out.lines().map(str::trim) {
        if let Some(k) = line.strip_prefix("zfs-kmod-") {
            v.kmod = v.kmod.or(version_numbers(k));
            lines.push(line);
        } else if let Some(u) = line.strip_prefix("zfs-") {
            v.userland = v.userland.or(version_numbers(u));
            lines.push(line);
        }
    }
    v.text = lines.join(", ");
    v
}

/// Version of the command-line tools, e.g. `zfs-2.4.1-1ubuntu5.1` → (2, 4).
pub fn zfs_version(out: &str) -> Option<(u32, u32)> {
    zfs_versions(out).userland
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BASE_PROPS, LIST_PROPS};

    const SYN_TSV: &str = include_str!("../tests/fixtures/synthetic_list.tsv");
    const SYN_JSON: &str = include_str!("../tests/fixtures/synthetic_list.json");
    const HOST_TSV: &str = include_str!("../tests/fixtures/host_list.tsv");
    const HOST_JSON: &str = include_str!("../tests/fixtures/host_list.json");

    #[test]
    fn json_and_tsv_agree() {
        assert_eq!(
            list_json(SYN_JSON, LIST_PROPS).unwrap(),
            list_tsv(SYN_TSV, LIST_PROPS).unwrap()
        );
        assert_eq!(
            list_json(HOST_JSON, &LIST_PROPS[..BASE_PROPS]).unwrap(),
            list_tsv(HOST_TSV, &LIST_PROPS[..BASE_PROPS]).unwrap()
        );
    }

    #[test]
    fn parses_snapshot_and_volume() {
        let r = list_tsv(SYN_TSV, LIST_PROPS).unwrap();
        let s1 = r.iter().find(|r| r.name == "tank/home@s1").unwrap();
        assert_eq!(s1.kind, Kind::Snapshot);
        assert_eq!(s1.props.used, 1 << 30);
        assert_eq!(s1.props.usedbydataset, 0);
        let vol = r.iter().find(|r| r.name == "tank/vol").unwrap();
        assert_eq!(vol.kind, Kind::Volume);
        assert_eq!(vol.props.volsize, Some(8 << 30));
        assert!((vol.props.compressratio - 1.0).abs() < 1e-9);
    }

    #[test]
    fn pools_json_and_tsv_agree() {
        let j = pools_json(include_str!("../tests/fixtures/host_pools.json")).unwrap();
        let t = pools_tsv(include_str!("../tests/fixtures/host_pools.tsv"), &POOL_PROPS[..7]).unwrap();
        assert_eq!(j, t);
        assert_eq!(j.len(), 2);
        assert_eq!(j[0].name, "bpool");
    }

    #[test]
    fn parses_reclaim_and_version() {
        let out = "destroy\ttank/home@s1\ndestroy\ttank/home@s2\nreclaim\t1610612736\n";
        assert_eq!(reclaim(out), Some(1610612736));
        assert_eq!(reclaim("destroy\ttank/x\n"), None);
        assert_eq!(zfs_version("zfs-2.4.1-1ubuntu5.1\nzfs-kmod-2.4.1\n"), Some((2, 4)));
        assert_eq!(zfs_version("zfs-0.8.3-1ubuntu12\n"), Some((0, 8)));
    }

    #[test]
    fn version_lines_in_all_known_shapes() {
        let v = zfs_versions("zfs-2.4.1-1ubuntu5.1\nzfs-kmod-2.3.0-1\n");
        assert_eq!((v.userland, v.kmod), (Some((2, 4)), Some((2, 3))));
        assert_eq!(v.text, "zfs-2.4.1-1ubuntu5.1, zfs-kmod-2.3.0-1");
        assert_eq!(zfs_version("zfs-2.2.4-FreeBSD_g256659204\n"), Some((2, 2)));
        assert_eq!(zfs_version("zfs-v2.2.99-1_gabc\n"), Some((2, 2)));
        assert_eq!(zfs_version("WARNING: something\nzfs-2.3.0-rc1\n"), Some((2, 3)));
        assert_eq!(zfs_version("unrecognized command 'version'\n"), None);
        assert_eq!(zfs_versions("zfs-2.4.1\n").kmod, None);
    }

    #[test]
    fn bad_values_are_errors_that_name_dataset_and_property() {
        // Human-readable sizes, as printed without -p.
        let line = SYN_TSV.lines().next().unwrap().replacen("24964497408", "23.2G", 1);
        let e = list_tsv(&line, LIST_PROPS).unwrap_err().to_string();
        assert!(
            e.contains("tank") && e.contains("\"used\"") && e.contains("23.2G"),
            "{e}"
        );

        let e = list_tsv("tank\tfilesystem\t1\n", LIST_PROPS).unwrap_err().to_string();
        assert!(e.contains("expected 27 tab-separated columns, got 3"), "{e}");

        let json = SYN_JSON.replacen("\"usedbysnapshots\"", "\"usedbysnaps\"", 1);
        let e = list_json(&json, LIST_PROPS).unwrap_err().to_string();
        assert!(e.contains("\"usedbysnapshots\" is missing"), "{e}");

        let e = list_json("zfs: oops", LIST_PROPS).unwrap_err().to_string();
        assert!(e.contains("not valid JSON"), "{e}");
    }

    #[test]
    fn unset_markers_are_zero_and_unknown_types_are_skipped() {
        let mut fields: Vec<&str> = SYN_TSV.lines().next().unwrap().split('\t').collect();
        let quota = LIST_PROPS.iter().position(|p| *p == "quota").unwrap();
        fields[quota] = "none";
        let r = list_tsv(&fields.join("\t"), LIST_PROPS).unwrap();
        assert_eq!(r[0].props.quota, 0);
        fields[1] = "hologram";
        assert!(list_tsv(&fields.join("\t"), LIST_PROPS).unwrap().is_empty());
    }

    #[test]
    fn fewer_columns_parse_when_fewer_were_requested() {
        let written = LIST_PROPS.iter().position(|p| *p == "written").unwrap();
        let cols: Vec<&str> = LIST_PROPS.iter().copied().filter(|p| *p != "written").collect();
        let line: Vec<&str> = SYN_TSV.lines().nth(1).unwrap().split('\t').collect();
        let line: Vec<&str> = line
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != written)
            .map(|(_, f)| *f)
            .collect();
        let r = list_tsv(&line.join("\t"), &cols).unwrap();
        assert_eq!(r[0].name, "tank/home");
        assert_eq!(r[0].props.written, 0);
        assert_eq!(r[0].props.usedbysnapshots, 4294967296);
    }

    #[test]
    fn json_layout_version_is_checked() {
        let newer = HOST_JSON.replacen("\"vers_major\":0", "\"vers_major\":1", 1);
        assert_ne!(newer, HOST_JSON, "fixture has no output_version");
        let e = list_json(&newer, &LIST_PROPS[..BASE_PROPS]).unwrap_err().to_string();
        assert!(e.contains("JSON layout version 1"), "{e}");
    }

    #[test]
    fn dedup_and_cloning_of_pools() {
        let pool = |tail: &str| {
            let line = format!("tank\t1000\t250\t750\t-\t25\tONLINE\t-\t0\t0\t1.50\t{tail}\n");
            pools_tsv(&line, POOL_PROPS).map(|mut p| p.remove(0))
        };
        let p = pool("64\t64\t100\t300").unwrap();
        assert_eq!(
            (p.dedup_table_size, p.bcloneused, p.bclonesaved),
            (Some(64), Some(100), Some(300))
        );
        assert!(p.dedup_table_full());
        for (raw, quota) in [("auto", "auto"), ("18446744073709551615", "auto"), ("0", "none")] {
            let p = pool(&format!("64\t{raw}\t0\t0")).unwrap();
            assert_eq!(p.dedup_table_quota.as_deref(), Some(quota));
            assert!(!p.dedup_table_full());
        }
        let p = pool("-\t-\t-\t-").unwrap();
        assert_eq!(
            (p.dedup_table_size, p.dedup_table_quota, p.bclonesaved),
            (None, None, None)
        );
        let e = pool("1.2G\tauto\t0\t0").unwrap_err().to_string();
        assert!(e.contains("\"dedup_table_size\"") && e.contains("1.2G"), "{e}");

        let json = r#"{"output_version":{"vers_major":0},"pools":{"tank":{"properties":{
            "size":{"value":1000},"allocated":{"value":250},"free":{"value":750},"dedupratio":{"value":"1.50"},
            "dedup_table_size":{"value":64},"dedup_table_quota":{"value":"auto"},
            "bcloneused":{"value":100},"bclonesaved":{"value":300}}}}}"#;
        let p = pools_json(json).unwrap().remove(0);
        assert_eq!(
            (p.dedupratio, p.dedup_table_size, p.bclonesaved),
            (1.5, Some(64), Some(300))
        );
        assert_eq!(p.dedup_table_quota.as_deref(), Some("auto"));
    }

    #[test]
    fn dedup_and_compression_of_datasets() {
        let r = list_tsv(SYN_TSV, LIST_PROPS).unwrap();
        let home = &r.iter().find(|r| r.name == "tank/home").unwrap().props;
        assert_eq!((home.compressratio, home.refcompressratio), (1.25, 1.30));
        assert_eq!((home.compression.as_str(), home.dedup.as_str()), ("lz4", "off"));
        // The settings do not apply to snapshots, the ratios do.
        let s1 = &r.iter().find(|r| r.name == "tank/home@s1").unwrap().props;
        assert_eq!((s1.refcompressratio, s1.dedup.as_str()), (1.20, ""));
    }

    #[test]
    fn pools_without_optional_columns() {
        let p = pools_tsv("tank\t1000\t250\t750\n", &["name", "size", "allocated", "free"]).unwrap();
        assert_eq!((p[0].capacity, p[0].fragmentation), (25, None));
        assert_eq!(p[0].health, "UNKNOWN");
        let p = pools_tsv(
            "tank\t1000\t250\t750\t-\t25%\tDEGRADED\t64\t8\t0\t1.50x\n",
            &POOL_PROPS[..11],
        )
        .unwrap();
        assert_eq!((p[0].capacity, p[0].fragmentation), (25, None));
        assert_eq!(p[0].health, "DEGRADED");
        assert_eq!((p[0].checkpoint, p[0].freeing, p[0].leaked), (64, 8, 0));
        assert!((p[0].dedupratio - 1.5).abs() < 1e-9);
        let e = pools_tsv(
            "tank\t1.8T\t250\t750\t-\t25\tONLINE\t-\t0\t0\t1.00\n",
            &POOL_PROPS[..11],
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("tank") && e.contains("\"size\"") && e.contains("1.8T"),
            "{e}"
        );
    }
}
