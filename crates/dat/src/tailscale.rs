//! This machine's tailnet address, for pairing codes made on a wildcard listener: a tailnet IP
//! stays the same as the machine moves between networks, and Tailscale finds the path itself.

/// A wildcard host (or no host) is no address another machine can dial.
pub fn wildcard(a: &str) -> bool {
    let host = a.rsplit_once(':').map_or(a, |(h, _)| h);
    matches!(host.trim_matches(|c| c == '[' || c == ']'), "" | "0.0.0.0" | "::")
}

/// The address a code made from `listen` carries: its first entry that isn't a wildcard, else
/// `<tailnet IP>:<port>` of its first wildcard entry when Tailscale is up here.
pub fn dialable(listen: &[String]) -> Option<String> {
    if let Some(a) = listen.iter().find(|a| !wildcard(a)) {
        return Some(a.clone());
    }
    let port = listen.first()?.rsplit_once(':')?.1;
    Some(format!("{}:{port}", ipv4()?))
}

/// This machine's tailnet IPv4 (`tailscale ip -4`), or `None` when Tailscale is missing,
/// stopped, logged out or doesn't answer within 2 s.
#[cfg(not(test))]
pub fn ipv4() -> Option<String> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    // `tailscale ip -4` answers at once when the daemon is up; past this the daemon is stuck.
    const LOOKUP: Duration = Duration::from_secs(2);
    let mut child = Command::new("tailscale").args(["ip", "-4"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let deadline = Instant::now() + LOOKUP;
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    parse_ipv4(&out)
}

/// Tests never ask the real Tailscale: `FAKE` is this thread's answer (none by default).
#[cfg(test)]
pub fn ipv4() -> Option<String> {
    FAKE.with(|f| f.borrow().clone())
}

#[cfg(test)]
thread_local! {
    pub static FAKE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The first line of `tailscale ip -4`, when it is an IPv4 address.
fn parse_ipv4(out: &str) -> Option<String> {
    let ip = out.lines().next()?.trim();
    ip.parse::<std::net::Ipv4Addr>().ok().map(|_| ip.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_specific_listener_wins_over_the_tailnet() {
        FAKE.with(|f| *f.borrow_mut() = Some("100.74.0.9".into()));
        assert_eq!(dialable(&v(&["0.0.0.0:7790", "192.168.1.5:7790"])).as_deref(), Some("192.168.1.5:7790"));
    }

    #[test]
    fn a_wildcard_listener_takes_the_tailnet_ip_and_its_port() {
        FAKE.with(|f| *f.borrow_mut() = Some("100.74.0.9".into()));
        assert_eq!(dialable(&v(&["0.0.0.0:7790"])).as_deref(), Some("100.74.0.9:7790"));
        assert_eq!(dialable(&v(&["[::]:7777"])).as_deref(), Some("100.74.0.9:7777"));
        assert_eq!(dialable(&[]), None);
    }

    #[test]
    fn no_tailscale_no_address() {
        assert_eq!(dialable(&v(&["0.0.0.0:7790"])), None);
    }

    #[test]
    fn only_an_ipv4_first_line_counts() {
        assert_eq!(parse_ipv4("100.74.131.80\n").as_deref(), Some("100.74.131.80"));
        assert_eq!(parse_ipv4("Tailscale is stopped.\n"), None);
        assert_eq!(parse_ipv4(""), None);
    }
}
