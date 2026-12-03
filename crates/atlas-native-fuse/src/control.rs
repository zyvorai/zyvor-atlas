// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The line protocol between a mount started with `--control-stdio` and the process that
//! started it (the CSI node plugin). It does not go through the mount, so it still works once
//! the mount has been detached from the namespace.
//!
//! One request, `flush`, ends write-back ([`Ops::end_write_back`]) and is answered with
//! `flushed <errno>`, 0 when everything buffered was stored.

use std::io::{self, BufRead, Write};

use crate::ops::{Errno, Ops};

const FLUSH: &str = "flush";
const FLUSHED: &str = "flushed ";

/// The mount's side: answers requests until `input` ends.
pub fn serve(ops: &Ops, input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    for line in input.lines() {
        match line?.as_str() {
            FLUSH => {
                let errno = ops.end_write_back().err().unwrap_or(0);
                writeln!(output, "{FLUSHED}{errno}")?;
                output.flush()?;
            }
            other => tracing::warn!(request = other, "unknown control request"),
        }
    }
    Ok(())
}

/// The supervisor's side: asks the mount to flush and waits for its answer. The outer error
/// means no answer came (the mount process is gone, or is not listening).
pub fn flush(input: &mut impl Write, output: &mut impl BufRead) -> io::Result<Result<(), Errno>> {
    writeln!(input, "{FLUSH}")?;
    input.flush()?;
    let mut line = String::new();
    if output.read_line(&mut line)? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    match line
        .trim_end()
        .strip_prefix(FLUSHED)
        .and_then(|e| e.parse().ok())
    {
        Some(0) => Ok(Ok(())),
        Some(errno) => Ok(Err(errno)),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected answer to flush: {line:?}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flush_reads_one_answer() {
        let mut sent = Vec::new();
        let mut replies = io::Cursor::new(b"flushed 0\nflushed 122\n".to_vec());
        assert_eq!(flush(&mut sent, &mut replies).unwrap(), Ok(()));
        assert_eq!(flush(&mut sent, &mut replies).unwrap(), Err(122));
        assert_eq!(sent, b"flush\nflush\n");
        let e = flush(&mut sent, &mut replies).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        let mut junk = io::Cursor::new(b"hello\n".to_vec());
        let e = flush(&mut sent, &mut junk).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }
}
