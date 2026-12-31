//! An answer that has a place ([`crate::state::RunPlaces`]) on its way to the
//! app. The app reads it as fast as it can or wants to, but the place comes
//! back at the latest [`ANSWER_TIME`] after the answer began to go out. What
//! isn't handed to the connection by then never is: the answer breaks off,
//! and can't be taken for a whole one.
//!
//! A connection takes what it can get, and asks for no more while it can't
//! write. So it gets small copies and only a few at once. Then the rest can
//! be let go of at any time, and the connection hears of it even if the app
//! reads nothing.

use std::{
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll, Waker},
    time::Duration,
};

use axum::{
    body::{Body, Bytes, HttpBody},
    response::Response,
    BoxError,
};
use http_body::{Frame, SizeHint};
use tokio::task::AbortHandle;

/// The longest time an answer has, from when it begins to go out.
pub const ANSWER_TIME: Duration = Duration::from_secs(30);
/// The most a connection gets at once, and how many of these it can have that
/// it hasn't written yet.
const PIECE_BYTES: usize = 16 * 1024;
const PIECES: usize = 8;

/// Marks an answer whose body has a place.
#[derive(Clone, Copy)]
pub(crate) struct HasPlace;

/// Gives an answer that [`HasPlace`] its time. All others stay as they are.
pub(crate) fn in_time<B>(answer: Response<B>) -> Response
where
    B: HttpBody<Data = Bytes> + Send + 'static,
    B::Error: Into<BoxError>,
{
    let (mut parts, body) = answer.into_parts();
    let body = Body::new(body);
    let body = match parts.extensions.remove::<HasPlace>() {
        Some(HasPlace) => Body::new(InTime::new(body)),
        None => body,
    };
    Response::from_parts(parts, body)
}

/// What isn't handed to the connection yet.
#[derive(Default)]
struct Rest {
    /// Has the place. `None`: all of it was read, or the time is over.
    body: Option<Body>,
    /// Read from `body`.
    read: Bytes,
    /// Pieces that the connection still has.
    out: usize,
    /// The time was over before everything was handed out.
    over: bool,
    waits: Option<Waker>,
}

#[derive(Default)]
struct Shared(Mutex<Rest>);

impl Shared {
    fn rest(&self) -> MutexGuard<'_, Rest> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The connection asks again.
    fn wake(&self) {
        let waits = self.rest().waits.take();
        if let Some(waits) = waits {
            waits.wake();
        }
    }

    /// The time is over.
    fn end(&self) {
        let mut rest = self.rest();
        if rest.body.is_none() && rest.read.is_empty() {
            return;
        }
        rest.over = true;
        let gone = (rest.body.take(), std::mem::take(&mut rest.read));
        drop(rest);
        drop(gone);
        tracing::warn!("an answer about a run wasn't read in time");
        self.wake();
    }
}

struct InTime {
    shared: Arc<Shared>,
    timer: AbortHandle,
}

impl InTime {
    fn new(body: Body) -> Self {
        let shared = Arc::new(Shared::default());
        shared.rest().body = Some(body);
        let ends = shared.clone();
        // From now on, not from when the task first gets its turn.
        let time = tokio::time::sleep(ANSWER_TIME);
        let timer = tokio::spawn(async move {
            time.await;
            ends.end();
        });
        Self {
            shared,
            timer: timer.abort_handle(),
        }
    }
}

/// The connection is gone, or has everything.
impl Drop for InTime {
    fn drop(&mut self) {
        self.timer.abort();
        let mut rest = self.shared.rest();
        let gone = (rest.body.take(), std::mem::take(&mut rest.read));
        drop(rest);
        drop(gone);
    }
}

/// A copy, so that it keeps neither the answer nor its place.
struct Piece {
    bytes: Vec<u8>,
    shared: Arc<Shared>,
}

impl AsRef<[u8]> for Piece {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for Piece {
    fn drop(&mut self) {
        self.shared.rest().out -= 1;
        self.shared.wake();
    }
}

impl HttpBody for InTime {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let mut guard = self.shared.rest();
        let rest = &mut *guard;
        if rest.over {
            return Poll::Ready(Some(Err("the answer wasn't read in time".into())));
        }
        rest.waits = Some(cx.waker().clone());
        if rest.out >= PIECES {
            return Poll::Pending;
        }
        while rest.read.is_empty() {
            let Some(body) = &mut rest.body else {
                return Poll::Ready(None);
            };
            match Pin::new(body).poll_frame(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => rest.body = None,
                Poll::Ready(Some(Err(e))) => {
                    rest.body = None;
                    return Poll::Ready(Some(Err(e.into())));
                }
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => rest.read = data,
                    Err(other) => return Poll::Ready(Some(Ok(other))),
                },
            }
        }
        let size = rest.read.len().min(PIECE_BYTES);
        let bytes = rest.read.split_to(size).to_vec();
        rest.out += 1;
        let shared = self.shared.clone();
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_owner(Piece {
            bytes,
            shared,
        })))))
    }

    /// As exact as the body's own, so an answer keeps its `content-length`.
    fn size_hint(&self) -> SizeHint {
        let rest = self.shared.rest();
        let read = rest.read.len() as u64;
        let body = rest.body.as_ref().map(HttpBody::size_hint);
        let body = body.unwrap_or_else(|| SizeHint::with_exact(0));
        let mut all = SizeHint::new();
        all.set_lower(body.lower() + read);
        if let Some(upper) = body.upper() {
            all.set_upper(upper + read);
        }
        all
    }
}
