//! In-process tests of dat-relay with raw tokio-tungstenite clients.
use dat_relay::{run, Limits};
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

const ROOM: &str = "AAAAAAAAAAAAAAAAAAAAAA";
const ROOM2: &str = "BBBBBBBBBBBBBBBBBBBBBB";

fn limits() -> Limits {
    Limits {
        splice_timeout: Duration::from_secs(5),
        idle: Duration::from_secs(30),
        ..Limits::default()
    }
}

async fn start(limits: Limits) -> (SocketAddr, JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let h = tokio::spawn(async move {
        let _ = run(vec![l], limits).await;
    });
    (addr, h)
}

async fn dial(addr: SocketAddr, path: &str) -> Client {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}{path}"))
        .await
        .expect("connect");
    ws
}

/// The server registers a socket after the upgrade, so give it a moment.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

/// The close code the server ends the socket with; None for an abrupt end.
async fn closed(ws: &mut Client) -> Option<u16> {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("socket neither closed nor sent anything");
        match m {
            Some(Ok(Message::Close(f))) => return f.map(|f| u16::from(f.code)),
            Some(Ok(_)) => continue,
            _ => return None,
        }
    }
}

async fn incoming(ctl: &mut Client) -> String {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ctl.next())
            .await
            .expect("no incoming")
            .expect("control closed")
            .expect("control error");
        let t = match m {
            Message::Ping(_) => continue,
            Message::Text(t) => t,
            m => panic!("expected text, got {m:?}"),
        };
        let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
        return v["incoming"].as_str().expect("incoming id").to_string();
    }
}

/// A host control socket, a phone and the host's data socket for it.
async fn pair(addr: SocketAddr) -> (Client, Client, Client) {
    let mut ctl = dial(addr, &format!("/v1/host/{ROOM}")).await;
    settle().await;
    let phone = dial(addr, &format!("/v1/phone/{ROOM}")).await;
    let id = incoming(&mut ctl).await;
    let host = dial(addr, &format!("/v1/host/{ROOM}/{id}")).await;
    (ctl, phone, host)
}

#[tokio::test]
async fn splices_three_binary_messages_each_way_in_order() {
    let (addr, _h) = start(limits()).await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    for i in 0..3u8 {
        phone
            .send(Message::Binary(vec![i, 1, 2].into()))
            .await
            .unwrap();
    }
    for i in 0..3u8 {
        match host.next().await.unwrap().unwrap() {
            Message::Binary(b) => assert_eq!(&b[..], &[i, 1, 2]),
            m => panic!("{m:?}"),
        }
    }
    for i in 0..3u8 {
        host.send(Message::Binary(vec![9, i].into())).await.unwrap();
    }
    for i in 0..3u8 {
        match phone.next().await.unwrap().unwrap() {
            Message::Binary(b) => assert_eq!(&b[..], &[9, i]),
            m => panic!("{m:?}"),
        }
    }
}

#[tokio::test]
async fn forwards_the_close_code_of_one_side() {
    let (addr, _h) = start(limits()).await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    host.send(Message::Close(Some(
        tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: 4401.into(),
            reason: "unknown device".into(),
        },
    )))
    .await
    .unwrap();
    assert_eq!(closed(&mut phone).await, Some(4401));
}

#[tokio::test]
async fn a_text_frame_on_a_data_socket_closes_the_pair() {
    let (addr, _h) = start(limits()).await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    phone.send(Message::Text("hi".into())).await.unwrap();
    assert_eq!(closed(&mut phone).await, Some(1003));
    assert!(closed(&mut host).await.is_some());
}

#[tokio::test]
async fn no_host_is_4404() {
    let (addr, _h) = start(limits()).await;
    let mut phone = dial(addr, &format!("/v1/phone/{ROOM}")).await;
    assert_eq!(closed(&mut phone).await, Some(4404));
}

#[tokio::test]
async fn a_newer_host_replaces_the_older_with_4409() {
    let (addr, _h) = start(limits()).await;
    let mut old = dial(addr, &format!("/v1/host/{ROOM}")).await;
    settle().await;
    let mut new = dial(addr, &format!("/v1/host/{ROOM}")).await;
    assert_eq!(closed(&mut old).await, Some(4409));
    settle().await;
    // The new one is live.
    let _phone = dial(addr, &format!("/v1/phone/{ROOM}")).await;
    incoming(&mut new).await;
}

#[tokio::test]
async fn a_host_that_never_dials_in_times_the_phone_out() {
    let (addr, _h) = start(Limits {
        splice_timeout: Duration::from_millis(300),
        ..limits()
    })
    .await;
    let mut ctl = dial(addr, &format!("/v1/host/{ROOM}")).await;
    settle().await;
    let mut phone = dial(addr, &format!("/v1/phone/{ROOM}")).await;
    incoming(&mut ctl).await;
    assert_eq!(closed(&mut phone).await, Some(4408));
}

