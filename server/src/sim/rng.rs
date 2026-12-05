//! SplitMix64: the game's seeded random generator, the same as `SplitMix64` in the game
//! (tetris_coliseum godot/rng.gd), so one seed gives the same pieces on the phone and here.

#[derive(Clone, Debug)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// 0 <= result < n, for n >= 1: the top 31 bits, like the game's `below`.
    pub fn below(&mut self, n: i32) -> i32 {
        ((self.next_u64() >> 33) % n as u64) as i32
    }

    /// lo <= result <= hi.
    pub fn range_int(&mut self, lo: i32, hi: i32) -> i32 {
        lo + self.below(hi - lo + 1)
    }

    /// 0.0 <= result < 1.0.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / 9_007_199_254_740_992.0
    }
}

#[cfg(test)]
mod tests {
    use super::SplitMix64;

    /// The same numbers as test.gd in the game (printed there as signed ints).
    #[test]
    fn same_numbers_as_the_game() {
        let want: [(u64, [i64; 5]); 3] = [
            (0, [-2152535657050944081, 7960286522194355700, 487617019471545679, -537132696929009172, 1961750202426094747]),
            (1, [-7995527694508729151, -4689498862643123097, -534904783426661026, 8196980753821780235, 8195237237126968761]),
            (1234567, [6457827717110365317, 3203168211198807973, -8629252141511181193, 4593380528125082431, -2037821214251327795]),
        ];
        for (seed, values) in want {
            let mut r = SplitMix64::new(seed);
            for v in values {
                assert_eq!(r.next_u64() as i64, v, "seed {seed}");
            }
        }
        let mut r = SplitMix64::new(42);
        let picks: Vec<i32> = (0..8).map(|_| r.range_int(0, 8)).collect();
        assert_eq!(picks, [3, 8, 0, 8, 6, 5, 1, 0]);
        assert_eq!(SplitMix64::new(42).unit(), 6679422623415661.0 / 9_007_199_254_740_992.0);
    }
}
