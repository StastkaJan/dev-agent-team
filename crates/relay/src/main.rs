//! `dat-relay serve`: the ciphertext-only forwarder for remote phones.
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use dat_relay::hosted::{load_state, TokensConfig};
use dat_relay::{
    parse_positive_size, parse_rate, parse_rooms, run_tokens, Admission, AllowList, Limits, Rate,
    Tokens,
};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(
    name = "dat-relay",
    version,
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
        /// Hosted mode: owners need an org token from this snapshot
        /// (`https://<org>/v1/relay/admission`, or http on loopback).
        #[arg(
            long,
            value_name = "URL",
            requires_all = ["admission_key_file", "state_dir"],
            conflicts_with_all = ["allow_room", "allow_rooms_file", "room_rate", "room_bytes_per_day"]
        )]
        admission_url: Option<String>,
        /// The relay service key (`dat-org admin relay-key`).
        #[arg(long, value_name = "PATH", requires = "admission_url")]
        admission_key_file: Option<PathBuf>,
        /// Where admission.json lives (created 0700).
        #[arg(long, value_name = "DIR", requires = "admission_url")]
        state_dir: Option<PathBuf>,
        /// Per-room rate in bytes/s (burst 8×): bytes, or K, M or G (binary, uppercase), e.g.
        /// 8M; self-hosted only.
        #[arg(long, value_name = "SIZE", value_parser = rate_arg)]
        room_rate: Option<Rate>,
        /// Per-room bytes per UTC day: bytes, or K, M or G (binary, uppercase), e.g. 10G;
        /// self-hosted only.
        #[arg(long, value_name = "SIZE", value_parser = size_arg)]
        room_bytes_per_day: Option<u64>,
    },
}

fn rate_arg(s: &str) -> Result<Rate, String> {
    parse_rate(s).map_err(|e| format!("{e:#}"))
}

fn size_arg(s: &str) -> Result<u64, String> {
    parse_positive_size(s).map_err(|e| format!("{e:#}"))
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

/// Hosted mode's settings; the key file's content is trimmed and never printed.
fn hosted_config(url: String, key_file: &Path, state_dir: &Path) -> Result<TokensConfig> {
    let key = std::fs::read_to_string(key_file)
        .with_context(|| format!("read {}", key_file.display()))?
        .trim()
        .to_string();
    let cfg = TokensConfig {
        admission_url: url,
        key,
        state_file: state_dir.join("admission.json"),
        every: Duration::from_secs(60),
    };
    cfg.check()?;
    Ok(cfg)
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
        admission_url,
        admission_key_file,
        state_dir,
        room_rate,
        room_bytes_per_day,
    } = Cli::parse().cmd;
    let mut hosted = None;
    let admission = if let (Some(url), Some(key_file), Some(dir)) =
        (admission_url, admission_key_file, state_dir)
    {
        let cfg = hosted_config(url, &key_file, &dir)?;
        let tokens = Tokens::new(dat_relay::system_clock());
        // Once, before serving (decision 12).
        load_state(&tokens, &cfg.state_file)?;
        eprintln!("hosted relay: admission from {}", cfg.admission_url);
        hosted = Some((tokens.clone(), cfg));
        Admission::Tokens(tokens)
    } else if allow_room.is_empty() && allow_rooms_file.is_none() {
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
        room_rate,
        room_bytes_per_day,
        clock: dat_relay::system_clock(),
    };
    match hosted {
        // Either ending ends the process.
        Some((tokens, cfg)) => tokio::select! {
            r = dat_relay::run(listeners, limits) => r,
            () = run_tokens(tokens, cfg) => anyhow::bail!("admission: the fetch loop ended"),
        },
        None => dat_relay::run(listeners, limits).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("dat-relay").chain(args.iter().copied()))
    }

    const URL: &str = "https://org.example/v1/relay/admission";

    #[test]
    fn hosted_flags_exclude_the_allow_list() {
        let hosted = [
            "serve",
            "--listen",
            "x",
            "--admission-url",
            URL,
            "--admission-key-file",
            "/k",
            "--state-dir",
            "/s",
        ];
        assert!(parse(&hosted).is_ok());
        for extra in [
            ["--allow-room", "AAAAAAAAAAAAAAAAAAAAAA"],
            ["--allow-rooms-file", "/rooms"],
        ] {
            let mut args = hosted.to_vec();
            args.extend(extra);
            assert_eq!(
                parse(&args).err().map(|e| e.kind()),
                Some(ErrorKind::ArgumentConflict),
                "{extra:?}"
            );
        }
    }

    #[test]
    fn hosted_mode_needs_the_key_file_and_the_state_dir() {
        for args in [
            &[
                "serve",
                "--listen",
                "x",
                "--admission-url",
                URL,
                "--state-dir",
                "/s",
            ][..],
            &[
                "serve",
                "--listen",
                "x",
                "--admission-url",
                URL,
                "--admission-key-file",
                "/k",
            ][..],
            &["serve", "--listen", "x", "--admission-key-file", "/k"][..],
        ] {
            assert_eq!(
                parse(args).err().map(|e| e.kind()),
                Some(ErrorKind::MissingRequiredArgument),
                "{args:?}"
            );
        }
    }

    #[test]
    fn the_key_file_is_trimmed_and_the_url_checked() {
        let d = tempfile::tempdir().unwrap();
        let k = d.path().join("key");
        std::fs::write(&k, "  the-key\n").unwrap();
        let c = hosted_config(URL.into(), &k, d.path()).unwrap();
        assert_eq!(c.key, "the-key");
        assert_eq!(c.state_file, d.path().join("admission.json"));
        assert!(
            hosted_config("http://org.example/v1/relay/admission".into(), &k, d.path()).is_err()
        );
        std::fs::write(&k, "\n").unwrap();
        assert!(
            hosted_config(URL.into(), &k, d.path()).is_err(),
            "empty key"
        );
    }

    #[test]
    fn room_rate_and_bytes_per_day_are_sizes_for_self_hosted_relays() {
        let base = ["serve", "--listen", "x"];
        let with = |extra: &[&str]| {
            let mut args = base.to_vec();
            args.extend(extra);
            parse(&args)
        };
        let Cmd::Serve {
            room_rate,
            room_bytes_per_day,
            ..
        } = with(&["--room-rate", "8M", "--room-bytes-per-day", "1G"])
            .unwrap()
            .cmd;
        assert_eq!(
            room_rate,
            Some(Rate {
                per_sec: 8 << 20,
                burst: 64 << 20
            })
        );
        assert_eq!(room_bytes_per_day, Some(1 << 30));
        for bad in [
            ["--room-rate", "0"],
            ["--room-rate", "8MB"],
            ["--room-bytes-per-day", "0"],
            ["--room-bytes-per-day=-1", "--room-rate=1K"],
        ] {
            assert_eq!(
                with(&bad).err().map(|e| e.kind()),
                Some(ErrorKind::ValueValidation),
                "{bad:?}"
            );
        }
        for flag in [["--room-rate", "8M"], ["--room-bytes-per-day", "1G"]] {
            let mut args = vec![
                "--admission-url",
                URL,
                "--admission-key-file",
                "/k",
                "--state-dir",
                "/s",
            ];
            args.extend(flag);
            assert_eq!(
                with(&args).err().map(|e| e.kind()),
                Some(ErrorKind::ArgumentConflict),
                "{flag:?}"
            );
        }
    }

    #[test]
    fn it_answers_version() {
        assert_eq!(
            parse(&["--version"]).err().map(|e| e.kind()),
            Some(ErrorKind::DisplayVersion)
        );
    }
}
