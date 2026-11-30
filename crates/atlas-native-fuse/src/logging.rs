// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The binaries' logger. A log that cannot be written (a file on a full disk) loses lines; it
//! must not take down the thread that logs, which may be the one reporting that data was not
//! stored.

use tracing_subscriber::{fmt::MakeWriter, EnvFilter};

/// Logs to `writer` what `RUST_LOG` selects, or `default_filter` without it.
pub fn init<W>(default_filter: &str, writer: W)
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| default_filter.into()),
        )
        .with_writer(writer)
        // Otherwise a failed write is reported with `eprintln!`, which panics if stderr is
        // what failed.
        .log_internal_errors(false)
        .init();
}
