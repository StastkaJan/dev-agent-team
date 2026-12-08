use super::*;

#[tokio::test]
async fn a_room_rate_slows_the_faster_leg() {
    let (addr, _h) = start(Limits {
        room_rate: Some(Rate {
            per_sec: 32 << 10,
            burst: 32 << 10,
        }),
        ..limits()
    })
    .await;
    let (_ctl, phone, mut data) = pair(addr).await;
    let (mut phone, took) = carry(phone, &mut data, 5, 32 << 10).await;
    // The burst passes the first at once; each of the other four waits a 1 s refill.
    assert!(took >= Duration::from_millis(3500), "{took:?}");
    // Nothing was refused: the pair still carries the other way.
    data.send(Message::Binary(vec![1].into())).await.unwrap();
    assert_eq!(next_data(&mut phone).await, Message::Binary(vec![1].into()));
}

#[tokio::test]
async fn oversized_messages_keep_the_sustained_rate() {
    let (addr, _h) = start(Limits {
        room_rate: Some(Rate {
            per_sec: 8 << 10,
            burst: 8 << 10,
        }),
        ..limits()
    })
    .await;
    let (_ctl, phone, mut data) = pair(addr).await;
    let (_phone, took) = carry(phone, &mut data, 4, 32 << 10).await;
    // (4 × 32 KiB − 8 KiB) / 8 KiB/s = 15 s of debt; the last leaves after 12 s.
    assert!(took >= Duration::from_secs(11), "{took:?}");
}

/// Noon UTC.
const NOON: i64 = 1_900_108_800 - 12 * 3600;

async fn dial_room(addr: SocketAddr) -> Client {
    dial(addr, &format!("/v1/dial/{}", room(1))).await
}

#[tokio::test]
async fn the_daily_cap_closes_pairs_and_refuses_dialers_until_midnight() {
    let clock = TestClock::new(NOON);
    let (addr, _h) = start(Limits {
        room_bytes_per_day: Some(100_000),
        clock: clock.clock(),
        ..limits()
    })
    .await;
    let mut ctl = host(addr, 1).await;

    // From the dialer: the first message passes, the second goes over the cap.
    let mut phone = dial_room(addr).await;
    let id = incoming(&mut ctl).await;
    let mut data = dial_host(addr, &format!("/v1/room/{id}"), 1).await;
    for _ in 0..2 {
        phone
            .send(Message::Binary(vec![0; 64 << 10].into()))
            .await
            .unwrap();
    }
    assert!(matches!(next_data(&mut data).await, Message::Binary(b) if b.len() == 64 << 10));
    assert_eq!(
        closed(&mut data).await,
        Some(4402),
        "the owner hears the quota"
    );
    assert_eq!(closed(&mut phone).await, Some(4429), "the dialer is busy");
    let mut late = dial_room(addr).await;
    assert_eq!(
        closed(&mut late).await,
        Some(4429),
        "refused until midnight"
    );

    // At UTC midnight the room carries again; the control socket was never closed.
    clock.advance(12 * 3600);
    let mut phone = dial_room(addr).await;
    let id = incoming(&mut ctl).await;
    let mut data = dial_host(addr, &format!("/v1/room/{id}"), 1).await;
    // From the owner this time: still 4429 to the dialer and 4402 to the owner.
    for _ in 0..2 {
        data.send(Message::Binary(vec![0; 64 << 10].into()))
            .await
            .unwrap();
    }
    assert!(matches!(next_data(&mut phone).await, Message::Binary(b) if b.len() == 64 << 10));
    assert_eq!(closed(&mut phone).await, Some(4429));
    assert_eq!(closed(&mut data).await, Some(4402));
    let mut late = dial_room(addr).await;
    assert_eq!(closed(&mut late).await, Some(4429));
}

#[tokio::test]
async fn the_daily_cap_closes_the_rooms_other_pairs_too() {
    let (addr, _h) = start(Limits {
        room_bytes_per_day: Some(100_000),
        clock: TestClock::new(NOON).clock(),
        ..limits()
    })
    .await;
    let mut ctl = host(addr, 1).await;
    let mut pairs = Vec::new();
    for _ in 0..2 {
        let mut phone = dial_room(addr).await;
        let id = incoming(&mut ctl).await;
        let mut data = dial_host(addr, &format!("/v1/room/{id}"), 1).await;
        // Spliced once a message gets through.
        phone.send(Message::Binary(vec![7].into())).await.unwrap();
        assert_eq!(next_data(&mut data).await, Message::Binary(vec![7].into()));
        pairs.push((phone, data));
    }
    let (mut quiet_phone, mut quiet_data) = pairs.pop().unwrap();
    let (mut phone, mut data) = pairs.pop().unwrap();
    for _ in 0..2 {
        phone
            .send(Message::Binary(vec![0; 64 << 10].into()))
            .await
            .unwrap();
    }
    assert_eq!(closed(&mut data).await, Some(4402));
    assert_eq!(closed(&mut phone).await, Some(4429));
    // The other pair sent nothing more, and closes all the same.
    assert_eq!(closed(&mut quiet_data).await, Some(4402));
    assert_eq!(closed(&mut quiet_phone).await, Some(4429));
}

