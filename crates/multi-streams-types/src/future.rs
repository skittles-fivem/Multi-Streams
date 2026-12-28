//! Futures behind traits that are used as `dyn`.

use std::future::Future;
use std::pin::Pin;

/// What an asynchronous method of a `dyn` trait returns: write it as `Box::pin(async move { .. })`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
