use super::*;

#[test]
fn paired_deadlines_scale_with_size() {
    let rate = 64 << 10;
    let stall = Duration::from_secs(25);
    assert_eq!(scaled_encoded(stall, 1 << 20, rate), stall, "a 1 MiB line keeps 25 s");
    assert_eq!(scaled_encoded(stall, 4 << 20, rate).as_secs(), 64, "a 4 MiB line at the floor");
    let blob = scaled_encoded(Duration::from_secs(600), (256u64 << 20).div_ceil(3) * 4, rate); // ceil(5461.3)
    assert_eq!(blob.as_secs(), 5462, "a 256 MiB blob, as base64");
    assert_eq!(write_deadline(1 << 20, false), WRITE_STALL);
    assert_eq!(blob_deadline(1 << 20, false), Duration::from_secs(600));
    assert_eq!(write_deadline(4 << 20, false), WRITE_STALL, "ssh and command: never scale");
    assert_eq!(blob_deadline(256 << 20, false), Duration::from_secs(600));
    assert_eq!(write_deadline(4 << 20, true), scaled_encoded(WRITE_STALL, 4 << 20, PAIRED_RATE));
    assert_eq!(blob_deadline(256 << 20, true), scaled_encoded(Duration::from_secs(600), (256u64 << 20).div_ceil(3) * 4, PAIRED_RATE));
}

/// Bytes of one line arrive slowly: a paired connection whose clock moves stays up, a plain one dies.
#[tokio::test]
async fn a_paired_connection_lives_on_decrypted_bytes_not_lines() {
    for paired in [true, false] {
        let (ours, mut theirs) = tokio::io::duplex(1 << 16);
        let (r, w) = tokio::io::split(ours);
        let alive = paired.then(|| Arc::new(AtomicU64::new(now_ms())));
        let c = Conn::spawn(BufReader::new(Box::new(r)), Box::new(w), proto::VERSION, None, None, alive.clone(), None);
        let feed = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for _ in 0..25 {
                let _ = theirs.write_all(b"xxxx").await; // never a newline
                if let Some(a) = &alive {
                    a.store(now_ms(), Ordering::SeqCst)
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            theirs
        });
        tokio::time::sleep(SILENCE_LIMIT + Duration::from_secs(1)).await;
        assert_eq!(c.is_dead(), !paired, "paired: {paired}");
        c.kill();
        drop(feed.await.unwrap());
    }
}

/// The connector pings every 30 s and a slow outgoing line holds back the daemon's pong:
/// a paired connection's clock gets `PAIRED_SILENCE_LIMIT` (45 s), not `SILENCE_LIMIT`.
#[tokio::test]
async fn a_paired_connection_gets_the_longer_silence_limit() {
    assert!(PAIRED_SILENCE_LIMIT > SILENCE_LIMIT + Duration::from_secs(1));
    let (ours, _theirs) = tokio::io::duplex(1 << 16);
    let (r, w) = tokio::io::split(ours);
    let alive = Some(Arc::new(AtomicU64::new(now_ms())));
    let c = Conn::spawn(BufReader::new(Box::new(r)), Box::new(w), proto::VERSION, None, None, alive, None);
    tokio::time::sleep(SILENCE_LIMIT + Duration::from_millis(500)).await;
    assert!(!c.is_dead(), "past SILENCE_LIMIT, within the paired one");
    tokio::time::sleep(PAIRED_SILENCE_LIMIT - SILENCE_LIMIT + Duration::from_millis(500)).await;
    assert!(c.is_dead(), "past the paired silence limit");
    c.kill();
}

/// A 2 MiB line toward a reader at 512 KiB/s takes 4 s: past WRITE_STALL (2 s in tests), within the scaled 8 s.
#[tokio::test]
async fn a_paired_write_gets_the_scaled_deadline() {
    for paired in [true, false] {
        let (ours, theirs) = tokio::io::duplex(64 << 10);
        let (r, w) = tokio::io::split(ours);
        let alive = paired.then(|| Arc::new(AtomicU64::new(now_ms())));
        let c = Conn::spawn(BufReader::new(Box::new(r)), Box::new(w), proto::VERSION, None, None, alive.clone(), None);
        let (mut tr, mut tw) = tokio::io::split(theirs);
        // Reads the slow way: 64 KiB every 125 ms, 512 KiB/s.
        let reader = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = vec![0u8; 64 << 10];
            loop {
                if matches!(tr.read(&mut buf).await, Ok(0) | Err(_)) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(125)).await;
            }
        });
        // Keeps both silence clocks fresh, so only the write deadline can end the connection:
        // a complete line every 500 ms, and the paired clock every 100 ms.
        let keep = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for i in 0..60u64 {
                if i % 5 == 0 && tw.write_all(b"{\"pong\":1}\n").await.is_err() {
                    return;
                }
                if let Some(a) = &alive {
                    a.store(now_ms(), Ordering::SeqCst)
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        assert!(c.send(Msg::Error("e".repeat(2 << 20))).await);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(c.is_dead(), !paired, "paired: {paired}");
        c.kill();
        for h in [reader, keep] {
            h.abort();
            let _ = h.await;
        }
    }
}
