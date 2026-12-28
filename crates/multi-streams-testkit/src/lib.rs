//! Shared by the other crates' tests, and only ever a dev-dependency.

pub mod folder;
pub mod ftp;
pub mod server;

/// A small seeded generator (SplitMix64): the same numbers on every run, so a failure can be
/// repeated from its seed.
#[derive(Debug, Clone)]
pub struct Random(pub u64);

impl Random {
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// From 0 up to `end`, not included.
    pub fn below(&mut self, end: u64) -> u64 {
        self.next_u64() % end
    }

    /// From `min` to `max`, both included.
    pub fn within(&mut self, min: u64, max: u64) -> u64 {
        min + self.below(max - min + 1)
    }

    pub fn one_of<T: Copy>(&mut self, choices: &[T]) -> T {
        choices[self.below(choices.len() as u64) as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_numbers_are_splitmix64s_and_stay_in_range() {
        // The published first number for seed 0. A change here would change what every seeded
        // test covers.
        assert_eq!(Random(0).next_u64(), 0xe220_a839_7b1d_cdaf);

        let mut random = Random(1);
        for _ in 0..1_000 {
            assert!(random.below(3) < 3);
            assert!((5..=7).contains(&random.within(5, 7)));
            assert!([2, 4].contains(&random.one_of(&[2, 4])));
        }
    }
}
