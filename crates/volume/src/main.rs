//! Docker volume plugin: gives each container its own cephfs-broker.
//!
//! Everything it knows is on disk or in systemd, so it can be restarted or
//! upgraded while containers run.

mod config;
mod delete;
mod fuse;
mod htcondor;
mod volume;

use clap::Parser;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::{env, process, thread};
use tiny_http::{Header, Request, Response, Server};

type Fallible<T> = Result<T, String>;

const MAX_BODY: u64 = 1 << 20;

/// Started by cephfs-volume-plugin.socket.
#[derive(Parser)]
#[command(version, about = "Docker volume plugin for CephFS in virtual machine containers")]
struct Opt {
    /// Describes the shares that volumes can use
    #[arg(long, default_value = "/etc/cephfs-broker.conf")]
    config: PathBuf,
    /// Holds a directory for each volume
    #[arg(long, default_value = "/run/cephfs-broker/volumes")]
    state: PathBuf,
    #[arg(long, default_value = "/usr/libexec/cephfs-broker")]
    broker: PathBuf,
    /// Unprivileged user that brokers run as
    #[arg(long, default_value = "cephfs-broker")]
    broker_user: String,
    /// Seconds to wait for Ceph; Docker itself gives up after 120
    #[arg(long, default_value_t = 90)]
    mount_timeout: u32,
    /// Seconds to wait for a volume's data to reach Ceph, for the htcondor and
    /// report options; Docker itself gives up after 60
    #[arg(long, default_value_t = 45)]
    unmount_timeout: u32,
    #[arg(long, default_value = "/run/docker.sock")]
    docker_socket: PathBuf,
    /// Most memory one broker may use, as systemd's MemoryMax
    #[arg(long, default_value = "4G")]
    memory_max: String,
    /// Extra systemd property for every broker, such as IPAddressDeny=any
    #[arg(long = "unit-property", value_name = "NAME=VALUE")]
    unit_properties: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Call {
    name: String,
    opts: Option<HashMap<String, String>>,
}

fn dispatch(volumes: &volume::Volumes, method: &str, call: Call) -> Fallible<Value> {
    let name = call.name.as_str();
    let describe = |name: &str, path: PathBuf| json!({ "Name": name, "Mountpoint": path });
    Ok(match method {
        "/Plugin.Activate" => json!({ "Implements": ["VolumeDriver"] }),
        "/VolumeDriver.Capabilities" => json!({ "Capabilities": { "Scope": "local" } }),
        "/VolumeDriver.Create" => {
            volumes.create(name, &call.opts.unwrap_or_default())?;
            json!({})
        }
        "/VolumeDriver.Mount" => json!({ "Mountpoint": volumes.mount(name)? }),
        "/VolumeDriver.Path" => json!({ "Mountpoint": volumes.get(name)? }),
        "/VolumeDriver.Get" => json!({ "Volume": describe(name, volumes.get(name)?) }),
        "/VolumeDriver.Unmount" => {
            volumes.unmount(name)?;
            json!({})
        }
        "/VolumeDriver.Remove" => {
            volumes.remove(name)?;
            json!({})
        }
        "/VolumeDriver.List" => {
            let all = volumes.list()?;
            json!({ "Volumes": all.into_iter().map(|(n, p)| describe(&n, p)).collect::<Vec<_>>() })
        }
        _ => return Err(format!("unknown method {method}")),
    })
}

fn serve(volumes: &volume::Volumes, mut request: Request) {
    let method = request.url().to_string();
    let mut body = String::new();
    let result = match request.as_reader().take(MAX_BODY).read_to_string(&mut body) {
        Err(e) => Err(e.to_string()),
        Ok(0) => dispatch(volumes, &method, Call::default()),
        Ok(_) => serde_json::from_str(&body)
            .map_err(|e| format!("bad request: {e}"))
            .and_then(|call| dispatch(volumes, &method, call)),
    };
    let reply = result.unwrap_or_else(|e| {
        let e = volume::one_line(&e);
        // Docker asks about volumes it has not created yet, so this is routine.
        if method != "/VolumeDriver.Get" {
            eprintln!("{method}: {e}");
        }
        json!({ "Err": e })
    });
    let kind = Header::from_bytes("Content-Type", "application/vnd.docker.plugins.v1.1+json").unwrap();
    let _ = request.respond(Response::from_string(reply.to_string()).with_header(kind));
}

/// The listening socket that systemd passes us.
fn listener() -> Fallible<UnixListener> {
    let ours = env::var("LISTEN_PID").is_ok_and(|pid| pid == process::id().to_string());
    if !ours || env::var("LISTEN_FDS").as_deref() != Ok("1") {
        return Err("must be started by systemd, through cephfs-volume-plugin.socket".into());
    }
    let fd = 3;
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        Ok(UnixListener::from_raw_fd(fd))
    }
}

fn run(opt: Opt) -> Fallible<()> {
    let server = Server::from_listener(listener()?, None).map_err(|e| e.to_string())?;
    let volumes = Arc::new(volume::Volumes::new(opt)?);
    for request in server.incoming_requests() {
        let volumes = volumes.clone();
        // A mount can take a while; others should not wait for it.
        thread::spawn(move || serve(&volumes, request));
    }
    Ok(())
}

fn main() {
    if let Err(e) = run(Opt::parse()) {
        eprintln!("cephfs-volume-plugin: {e}");
        process::exit(1);
    }
}
