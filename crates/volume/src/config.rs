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
    Ok(Share {
        path: need(path, "PATH")?,
        client: need(client, "CEPH_CLIENT")?,
        keyring: need(keyring, "CEPH_KEYRING")?,
        conf: take("CEPH_CONF"),
        fs: take("CEPH_FS"),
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
        assert_eq!((share.conf, share.fs), (None, None));
        assert_eq!(parse(text, "other").unwrap_err(), "OTHER_CEPH_CLIENT is not set");
        assert!(parse("nonsense", "x").is_err());
    }
}
