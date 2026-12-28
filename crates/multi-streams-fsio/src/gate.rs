//! Lets many threads use something at once, and one thread have it to itself.

use std::io;
use std::sync::{PoisonError, RwLock};

use multi_streams_types::error::Error;

/// What a partial download is open for.
enum Phase<T> {
    /// Reads and writes, through `T`.
    Open(T),
    /// Nothing: it is being published or discarded.
    Busy,
    /// Nothing more: it has been published or discarded.
    Done,
}

pub struct Gate<T>(RwLock<Phase<T>>);

impl<T> Gate<T> {
    pub fn new(value: T) -> Self {
        Self(RwLock::new(Phase::Open(value)))
    }

    /// Runs `action`, keeping [`Self::take`] waiting until it is over.
    pub fn enter<R>(&self, action: impl FnOnce(&T) -> io::Result<R>) -> Result<R, Error> {
        match &*self.0.read().unwrap_or_else(PoisonError::into_inner) {
            Phase::Open(value) => action(value).map_err(|error| Error::from_disk(&error)),
            _ => Err(not_open()),
        }
    }

    /// Waits for every [`Self::enter`] to end, then lets no more in. The lock isn't held
    /// meanwhile, so whoever asks for it is told no instead of waiting. `None` once done.
    pub fn take(&self) -> Result<Option<Taken<'_, T>>, Error> {
        let phase = &mut *self.0.write().unwrap_or_else(PoisonError::into_inner);
        match std::mem::replace(phase, Phase::Busy) {
            Phase::Open(value) => Ok(Some(Taken {
                gate: self,
                value: Some(value),
            })),
            Phase::Busy => Err(not_open()),
            Phase::Done => {
                *phase = Phase::Done;
                Ok(None)
            }
        }
    }

    fn put(&self, phase: Phase<T>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = phase;
    }
}

pub fn not_open() -> Error {
    Error::other("This download’s files aren’t open for that any more.")
}

/// Has the gate closed. Opens it again when dropped, by an error or a panic too, unless
/// [`Self::finish`]ed.
pub struct Taken<'a, T> {
    gate: &'a Gate<T>,
    value: Option<T>,
}

impl<T> Taken<'_, T> {
    pub fn value(&self) -> Option<&T> {
        self.value.as_ref()
    }

    /// Drops the value, and leaves the gate closed for good.
    pub fn finish(mut self) {
        self.value = None;
    }
}

impl<T> Drop for Taken<'_, T> {
    fn drop(&mut self) {
        self.gate.put(match self.value.take() {
            Some(value) => Phase::Open(value),
            None => Phase::Done,
        });
    }
}
