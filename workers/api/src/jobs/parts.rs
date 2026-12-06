//! Regroups a source stream into equal parts and keeps reading the next part while the
//! previous one is being stored, so a track's wall time is the longer of the two waits
//! instead of their sum.

use std::collections::VecDeque;

use catalog_core::jobs::PartBuffer;
use futures_util::{future::join, Stream, StreamExt};

use super::source::SourceError;

/// Yields each full part as soon as its last byte arrives, then the short tail.
struct PartReader<S> {
    body: S,
    buffer: Option<PartBuffer>,
    ready: VecDeque<Vec<u8>>,
}

impl<S: Stream<Item = Result<Vec<u8>, SourceError>> + Unpin> PartReader<S> {
    fn new(body: S, part_bytes: usize) -> Self {
        Self {
            body,
            buffer: Some(PartBuffer::new(part_bytes)),
            ready: VecDeque::new(),
        }
    }

    /// The next part, or `None` after a clean end of the stream.
    async fn next(&mut self) -> Result<Option<Vec<u8>>, SourceError> {
        loop {
            if let Some(part) = self.ready.pop_front() {
                return Ok(Some(part));
            }
            let Some(buffer) = self.buffer.as_mut() else {
                return Ok(None);
            };
            match self.body.next().await {
                Some(chunk) => self.ready.extend(buffer.push(&chunk?)),
                None => {
                    let tail = self.buffer.take().map(PartBuffer::finish);
                    return Ok(tail.filter(|tail| !tail.is_empty()));
                }
            }
        }
    }
}

