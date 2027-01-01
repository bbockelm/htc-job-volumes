# Debug information is stripped into the usual -debuginfo packages.
%global kataconf %{_sysconfdir}/kata-containers/runtime-rs/config.d

Name:           htc-job-volumes
Version:        0.4.0
Release:        1%{?dist}
Summary:        Storage for jobs, with no more rights than the job's user
License:        Apache-2.0 AND BSD-3-Clause
Source0:        %{name}-%{version}.tar.gz
ExclusiveArch:  x86_64 aarch64
BuildRequires:  cargo, rust, gcc, clang-devel
BuildRequires:  libcephfs-devel, libseccomp-devel, libcap-ng-devel
BuildRequires:  systemd-rpm-macros

%description
Storage for jobs in containers and virtual machines, with no more rights than
the job's user has.

%package -n cephfs-broker
Summary:        CephFS volumes for jobs that must not get the Ceph key
Obsoletes:      kata-cephfs < 0.4.0
%{?systemd_requires}
%if 0%{?rhel} == 9
%{?sysusers_requires_compat}
%endif

%description -n cephfs-broker
cephfs-broker holds one job's CephFS mount and Ceph key. cephfs-volume-plugin
starts one for each Docker volume that needs it.

%package -n virtiofsd-job
Summary:        virtiofsd that works as the job's user
Obsoletes:      kata-cephfs < 0.4.0

%description -n virtiofsd-job
Serves the volumes of a virtual machine with the rights of the user whose job
runs in it, and the CephFS directories of cephfs-broker.

%package kata
Summary:        Have Kata Containers use virtiofsd-job
Requires:       virtiofsd-job%{?_isa} = %{version}-%{release}
Obsoletes:      kata-cephfs < 0.4.0

%description kata
Settings that have Kata Containers use virtiofsd-job in place of its own
virtiofsd.

%prep
%autosetup

%build
cargo build --release --locked --workspace

%install
install -D -m 0755 ${CARGO_TARGET_DIR:-target}/release/cephfs-broker %{buildroot}%{_libexecdir}/cephfs-broker
install -D -m 0755 ${CARGO_TARGET_DIR:-target}/release/virtiofsd-job %{buildroot}%{_libexecdir}/virtiofsd-job
install -D -m 0755 ${CARGO_TARGET_DIR:-target}/release/cephfs-volume-plugin %{buildroot}%{_libexecdir}/cephfs-volume-plugin
install -D -m 0644 -t %{buildroot}%{_unitdir} packaging/el/cephfs-volume-plugin.socket packaging/el/cephfs-volume-plugin.service
install -D -m 0644 packaging/el/cephfs.spec %{buildroot}%{_prefix}/lib/docker/plugins/cephfs.spec
install -D -m 0644 packaging/el/cephfs-broker.conf %{buildroot}%{_sysconfdir}/cephfs-broker.conf
install -D -m 0644 packaging/el/50-virtiofsd-job.toml %{buildroot}%{kataconf}/50-virtiofsd-job.toml
install -D -m 0644 packaging/el/sysusers.conf %{buildroot}%{_sysusersdir}/cephfs-broker.conf

%pre -n cephfs-broker
%if 0%{?rhel} == 9
%sysusers_create_compat %{_builddir}/%{name}-%{version}/packaging/el/sysusers.conf
%endif
# For the trigger below: both %%post and the old package turn the plugin off.
if [ $1 -eq 1 ] && systemctl is-enabled --quiet cephfs-volume-plugin.socket 2>/dev/null; then
	touch /run/cephfs-volume-plugin.was-enabled
fi
:

%post -n cephfs-broker
%systemd_post cephfs-volume-plugin.socket

%preun -n cephfs-broker
%systemd_preun cephfs-volume-plugin.socket cephfs-volume-plugin.service

%postun -n cephfs-broker
%systemd_postun_with_restart cephfs-volume-plugin.service

# After the package that this one replaces is gone. It leaves its configuration
# file behind if that was changed.
%triggerpostun -n cephfs-broker -- kata-cephfs < 0.4.0
old=%{_sysconfdir}/kata-cephfs.conf.rpmsave new=%{_sysconfdir}/cephfs-broker.conf
if [ $2 -eq 0 ] && [ -f $old ] && ! grep -q '^[^#]' $new; then
	mv $old $new && echo "$old is now $new"
fi
if [ -e /run/cephfs-volume-plugin.was-enabled ]; then
	rm /run/cephfs-volume-plugin.was-enabled
	systemctl daemon-reload
	systemctl enable --quiet --now cephfs-volume-plugin.socket
	# Until it restarts, Docker calls the plugin where it first found it.
	ln -sfn /run/cephfs-broker/plugin.sock /run/kata-cephfs/plugin.sock
