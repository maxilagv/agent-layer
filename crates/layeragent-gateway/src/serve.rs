//! Bounded HTTP/1 serving for the TCP gateway.
//!
//! Anything that reaches the port can open connections before authenticating, so
//! the listener caps how many it holds, closes connections that do not finish a
//! request head (or sit idle between keep-alive requests) in time, and leaves the
//! rest of the process's descriptors to the owner-only UNIX socket.
use axum::Router;
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::Semaphore};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug)]
pub struct ConnectionLimits {
    /// Concurrent TCP connections held; further clients wait in the kernel backlog.
    pub max_connections: usize,
    /// Time allowed to send a complete request head, including idle keep-alive.
    pub header_read_timeout: Duration,
    /// Time in-flight connections get to finish once shutdown starts.
    pub drain_timeout: Duration,
}
impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            max_connections: 512,
            header_read_timeout: Duration::from_secs(10),
            drain_timeout: Duration::from_secs(10),
        }
    }
}

/// Serves `router` on `listener` until `shutdown` is cancelled.
pub async fn serve_bounded(
    listener: TcpListener,
    router: Router,
    shutdown: CancellationToken,
    limits: ConnectionLimits,
) -> std::io::Result<()> {
    let capacity = limits.max_connections.clamp(1, Semaphore::MAX_PERMITS);
    let permits = Arc::new(Semaphore::new(capacity));
    let service = hyper_util::service::TowerToHyperService::new(router);
    loop {
        // Hold a slot before accepting so excess clients never cost a descriptor.
        let permit = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            permit = permits.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };
        let stream = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    // EMFILE and friends: back off instead of spinning.
                    tracing::warn!(%error, "gateway accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let service = service.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(limits.header_read_timeout)
                .keep_alive(true);
            let connection = builder
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .with_upgrades();
            tokio::pin!(connection);
            tokio::select! {
                _ = connection.as_mut() => return,
                _ = shutdown.cancelled() => {}
            }
            connection.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(limits.drain_timeout, connection).await;
        });
    }
    drop(listener);
    // Every connection task returns its slot when it ends; wait for them, bounded.
    let all = u32::try_from(capacity).unwrap_or(u32::MAX);
    let _ = tokio::time::timeout(
        limits.drain_timeout + Duration::from_secs(1),
        permits.acquire_many(all),
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, routing::get};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn get_health(address: std::net::SocketAddr) -> std::io::Result<String> {
        let mut stream = tokio::net::TcpStream::connect(address).await?;
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await?;
        Ok(response)
    }

    #[tokio::test]
    async fn silent_connections_are_capped_and_closed_while_requests_still_succeed()
    -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let router = Router::new().route("/health", get(|| async { Json(json!({"ok":true})) }));
        let shutdown = CancellationToken::new();
        let limits = ConnectionLimits {
            max_connections: 4,
            header_read_timeout: Duration::from_millis(400),
            drain_timeout: Duration::from_secs(1),
        };
        let server = tokio::spawn(serve_bounded(listener, router, shutdown.clone(), limits));
        // Far more silent clients than the cap, plus one that stalls mid-header.
        let mut silent = Vec::new();
        for _ in 0..40 {
            silent.push(tokio::net::TcpStream::connect(address).await?);
        }
        let mut partial = tokio::net::TcpStream::connect(address).await?;
        partial.write_all(b"GET /health HTTP/1.1\r\nHo").await?;
        let response = tokio::time::timeout(Duration::from_secs(15), get_health(address)).await??;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        // Accepted silent connections are closed by the server, not held forever.
        for stream in [&mut silent[0], &mut partial] {
            let mut rest = Vec::new();
            let closed =
                tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest)).await;
            assert!(closed.is_ok(), "server kept an idle connection open");
        }
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), server).await???;
        Ok(())
    }
}
