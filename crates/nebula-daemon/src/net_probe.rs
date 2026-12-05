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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn probe_succeeds_only_while_something_listens() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        assert!(probe(&addr, TIMEOUT).await.is_ok());
        drop(listener);
        assert!(probe(&addr, TIMEOUT).await.is_err());
    }
}