#[tokio::test]
async fn too_many_pending_phones_get_4429() {
    let (addr, _h) = start(Limits {
        max_pending: 1,
        ..limits()
    })
    .await;
    let _ctl = dial(addr, &format!("/v1/host/{ROOM}")).await;
    settle().await;
    let _first = dial(addr, &format!("/v1/phone/{ROOM}")).await;
    settle().await;
    let mut second = dial(addr, &format!("/v1/phone/{ROOM}")).await;
    assert_eq!(closed(&mut second).await, Some(4429));
}

#[tokio::test]
async fn too_many_rooms_get_4429() {
    let (addr, _h) = start(Limits {
        max_rooms: 1,
        ..limits()
    })
    .await;
    let _a = dial(addr, &format!("/v1/host/{ROOM}")).await;
    settle().await;
    let mut b = dial(addr, &format!("/v1/host/{ROOM2}")).await;
    assert_eq!(closed(&mut b).await, Some(4429));
}

#[tokio::test]
async fn a_bad_room_is_4400() {
    let (addr, _h) = start(limits()).await;
    for p in [
        "/v1/phone/short",
        "/v1/host/short",
        "/v1/phone/AAAAAAAAAAAAAAAAAAAAA!",
        "/v1/host/AAAAAAAAAAAAAAAAAAAAAA/not-an-id",
    ] {
        let mut ws = dial(addr, p).await;
        assert_eq!(closed(&mut ws).await, Some(4400), "{p}");
    }
}

#[tokio::test]
async fn an_unknown_path_is_refused_at_the_upgrade() {
    let (addr, _h) = start(limits()).await;
    assert!(tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .is_err());
    assert!(
        tokio_tungstenite::connect_async(format!("ws://{addr}/v2/host/{ROOM}"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_unknown_connection_id_is_4404() {
    let (addr, _h) = start(limits()).await;
    let mut ws = dial(addr, &format!("/v1/host/{ROOM}/{ROOM2}")).await;
    assert_eq!(closed(&mut ws).await, Some(4404));
}

#[tokio::test]
async fn an_oversize_message_closes_the_connection() {
    let (addr, _h) = start(limits()).await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    phone
        .send(Message::Binary(vec![0u8; 70_000].into()))
        .await
        .unwrap();
    let c = closed(&mut phone).await;
    assert!(c.is_none() || c == Some(1009), "{c:?}");
    // The host side ends too, with or without a close frame.
    let _ = closed(&mut host).await;
}

#[tokio::test]
async fn an_idle_pair_is_closed() {
    let (addr, _h) = start(Limits {
        idle: Duration::from_millis(400),
        ..limits()
    })
    .await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    assert_eq!(closed(&mut phone).await, Some(4408));
    assert_eq!(closed(&mut host).await, Some(4408));
}

#[tokio::test]
async fn traffic_keeps_a_pair_from_going_idle() {
    let (addr, _h) = start(Limits {
        idle: Duration::from_millis(600),
        ..limits()
    })
    .await;
    let (_ctl, mut phone, mut host) = pair(addr).await;
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        phone.send(Message::Binary(vec![1].into())).await.unwrap();
        assert!(matches!(
            host.next().await.unwrap().unwrap(),
            Message::Binary(_)
        ));
    }
}

#[tokio::test]
async fn one_ip_cannot_hold_more_sockets_than_the_cap() {
    let (addr, _h) = start(Limits {
        max_per_ip: 2,
        ..limits()
    })
    .await;
    let _a = dial(addr, &format!("/v1/host/{ROOM}")).await;
    let _b = dial(addr, &format!("/v1/host/{ROOM2}")).await;
    settle().await;
    let c = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/phone/{ROOM}")).await;
    match c {
        Err(_) => {}
        Ok((mut ws, _)) => {
            let code = closed(&mut ws).await;
            assert!(code.is_none() || code == Some(4429), "{code:?}");
        }
    }
}

#[tokio::test]
async fn a_half_open_connection_holds_a_per_ip_slot() {
    // A TCP client that never speaks HTTP holds its slot until the upgrade timeout.
    let (addr, _h) = start(Limits {
        max_per_ip: 1,
        ..limits()
    })
    .await;
    let _raw = TcpStream::connect(addr).await.unwrap();
    settle().await;
    // The only per-IP slot is taken, so a second connection is dropped.
    assert!(
        tokio_tungstenite::connect_async(format!("ws://{addr}/v1/phone/{ROOM}"))
            .await
            .is_err()
    );
}
