//! Parsers for `zfs list` / `zpool list` output, JSON (OpenZFS >= 2.3) and `-Hp` TSV.

use serde_json::Value;

use crate::Error;
use crate::model::{Kind, LIST_PROPS, Pool, Props, Record};

/// Properties requested from `zpool list`, in `-H` column order.
pub const POOL_PROPS: &[&str] = &[
    "name",
    "size",
    "allocated",
    "free",
    "fragmentation",
    "capacity",
    "health",
];

fn num(s: &str) -> u64 {
    s.trim_end_matches('%').parse().unwrap_or(0)
}

fn set_prop(p: &mut Props, key: &str, raw: &str) {
    match key {
        "createtxg" => p.createtxg = num(raw),
        "creation" => p.creation = raw.parse().unwrap_or(0),
        "used" => p.used = num(raw),
        "available" => p.available = num(raw),
        "referenced" => p.referenced = num(raw),
        "usedbydataset" => p.usedbydataset = num(raw),
        "usedbysnapshots" => p.usedbysnapshots = num(raw),
        "usedbychildren" => p.usedbychildren = num(raw),
        "usedbyrefreservation" => p.usedbyrefreservation = num(raw),
        "logicalused" => p.logicalused = num(raw),
        "written" => p.written = num(raw),
        "compressratio" => p.compressratio = raw.trim_end_matches('x').parse().unwrap_or(1.0),
        "quota" => p.quota = num(raw),
        "refquota" => p.refquota = num(raw),
        "reservation" => p.reservation = num(raw),
        "refreservation" => p.refreservation = num(raw),
        "volsize" => p.volsize = raw.parse().ok(),
        _ => {}
    }
}

fn value_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// `zfs list -Hp -o <LIST_PROPS>`
pub fn list_tsv(out: &str) -> Result<Vec<Record>, Error> {
    let mut records = Vec::new();
    for (lineno, line) in out.lines().enumerate().filter(|(_, l)| !l.is_empty()) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() != LIST_PROPS.len() {
            return Err(Error::Parse(format!(
                "zfs list line {}: expected {} columns, got {}",
                lineno + 1,
                LIST_PROPS.len(),
                cols.len()
            )));
        }
        let kind = Kind::parse(cols[1]).ok_or_else(|| Error::Parse(format!("unknown type {:?}", cols[1])))?;
        let mut props = Props::default();
        for (key, raw) in LIST_PROPS.iter().zip(&cols).skip(2) {
            set_prop(&mut props, key, raw);
        }
        records.push(Record {
            name: cols[0].to_string(),
            kind,
            props,
        });
    }
    Ok(records)
}

/// `zfs list -j --json-int -o <LIST_PROPS>`
pub fn list_json(out: &str) -> Result<Vec<Record>, Error> {
    let root: Value = serde_json::from_str(out).map_err(|e| Error::Parse(e.to_string()))?;
    let datasets = root
        .get("datasets")
        .and_then(Value::as_object)
        .ok_or_else(|| Error::Parse("zfs list JSON has no \"datasets\"".into()))?;
    let mut records = Vec::new();
    for (name, d) in datasets {
        let kind = d
            .get("type")
            .and_then(Value::as_str)
            .and_then(Kind::parse)
            .ok_or_else(|| Error::Parse(format!("{name}: missing or unknown type")))?;
        let mut props = Props::default();
        if let Some(map) = d.get("properties").and_then(Value::as_object) {
            for (key, p) in map {
                if let Some(v) = p.get("value") {
                    set_prop(&mut props, key, &value_str(v));
                }
            }
        }
        if let Some(txg) = d.get("createtxg") {
            set_prop(&mut props, "createtxg", &value_str(txg));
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

fn pool_from(get: impl Fn(&str) -> String) -> Pool {
    let frag = get("fragmentation");
    Pool {
        name: get("name"),
        size: num(&get("size")),
        allocated: num(&get("allocated")),
        free: num(&get("free")),
        fragmentation: frag.trim_end_matches('%').parse().ok(),
        capacity: num(&get("capacity")),
        health: get("health"),
    }
}

/// `zpool list -Hp -o <POOL_PROPS>`
pub fn pools_tsv(out: &str) -> Result<Vec<Pool>, Error> {
    out.lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() != POOL_PROPS.len() {
                return Err(Error::Parse(format!("zpool list: bad line {line:?}")));
            }
            Ok(pool_from(|k| {
                let i = POOL_PROPS.iter().position(|p| *p == k).unwrap();
                cols[i].to_string()
            }))
        })
        .collect()
}

/// `zpool list -j --json-int`
pub fn pools_json(out: &str) -> Result<Vec<Pool>, Error> {
    let root: Value = serde_json::from_str(out).map_err(|e| Error::Parse(e.to_string()))?;
    let pools = root
        .get("pools")
        .and_then(Value::as_object)
        .ok_or_else(|| Error::Parse("zpool list JSON has no \"pools\"".into()))?;
    let mut list: Vec<Pool> = pools
        .iter()
        .map(|(name, p)| {
            pool_from(|k| {
                if k == "name" {
                    return name.clone();
                }
                p.get("properties")
                    .and_then(|props| props.get(k))
                    .and_then(|v| v.get("value"))
                    .map(value_str)
                    .unwrap_or_default()
            })
        })
        .collect();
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

/// `zfs version` first line, e.g. `zfs-2.4.1-1ubuntu5.1` → (2, 4).
pub fn zfs_version(out: &str) -> Option<(u32, u32)> {
    let line = out.lines().next()?;
    let v = line.strip_prefix("zfs-")?;
    let mut it = v.split(['.', '-']);
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYN_TSV: &str = include_str!("../tests/fixtures/synthetic_list.tsv");
    const SYN_JSON: &str = include_str!("../tests/fixtures/synthetic_list.json");
    const HOST_TSV: &str = include_str!("../tests/fixtures/host_list.tsv");
    const HOST_JSON: &str = include_str!("../tests/fixtures/host_list.json");

    #[test]
    fn json_and_tsv_agree() {
        assert_eq!(list_json(SYN_JSON).unwrap(), list_tsv(SYN_TSV).unwrap());
        assert_eq!(list_json(HOST_JSON).unwrap(), list_tsv(HOST_TSV).unwrap());
    }

    #[test]
    fn parses_snapshot_and_volume() {
        let r = list_tsv(SYN_TSV).unwrap();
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
        let t = pools_tsv(include_str!("../tests/fixtures/host_pools.tsv")).unwrap();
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
}
