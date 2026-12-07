//! Bound Axum's multipart read-ahead independently of the canvas upload cap.

use axum::body::{Body, BodyDataStream};
use axum::extract::multipart::{Field, MultipartError};
use axum::extract::{FromRequest, Multipart, Request};
use axum::http::StatusCode;
use bytes::Bytes;
use futures::Stream;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};

pub(super) const FRAMING_LIMIT: usize = 16 * 1024;
const CHUNK_BYTES: usize = 8 * 1024;
// Beyond framing itself, allow data read ahead by next_field() and chunk().
const READ_AHEAD_LIMIT: u64 = (FRAMING_LIMIT + 2 * CHUNK_BYTES) as u64;

#[derive(Clone)]
struct Feed(Arc<Mutex<FeedState>>);

struct FeedState {
    body: BodyDataStream,
    pending: Bytes,
    read: u64,
    file: u64,
    yield_before_refill: bool,
    framing_exceeded: bool,
}

impl Stream for Feed {
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut state = self.0.lock().unwrap();
        // Multer pulls every ready chunk before looking for a delimiter. Yield
        // after one slice, even when the transport already has more bytes.
        if std::mem::take(&mut state.yield_before_refill) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let credit = READ_AHEAD_LIMIT.saturating_sub(state.read - state.file);
        if credit == 0 {
            state.framing_exceeded = true;
            return Poll::Ready(Some(Err(axum::Error::new(CanvasMultipartError::Framing))));
        }
        if state.pending.is_empty() {
            match ready!(Pin::new(&mut state.body).poll_next(cx)) {
                Some(Ok(bytes)) => state.pending = bytes,
                other => return Poll::Ready(other),
            }
        }
        let len = state.pending.len().min(CHUNK_BYTES).min(credit as usize);
        let bytes = state.pending.split_to(len);
        state.read += len as u64;
        state.yield_before_refill = true;
        Poll::Ready(Some(Ok(bytes)))
    }
}

impl Feed {
    fn parse_error(&self, error: MultipartError) -> CanvasMultipartError {
        if self.0.lock().unwrap().framing_exceeded {
            CanvasMultipartError::Framing
        } else {
            CanvasMultipartError::Parse(error)
        }
    }

    async fn finish(&self) -> Result<(), CanvasMultipartError> {
        // Multer stops at the closing delimiter. Count even bytes it left in
        // the final frame or didn't read, without buffering epilogue bytes.
        std::future::poll_fn(|cx| {
            let mut state = self.0.lock().unwrap();
            state.read += state.pending.len() as u64;
            state.pending = Bytes::new();
            loop {
                if state.read - state.file > FRAMING_LIMIT as u64 {
                    return Poll::Ready(Err(CanvasMultipartError::Framing));
                }
                match ready!(Pin::new(&mut state.body).poll_next(cx)) {
                    Some(Ok(bytes)) => state.read += bytes.len() as u64,
                    Some(Err(error)) => return Poll::Ready(Err(CanvasMultipartError::Body(error))),
                    None => return Poll::Ready(Ok(())),
                }
            }
        })
        .await
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CanvasMultipartError {
    #[error(transparent)]
    Parse(MultipartError),
    #[error("Multipart framing exceeds 16 KiB")]
    Framing,
    #[error("Could not read multipart body")]
    Body(#[source] axum::Error),
}

impl CanvasMultipartError {
    pub(super) fn status(&self) -> StatusCode {
        match self {
            Self::Parse(error) => error.status(),
            Self::Framing | Self::Body(_) => StatusCode::BAD_REQUEST,
        }
    }
}

pub(super) struct CanvasMultipart {
    inner: Multipart,
    feed: Feed,
}

impl<S: Send + Sync> FromRequest<S> for CanvasMultipart {
    type Rejection = <Multipart as FromRequest<S>>::Rejection;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let (parts, body) = req.into_parts();
        let feed = Feed(Arc::new(Mutex::new(FeedState {
            body: body.into_data_stream(),
            pending: Bytes::new(),
            read: 0,
            file: 0,
            yield_before_refill: false,
            framing_exceeded: false,
        })));
        let req = Request::from_parts(parts, Body::from_stream(feed.clone()));
        let inner = Multipart::from_request(req, state).await?;
        Ok(Self { inner, feed })
    }
}

impl CanvasMultipart {
    pub(super) async fn next_field(
        &mut self,
    ) -> Result<Option<CanvasField<'_>>, CanvasMultipartError> {
        let field = self
            .inner
            .next_field()
            .await
            .map_err(|e| self.feed.parse_error(e))?;
        match field {
            Some(field) => Ok(Some(CanvasField {
                field,
                feed: &self.feed,
            })),
            None => {
                self.feed.finish().await?;
                Ok(None)
            }
        }
    }
}

pub(super) struct CanvasField<'a> {
    field: Field<'a>,
    feed: &'a Feed,
}

