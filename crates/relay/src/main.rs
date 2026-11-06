//! `dat-relay serve`: the ciphertext-only forwarder for remote phones.
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use dat_relay::{parse_rooms, Admission, AllowList, Limits};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(
    name = "dat-relay",
    about = "Forwards Noise ciphertext between a host and its phones"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Listen for hosts and phones (plain WS; put a TLS reverse proxy in front).
    Serve {
        /// Address to listen on; repeatable.
        #[arg(long, required = true)]
        listen: Vec<String>,
        /// Rooms (hosts with a control socket) at once.
        #[arg(long, default_value_t = 1000)]
        max_rooms: usize,
        /// Phones waiting for the host, per room.
        #[arg(long, default_value_t = 8)]
        max_pending: usize,
        /// Open sockets per client IP.
        #[arg(long, default_value_t = 32)]
        max_per_ip: usize,
        /// Seconds a phone waits for the host to dial in.
        #[arg(long, default_value_t = 10)]
        splice_timeout: u64,
        /// Seconds a leg of a pair may be silent before the pair is closed.
        #[arg(long, default_value_t = 180)]
        idle: u64,
        /// Take the client IP from the last X-Forwarded-For entry (only behind a reverse proxy).
        #[arg(long)]
        trust_forwarded: bool,
        /// Only this room may register (`dat remote relay show` prints it); repeatable.
        #[arg(long = "allow-room", value_name = "ROOM")]
        allow_room: Vec<String>,
        /// Rooms that may register, one per line (`#` comments); re-read on SIGHUP.
        #[arg(long, value_name = "PATH")]
        allow_rooms_file: Option<PathBuf>,
    },
}

/// The flag's rooms plus the file's.
fn rooms(flag: &[String], file: Option<&Path>) -> Result<Vec<String>> {
    let mut all = parse_rooms(&flag.join("\n")).context("--allow-room")?;
    if let Some(f) = file {
        let text = std::fs::read_to_string(f).with_context(|| format!("read {}", f.display()))?;
        all.extend(parse_rooms(&text).with_context(|| f.display().to_string())?);
    }
    Ok(all)
}

#[tokio::main]
async fn main() -> Result<()> {
    let Cmd::Serve {
        listen,
        max_rooms,
        max_pending,
        max_per_ip,
        splice_timeout,
        idle,
        trust_forwarded,
        allow_room,
        allow_rooms_file,
    } = Cli::parse().cmd;
    let admission = if allow_room.is_empty() && allow_rooms_file.is_none() {
        Admission::Open
    } else {
        let list = AllowList::new(rooms(&allow_room, allow_rooms_file.as_deref())?);
        eprintln!("allow-list: {} rooms", list.len());
        Admission::Rooms(list)
    };
    if let (Admission::Rooms(list), Some(file)) = (admission.clone(), allow_rooms_file) {
        let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .context("listen for SIGHUP")?;
        tokio::spawn(async move {
            while hup.recv().await.is_some() {
                // A file that doesn't parse keeps the list as it was.
                match rooms(&allow_room, Some(&file)) {
                    Ok(r) => {
                        list.set(r);
                        eprintln!("allow-list reloaded: {} rooms", list.len());
                    }
                    Err(e) => eprintln!("allow-list not reloaded: {e:#}"),
                }
            }
        });
    }
    let mut listeners = Vec::new();
    for a in &listen {
        let l = TcpListener::bind(a)
            .await
            .with_context(|| format!("listen on {a}"))?;
        eprintln!("listening on {}", l.local_addr()?);
        listeners.push(l);
    }
    let limits = Limits {
        max_rooms,
        max_pending,
        max_per_ip,
        splice_timeout: Duration::from_secs(splice_timeout),
        idle: Duration::from_secs(idle),
        trust_forwarded,
        admission,
    };
    dat_relay::run(listeners, limits).await
}
