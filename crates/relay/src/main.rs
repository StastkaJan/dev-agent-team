//! `dat-relay serve`: the ciphertext-only forwarder for remote phones.
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use dat_relay::Limits;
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
        /// Seconds without traffic before a spliced pair is closed.
        #[arg(long, default_value_t = 180)]
        idle: u64,
        /// Take the client IP from the last X-Forwarded-For entry (only behind a reverse proxy).
        #[arg(long)]
        trust_forwarded: bool,
    },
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
    } = Cli::parse().cmd;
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
    };
    dat_relay::run(listeners, limits).await
}
