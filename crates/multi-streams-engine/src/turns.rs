//! Saves of one record, one after the other.

use std::cell::Cell;

use tokio::sync::Mutex;

/// Whoever asks for a save while another is being written gets the next one, together with all the
/// others who wait. Each save waits for the disk, and many small files ask for several each.
#[derive(Default)]
pub(crate) struct Turns {
    turn: Mutex<()>,
    asked: Cell<u64>,
    /// All up to this one are on the disk.
    done: Cell<u64>,
}

impl Turns {
    pub fn is_saving(&self) -> bool {
        self.turn.try_lock().is_err()
    }

    /// Has `write` save what there is, unless that has been done since this was called. `write` has
    /// to take the state before it first waits for anything, and gives `true` once it is on the
    /// disk. If it isn't, the others try for themselves.
    pub async fn save<E>(&self, write: impl AsyncFnOnce() -> Result<bool, E>) -> Result<bool, E> {
        let number = self.asked.get() + 1;
        self.asked.set(number);
        let _turn = self.turn.lock().await;
        if self.done.get() >= number {
            return Ok(true);
        }
        let up_to = self.asked.get();
        let saved = write().await;
        if matches!(saved, Ok(true)) {
            self.done.set(up_to);
        }
        saved
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use tokio::task::yield_now;

    use super::*;

    /// Eight change something and save it, all at once. `disk` says how each write goes. Returns what
    /// each was told, with whether its change was on the disk by then, and how many writes it took.
    async fn eight(disk: impl Fn(u32) -> Result<bool, ()>) -> (Vec<(Result<bool, ()>, bool)>, u32) {
        let (turns, writes) = (Turns::default(), Cell::new(0));
        let (state, on_disk) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
        let told = RefCell::new(Vec::new());
        let one = async |who: u32| {
            // They don't all come at the same moment.
            for _ in 0..who {
                yield_now().await;
            }
            state.borrow_mut().push(who);
            let saved = turns
                .save(async || {
                    let taken = state.borrow().clone();
                    for _ in 0..3 {
                        yield_now().await;
                    }
                    writes.set(writes.get() + 1);
                    let saved = disk(writes.get());
                    if saved == Ok(true) {
                        *on_disk.borrow_mut() = taken;
                    }
                    saved
                })
                .await;
            let is_there = on_disk.borrow().contains(&who);
            told.borrow_mut().push((saved, is_there));
        };
        tokio::join!(
            one(0),
            one(1),
            one(2),
            one(3),
            one(4),
            one(5),
            one(6),
            one(7)
        );
        assert!(!turns.is_saving());
        (told.into_inner(), writes.get())
    }

    #[tokio::test]
    async fn those_who_wait_share_the_next_write_and_none_goes_on_before_its_change_is_there() {
        let (told, writes) = eight(|_| Ok(true)).await;
        assert_eq!(told, [(Ok(true), true); 8]);
        assert!(writes <= 4, "{writes} writes");
    }

    #[tokio::test]
    async fn a_write_that_failed_answers_only_the_one_who_made_it() {
        for failure in [Err(()), Ok(false)] {
            let (told, _) = eight(|write| if write <= 3 { failure } else { Ok(true) }).await;
            assert_eq!(told.len(), 8);
            let failed = told.iter().filter(|(saved, _)| *saved == failure);
            assert_eq!(failed.count(), 3);
            let mut others = told.iter().filter(|(saved, _)| *saved != failure);
            assert!(others.all(|told| *told == (Ok(true), true)));
        }
    }
}
