//! Reachability of a model provider: DNS plus a TCP connect, no request sent.

use nebula_core::AgentKind;
use std::time::Duration;

pub const TIMEOUT: Duration = Duration::from_secs(5);

/// `host:port` a session of this kind talks to. `NEBULA_HEARTBEAT_PROBE_ADDR`
/// replaces it for every kind.
pub fn provider_addr(kind: AgentKind) -> String {
    if let Ok(addr) = std::env::var("NEBULA_HEARTBEAT_PROBE_ADDR") {
        return addr;
    }
    match kind {
        AgentKind::Codex => "api.openai.com:443",
        AgentKind::Cursor => "api2.cursor.sh:443",
        AgentKind::Antigravity => "generativelanguage.googleapis.com:443",
        AgentKind::Claude | AgentKind::Pi => "api.anthropic.com:443",
    }
    .into()
}

/// Ok once a connection to `addr` opens within `timeout`; the socket is dropped at once.
pub async fn probe(addr: &str, timeout: Duration) -> Result<(), String> {
    match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("no connection within {}s", timeout.as_secs())),
    }
}

/// Ok once any of `addrs` connects; every address is tried at once, each within `timeout`.
pub async fn probe_any(addrs: &[String], timeout: Duration) -> Result<(), String> {
    let mut connects = tokio::task::JoinSet::new();
    for addr in addrs {
        let addr = addr.clone();
        connects.spawn(async move {
            probe(&addr, timeout)
                .await
                .map_err(|e| format!("{addr}: {e}"))
        });
    }
    let mut errors = Vec::new();
    while let Some(connected) = connects.join_next().await {
        match connected {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(e)) => errors.push(e),
            Err(e) => errors.push(e.to_string()),
        }
    }
    Err(errors.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn any_one_reachable_address_is_enough() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let open = listener.local_addr().unwrap().to_string();
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let refused = socket.local_addr().unwrap();
        let closed = refused.to_string();
        let attempt = Duration::from_millis(500);
        assert_eq!(probe_any(&[closed.clone(), open], attempt).await, Ok(()));
        assert!(probe_any(&[closed], attempt).await.is_err());
        assert_eq!(
            std::net::TcpListener::bind(refused).unwrap_err().kind(),
            std::io::ErrorKind::AddrInUse
        );
    }
}
