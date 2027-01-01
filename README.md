# kata-cephfs

CephFS volumes for [Kata Containers](https://katacontainers.io), without a CephFS mount on the host and without giving the guest, or anything the guest talks to, a Ceph key. They also work for [ordinary containers and other jobs on the host](#on-the-host-without-a-virtual-machine), through FUSE and not the kernel's CephFS client.

This is a prototype. Its tests use a real Ceph cluster and a real QEMU guest, and CI also runs containers under Kata itself, but it has not been used in production.

## How it works

```
 guest VM            host, one pair per job
┌─────────┐ virtio  ┌────────────────┐  Unix socket  ┌───────────────┐
│ job     │────────▶│ virtiofsd-ceph │──────────────▶│ cephfs-broker │────▶ Ceph
│ /staging│   fs    │ (router)       │ shared memory │ libcephfs, key│
└─────────┘         └────────────────┘               └───────────────┘
                     no network, no key               no guest access
```

- **`cephfs-broker`** mounts one CephFS directory with libcephfs. It reads the key as root, then switches to an unprivileged user. Every operation runs as the user and groups given on its command line. The router cannot ask for a different user or name a path outside the directory.
- **`virtiofsd-ceph`** is virtiofsd 1.15.0 with two additions and a tighter sandbox. When a shared directory contains a broker's socket (`.cephfs-broker.sock`), the guest sees the broker's CephFS directory there instead. And it works on the container's other volumes as [the user that the container runs as](#other-volumes).
- **`cephfs-volume-plugin`** is a Docker volume plugin. It starts a broker when a container starts and stops it afterwards.

Kata starts one virtiofsd per VM and bind-mounts each volume into its shared directory, so a container manager only has to mount the *placeholder* directory that holds the socket.

## Install

Packages for Enterprise Linux are built with:

```
packaging/build-el 10 tentacle amd64 out
packaging/build-kata kata-static-4.5.0-amd64.tar.zst out
```

The first makes `kata-cephfs`, which installs the programs, the `cephfs-broker` user, and a Kata drop-in that selects `virtiofsd-ceph`. The second repackages Kata's own release for hosts whose distribution has no Kata package.

## Use with Docker

List the CephFS directories to share in `/etc/kata-cephfs.conf`:

```
STAGING_PATH = /staging
STAGING_CEPH_CLIENT = staging
STAGING_CEPH_KEYRING = /etc/ceph/ceph.client.staging.keyring
```

Shares can also set `STAGING_CEPH_CONF` and `STAGING_CEPH_FS`, and:

- `STAGING_READAHEAD_MB`: how far Ceph reads ahead of a job that reads a file in order. Ceph's own default is normally 16 MB; 64 can be faster on hard drives.
- `STAGING_MAX_FILES`: how many files the broker keeps open for a VM, by default 250000. Each takes about 3 KB of its memory. Beyond that, it closes files that were not used lately and opens them again when needed, which takes one more request to Ceph.

Then enable the plugin. Docker does not need a restart.

```
systemctl enable --now cephfs-volume-plugin.socket
docker run --runtime io.containerd.kata.v2 --mount \
    type=volume,source=job1,target=/staging,volume-nocopy,volume-driver=cephfs,volume-opt=share=STAGING,volume-opt=user=alice ...
```

| Option | |
|---|---|
| `share` | Name of a share in the configuration file. Required. |
| `user` | Host user whose ID and groups every operation runs as. Required; must not be root. |
| `path` | Directory of the share to mount, such as `a/alice`, instead of the whole share. |
| `show` | Hide everything at the top of the volume except what the user can read in one of these ways: `user` (as its owner), `group` (as a member of its group), `world` (as anyone else). Join several with `+`. |
| `read_only` | `true` to refuse all changes. |
| `nosuid`, `nodev`, `noexec` | `true` for the effect of the mount option of that name; [see below](#mount-options). |
| `peer_uid` | User, or its number, that `virtiofsd-ceph` runs as, if not root; [see below](#without-root). |
| `htcondor` | `true` to have HTCondor run the job again if CephFS failed under it; [see below](#when-cephfs-fails-under-a-job). |
| `report` | `true` to have `Unmount` fail if CephFS failed; for programs that call the plugin themselves; [see below](#use-the-plugin-without-docker). |
| `fuse` | `true` to mount CephFS on the host itself, for jobs that do not run in a virtual machine; [see below](#on-the-host-without-a-virtual-machine). |

The user must be allowed to pass through each directory above `path`, and no part of `path` may be a symbolic link. If the directory is missing or out of reach, the container does not start.

With `show`, only one class counts for each entry, as in Linux: a directory in one of the user's groups is judged by its group permissions alone. Directories need both read and search permission. Hidden entries are missing from listings and cannot be opened by name. The top of the volume cannot be changed, and has no `.snap`. Below it, the usual permissions apply. An entry that the user can reach only through an ACL stays hidden.

Always include `volume-nocopy`, and use a new volume name for each container: a volume serves one container and disappears when that container stops or fails to start. Under an ordinary runtime the volume appears empty except for the broker's socket.

Each broker is a systemd unit, `cephfs-volume-NAME.service`, with its messages in the journal. It may use 4 GB of memory; to change that, add `--memory-max` to the plugin's command line. `--unit-property` sets any other systemd property. Restarting the plugin does not affect running containers.

## Other volumes

`virtiofsd-ceph` also serves the directories and volumes of the host that a container mounts. If the container has a user other than root (`docker run --user`), everything in them is done as that user, with the groups from `--group-add`. Root in the guest gets no more than that, and files it makes belong to the user. The container's image is still root's.

So a home directory with mode 0700 works on an NFS server that gives root no rights (`root_squash`):

```
docker volume create --opt type=nfs --opt o=addr=nfs.example.org,vers=4.2,nosuid,nodev --opt device=:/home nfs_home
docker run --runtime io.containerd.kata.v2 --user 1001:1001 --group-add 2000 --mount \
    type=volume,source=nfs_home,target=/home/alice,volume-nocopy,volume-subpath=alice ...
```

`volume-subpath` needs Docker 26. Mount only what the container is meant to have: it can use all that its user can use there.

- `nosuid`, `nodev` and `noexec` apply in the container if the volume is mounted that way on the host; [see below](#mount-options).
- If the user cannot be found, or the container runs as root, these volumes are used as root. The first is logged as `Working on volumes as root`. `--volume-user=root` in `virtio_fs_extra_args` asks for that. The mount options above then have no effect.
- Programs that their user may run but not read do not start from these volumes.
- File locks work between processes in the VM, not with other machines.

## Mount options

The guest mounts one filesystem for all volumes, so it cannot have `nosuid`, `nodev` or `noexec` for some of them. Instead, it is shown files that these leave nothing to forbid:

- `nosuid`: no file has the setuid or setgid bit, or file capabilities. Directories keep setgid. Changing a file's mode in the container removes the bits.
- `nodev`: device files belong to no device, and cannot be opened.
- `noexec`: no file is executable. Scripts and programs still run through an interpreter or loader (`sh script`), or from a copy elsewhere. `chmod +x` works but does not show in the container. `chmod` keeps execute permission for everyone it leaves read permission; it cannot take away only the former.

They bind programs in the container, not someone who controls the guest's kernel.

For a CephFS volume they are options of the volume. For others, they come from the host's mount of the directory given to Docker; filesystems mounted further down in it count as part of it.

## Use with HTCondor

This mounts each user's own directory, here `/staging/a/alice`, in their Docker universe jobs:

```
CEPH_USER = (TARGET.OsUser ?: splitUserName(TARGET.User)[0])
CEPH_HOME = strcat(substr($(CEPH_USER), 0, 1), "/", $(CEPH_USER))

DOCKER_VOLUMES = $(DOCKER_VOLUMES) CEPH_STAGING
DOCKER_MOUNT_VOLUMES = $(DOCKER_MOUNT_VOLUMES) CEPH_STAGING
DOCKER_VOLUME_DIR_CEPH_STAGING = strcat("staging_", splitSlotName(MY.Name)[0], "_", TARGET.ClusterId, "_", TARGET.ProcId, "_", time(), ":/staging/", $(CEPH_HOME))
DOCKER_VOLUME_DIR_CEPH_STAGING_TYPE = volume
DOCKER_VOLUME_DIR_CEPH_STAGING_MOUNT_OPTS = strcat("volume-nocopy,volume-driver=cephfs,volume-opt=share=STAGING,volume-opt=user=", $(CEPH_USER), ",volume-opt=htcondor=true,volume-opt=nosuid=true,volume-opt=nodev=true,volume-opt=path=", $(CEPH_HOME))
DOCKER_VOLUME_DIR_CEPH_STAGING_MOUNT_IF = (TARGET.UidDomain == "$(UID_DOMAIN)") && (TARGET.RunAsOwner =!= False) && (substr(strcat(".", MY.ClientMachine), -size(".$(UID_DOMAIN)")) == ".$(UID_DOMAIN)")
DOCKER_EXTRA_ARGUMENTS = $(DOCKER_EXTRA_ARGUMENTS) --runtime=io.containerd.kata.v2 --cpus=4
```

For a directory of projects, where each job should see only the ones that belong to its user or the user's groups, add a second volume:

```
DOCKER_VOLUMES = $(DOCKER_VOLUMES) CEPH_PROJECTS
DOCKER_MOUNT_VOLUMES = $(DOCKER_MOUNT_VOLUMES) CEPH_PROJECTS
DOCKER_VOLUME_DIR_CEPH_PROJECTS = strcat("projects_", splitSlotName(MY.Name)[0], "_", TARGET.ClusterId, "_", TARGET.ProcId, "_", time(), ":/projects")
DOCKER_VOLUME_DIR_CEPH_PROJECTS_TYPE = volume
DOCKER_VOLUME_DIR_CEPH_PROJECTS_MOUNT_OPTS = strcat("volume-nocopy,volume-driver=cephfs,volume-opt=share=PROJECTS,volume-opt=htcondor=true,volume-opt=nosuid=true,volume-opt=nodev=true,volume-opt=show=user+group,volume-opt=user=", $(CEPH_USER))
DOCKER_VOLUME_DIR_CEPH_PROJECTS_MOUNT_IF = $(DOCKER_VOLUME_DIR_CEPH_STAGING_MOUNT_IF)
```

- `CEPH_USER` and `MOUNT_IF` follow the starter's own rules for running a job as its owner: the job comes from a machine in this `UID_DOMAIN` and did not turn off `RunAsOwner`. Without `MOUNT_IF`, a job from another domain would get the files of the local user with the same name. If you set `STARTER_ALLOW_RUNAS_OWNER`, add its condition.
- Build these options only from attributes that users cannot set. A comma in a value would start another option, such as a different `user`.
- `time()` gives each attempt of a job its own volumes. When an attempt fails, its container stays behind and keeps the names of its volumes in use.
- If other volumes already mount all of `/staging` or `/projects`, turn them off for these jobs.
- Kata sizes the VM from `--cpus`, which is the same for every job here, and from the memory limit that HTCondor sets. Without `--cpus`, a job gets one CPU. On top of the memory limit, the VM gets `overhead_memory` from Kata's configuration for its own kernel and processes. Kata's default of 32 MB is too little: the guest itself uses about 90 MB for a job with 256 MB, and 290 MB for one with 4 GB. The `kata-containers-static` package sets 512 MB, which should be enough for jobs of up to about 12 GB. For larger jobs, set more in `/etc/kata-containers/runtime-rs/config.d/40-size.toml`.

### Home directories and shared data

HTCondor runs a container as the job's user, with that user's groups, so [other volumes](#other-volumes) need only be mounted. For home directories on NFS, create the volume `nfs_home` as above on each execution point, and add:

```
DOCKER_VOLUMES = $(DOCKER_VOLUMES) NFS_HOME
DOCKER_MOUNT_VOLUMES = $(DOCKER_MOUNT_VOLUMES) NFS_HOME
DOCKER_VOLUME_DIR_NFS_HOME = strcat("nfs_home:/home/", $(CEPH_USER))
DOCKER_VOLUME_DIR_NFS_HOME_TYPE = volume
DOCKER_VOLUME_DIR_NFS_HOME_MOUNT_OPTS = strcat("volume-nocopy,volume-subpath=", $(CEPH_USER))
DOCKER_VOLUME_DIR_NFS_HOME_MOUNT_IF = $(DOCKER_VOLUME_DIR_CEPH_STAGING_MOUNT_IF)
```

A job whose user has no directory there does not start.

Data that the host has mounted, such as a disk image with a read-only filesystem, needs no volume. This assumes that the machine advertises `HasReference` while it is mounted:

```
DOCKER_VOLUMES = $(DOCKER_VOLUMES) REFERENCE
DOCKER_MOUNT_VOLUMES = $(DOCKER_MOUNT_VOLUMES) REFERENCE
DOCKER_VOLUME_DIR_REFERENCE = /srv/reference:/reference:ro
DOCKER_VOLUME_DIR_REFERENCE_MOUNT_IF = (MY.HasReference ?: false)
```

### When CephFS fails under a job

A job may ignore errors from CephFS and exit with 0. With `htcondor=true`, the plugin checks each volume when the container exits. If something went wrong, it writes the reason to `.job_wrapper_failure` in the job's scratch directory. The starter then drops the results and puts the job back in the queue. It does this whatever the job's exit code, and without `USER_JOB_WRAPPER`. The container does not start if the job runs as anyone but `user`. A file that a job wrapper has written is left alone.

These count as failures:

- The broker died.
- The job got an I/O error, or Ceph dropped the broker.
- Data was lost after the job closed the file, or did not reach Ceph within 45 seconds of the job's end (`--unmount-timeout`).
- The broker ran out of room for open files (see [below](#behaviour-to-know-about)).

Other errors, such as a missing file or no permission, are left to the job. So are a full filesystem and an exceeded quota, if a call to `write` or `fsync` returned the error. If it came later, or only from `close`, it counts as a failure: a process that exits closes its files too, and nobody sees the result.

To hold jobs that keep failing, on the access point:

```
SYSTEM_PERIODIC_HOLD_NAMES = $(SYSTEM_PERIODIC_HOLD_NAMES) StarterErrors
SYSTEM_PERIODIC_HOLD_StarterErrors = JobStatus == 1 && NumVacatesByReason.StarterError > 5
SYSTEM_PERIODIC_HOLD_StarterErrors_REASON = strcat("Failed too often on execution points. Last: ", VacateReason)
```

The access point checks this every `PERIODIC_EXPR_INTERVAL` seconds, so a job that soon starts again can get a few more attempts.

The starter does not remove the container of a failed attempt. The startd does so when it starts; to do it sooner, run this now and then on the execution point:

```sh
docker container prune -f --filter label=org.htcondorproject=True --filter until=1h
```

## Use the plugin without Docker

A program that starts virtual machines itself can call the plugin as Docker does, with [Docker's protocol](https://docs.docker.com/engine/extend/plugins_volume/) on `/run/kata-cephfs/plugin.sock`: `Create`, `Mount`, then `Unmount` and `Remove`.

With `report=true`, it learns whether the job's data can be trusted:

- Call `Unmount` after the virtual machine and `virtiofsd-ceph` have ended. If `virtiofsd-ceph` is still connected 5 seconds later, `Unmount` stops the broker and fails: "it was still in use". Otherwise, it answers when all data is in Ceph. If something went wrong, or the data was not written within 45 seconds, `Err` says why, on one line. The [same things](#when-cephfs-fails-under-a-job) count as failures as for `htcondor=true`.
- The volume stays until `Remove`. Before that, `Unmount` can be called again, for example if its answer was lost. If the data was only late, it may then succeed.
- `Remove` does not wait, and does not say whether the data was written.
- The broker waits for the guest without a time limit, so always end with `Unmount` and `Remove`, even if the virtual machine did not start.

Allow more than 45 seconds for the answer. Docker does not pass it on, so do not use `report` with Docker.

### On the host, without a virtual machine

With `fuse=true`, the plugin mounts CephFS on the host itself, for a job that runs there in a mount namespace of its own. The broker serves it through `/dev/fuse`. As before, it holds the key, and does everything as the job's user.

- `Mountpoint` is the mount. Only root can reach it. Bind-mount it into the job's namespace. It serves root and the job's user, and nobody else.
- It is always mounted `nosuid` and `nodev`. `read_only`, `noexec`, `path` and `show` work as above. `peer_uid` can only be the volume's user.
- With `report=true`, call `Unmount` once all of the job's processes have ended. If the mount is still used anywhere 5 seconds later, that is a failure, and whoever uses it gets errors from then on.
- End every process that could see the mount, not only the job's process group. Apptainer, for example, leaves a helper in a group of its own. HTCondor ends the job's whole cgroup.
- Every mount namespace on the host must receive unmounts from it: "slave" or "shared" propagation, as with `unshare --propagation slave`. A private one that was made while the volume was mounted keeps it in use.
- While Ceph does not answer, a process that uses the mount waits. Once it is killed, it ends within about 30 seconds.
- Never delete anything in `/run/kata-cephfs/volumes` by hand: what looks like a directory there can be a user's CephFS directory. The plugin itself deletes nothing in a mount.

Ordinary Docker containers can use such a volume, too. Add `volume-opt=fuse=true` to its `--mount` option, or to `DOCKER_VOLUME_DIR_xxx_MOUNT_OPTS` in HTCondor. `htcondor=true` works as it does under Kata. The container shares the host's kernel, so it is not isolated as a virtual machine is.

## Use without Docker's plugin

Start a broker by hand, as root, with a root-owned placeholder directory:

```
mkdir -m 0755 /run/example
/usr/libexec/cephfs-broker --placeholder /run/example \
    --uid 1001 --gid 1001 --groups 2000 --root /staging \
    --id staging --keyring /etc/ceph/ceph.client.staging.keyring \
    --run-as-uid "$(id -u cephfs-broker)" --run-as-gid "$(id -g cephfs-broker)"
```

Once it prints `READY`, bind-mount the placeholder into one container. The broker exits when the VM does, on SIGTERM, or if no VM connects within `--connect-timeout` seconds. Do not SIGKILL it: Ceph then keeps its locks and cached state until the session times out, and other clients of the same files wait.

### Without root

`virtiofsd-ceph` can also run as the job's user, for example for a virtual machine that libvirt starts. Give the broker that user's number with `--peer-uid`. It then accepts only that user, and hands the placeholder and its socket over to them. It does not take back a placeholder that it has given away, so make a new one for each broker.

Start `virtiofsd-ceph` with `--sandbox=namespace`. The placeholder must be in the shared directory or one level further down, not the shared directory itself. The broker leaves if nobody has looked at the placeholder within `--connect-timeout` seconds.

Where the host does not allow user namespaces, a launcher that runs as root can build the sandbox instead, and start `virtiofsd-ceph` in it as the job's user with `--sandbox=none`. Use this only as a fallback: `virtiofsd-ceph` then does not isolate itself, and relies on the launcher for that. The launcher must:

- give it its own mount, PID, network and IPC namespaces, and a root directory that holds only the shared directory, `/proc` and a read-only `/usr`;
- drop all capabilities and set `no_new_privs` before it starts `virtiofsd-ceph`;
- raise the open-file limit first, as the job's user cannot;
- add `squash-host` rules to `--translate-uid` and `--translate-gid` for every number except the job's, so that other owners and groups appear as 65534.

`--uid-map`, `--gid-map`, `--translate-uid` and `--translate-gid` apply to CephFS as they do to other directories. A file's owner or group that has no name in the user namespace appears as 65534.

With `--translate-gid`, all groups in the broker's `--groups` appear as the job's main group. The guest's kernel then allows its user what the job may do as a member of any of them. `ls -l` does not tell them apart, and a file cannot be moved from one to another in the guest.

## Security

Root in the guest can do no more in CephFS than the job's user can, because the broker checks every request.

A guest that takes over `virtiofsd-ceph` gets no key and no network, and in CephFS still only what the job's user can do. Its sandbox holds it to the VM's shared directory, which includes the other directories mounted into the container. There it can read and change files of any owner, as Kata's own virtiofsd can: that it otherwise works as the container's user holds only until then. An NFS server with `root_squash` does not stop it either, since it can claim to be any user. Where the host allows user namespaces, it is root only inside one, with no power over the rest of the host. Otherwise it logs `Continuing without a user namespace` and runs as the host's root with six capabilities.

A guest that goes on to take over `cephfs-broker` gets the key. Ceph's path restrictions cover metadata only: with the usual `allow rw tag cephfs data=<fs>` capability, that key can read and write all file data in the filesystem. `path` does not limit the key either. Use a separate key for these volumes, limited to the needed pools or namespaces. Give it no `s` flag, unless users should be able to make and delete snapshots through `.snap`.

On the host, the broker is an unprivileged process that cannot start programs, change files by name, or signal other processes. systemd shows it a read-only system without home directories. Where the kernel has Landlock, it can read only system directories and its Ceph configuration; otherwise it logs `continuing without Landlock`. It can reach any network address. To allow only Ceph's networks, and DNS servers if `ceph.conf` uses names, add to the plugin's command line:

```
--unit-property=IPAddressDeny=any --unit-property=IPAddressAllow=192.0.2.0/24
```

Root in the guest cannot make device files or set file capabilities in the container's own files. To allow both, add `--user-namespace=never` and `--modcaps=+mknod:+setfcap` to `virtio_fs_extra_args`.

## Behaviour to know about

- `df` shows the space of the whole share, even when `path` selects one directory.
- Symbolic links are resolved in the container. One that points outside the volume leads to the container's own files, or nowhere.
- Changes made by other clients can take about a second to appear (`--cache-timeout-ms`).
- File locks work between processes in the VM, not between VMs.
- If a broker dies, its volume returns `ENOTCONN` until the VM restarts.
- Writes are cached, as on other CephFS clients. If Ceph later refuses the data, for example because the pool is full, `fsync` and `close` report it.
- Appending finds the real end of the file even if another machine has moved it. As with `ceph-fuse`, two machines that append at the same instant can still overwrite each other's data.
- A file opened with `O_APPEND` cannot be mapped with `MAP_SHARED` on older guest kernels.
- POSIX ACLs that others have set are enforced, but the job cannot see or change them. The guest kernel checks the ordinary mode first, so an ACL cannot give a job more than the mode shows for its user and groups.
- The broker cannot close files in snapshots, deleted files that are still in use, or directories with a quota. If a VM has more than four times `MAX_FILES` of these in its cache, or 14 million files in all, it gets `ENFILE` until it drops some. The container's own files have a separate limit of about a million.
- Extended attributes need `--xattr` in `virtio_fs_extra_args`; only `user.*` can be set.

## Check a host

`check/vm-check` tests a share from inside a small VM, using Kata's QEMU and kernel but not Kata itself. It does not need the host's `vhost` module.

```
check/build-initramfs out/check && cp check/vm-check out/check/
out/check/vm-check --share STAGING --user alice    # on the host, as root
```

It writes only in a new directory in the share, which it removes. If the host has the share mounted too, it times the same work there.

## Development

```
docker build -t kata-cephfs-dev dev
docker build -t kata-cephfs-dev20 -f dev/Dockerfile.ceph20 dev
dev/run dev/test    # broker tests against a throwaway Ceph cluster
KATA_CEPHFS_IMAGE=kata-cephfs-dev20 dev/run dev/test # the same with the Ceph release of the packages
dev/run dev/e2e     # the same cluster, from inside a QEMU guest
dev/run dev/e2e --user-router # the same with virtiofsd-ceph run by the job's user
dev/plugin-test RPM # the packaged plugin with Docker and systemd on the EL release it is for
dev/htcondor-test RPM # Docker universe jobs in a small HTCondor pool, set up as above
dev/kata-test RPM KATA-RPM # a container under Kata; needs x86_64 with KVM
```

CI runs all of these. Publishing a GitHub release attaches that version's RPMs to it.