impl CanvasField<'_> {
    pub(super) fn name(&self) -> Option<&str> {
        self.field.name()
    }

    pub(super) async fn chunk(&mut self) -> Result<Option<Bytes>, CanvasMultipartError> {
        let bytes = self
            .field
            .chunk()
            .await
            .map_err(|e| self.feed.parse_error(e))?;
        if let (Some("file"), Some(bytes)) = (self.name(), &bytes) {
            self.feed.0.lock().unwrap().file += bytes.len() as u64;
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn multipart(body: Body) -> CanvasMultipart {
        let request = Request::post("/")
            .header("content-type", "multipart/form-data; boundary=canvas")
            .body(body)
            .unwrap();
        CanvasMultipart::from_request(request, &()).await.unwrap()
    }

    #[tokio::test]
    async fn large_file_with_fragmented_boundaries_retains_bounded_chunks() {
        let payload = vec![b'x'; 5 * CHUNK_BYTES];
        let mut envelope = b"--canvas\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\nRecovered\r\n--canvas\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\n".to_vec();
        envelope.extend_from_slice(&payload);
        envelope.extend_from_slice(b"\r\n--canvas--\r\n");
        let framing = envelope.len() - payload.len();
        envelope.resize(envelope.len() + FRAMING_LIMIT - framing, b' ');
        let envelope = Bytes::from(envelope);
        for width in [1, 11, CHUNK_BYTES * 4] {
            let bytes = envelope.clone();
            let stream =
                futures::stream::iter((0..bytes.len()).step_by(width).map(move |i| {
                    Ok::<_, Infallible>(bytes.slice(i..(i + width).min(bytes.len())))
                }));
            let mut form = multipart(Body::from_stream(stream)).await;
            {
                let mut name = form.next_field().await.unwrap().unwrap();
                assert_eq!(name.name(), Some("name"));
                let mut name_bytes = Vec::new();
                while let Some(bytes) = name.chunk().await.unwrap() {
                    name_bytes.extend_from_slice(&bytes);
                }
                assert_eq!(name_bytes, b"Recovered");
            }
            {
                let mut file = form.next_field().await.unwrap().unwrap();
                assert_eq!(file.name(), Some("file"));
                let mut received = Vec::new();
                while let Some(bytes) = file.chunk().await.unwrap() {
                    assert!(bytes.len() as u64 <= READ_AHEAD_LIMIT);
                    received.extend_from_slice(&bytes);
                }
                assert_eq!(received, payload);
            }
            assert!(form.next_field().await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn oversized_preamble_or_part_headers_do_not_buffer_the_upload() {
        for prefix in [
            &b""[..],
            b"--canvas\r\nContent-Disposition: form-data; name=\"file\"; filename=\"",
        ] {
            let read = Arc::new(AtomicUsize::new(0));
            let seen = read.clone();
            let stream = futures::stream::iter(0..1024).map(move |index| {
                seen.fetch_add(1, Ordering::Relaxed);
                let bytes = if index == 0 && !prefix.is_empty() {
                    Bytes::from_static(prefix)
                } else {
                    Bytes::from_static(&[b'x'; 4096])
                };
                Ok::<_, Infallible>(bytes)
            });
            let mut form = multipart(Body::from_stream(stream)).await;
            let result = form.next_field().await;
            assert!(matches!(result, Err(CanvasMultipartError::Framing)));
            assert!(read.load(Ordering::Relaxed) < 12);
        }
    }

    #[tokio::test]
    async fn streaming_body_cannot_exceed_framing_limit_after_closing_delimiter() {
        let stream = futures::stream::iter([
            Ok::<_, Infallible>(Bytes::from_static(b"--canvas\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\ndb\r\n--canvas--\r\n")),
            Ok(Bytes::from_static(&[b' '; FRAMING_LIMIT])),
        ]);
        let mut form = multipart(Body::from_stream(stream)).await;
        {
            let mut field = form.next_field().await.unwrap().unwrap();
            assert_eq!(field.chunk().await.unwrap().unwrap(), "db");
            assert!(field.chunk().await.unwrap().is_none());
        }
        assert!(matches!(
            form.next_field().await,
            Err(CanvasMultipartError::Framing)
        ));
    }
}
