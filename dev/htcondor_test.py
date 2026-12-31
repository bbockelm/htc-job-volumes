"""Runs in the Enterprise Linux container of dev/htcondor-test."""
import glob, json, os, re, shlex, socket, subprocess, sys, time

from nfs import Nfs

KATA = os.path.exists("/tmp/kata.rpm")
JOBS = "/home/alice"
HERS = "/staging/a/alice"


def run(*cmd, ok=True, user=None):
    if user:
        cmd = ["runuser", "-u", user, "--", *cmd]
    p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=300)
    if ok and p.returncode != 0:
        sys.exit(f"{' '.join(cmd)}: exit {p.returncode}\n{p.stdout}")
    return p.stdout.strip()


def give_up(what):
    print(f"FAIL {what}")
    print(run("condor_q", "-all", "-af:h", "ClusterId", "JobStatus", "HoldReason", "VacateReason", ok=False))
    print(run("condor_status", "-af:h", "Name", "State", "HasDocker", "DockerOfflineReason", ok=False))
    for log in ("StartLog", "StarterLog*", "ShadowLog"):
        for path in glob.glob("/var/log/condor/" + log):
            print(f"== {path}\n" + "".join(open(path, errors="replace").readlines()[-60:]))
    print(run("journalctl", "-n", "40", "--no-pager", ok=False))
    sys.exit(1)


def wait(what, test, seconds=90):
    end = time.time() + seconds
    while not (result := test()):
        if time.time() > end:
            give_up("timed out: " + what)
        time.sleep(0.3)
    return result


def check(what, want, got):
    if want != got:
        print(f"wanted {want!r}, got {got!r}")
        give_up(what)
    print("ok", what, flush=True)


def configure():
    """Everything between ``` in the README's part on HTCondor."""
    text = open("/tmp/README.md").read()
    part = text[text.index("## Use with HTCondor"):text.index("## Use without Docker's plugin")]
    blocks = re.findall(r"^```\n(.*?)^```$", part, re.S | re.M)
    readme = "\n".join(blocks)
    for name in ("CEPH_STAGING_MOUNT_IF", "CEPH_PROJECTS_MOUNT_OPTS", "SYSTEM_PERIODIC_HOLD_StarterErrors"):
        assert name in readme, name
    # Faster than an administrator wants it.
    readme, n = re.subn(r"(NumVacatesByReason.StarterError > )5", r"\g<1>1", readme)
    # KVM inside a VM cannot do --cpus, and without Kata there is no such runtime.
    readme, m = re.subn(r"^(DOCKER_EXTRA_ARGUMENTS = .*?) --runtime=\S+ --cpus=4$", r"\1 " + ("--runtime=io.containerd.kata.v2" if KATA else ""), readme, flags=re.M)
    assert (n, m) == (1, 1), readme
    # The home directories.
    create = re.search(r"^docker volume create .*$", text, re.M)[0]
    assert "nfs.example.org" in create and "device=:/home" in create, create
    run(*shlex.split(create.replace("nfs.example.org", "127.0.0.1").replace("nosuid", "nosuid,soft").replace(":/home", ":/")))
    with open("/etc/condor/config.d/50-test", "w") as f:
        f.write("""use role : personal
CONDOR_HOST = $(IP_ADDRESS)
NETWORK_HOSTNAME = ep.example.test
UID_DOMAIN = example.test
STARTER_ALLOW_RUNAS_OWNER = True
NEGOTIATOR_INTERVAL = 2
NEGOTIATOR_CYCLE_DELAY = 1
NEGOTIATOR_MIN_INTERVAL = 1
SCHEDD_INTERVAL = 3
UPDATE_INTERVAL = 5
PERIODIC_EXPR_INTERVAL = 2
SYSTEM_PERIODIC_HOLD_NAMES =
DOCKER_VOLUMES =
DOCKER_MOUNT_VOLUMES =
DOCKER_EXTRA_ARGUMENTS =
HasReference = True
STARTD_ATTRS = $(STARTD_ATTRS) HasReference
""" + readme)


