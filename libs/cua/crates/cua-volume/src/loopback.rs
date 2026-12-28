// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A loopback TCP connection with both ends in this process.
//!
//! A port on 127.0.0.1 is open to every user and program on the machine, so
//! a guest's stream gets a connection of its own instead of a port to
//! connect to.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};

/// Both ends of one new connection. The listener behind it exists only
/// until its own client arrives, and drops whoever else connects meanwhile.
pub(crate) async fn pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let connect = async {
        let near = TcpStream::connect(listener.local_addr()?).await?;
        let far = accept_from(&listener, near.local_addr()?).await?;
        near.set_nodelay(true)?;
        far.set_nodelay(true)?;
        Ok((near, far))
    };
    tokio::time::timeout(Duration::from_secs(5), connect)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "loopback connection timed out"))?
}

/// The connection from `client`; every other one is closed.
async fn accept_from(listener: &TcpListener, client: SocketAddr) -> io::Result<TcpStream> {
    loop {
        match listener.accept().await {
            Ok((s, from)) if from == client => return Ok(s),
            Ok((_, from)) => tracing::warn!(%from, "drive: dropped a stray loopback connection"),
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_pair_drops_whoever_else_connects() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        // First in the queue, and not the expected client.
        let mut stray = TcpStream::connect(addr).await.unwrap();
        let near = TcpStream::connect(addr).await.unwrap();
        let far = accept_from(&listener, near.local_addr().unwrap())
            .await
            .unwrap();
        assert_eq!(far.peer_addr().unwrap(), near.local_addr().unwrap());
        let mut b = [0u8; 1];
        let got = tokio::io::AsyncReadExt::read(&mut stray, &mut b).await;
        assert!(matches!(got, Ok(0) | Err(_)), "{got:?}");

        let (near, far) = pair().await.unwrap();
        assert_eq!(near.local_addr().unwrap(), far.peer_addr().unwrap());
        // Nothing listens once the pair exists.
        assert!(TcpStream::connect(far.local_addr().unwrap()).await.is_err());
    }
}