fi
:

%files -n cephfs-broker
%license LICENSE-APACHE
%doc README.md
%{_libexecdir}/cephfs-broker
%{_libexecdir}/cephfs-volume-plugin
%{_unitdir}/cephfs-volume-plugin.socket
%{_unitdir}/cephfs-volume-plugin.service
%dir %{_prefix}/lib/docker
%dir %{_prefix}/lib/docker/plugins
%{_prefix}/lib/docker/plugins/cephfs.spec
%config(noreplace) %{_sysconfdir}/cephfs-broker.conf
%{_sysusersdir}/cephfs-broker.conf

%files -n virtiofsd-job
%license LICENSE-APACHE LICENSE-BSD-3-Clause
%doc README.md
%{_libexecdir}/virtiofsd-job

%files kata
%license LICENSE-APACHE
%dir %{_sysconfdir}/kata-containers
%dir %{_sysconfdir}/kata-containers/runtime-rs
%dir %{kataconf}
%config(noreplace) %{kataconf}/50-virtiofsd-job.toml

%changelog
* Fri Jan 01 2027 htc-job-volumes maintainers - 0.4.0-1
- Rename kata-cephfs to htc-job-volumes, and split it into cephfs-broker,
  virtiofsd-job and htc-job-volumes-kata
- Rename virtiofsd-ceph to virtiofsd-job, /etc/kata-cephfs.conf to
  /etc/cephfs-broker.conf, and /run/kata-cephfs to /run/cephfs-broker

* Fri Jan 01 2027 kata-cephfs maintainers - 0.3.0-1
- Add the fuse option, which mounts CephFS on the host for ordinary containers
  and other jobs that run there
- Never enter a mount when deleting a volume's directory

* Thu Dec 31 2026 kata-cephfs maintainers - 0.2.9-1
- Add the report option, for programs that call the volume plugin themselves:
  Unmount fails if data did not reach Ceph, or if the volume was still in use
- Keep the volume plugin's errors to one line of limited length

* Thu Dec 31 2026 kata-cephfs maintainers - 0.2.8-1
- Say in the README how much memory Kata's VMs need; no change in the programs

* Thu Dec 31 2026 kata-cephfs maintainers - 0.2.7-1
- Work on a container's other volumes as the user it runs as, not as root
- Add the nosuid, nodev and noexec options, and follow them on other volumes
- Work with a virtiofsd-ceph that runs as the job's user: add the peer_uid
  option, and translate the owners of files in CephFS as in other directories

* Thu Dec 31 2026 kata-cephfs maintainers - 0.2.6-1
- Close files that were not used lately instead of failing at a million
- MAX_FILES sets how many stay open
- Have the broker itself check that new names are free and that attributes may
  be read, and keep quotas in force whatever the guest forgets
- Refuse the htcondor option if the job does not run as the volume's user

* Thu Dec 31 2026 kata-cephfs maintainers - 0.2.5-1
- Add the MAX_FILES setting for shares
- Add the htcondor option, which has HTCondor run a job again if CephFS failed

* Thu Dec 31 2026 kata-cephfs maintainers - 0.2.4-1
- Run virtiofsd-ceph in a user namespace where the host allows it
- Stop guests from making device files and setting file capabilities on Kata's
  own shared files
- Confine cephfs-broker with systemd's sandboxing, Landlock, and a list of
  allowed system calls
- Add --unit-property to the plugin

* Thu Dec 31 2026 kata-cephfs maintainers - 0.2.3-1
- Add the path option, which mounts one directory of a share
- Add the show option, which hides directories the user cannot read

* Wed Dec 30 2026 kata-cephfs maintainers - 0.2.2-1
- Report writes that failed late from fsync and close
- Append at the end of the file even when another machine has moved it
- Keep the rest of a container working while Ceph does not answer
- Limit the memory of each broker, and how long starting and stopping can take
- Honour ACLs, and check requests more strictly
- Undo a mount that was interrupted by a restart of the plugin

* Wed Dec 30 2026 kata-cephfs maintainers - 0.2.1-1
- Add the READAHEAD_MB setting for shares
- Remove a volume when CephFS cannot be mounted for it

* Wed Dec 30 2026 kata-cephfs maintainers - 0.2.0-1
- Add the Docker volume plugin

* Wed Dec 30 2026 kata-cephfs maintainers - 0.1.0-1
- First package
