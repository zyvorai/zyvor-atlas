// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! The build can do TLS to Postgres. No server is needed: a stand-in accepts the client's
//! `SSLRequest` and checks that a TLS handshake follows. A build without a TLS feature fails the
//! connection instead of sending one.

use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn sslmode_require_starts_a_tls_handshake() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("postgres://atlas:x@127.0.0.1:{port}/atlas?sslmode=require");
    let client = tokio::spawn(async move { atlas_inventory::connect(&url).await.map(drop) });

    let first_byte = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut ssl_request = [0u8; 8];
        socket.read_exact(&mut ssl_request).await.unwrap();
        // Length 8, then the SSLRequest code 80877103.
        assert_eq!(ssl_request, [0, 0, 0, 8, 4, 210, 22, 47]);
        socket.write_all(b"S").await.unwrap();
        let mut byte = [0u8; 1];
        socket.read_exact(&mut byte).await.unwrap();
        byte[0]
    })
    .await
    .expect("the client sent no TLS handshake");
    assert_eq!(first_byte, 0x16, "a TLS handshake record");
    client.abort();
}
