// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Marks the requests that arrived over the gateway's own TLS. A marker is a request extension,
//! which a client cannot send, unlike a forwarding header: TLS ended at a proxy in front of the
//! gateway does not count, as the key then crosses the last hop in the clear.

use hyper::{body::Incoming, service::Service};
use s3s::service::S3Service;

#[derive(Debug, Clone, Copy)]
pub struct SecureTransport;

/// The service to serve TLS connections with. Never use it for plain ones.
#[derive(Clone)]
pub struct Secured(pub S3Service);

impl Service<http::Request<Incoming>> for Secured {
    type Response = <S3Service as Service<http::Request<Incoming>>>::Response;
    type Error = <S3Service as Service<http::Request<Incoming>>>::Error;
    type Future = <S3Service as Service<http::Request<Incoming>>>::Future;

    fn call(&self, mut req: http::Request<Incoming>) -> Self::Future {
        req.extensions_mut().insert(SecureTransport);
        Service::call(&self.0, req)
    }
}