/// Hand `total` bytes of `body` to `write` in `part_bytes` parts, one write at a time and in
/// order. While a part is written the stream is read ahead by one part, so at most two parts
/// are in memory. The final part is held back until the stream has ended cleanly, so a source
/// that fails or runs long after the expected size never has its last part stored. A write
/// that is already running finishes before an error is returned, so its progress is kept.
pub(super) async fn store_parts<S>(
    body: S,
    part_bytes: usize,
    total: u64,
    mut write: impl AsyncFnMut(Vec<u8>) -> Result<(), SourceError>,
) -> Result<(), SourceError>
where
    S: Stream<Item = Result<Vec<u8>, SourceError>> + Unpin,
{
    let fetch_failed = || SourceError::retryable("file_fetch_failed");
    let mut reader = PartReader::new(body, part_bytes);
    let mut queued = 0u64;
    let mut current = reader.next().await?;
    while let Some(part) = current {
        queued += part.len() as u64;
        // Only the final part may be short, and nothing may run past the expected size.
        if queued > total || (queued < total && part.len() < part_bytes) {
            return Err(fetch_failed());
        }
        if queued == total {
            if reader.next().await?.is_some() {
                return Err(fetch_failed());
            }
            return write(part).await;
        }
        let (written, following) = join(write(part), reader.next()).await;
        written?;
        current = following?;
    }
    // The stream ended before the expected size.
    Err(fetch_failed())
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::future::Future;
    use std::pin::pin;

    use futures_util::stream;

    use super::*;

    /// Pending on the first poll only.
    async fn pause() {
        let mut paused = false;
        std::future::poll_fn(|_| {
            if std::mem::replace(&mut paused, true) {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
    }

    fn drive<F: Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};

        let mut future = pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..50 {
            if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return output;
            }
        }
        panic!("future did not finish");
    }

    fn chunks(
        items: Vec<Result<&'static [u8], SourceError>>,
    ) -> impl Stream<Item = Result<Vec<u8>, SourceError>> + Unpin {
        stream::iter(
            items
                .into_iter()
                .map(|item| item.map(<[u8]>::to_vec))
                .collect::<Vec<_>>(),
        )
    }

    fn run(
        items: Vec<Result<&'static [u8], SourceError>>,
        total: u64,
    ) -> (Result<(), SourceError>, Vec<Vec<u8>>) {
        let written = RefCell::new(Vec::new());
        let result = drive(store_parts(chunks(items), 4, total, async |part| {
            written.borrow_mut().push(part);
            Ok(())
        }));
        (result, written.into_inner())
    }

    #[test]
    fn chunks_of_any_size_become_ordered_equal_parts_and_a_tail() {
        let (result, written) = run(vec![Ok(b"ab"), Ok(b"cdefg"), Ok(b"h"), Ok(b"ij")], 10);
        assert_eq!(result, Ok(()));
        assert_eq!(
            written,
            [b"abcd".to_vec(), b"efgh".to_vec(), b"ij".to_vec()]
        );
    }

    #[test]
    fn a_full_sized_final_part_is_written_after_the_stream_ends() {
        let (result, written) = run(vec![Ok(b"abcdefgh")], 8);
        assert_eq!(result, Ok(()));
        assert_eq!(written, [b"abcd".to_vec(), b"efgh".to_vec()]);
    }

    #[test]
    fn a_failure_after_the_last_byte_stores_no_final_part() {
        let (result, written) = run(
            vec![Ok(b"abcdefgh"), Err(SourceError::retryable("reset"))],
            8,
        );
        assert_eq!(result, Err(SourceError::retryable("reset")));
        assert_eq!(written, [b"abcd".to_vec()]);
    }

    #[test]
    fn extra_bytes_after_the_expected_size_are_refused() {
        for total in [8, 6] {
            let (result, written) = run(vec![Ok(b"abcdefghi")], total);
            assert_eq!(result, Err(SourceError::retryable("file_fetch_failed")));
            assert_eq!(written, [b"abcd".to_vec()], "total {total}");
        }
    }

    #[test]
    fn a_short_stream_keeps_the_parts_it_stored_and_fails() {
        let (result, written) = run(vec![Ok(b"abcdef")], 10);
        assert_eq!(result, Err(SourceError::retryable("file_fetch_failed")));
        assert_eq!(written, [b"abcd".to_vec()]);
        let (result, written) = run(vec![], 4);
        assert_eq!(result, Err(SourceError::retryable("file_fetch_failed")));
        assert!(written.is_empty());
    }

    #[test]
    fn the_next_part_is_read_while_the_previous_one_is_stored() {
        let events = RefCell::new(Vec::new());
        let body = stream::unfold(0, |count| {
            let events = &events;
            async move {
                if count == 3 {
                    return None;
                }
                events.borrow_mut().push(format!("read {count} start"));
                pause().await;
                events.borrow_mut().push(format!("read {count} end"));
                Some((Ok(b"abcd".to_vec()), count + 1))
            }
        })
        .boxed_local();
        let result = drive(store_parts(body, 4, 12, async |part| {
            events
                .borrow_mut()
                .push(format!("write {} start", part.len()));
            pause().await;
            events.borrow_mut().push("write end".to_owned());
            Ok(())
        }));
        assert_eq!(result, Ok(()));
        let events = events.into_inner();
        let at = |name: &str, from: usize| {
            from + events[from..]
                .iter()
                .position(|event| event == name)
                .unwrap_or_else(|| panic!("{name} missing from {events:?}"))
        };
        // The second read starts before the first write ends.
        let first_write = at("write 4 start", 0);
        assert!(
            at("read 1 start", 0) < at("write end", first_write),
            "{events:?}"
        );
        // Parts are never stored concurrently.
        let mut open = 0;
        for event in &events {
            if event.starts_with("write") && event.ends_with("start") {
                open += 1;
                assert_eq!(open, 1, "{events:?}");
            } else if event == "write end" {
                open -= 1;
            }
        }
    }

    #[test]
    fn a_write_that_is_running_finishes_before_a_read_error_is_returned() {
        let finished = Cell::new(0);
        let body = chunks(vec![Ok(b"abcd"), Err(SourceError::retryable("reset"))]);
        let result = drive(store_parts(body, 4, 12, async |_| {
            pause().await;
            finished.set(finished.get() + 1);
            Ok(())
        }));
        assert_eq!(result, Err(SourceError::retryable("reset")));
        assert_eq!(finished.get(), 1);
    }

    #[test]
    fn a_write_failure_is_returned_before_the_read_result() {
        let body = chunks(vec![Ok(b"abcd"), Err(SourceError::retryable("reset"))]);
        let result = drive(store_parts(body, 4, 12, async |_| {
            Err(SourceError::retryable("storage_error"))
        }));
        assert_eq!(result, Err(SourceError::retryable("storage_error")));
    }
}
