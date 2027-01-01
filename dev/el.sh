# Sourced by the tests that need Docker and systemd on Enterprise Linux, with the
# path of the cephfs-broker package as $1, and the others next to it. Starts a
# throwaway cluster in $id-ceph and an EL host of the package's version in
# $id-el; both go away on exit. $more adds lines to the host's Dockerfile, and
# $flavor names the result.
rpm=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
here=$(cd "$(dirname "$0")/.." && pwd)
id=kcfs-plugin-$$
flavor=${flavor:-docker}
el=$(expr "$rpm" : '.*\.el\([0-9]*\)\.')
cleanup() {
	docker rm -f -v $id-ceph $id-el >/dev/null 2>&1 || true
	docker network rm $id >/dev/null 2>&1 || true
}
trap cleanup EXIT
docker network create $id >/dev/null
docker run -d --init --name $id-ceph --network $id --ulimit nofile=1048576 --shm-size 1g \
	-v "$here":/work:ro job-volumes-dev sleep 1800 >/dev/null
{ cat <<'DOCKERFILE'; echo "$more"; } | docker build -q -t job-volumes-el$el-$flavor --build-arg EL=$el - >/dev/null
ARG EL
FROM debian:trixie-slim AS qemu
RUN apt-get -qq update && apt-get -qq install -y --no-install-recommends qemu-system-x86 >/dev/null 2>&1
FROM almalinux:$EL
COPY --from=qemu / /deb/
RUN dnf -q -y install epel-release centos-release-ceph-tentacle && \
    curl -sSfo /etc/yum.repos.d/docker-ce.repo https://download.docker.com/linux/centos/docker-ce.repo && \
    dnf -q -y install systemd docker-ce-29.10.2 libcephfs2 libseccomp libcap-ng python3 iptables-nft procps-ng ceph-fuse && \
    systemctl enable docker && mkdir -p /etc/docker && \
    echo '{"storage-driver": "overlay2"}' > /etc/docker/daemon.json
CMD ["/sbin/init"]
DOCKERFILE
mounts=
for name in cephfs-broker virtiofsd-job htc-job-volumes-kata; do
	mounts="$mounts -v $(dirname "$rpm")/$name-${rpm##*/cephfs-broker-}:/tmp/$name.rpm:ro"
done
# Privileged, for Docker inside Docker.
docker run -d --name $id-el --hostname ep.example.test --network $id --privileged --cgroupns private --shm-size 4g -v /var/lib/docker -v /var/lib/containerd \
	-v "$here/dev":/dev-scripts:ro $mounts job-volumes-el$el-$flavor >/dev/null
docker exec $id-ceph sh -c 'dev/ceph-start && python3 dev/populate.py' >/dev/null 2>&1
docker exec $id-ceph tar c -C /etc ceph | docker exec -i $id-el tar x -C /etc
