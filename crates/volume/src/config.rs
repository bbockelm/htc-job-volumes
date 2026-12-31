//! Shares, written as in HTCondor configuration: NAME = value.

use crate::Fallible;
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, PartialEq)]
pub struct Share {
    pub path: String,
    pub client: String,
    pub keyring: String,
    pub conf: Option<String>,
    pub fs: Option<String>,
    /// How far Ceph reads ahead of a sequential reader.
    pub readahead_mb: Option<u32>,
    /// How many files one volume can keep track of at once.
    pub max_files: Option<u32>,
}

/// Read again for each volume, so that changes need no restart.
pub fn share(file: &Path, name: &str) -> Fallible<Share> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    parse(&text, name).map_err(|e| format!("{}: {e}", file.display()))
}

fn parse(text: &str, name: &str) -> Fallible<Share> {
    let mut values = HashMap::new();
    for (n, line) in text.lines().map(str::trim).enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=').ok_or(format!("line {} is not NAME = value", n + 1))?;
        values.insert(key.trim().to_ascii_uppercase(), value.trim().to_string());
    }
    let name = name.to_ascii_uppercase();
    let mut take = |suffix: &str| values.remove(&format!("{name}_{suffix}")).filter(|v| !v.is_empty());
    let (path, client, keyring) = (take("PATH"), take("CEPH_CLIENT"), take("CEPH_KEYRING"));
    let need = |value: Option<String>, suffix: &str| value.ok_or(format!("{name}_{suffix} is not set"));
    let mut number = |suffix: &str| match take(suffix) {
        None => Ok(None),
        Some(v) => match v.parse() {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => Err(format!("{name}_{suffix} must be a positive whole number, not {v:?}")),
        },
    };
    let (readahead_mb, max_files) = (number("READAHEAD_MB")?, number("MAX_FILES")?);
    Ok(Share {
        path: need(path, "PATH")?,
        client: need(client, "CEPH_CLIENT")?,
        keyring: need(keyring, "CEPH_KEYRING")?,
        conf: take("CEPH_CONF"),
        fs: take("CEPH_FS"),
        readahead_mb,
        max_files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_one_share() {
        let text = "# comment\n\nstaging_path = /staging\nSTAGING_CEPH_CLIENT=ep\n\
                    STAGING_CEPH_KEYRING = /k\nSTAGING_CEPH_FS =\nOTHER_PATH = /other\n";
        let share = parse(text, "Staging").unwrap();
        assert_eq!((share.path.as_str(), share.client.as_str()), ("/staging", "ep"));
        assert_eq!((share.conf, share.fs, share.readahead_mb), (None, None, None));
        assert_eq!(parse(text, "other").unwrap_err(), "OTHER_CEPH_CLIENT is not set");
        assert!(parse("nonsense", "x").is_err());
    }

    #[test]
    fn numbers_are_positive() {
        let with = |v: &str| parse(&format!("A_PATH=/a\nA_CEPH_CLIENT=c\nA_CEPH_KEYRING=/k\nA_READAHEAD_MB = {v}\nA_MAX_FILES = 5\n"), "a");
        assert_eq!(with("64").unwrap().readahead_mb, Some(64));
        assert_eq!(with("64").unwrap().max_files, Some(5));
        assert_eq!(with("").unwrap().readahead_mb, None);
        for bad in ["0", "-1", "64M", "1.5"] {
            assert!(with(bad).unwrap_err().contains("A_READAHEAD_MB"), "{bad}");
        }
    }
}