def submit(name, script, runs=1):
    d = f"{JOBS}/{name}"
    os.makedirs(d)
    with open(f"{d}/job", "w") as f:
        f.write(f"""universe = docker
docker_image = busybox
executable = /bin/sh
transfer_executable = false
arguments = "-c '{script}'"
output = out
error = err
log = log
should_transfer_files = yes
when_to_transfer_output = on_exit
transfer_output_files = result
request_cpus = 1
request_memory = 256MB
request_disk = 100MB
queue
""")
    run("chown", "-R", "alice:", d)
    return run(
        "sh", "-c", f"cd {d} && exec runuser -u alice -- condor_submit -terse job").split(" ")[0]


def ad(job):
    found = json.loads(run("condor_q", job, "-json") or "[]") or json.loads(run("condor_history", job, "-json", "-limit", "1") or "[]")
    return found[0] if found else {}


def brokers():
    return run("systemctl", "list-units", "--plain", "--no-legend", "--state=active", "cephfs-volume-*.service").split("\n")


def broker(job, kind="staging"):
    """The unit of a job's broker, once its container runs."""
    number = job.replace(".", "_")
    return wait(f"broker of {job}", lambda: next((u.split()[0] for u in brokers() if f"{kind}_" in u and f"_{number}_" in u), None))


def pid(unit):
    return int(run("systemctl", "show", "-P", "MainPID", unit))


def started(job, times=1):
    wait(f"start {times} of {job}", lambda: ad(job).get("NumShadowStarts", 0) >= times and ad(job).get("JobStatus") == 2)
    unit = broker(job)
    if not KATA:
        # Until something connects, the broker expects a VM to come.
        s = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        s.connect(f"/run/kata-cephfs/volumes/{unit[len('cephfs-volume-'):-len('.service')]}/mnt/.cephfs-broker.sock")
        vms.append(s)
    # Without CephFS, Kata cannot create the container, and HTCondor holds the job.
    name = f"HTCJob{job.replace('.', '_')}_"
    wait(f"container of {job}", lambda: run("docker", "ps", "-q", "--filter", f"name={name}", "--filter", "status=running"))
    return unit


def done(job):
    return wait(f"end of {job}", lambda: (a := ad(job)).get("JobStatus") in (4, 5) and a)


vms = []
wait("docker", lambda: run("systemctl", "is-active", "docker", ok=False) == "active")
run("rpm", "-i", "/tmp/kata-cephfs.rpm", *(["/tmp/kata.rpm"] if KATA else []))
run("groupadd", "-g", "2000", "project")
run("useradd", "-m", "-u", "1001", "-G", "project", "alice")
os.chmod(JOBS, 0o755)
with open("/etc/kata-cephfs.conf", "a") as f:
    for share in ("STAGING", "PROJECTS"):
        f.write(f"{share}_PATH = /{share.lower()}\n{share}_CEPH_CLIENT = admin\n{share}_CEPH_FS = cephfs\n"
                f"{share}_CEPH_KEYRING = /etc/ceph/ceph.client.admin.keyring\n")
run("systemctl", "enable", "--now", "cephfs-volume-plugin.socket")
run("docker", "pull", "-q", "busybox")
os.makedirs("/tmp/nfs")
nfs = Nfs("/tmp/nfs", {"alice": 1001, "bob": 1002})
os.makedirs("/srv/reference")
with open("/srv/reference/genome", "w") as f:
    f.write("reference")
configure()
run("systemctl", "restart", "condor")
wait("a slot with Docker", lambda: run("condor_status", "-const", "HasDocker", "-af", "Name", ok=False).startswith("slot"))
print(run("condor_version").splitlines()[0], "with Kata" if KATA else "without Kata")

