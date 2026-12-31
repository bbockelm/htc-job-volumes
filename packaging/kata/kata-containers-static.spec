# Repackages the parts of upstream's release tarball that Docker with QEMU
# needs. Binaries are upstream's, unmodified, at the /opt/kata paths compiled
# into them.
%global __strip /bin/true
%global debug_package %{nil}
%global __brp_mangle_shebangs %{nil}
%global _build_id_links none
%global kernel 6.18.62-216
%global guest kata-ubuntu-resolute.image

Name:           kata-containers-static
Version:        4.5.0
Release:        2%{?dist}
Summary:        Kata Containers runtime (upstream static build, QEMU only)
License:        Apache-2.0 AND GPL-2.0-only
URL:            https://github.com/kata-containers/kata-containers
Source0:        %{url}/releases/download/%{version}/kata-static-%{version}-amd64.tar.zst
ExclusiveArch:  x86_64
BuildRequires:  zstd
Requires:       containerd.io
Conflicts:      kata-containers
AutoReqProv:    no

%description
Runs each container in its own virtual machine. Docker can use it as
"--runtime io.containerd.kata.v2" without further configuration.

%prep
%setup -q -c -T
echo "959bbddf993cfb1d6ea2be6f1247f580d0ce6a27e6e1f63a9622b0cb751e10ad  %{SOURCE0}" | sha256sum -c -
zstd -dc %{SOURCE0} | tar xf - \
    ./opt/kata/VERSION ./opt/kata/versions.yaml \
    ./opt/kata/runtime-rs/bin/containerd-shim-kata-v2 \
    ./opt/kata/bin/qemu-system-x86_64 \
    ./opt/kata/libexec/virtiofsd \
    ./opt/kata/share/kata-qemu \
    ./opt/kata/share/kata-containers/vmlinux-%{kernel} \
    ./opt/kata/share/kata-containers/vmlinux.container \
    ./opt/kata/share/kata-containers/%{guest} \
    ./opt/kata/share/kata-containers/kata-containers.img \
    ./opt/kata/share/defaults/kata-containers/runtime-rs/configuration-qemu-runtime-rs.toml

%install
mkdir -p %{buildroot}/opt %{buildroot}%{_bindir} %{buildroot}%{_sysconfdir}/kata-containers/runtime-rs/config.d
cp -a opt/kata %{buildroot}/opt/
chmod -R u+rwX,go+rX,go-w %{buildroot}/opt/kata
# The name containerd looks for on its PATH.
ln -s /opt/kata/runtime-rs/bin/containerd-shim-kata-v2 %{buildroot}%{_bindir}/containerd-shim-kata-v2
install -m 0644 opt/kata/share/defaults/kata-containers/runtime-rs/configuration-qemu-runtime-rs.toml \
    %{buildroot}%{_sysconfdir}/kata-containers/runtime-rs/configuration.toml

# Upstream adds 32 MB to a container's memory limit, less than the guest itself
# uses, and 0.2 CPUs, which rounds up to a whole one. With a CPU limit and no
# memory limit, the VM has only the added memory and cannot boot with 32 MB.
cat > %{buildroot}%{_sysconfdir}/kata-containers/runtime-rs/config.d/40-size.toml <<'EOT'
# What the VM gets on top of the container's own limits.
[hypervisor.qemu]
overhead_memory = 512
overhead_vcpus = 0.0
EOT

%files
%defattr(-,root,root,-)
/opt/kata
%{_bindir}/containerd-shim-kata-v2
%dir %{_sysconfdir}/kata-containers
%dir %{_sysconfdir}/kata-containers/runtime-rs
%dir %{_sysconfdir}/kata-containers/runtime-rs/config.d
%config(noreplace) %{_sysconfdir}/kata-containers/runtime-rs/configuration.toml
%config(noreplace) %{_sysconfdir}/kata-containers/runtime-rs/config.d/40-size.toml

%changelog
* Thu Dec 31 2026 kata-cephfs maintainers - 4.5.0-2
- Give the VM more memory than the container's limit, and as many CPUs

* Wed Dec 30 2026 kata-cephfs maintainers - 4.5.0-1
- Package upstream 4.5.0
