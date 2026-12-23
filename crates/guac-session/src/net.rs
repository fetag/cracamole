use crate::error::SessionError;
use guac_protocol::Status;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpStream;

/// Connect over TCP, attempting every resolved address **at once** under one
/// shared deadline. The timeout bounds the whole attempt, not each address:
/// a dead address (for example a blackholed IPv6 route) can no longer delay a
/// live one by the full timeout — the old sequential loop could spend
/// `timeout_secs` per address, so a hostname resolving to N addresses worst
/// case waited N × `timeout_secs` before reaching a reachable one.
///
/// Failure mapping (the C plugins did not check or distinguish connect
/// failures; see DEVIATIONS): unresolvable host -> UPSTREAM_NOT_FOUND,
/// deadline exhausted or per-attempt timeout -> UPSTREAM_TIMEOUT, anything
/// else -> UPSTREAM_UNAVAILABLE.
pub async fn connect_tcp(
    host: &str,
    port: u16,
    timeout_secs: u64,
) -> Result<TcpStream, SessionError> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| {
            SessionError::plugin(
                Status::UpstreamNotFound,
                format!("Unable to resolve host \"{host}\": {e}"),
            )
        })?
        .collect();
    if addrs.is_empty() {
        return Err(SessionError::plugin(
            Status::UpstreamNotFound,
            format!("No addresses found for \"{host}\"."),
        ));
    }
    connect_all(host, port, addrs, Duration::from_secs(timeout_secs.max(1))).await
}

/// Race every address against one deadline; the first successful connection
/// wins and the remaining attempts are aborted. When every attempt fails
/// before the deadline, the last failure decides the status (a per-attempt
/// kernel timeout still maps to UPSTREAM_TIMEOUT, mirroring the old loop).
async fn connect_all(
    host: &str,
    port: u16,
    addrs: Vec<SocketAddr>,
    timeout: Duration,
) -> Result<TcpStream, SessionError> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handles = Vec::with_capacity(addrs.len());
    for addr in addrs {
        let tx = tx.clone();
        handles.push(tokio::spawn(async move {
            let _ = tx.send((addr, TcpStream::connect(addr).await));
        }));
    }
    drop(tx);
    let outcome = tokio::time::timeout(timeout, async {
        let mut last: Option<std::io::Error> = None;
        while let Some((_, result)) = rx.recv().await {
            match result {
                Ok(stream) => return Ok(stream),
                Err(e) => last = Some(e),
            }
        }
        // Every task reported a failure (or vanished); `last` is the
        // most recent one, same spirit as the old sequential loop.
        Err(last.unwrap_or_else(|| std::io::Error::other("Unable to connect.")))
    })
    .await;
    // Cancel whatever is still in flight as soon as the race is decided;
    // aborting an already-finished task is a no-op, and an aborted connect
    // drops its socket.
    for handle in &handles {
        handle.abort();
    }
    match outcome {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            Ok(stream)
        }
        Ok(Err(e)) => Err(classify_connect_error(host, port, e)),
        Err(_) => Err(SessionError::plugin(
            Status::UpstreamTimeout,
            format!("Timed out connecting to \"{host}:{port}\"."),
        )),
    }
}

fn classify_connect_error(host: &str, port: u16, e: std::io::Error) -> SessionError {
    let status = if e.kind() == ErrorKind::TimedOut {
        Status::UpstreamTimeout
    } else {
        Status::UpstreamUnavailable
    };
    SessionError::plugin(
        status,
        format!("Unable to connect to \"{host}:{port}\": {e}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A live 127.0.0.1 listener plus an address that silently drops SYNs
    /// (RFC 5737 TEST-NET-1). The parallel race must connect in milliseconds;
    /// the old sequential loop burned the full timeout on the dead address
    /// first on networks that blackhole it. On networks that reject the dead
    /// address fast the assertion still holds, so the test is not
    /// environment-fragile.
    #[tokio::test]
    async fn a_live_address_is_not_delayed_by_a_dead_one() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let live = listener.local_addr().unwrap();
        let addrs = vec!["192.0.2.1:3389".parse::<SocketAddr>().unwrap(), live];
        let started = Instant::now();
        let stream = connect_all("probe", 3389, addrs, Duration::from_secs(4))
            .await
            .expect("the live address must win the race");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "connect took {elapsed:?}; a dead address must not stall a live one"
        );
        assert!(stream.peer_addr().is_ok());
    }

    /// Every address refused before the deadline: the failure mapping of the
    /// old loop is preserved (ECONNREFUSED -> UPSTREAM_UNAVAILABLE).
    #[tokio::test]
    async fn refused_connections_keep_the_old_error_mapping() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let error = connect_all("h", addr.port(), vec![addr], Duration::from_secs(2))
            .await
            .unwrap_err();
        assert_eq!(error.status(), Status::UpstreamUnavailable);
    }

    /// An address that never answers must not exceed the shared deadline:
    /// the total stays bounded by the timeout (plus scheduler slack), even
    /// though the kernel's own SYN retries would run for minutes.
    #[tokio::test]
    async fn the_deadline_bounds_the_total_attempt_time() {
        // Class-E reserved space: verified to drop SYNs silently on this LAN;
        // a network that rejects it fast also satisfies the bounds below.
        let addrs = vec!["240.0.0.1:3389".parse::<SocketAddr>().unwrap()];
        let started = Instant::now();
        let error = connect_all("h", 3389, addrs, Duration::from_secs(1))
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "deadline did not bound the attempt: {elapsed:?}"
        );
        assert!(matches!(
            error.status(),
            Status::UpstreamTimeout | Status::UpstreamUnavailable
        ));
    }
}
