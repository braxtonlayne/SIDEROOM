//! Connecting to a member's endpoint without trusting DNS twice (BYOS-BRW-001, the rebind gap of wave 27).
//!
//! An endpoint is checked against the SSRF policy when a mount is saved, but a name can answer differently
//! later (DNS rebinding). The clients this crate signs itself ([`crate::s3admin::S3Admin`],
//! [`crate::s3multipart::S3Multipart`]) therefore connect to addresses that were resolved and checked
//! **once, just before the call**: an [`EndpointGuard`] returns them and the client pins the host name to
//! exactly those addresses (`reqwest`'s `resolve_to_addrs`), so the connection cannot be redirected by a
//! second lookup. TLS still validates the host name, so a pinned address does not weaken it.
//!
//! The one client that cannot be pinned is `object_store`'s (listing, metadata, header reads): it builds its
//! own `reqwest` and has no resolver hook. Those paths re-check the endpoint through the guard immediately
//! before the call, which narrows the window to the milliseconds between the check and the connect.

use std::net::SocketAddr;

use async_trait::async_trait;

/// Resolves and vets the host of an endpoint URL.
#[async_trait]
pub trait EndpointGuard: Send + Sync {
    /// Resolve the host of `url` once, check every address against the policy, and return the addresses to
    /// connect to. `Err` carries a reason that is safe to log, never to show.
    async fn validated_addrs(&self, url: &str) -> Result<Vec<SocketAddr>, String>;
}

/// Refuses every name: a pinned client reaches the pinned host and no other.
struct NoLookup;

impl reqwest::dns::Resolve for NoLookup {
    fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let refused: Box<dyn std::error::Error + Send + Sync> =
            "host is not pinned to a checked address".into();
        Box::pin(std::future::ready(Err::<reqwest::dns::Addrs, _>(refused)))
    }
}

/// `builder` pinned to `addrs` for the host of `base_url`, with every other name refused. The host comes from
/// the URL parser `reqwest` itself uses, so it is exactly the name it will ask for (punycode, lower case, a
/// trailing dot kept). An IP literal needs no pin. A URL with no readable host is an error: never an
/// unpinned client.
pub(crate) fn pin(
    builder: reqwest::ClientBuilder,
    base_url: &str,
    addrs: &[SocketAddr],
) -> Result<reqwest::ClientBuilder, &'static str> {
    let url = reqwest::Url::parse(base_url).map_err(|_| "the endpoint is not a URL")?;
    if url.host_str().is_none() {
        return Err("the endpoint has no host");
    }
    let builder = builder.dns_resolver(NoLookup);
    Ok(match url.domain() {
        Some(name) => builder.resolve_to_addrs(name, addrs),
        None => builder,
    })
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::pin;

    /// A server on loopback that answers every request with 204.
    async fn server() -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut chunk = [0u8; 4096];
                let _ = sock.read(&mut chunk).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                    .await;
                let _ = sock.shutdown().await;
            }
        });
        addr
    }

    #[tokio::test]
    async fn a_pinned_client_refuses_another_name_and_an_unpinned_one_is_unchanged() {
        let addr = server().await;
        let other = format!("http://localhost:{}/", addr.port());
        let builder = reqwest::Client::builder().no_proxy();
        let pinned = pin(builder, "http://shelf.invalid", &[addr])
            .unwrap()
            .build()
            .unwrap();
        assert!(pinned.get(&other).send().await.is_err());

        // The operator's own storage is never pinned and keeps normal name lookup.
        let plain = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(plain.get(&other).send().await.unwrap().status(), 204);
    }

    #[test]
    fn a_pin_without_a_readable_host_is_an_error() {
        let builder = || reqwest::Client::builder();
        for bad in ["", "s3.example.test", "http://", "data:text/plain,x"] {
            assert!(pin(builder(), bad, &[]).is_err(), "{bad}");
        }
        assert!(pin(builder(), "http://127.0.0.1:3900", &[]).is_ok());
        assert!(pin(builder(), "http://[::1]:3900", &[]).is_ok());
    }
}
