//! A ZeroMQ subscriber, just enough of ZMTP 3.0 to read what datalink
//! decoders publish: one TCP connection, no authentication, every topic.
//!
//! dumpvdl2 and ACARS Router serve decoded messages only this way. A dropped
//! connection is an error for the caller, which connects again.

use std::io::{Error, ErrorKind, Result};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest frame accepted. Decoded messages are a few KB.
const MAX_FRAME: u64 = 1024 * 1024;

const MORE: u8 = 1;
const LONG: u8 = 2;
const COMMAND: u8 = 4;

fn bad(what: &str) -> Error {
    Error::new(ErrorKind::InvalidData, what)
}

fn greeting() -> [u8; 64] {
    let mut g = [0u8; 64];
    g[0] = 0xff;
    g[9] = 0x7f;
    g[10] = 3; // Version 3.0.
    g[12..16].copy_from_slice(b"NULL");
    g
}

pub struct Subscriber<S> {
    io: S,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Subscriber<S> {
    /// Greet the publisher and subscribe to everything it sends.
    pub async fn open(mut io: S) -> Result<Self> {
        io.write_all(&greeting()).await?;
        let mut theirs = [0u8; 64];
        io.read_exact(&mut theirs).await?;
        if theirs[0] != 0xff || theirs[9] & 1 != 1 || theirs[10] < 3 {
            return Err(bad("not a ZeroMQ 4 publisher"));
        }
        if &theirs[12..17] != b"NULL\0" {
            return Err(bad("the publisher needs a login"));
        }
        let mut ready = vec![COMMAND, 0];
        ready.extend_from_slice(b"\x05READY\x0bSocket-Type\0\0\0\x03SUB");
        ready[1] = (ready.len() - 2) as u8;
        io.write_all(&ready).await?;
        let mut me = Self { io };
        let (flags, body) = me.frame().await?;
        if flags & COMMAND == 0 || !body.starts_with(b"\x05READY") {
            return Err(bad("the publisher refused the connection"));
        }
        // Subscribe: a one-frame message, 1 and an empty topic.
        me.io.write_all(&[0, 1, 1]).await?;
        me.io.flush().await?;
        Ok(me)
    }

    async fn frame(&mut self) -> Result<(u8, Vec<u8>)> {
        let flags = self.io.read_u8().await?;
        let len = if flags & LONG != 0 {
            self.io.read_u64().await?
        } else {
            self.io.read_u8().await?.into()
        };
        if len > MAX_FRAME {
            return Err(bad("message too large"));
        }
        let mut body = vec![0; len as usize];
        self.io.read_exact(&mut body).await?;
        Ok((flags, body))
    }

    /// The next message. Its parts are joined; commands are skipped.
    /// Not cancel safe: drop the subscriber when giving up on a read.
    pub async fn next(&mut self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let (flags, body) = self.frame().await?;
            if flags & COMMAND != 0 {
                continue;
            }
            if (out.len() + body.len()) as u64 > MAX_FRAME {
                return Err(bad("message too large"));
            }
            out.extend_from_slice(&body);
            if flags & MORE == 0 {
                return Ok(out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_short_long_and_multipart_messages() {
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let publisher = tokio::spawn(async move {
            let mut hello = [0u8; 64];
            theirs.read_exact(&mut hello).await.unwrap();
            assert_eq!(hello, greeting());
            theirs.write_all(&greeting()).await.unwrap();
            let mut ready = [0u8; 27];
            theirs.read_exact(&mut ready).await.unwrap();
            assert_eq!(&ready[..8], b"\x04\x19\x05READY");
            theirs.write_all(&ready).await.unwrap();
            let mut sub = [0u8; 3];
            theirs.read_exact(&mut sub).await.unwrap();
            assert_eq!(sub, [0, 1, 1]);
            theirs.write_all(b"\x00\x02hi").await.unwrap();
            // A PING command between messages, then two parts, then a long one.
            theirs.write_all(b"\x04\x07\x04PING\0\0").await.unwrap();
            theirs.write_all(b"\x01\x01a\x00\x01b").await.unwrap();
            theirs.write_all(&[LONG, 0, 0, 0, 0, 0, 0, 1, 44]).await.unwrap();
            theirs.write_all(&[b'x'; 300]).await.unwrap();
        });
        let mut s = Subscriber::open(ours).await.unwrap();
        assert_eq!(s.next().await.unwrap(), b"hi");
        assert_eq!(s.next().await.unwrap(), b"ab");
        assert_eq!(s.next().await.unwrap(), vec![b'x'; 300]);
        publisher.await.unwrap();
        // The publisher went away.
        assert!(s.next().await.is_err());
    }

    #[tokio::test]
    async fn refuses_other_servers_and_huge_frames() {
        let (ours, mut theirs) = tokio::io::duplex(1024);
        theirs.write_all(&[b'H'; 64]).await.unwrap();
        assert!(Subscriber::open(ours).await.is_err());
        let (ours, mut theirs) = tokio::io::duplex(1024);
        theirs.write_all(&[LONG, 1, 0, 0, 0, 0, 0, 0, 0]).await.unwrap();
        assert!(Subscriber { io: ours }.next().await.is_err());
    }
}
