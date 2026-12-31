//! What the guest is told about the owners of files in CephFS.
//!
//! virtiofsd itself translates ids only in the directories it serves. There, two
//! things do: its user namespace, which has names for some of the host's ids
//! only, and then the rules of --translate-uid and --translate-gid.

use cephfs_proto::Hello;
use std::io::{Error, Result};
use virtiofsd::soft_idmap::{cmdline, GuestGid, GuestUid, HostGid, HostUid, Id, IdMap};

/// What Linux shows for an id that has no name in a namespace.
const OVERFLOW: u32 = 65534;

/// Some ids of a user namespace.
pub struct Range {
    pub inside: u32,
    pub outside: u32,
    pub count: u32,
}

/// `None` if the namespace has all ids.
type Namespace = Option<Vec<Range>>;

pub struct Ids {
    namespace: (Namespace, Namespace),
    uids: IdMap<GuestUid, HostUid>,
    gids: IdMap<GuestGid, HostGid>,
    /// Whether all of the job's groups are one to the guest.
    one_group: bool,
}

fn shift(id: u32, from: u32, to: u32, count: u32) -> Option<u32> {
    id.checked_sub(from).filter(|n| *n < count).and_then(|n| to.checked_add(n))
}

fn inside(namespace: &Namespace, id: u32) -> u32 {
    let Some(ranges) = namespace else { return id };
    ranges.iter().find_map(|r| shift(id, r.outside, r.inside, r.count)).unwrap_or(OVERFLOW)
}

fn outside(namespace: &Namespace, id: u32) -> Result<u32> {
    let Some(ranges) = namespace else { return Ok(id) };
    let found = ranges.iter().find_map(|r| shift(id, r.inside, r.outside, r.count));
    found.ok_or_else(|| Error::from_raw_os_error(libc::EPERM))
}

impl Ids {
    pub fn new(
        namespace: (Namespace, Namespace),
        uids: Vec<cmdline::IdMap>,
        gids: Vec<cmdline::IdMap>,
    ) -> Result<Ids> {
        let one_group = !gids.is_empty();
        Ok(Ids { namespace, uids: uids.try_into()?, gids: gids.try_into()?, one_group })
    }

    /// The group to show instead of `gid`. Rules name only one group of the job in
    /// the guest. If it did not stand for the others too, the guest's kernel
    /// would refuse what the job may do as a member of those.
    pub fn group(&self, gid: u32, job: &Hello) -> u32 {
        if self.one_group && job.groups.contains(&gid) { job.gid } else { gid }
    }

    pub fn uid_to_guest(&self, uid: u32) -> Result<GuestUid> {
        Ok(self.uids.map_host(inside(&self.namespace.0, uid).into())?)
    }

    pub fn gid_to_guest(&self, gid: u32) -> Result<GuestGid> {
        Ok(self.gids.map_host(inside(&self.namespace.1, gid).into())?)
    }

    pub fn uid_to_host(&self, uid: GuestUid) -> Result<u32> {
        outside(&self.namespace.0, self.uids.map_guest(uid)?.into_inner())
    }

    pub fn gid_to_host(&self, gid: GuestGid) -> Result<u32> {
        outside(&self.namespace.1, self.gids.map_guest(gid)?.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(inside: Option<u32>, rules: &[&str]) -> Ids {
        let rules = || rules.iter().map(|r| r.parse().unwrap()).collect();
        let namespace = || inside.map(|inside| vec![Range { inside, outside: 1001, count: 1 }]);
        Ids::new((namespace(), namespace()), rules(), rules()).unwrap()
    }

    fn check(ids: &Ids, to_guest: &[(u32, u32)], to_host: &[(u32, Option<u32>)]) {
        for &(host, guest) in to_guest {
            assert_eq!(ids.uid_to_guest(host).unwrap().into_inner(), guest, "{host}");
            assert_eq!(ids.gid_to_guest(host).unwrap().into_inner(), guest, "{host}");
        }
        for &(guest, host) in to_host {
            assert_eq!(ids.uid_to_host(guest.into()).ok(), host, "{guest}");
            assert_eq!(ids.gid_to_host(guest.into()).ok(), host, "{guest}");
        }
    }

    #[test]
    fn ids_stay_as_they_are_by_default() {
        check(&ids(None, &[]), &[(0, 0), (1001, 1001)], &[(0, Some(0)), (1001, Some(1001))]);
    }

    #[test]
    fn rules_make_the_jobs_groups_one() {
        let job = Hello { version: 0, lanes: 0, cache_timeout_ms: 0, direct_io: false, gid: 1001, groups: vec![5, 6] };
        let groups = |ids: &Ids| [5, 6, 7, 1001].map(|gid| ids.group(gid, &job));
        assert_eq!(groups(&ids(None, &["map:2000:1001:1"])), [1001, 1001, 7, 1001]);
        assert_eq!(groups(&ids(Some(0), &[])), [5, 6, 7, 1001]);
    }

    #[test]
    fn a_namespace_hides_other_ids() {
        check(&ids(Some(0), &[]), &[(1001, 0), (0, OVERFLOW), (1002, OVERFLOW)], &[(0, Some(1001)), (1001, None)]);
        check(&ids(Some(1001), &[]), &[(1001, 1001), (0, OVERFLOW)], &[(0, None), (1001, Some(1001))]);
    }

    #[test]
    fn rules_name_the_job_user_in_the_guest() {
        let rules = ["squash-guest:0:1001:2000", "map:2000:1001:1", "squash-guest:2001:1001:4294965294"];
        let to_host = [(0, Some(1001)), (2000, Some(1001)), (1001, Some(1001)), (70000, Some(1001))];
        check(&ids(Some(1001), &rules), &[(1001, 2000), (0, OVERFLOW), (2000, OVERFLOW)], &to_host);
        // As virtiofsd does, without a namespace.
        check(&ids(None, &rules), &[(1001, 2000), (0, 0)], &to_host);
    }
}