/// A `dat-relay serve` process on loopback, killed on drop; its stderr lines arrive on `log`.
struct Served {
    _child: tokio::process::Child,
    log: tokio::sync::mpsc::UnboundedReceiver<String>,
}

async fn serve_bin(args: &[&str]) -> (SocketAddr, Served) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_dat-relay"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let (tx, mut log) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(Some(l)) = lines.next_line().await {
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    let served = loop {
        let l = tokio::time::timeout(Duration::from_secs(10), log.recv())
            .await
            .expect("the relay never listened")
            .expect("the relay exited");
        if let Some(a) = l.strip_prefix("listening on ") {
            break a.parse().unwrap();
        }
    };
    (served, Served { _child: child, log })
}

impl Served {
    /// The first log line containing `want`, within 10 s.
    async fn line(&mut self, want: &str) -> String {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let l = self.log.recv().await.expect("the relay exited");
                if l.contains(want) {
                    return l;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no log line with {want:?}"))
    }
}

#[tokio::test]
async fn early_messages_are_charged() {
    // The real binary, for its log (its clock is the system's: a run across UTC midnight
    // would start a new day, which only lifts the cap).
    let (addr, mut relay) = serve_bin(&["--room-bytes-per-day", "10000"]).await;
    let mut ctl = host(addr, 1).await;
    let mut phone = dial_room(addr).await;
    // 16 KiB, all the early buffer takes, before the owner's data socket arrives.
    for i in 0..4u8 {
        phone
            .send(Message::Binary(vec![i; 4 << 10].into()))
            .await
            .unwrap();
    }
    let id = incoming(&mut ctl).await;
    // The only sleep here: it gives the relay time to read all four into its early buffer, so
    // none of them takes the ordinary path.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut data = dial_host(addr, &format!("/v1/room/{id}"), 1).await;
    // Exactly two fit under the cap; the third goes over it.
    let mut got = Vec::new();
    let code = loop {
        match next_data(&mut data).await {
            Message::Binary(b) => got.push(b[0]),
            Message::Close(f) => break f.map(|f| u16::from(f.code)),
            m => panic!("{m:?}"),
        }
    };
    assert_eq!((got, code), (vec![0, 1], Some(4402)));
    assert_eq!(closed(&mut phone).await, Some(4429));
    // The early bytes that were carried are counted.
    let line = relay.line("pair closed").await;
    assert!(
        line.ends_with("pair closed: room bytes per day, 8192 B to owner, 0 B from owner"),
        "{line}"
    );
}

#[tokio::test]
async fn a_bucket_wait_is_not_idleness() {
    let (addr, _h) = start(Limits {
        idle: Duration::from_millis(400),
        room_rate: Some(Rate {
            per_sec: 512,
            burst: 512,
        }),
        ..limits()
    })
    .await;
    let (_ctl, mut phone, mut data) = pair(addr).await;
    // The first empties the bucket; the second waits 1 s for it, more than `idle`.
    for i in 0..2u8 {
        phone
            .send(Message::Binary(vec![i; 512].into()))
            .await
            .unwrap();
    }
    for i in 0..2u8 {
        match next_data(&mut data).await {
            Message::Binary(b) => assert_eq!(b[0], i),
            m => panic!("{m:?}"),
        }
    }
    // Still open both ways.
    data.send(Message::Binary(vec![9].into())).await.unwrap();
    assert_eq!(next_data(&mut phone).await, Message::Binary(vec![9].into()));
}

#[tokio::test]
async fn a_bucket_wait_for_early_messages_is_not_idleness() {
    let (addr, _h) = start(Limits {
        idle: Duration::from_millis(400),
        room_rate: Some(Rate {
            per_sec: 512,
            burst: 512,
        }),
        ..limits()
    })
    .await;
    let mut ctl = host(addr, 1).await;
    let mut phone = dial(addr, &format!("/v1/phone/{}", room(1))).await;
    let id = incoming(&mut ctl).await;
    // Both are early: the second waits 1 s for the bucket, more than `idle`, before the pair
    // is watched.
    for i in 0..2u8 {
        phone
            .send(Message::Binary(vec![i; 512].into()))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut data = dial_host(addr, &format!("/v1/host/{id}"), 1).await;
    for i in 0..2u8 {
        match next_data(&mut data).await {
            Message::Binary(b) => assert_eq!(b[0], i),
            m => panic!("{m:?}"),
        }
    }
    // Still open both ways.
    data.send(Message::Binary(vec![9].into())).await.unwrap();
    assert_eq!(next_data(&mut phone).await, Message::Binary(vec![9].into()));
    phone.send(Message::Binary(vec![8].into())).await.unwrap();
    assert_eq!(next_data(&mut data).await, Message::Binary(vec![8].into()));
}

#[test]
fn the_pair_closed_line_names_the_bytes() {
    assert_eq!(
        dat_relay::closed_line("closed", 3, 5),
        "pair closed: closed, 3 B to owner, 5 B from owner"
    );
}
