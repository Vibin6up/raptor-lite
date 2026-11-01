//! Cancel-safety of the frame reader (P3-A4-4A).
//!
//! The scan worker reads into a caller-owned buffer from inside
//! `tokio::select!`; when an outbound or ping branch wins, the in-flight
//! read is cancelled. tokio's `read_buf` fills a `BufMut` in a single
//! `poll_read` — bytes land in the caller's buffer or stay in the socket —
//! so a cancelled read loses nothing the next `select!` round re-reads,
//! and [`rl_p2p::peer::transport::take_frame`] reassembles a frame split
//! across such reads. These tests pin that contract on a
//! `tokio::io::duplex` pipe.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::task::{Context, Poll, Wake, Waker};

use rl_p2p::cmd::Command;
use rl_p2p::framing::Frame;
use rl_p2p::peer::transport::{TransportError, take_frame};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAGIC: [u8; 4] = [0x01, 0x02, 0x03, 0x04];

/// A fully encoded frame over the given payload.
fn sample_frame(payload: &[u8]) -> Vec<u8> {
    let frame = Frame::new(
        MAGIC,
        Command::new("merkleblock").unwrap(),
        payload.to_vec(),
    )
    .unwrap();
    frame.encode()
}

/// A waker that never wakes: one poll with it is a single non-blocking
/// step — exactly what a `select!` branch does before a winning sibling
/// drops it.
#[derive(Clone)]
struct NoopWaker;

impl Wake for NoopWaker {
    fn wake(self: std::sync::Arc<Self>) {}
}

fn noop_waker() -> Waker {
    Waker::from(std::sync::Arc::new(NoopWaker))
}

/// A frame split across reads with a cancelled read between them: the
/// partial bytes a dropped `read_buf` already filled survive in the
/// caller-owned buffer, and `take_frame` reassembles the frame.
#[tokio::test(flavor = "current_thread")]
async fn split_frame_survives_cancelled_read() {
    let frame = sample_frame(&[7u8; 120]);
    let expect = frame.clone(); // kept for the final assert (the original moves into the writer)
    let frame_len = frame.len();
    let half = frame_len / 2;
    // Buffer holds `half` bytes, so the writer's first write fills it and
    // the second blocks until the reader drains — a genuine mid-frame
    // split, like a socket delivering a frame in two segments.
    let (mut writer, mut reader) = tokio::io::duplex(half);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let writer_task = tokio::spawn(async move {
        writer.write_all(&frame[..half]).await.unwrap();
        ready_tx.send(()).unwrap();
        writer.write_all(&frame[half..]).await.unwrap();
    });

    // First half queued in the pipe...
    ready_rx.await.unwrap();
    // Caller-owned buffer with room for the whole frame.
    let mut buf: Vec<u8> = Vec::with_capacity(frame_len);
    {
        // ...one poll fills it (a partial read), then the future is
        // dropped: the select! race the worker loses. Because `read_buf`
        // commits whole `poll_read` batches, the half-frame already
        // landed in `buf` and survives the drop.
        let mut read = Box::pin(reader.read_buf(&mut buf));
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(matches!(read.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    }
    assert!(
        !buf.is_empty(),
        "a cancelled read must not lose bytes it already filled"
    );
    assert!(
        buf.len() < frame_len,
        "the frame was split: only the first half arrived"
    );
    assert!(
        matches!(take_frame(&mut buf), Ok(None)),
        "partial frame: more bytes needed"
    );

    // Keep reading until the frame reassembles — the pipe may deliver
    // in arbitrary chunks, exactly like a real socket.
    loop {
        match take_frame(&mut buf) {
            Ok(Some(reassembled)) => {
                assert_eq!(reassembled, expect);
                assert!(buf.is_empty());
                break;
            }
            Ok(None) => {
                reader.read_buf(&mut buf).await.unwrap();
            }
            Err(e) => panic!("unexpected frame error: {e}"),
        }
    }
    writer_task.await.unwrap();
}

/// Two frames queued in one read: `take_frame` returns them in order
/// and then reports no more complete frames.
#[tokio::test(flavor = "current_thread")]
async fn two_frames_in_one_read() {
    let f1 = sample_frame(&[1u8; 40]);
    let f2 = sample_frame(&[2u8; 64]);
    let (e1, e2) = (f1.clone(), f2.clone()); // kept for the final asserts (originals move into the writer)
    let total = f1.len() + f2.len();
    // Both frames fit, so a single read delivers them together.
    let (mut writer, mut reader) = tokio::io::duplex(total);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let writer_task = tokio::spawn(async move {
        writer.write_all(&f1).await.unwrap();
        writer.write_all(&f2).await.unwrap();
        ready_tx.send(()).unwrap();
    });

    ready_rx.await.unwrap(); // both complete frames queued
    let mut buf: Vec<u8> = Vec::with_capacity(total);
    // Collect both frames — the pipe may chunk the reads.
    while buf.len() < total {
        reader.read_buf(&mut buf).await.unwrap();
    }

    assert_eq!(take_frame(&mut buf).unwrap().unwrap(), e1);
    assert_eq!(take_frame(&mut buf).unwrap().unwrap(), e2);
    assert!(matches!(take_frame(&mut buf), Ok(None)));
    writer_task.await.unwrap();
}

/// A header declaring a payload above the protocol maximum is rejected
/// by `take_frame` (the MAX_PAYLOAD check holds on the split-read path).
#[tokio::test(flavor = "current_thread")]
async fn oversize_length_is_rejected() {
    let (mut writer, mut reader) = tokio::io::duplex(64);
    // magic | 12 zero command | len = u32::MAX (LE) | 4 zero checksum.
    let mut header = vec![0u8; 24];
    header[0..4].copy_from_slice(&MAGIC);
    header[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
    let writer_task = tokio::spawn(async move {
        writer.write_all(&header).await.unwrap();
    });

    let mut buf: Vec<u8> = Vec::with_capacity(64);
    while buf.len() < 24 {
        reader.read_buf(&mut buf).await.unwrap();
    }
    assert!(
        matches!(
            take_frame(&mut buf),
            Err(TransportError::PayloadTooLarge { len: u32::MAX, .. })
        ),
        "oversize declaration must be rejected"
    );
    writer_task.await.unwrap();
}
