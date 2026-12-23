//! The host's ends of the streams that the store reads and writes.

use futures::channel::oneshot;
use std::pin::Pin;
use std::task::{Context, Poll};
use wasmtime::component::{Accessor, FutureReader, Source, StreamConsumer, StreamReader, StreamResult};
use wasmtime::component::{FutureConsumer, HasData};
use wasmtime::{Result, StoreContextMut};

/// A Squire `Stream<Bytes, Str>`.
pub type ByteStream = (StreamReader<u8>, FutureReader<std::result::Result<(), String>>);

/// The bytes of `stream`, or the error it ends with.
pub async fn read<T: 'static, D: HasData>(
    store: &Accessor<T, D>,
    (stream, end): ByteStream,
) -> Result<std::result::Result<Vec<u8>, String>> {
    let (bytes, all) = oneshot::channel();
    let (how, ended) = oneshot::channel();
    store.with(|mut store| {
        let gather = Gather {
            read: Vec::new(),
            done: Some(bytes),
        };
        stream.pipe(&mut store, gather)?;
        end.pipe(&mut store, End(Some(how)))
    })?;
    let (all, ended) = (all.await?, ended.await?);
    Ok(ended.map(|()| all))
}

/// Takes all that a stream has, and gives it once the stream has ended.
struct Gather {
    read: Vec<u8>,
    done: Option<oneshot::Sender<Vec<u8>>>,
}

impl Drop for Gather {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            _ = done.send(std::mem::take(&mut self.read));
        }
    }
}

impl<D: 'static> StreamConsumer<D> for Gather {
    type Item = u8;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        store: StoreContextMut<D>,
        source: Source<'_, u8>,
        _finish: bool,
    ) -> Poll<Result<StreamResult>> {
        let mut source = source.as_direct(store);
        let bytes = source.remaining()?;
        let count = bytes.len();
        self.read.extend_from_slice(bytes);
        source.mark_read(count);
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

/// Takes how a stream ended.
struct End(Option<oneshot::Sender<std::result::Result<(), String>>>);

impl<D: 'static> FutureConsumer<D> for End {
    type Item = std::result::Result<(), String>;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        store: StoreContextMut<D>,
        mut source: Source<'_, Self::Item>,
        _finish: bool,
    ) -> Poll<Result<()>> {
        let mut how = None;
        source.read(store, &mut how)?;
        if let (Some(how), Some(done)) = (how, self.0.take()) {
            _ = done.send(how);
        }
        Poll::Ready(Ok(()))
    }
}
