//! A hosted relay (`Admission::Tokens`): owner sockets need an org token from the snapshot.
#[path = "../common/mod.rs"]
mod common;

use common::*;
use dat_org::testing::TestOrg;
use dat_org::{
    clock::TestClock,
    token,
    wire::{AdmissionToken, RelayQuotas, Snapshot},
};
use dat_relay::hosted::{run_tokens, TokensConfig};
use dat_relay::{Admission, Limits, Tokens};
use futures_util::SinkExt;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

mod fetch;
mod snapshot;
mod state_file;
mod url;
mod usage;

const T0: i64 = 1_900_000_000;

fn tok(n: u8) -> String {
    format!(
        "dat_org_oaaaaaaaaaaaa_{}",
        std::iter::repeat_n(char::from(b'a' + n), 52).collect::<String>()
    )
}

/// An org id as dat-org makes them (`o` + 12 base32 characters) for a short name: `o1` is
/// `oaaaaaaaaaaab`.
fn org_id(short: &str) -> String {
    let tail: String = short
        .chars()
        .skip(1)
        .map(|c| char::from(b'a' + c.to_digit(10).unwrap_or(0) as u8))
        .collect();
    format!("o{tail:a>12}")
}

fn entry(n: u8, org: &str, expires_at: Option<i64>) -> AdmissionToken {
    AdmissionToken {
        hash: token::hash(&tok(n)),
        id: format!("taaaaaaaaaaa{}", char::from(b'a' + n)),
        org: org_id(org),
        quotas: RelayQuotas::default(),
        expires_at,
    }
}

fn snap(tokens: Vec<AdmissionToken>) -> Snapshot {
    Snapshot {
        issued_at: T0,
        tokens,
    }
}

async fn hosted(tokens: Tokens) -> std::net::SocketAddr {
    start(Limits {
        admission: Admission::Tokens(tokens),
        ..limits()
    })
    .await
    .0
}

fn bearer(t: &str) -> String {
    format!("Bearer {t}")
}

/// An owner control socket for secret `n` with bearer `t`.
async fn owner_with(addr: std::net::SocketAddr, n: u8, t: &str) -> Client {
    dial_with(
        addr,
        "/v1/room",
        &[
            ("x-dat-relay-secret", &secret(n)),
            ("authorization", &bearer(t)),
        ],
    )
    .await
}

fn tokens(clock: &TestClock) -> Tokens {
    Tokens::with_timing(
        clock.clock(),
        Duration::from_secs(600),
        Duration::from_millis(20),
    )
}

/// A dialer for room `n` and the owner's data socket for it (secret `n`, bearer `t`).
async fn splice_through(
    addr: std::net::SocketAddr,
    ctl: &mut Client,
    n: u8,
    t: &str,
) -> (Client, Client) {
    let phone = dial(addr, &format!("/v1/dial/{}", room(n))).await;
    let id = incoming(ctl).await;
    let data = dial_with(
        addr,
        &format!("/v1/room/{id}"),
        &[
            ("x-dat-relay-secret", &secret(n)),
            ("authorization", &bearer(t)),
        ],
    )
    .await;
    (phone, data)
}

/// Polls `f` every 20 ms for up to 5 s; panics after.
async fn wait_until(f: impl Fn() -> bool) {
    for _ in 0..250 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not met within 5 s");
}

/// A Tokens relay fed by `o` every 100 ms; the third value is the fetch-and-report task.
/// Returns once the first snapshot is installed and saved.
async fn hosted_by(
    o: &TestOrg,
    state: &std::path::Path,
) -> (std::net::SocketAddr, Tokens, tokio::task::JoinHandle<()>) {
    hosted_every(o, state, Duration::from_millis(100)).await
}

/// `hosted_by`, fetching every `every`.
async fn hosted_every(
    o: &TestOrg,
    state: &std::path::Path,
    every: Duration,
) -> (std::net::SocketAddr, Tokens, tokio::task::JoinHandle<()>) {
    let t = Tokens::with_timing(
        o.clock.clock(),
        Duration::from_secs(600),
        Duration::from_millis(20),
    );
    let cfg = TokensConfig {
        admission_url: format!("{}{}", o.url, dat_org::wire::ADMISSION_PATH),
        key: o.relay_key.clone(),
        state_file: state.join("relay-state/admission.json"),
        every,
    };
    let file = cfg.state_file.clone();
    dat_relay::hosted::load_state(&t, &cfg.state_file).unwrap(); // once, as main does
    let j = tokio::spawn(run_tokens(t.clone(), cfg));
    // The file alone doesn't tell: the usage loop may have saved it before the first snapshot.
    let saved = || {
        let bytes = std::fs::read(&file).unwrap_or_default();
        serde_json::from_slice::<dat_relay::hosted::StateFile>(&bytes).is_ok_and(|f| f.snapshot.is_some())
    };
    wait_until(|| t.loaded().is_some() && saved()).await;
    (hosted(t.clone()).await, t, j)
}

fn read_state(p: &std::path::Path) -> dat_relay::hosted::StateFile {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn write_state(p: &std::path::Path, f: &dat_relay::hosted::StateFile) {
    std::fs::write(p, serde_json::to_vec(f).unwrap()).unwrap();
}

/// Quotas from the owner token's snapshot entry (spec §7.3, plan decisions 3, 6-8).
mod quota;