# A job for which all goes well.
use = f"sleep 4; cat {HERS}/input > result && echo written > {HERS}/output && ls /projects > projects && cat projects" if KATA else "sleep 4; echo fine > result"
home = "ls /home > /home/alice/homes; cat /reference/genome > /home/alice/copy; touch /reference/x || echo kept > /home/alice/kept"
good = submit("good", f"{home}; {use}; id -u")
unit = started(good)
args = open(f"/proc/{pid(unit)}/cmdline").read().split("\0")
check("the broker serves the user's own directory", (True, True, True), tuple(a in args for a in ("--uid=1001", "--root=/staging", "--path=a/alice")))
args = open(f"/proc/{pid(broker(good, 'projects'))}/cmdline").read().split("\0")
check("the broker shows the user's projects", (True, True), tuple(a in args for a in ("--root=/projects", "--show=user+group")))
end = done(good)
check("the job succeeds at the first attempt", (4, 0, 1), (end["JobStatus"], end.get("ExitCode"), end["NumShadowStarts"]))
check("results come back", "from CephFS" if KATA else "fine", open(f"{JOBS}/good/result").read().strip())
said = open(f"{JOBS}/good/out").read().split()
check("the job runs as its owner", "1001", said[-1])
check("the job has its user's home directory only", "alice", run("cat", nfs.mnt + "/alice/homes", user="alice"))
check("the job reads shared data", "reference", run("cat", nfs.mnt + "/alice/copy", user="alice"))
check("shared data is read-only", "kept", run("cat", nfs.mnt + "/alice/kept", user="alice"))
check("files on NFS belong to the user", {1001}, {os.lstat(f"{nfs.export}/alice/{n}").st_uid for n in os.listdir(nfs.export + "/alice")})
if KATA:
    check("the job sees only the user's projects", ["hers", "ours"], sorted(said[:-1]))

# The broker dies, and the job neither notices nor cares.
bad = submit("bad", "echo attempt; sleep 6; echo done > result; exit 0")
os.kill(pid(started(bad)), 9)
wait("eviction", lambda: ad(bad).get("NumVacatesByReason", {}).get("StarterError") == 1)
now = ad(bad)
check("HTCondor knows why", True, "its broker died" in now.get("VacateReason", ""))
check("results of the failed attempt are dropped", False, os.path.exists(f"{JOBS}/bad/result"))
started(bad, 2)
end = done(bad)
check("the second attempt counts", (4, 0, 2, "done"), (end["JobStatus"], end.get("ExitCode"), end["NumShadowStarts"], open(f"{JOBS}/bad/result").read().strip()))

# It happens every time.
worse = submit("worse", "sleep 6; echo done > result")
for attempt in range(1, 7):
    os.kill(pid(started(worse, attempt)), 9)
    wait(f"eviction {attempt}", lambda: ad(worse).get("NumVacatesByReason", {}).get("StarterError") == attempt)
    # The job may start again before the schedd looks at it.
    after = wait("a hold or a new start", lambda: (a := ad(worse)) and (a["JobStatus"] == 5 or a["NumShadowStarts"] > attempt) and a)
    if after["JobStatus"] == 5:
        break
end = done(worse)
print(end.get("HoldReason"))
check("the job is held in the end", (5, True), (end["JobStatus"], "Failed too often on execution points" in end.get("HoldReason", "") and "its broker died" in end["HoldReason"]))
for s in vms:
    s.close()
wait("volumes gone", lambda: not os.listdir("/run/kata-cephfs/volumes"))
prune = re.search(r"^docker container prune .*$", open("/tmp/README.md").read(), re.M)[0].replace("1h", "0s")
run(*prune.split())
check("nothing is left behind", ("", "nfs_home"), (run("docker", "ps", "-aq"), run("docker", "volume", "ls", "-q")))
run("docker", "volume", "rm", "nfs_home")
nfs.stop()
