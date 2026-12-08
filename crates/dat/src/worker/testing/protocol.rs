use super::*;

/// Speaks the protocol line by line, for daemon tests.
pub(crate) struct Client {
    lines: Lines<BufReader<OwnedReadHalf>>,
    w: OwnedWriteHalf,
}

impl Client {
    pub async fn connect(sock: &Path) -> Client {
        let (r, w) = tokio::net::UnixStream::connect(sock).await.unwrap().into_split();
        Client { lines: BufReader::new(r).lines(), w }
    }

    pub async fn hello_as(sock: &Path, client: &str) -> Client {
        let mut c = Self::connect(sock).await;
        c.send(&Msg::hello(client)).await;
        assert!(matches!(c.recv().await, Some(Msg::Ok(_))));
        c
    }

    pub async fn hello(sock: &Path) -> Client {
        Self::hello_as(sock, "test").await
    }

    /// connector.sock: `via` (controller "test-laptop"), then `hello` as `client`.
    pub async fn via_as(sock: &Path, principal: &str, client: &str) -> Client {
        let mut c = Self::connect(sock).await;
        c.send(&Msg::Via { principal: principal.into(), controller: "test-laptop".into() }).await;
        c.send(&Msg::hello(client)).await;
        assert!(matches!(c.recv().await, Some(Msg::Ok(_))));
        c
    }

    pub async fn via(sock: &Path, principal: &str) -> Client {
        Self::via_as(sock, principal, "test").await
    }

    /// connector.sock: an `admin` first line; no reply is read.
    pub async fn admin(sock: &Path, req: Value) -> Client {
        let mut c = Self::connect(sock).await;
        c.send(&Msg::Admin(req)).await;
        c
    }

    pub async fn send(&mut self, m: &Msg) {
        proto::write_msg(&mut self.w, m).await.unwrap();
    }

    /// Raw bytes, for malformed input; the daemon may hang up before taking them all.
    pub async fn send_raw(&mut self, bytes: &[u8]) {
        let _ = self.w.write_all(bytes).await;
        let _ = self.w.flush().await;
    }

    /// The next message, or `None` once the daemon closed the connection. A reset is a close
    /// with our input unread; any other read error panics.
    pub async fn recv(&mut self) -> Option<Msg> {
        let line = match tokio::time::timeout(Duration::from_secs(20), self.lines.next_line()).await.expect("no message within 20 s") {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => None,
            r => r.unwrap(),
        };
        line.map(|l| proto::decode(&l).unwrap())
    }

    /// Events of `id` until its result.
    pub async fn follow_to_end(&mut self, id: &str) -> (Vec<(u64, Value)>, Result<Value, String>) {
        let mut events = vec![];
        loop {
            match self.recv().await {
                Some(Msg::Event { id: e, seq, data }) if e == id => events.push((seq, data)),
                Some(Msg::Result { id: r, ok, err }) if r == id => {
                    return (events, match err { Some(e) => Err(e), None => Ok(ok.unwrap_or(Value::Null)) });
                }
                Some(_) => {}
                None => panic!("connection closed before the result of {id}"),
            }
        }
    }

    /// Starts `op` as `id` and follows it to its result.
    pub async fn run(&mut self, id: &str, op: &str, args: Value) -> Result<Value, String> {
        self.send(&Msg::Start { id: id.into(), op: op.into(), args }).await;
        self.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
        self.follow_to_end(id).await.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon that closes with the client's bytes unread resets the connection: that reads
    /// as the close it is, not a panic.
    #[tokio::test]
    async fn a_reset_reads_as_closed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s.sock");
        let l = tokio::net::UnixListener::bind(&p).unwrap();
        let mut c = Client::connect(&p).await;
        let (s, _) = l.accept().await.unwrap();
        c.send_raw(b"unread\n").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(s);
        assert_eq!(c.recv().await, None);
    }
}
