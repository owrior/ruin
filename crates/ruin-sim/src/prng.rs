//! The simulator's only source of randomness: Xoshiro256++ seeded through SplitMix64, owned here
//! so runs replay exactly across Rust and dependency versions. No floats: probabilities are
//! integer [`Ratio`]s.

/// A probability `numerator / denominator`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ratio {
    pub numerator: u64,
    pub denominator: u64,
}

pub const fn ratio(numerator: u64, denominator: u64) -> Ratio {
    assert!(denominator > 0 && numerator <= denominator);
    Ratio { numerator, denominator }
}

#[derive(Debug, Clone)]
pub struct Prng {
    s: [u64; 4],
}

impl Prng {
    pub fn from_seed(seed: u64) -> Self {
        let mut x = seed;
        let mut next = || {
            x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        Prng { s: [next(), next(), next(), next()] }
    }

    pub fn next_u64(&mut self) -> u64 {
        let s = &mut self.s;
        let result = s[0].wrapping_add(s[3]).rotate_left(23).wrapping_add(s[0]);
        let t = s[1] << 17;
        s[2] ^= s[0];
        s[3] ^= s[1];
        s[1] ^= s[2];
        s[0] ^= s[3];
        s[2] ^= t;
        s[3] = s[3].rotate_left(45);
        result
    }

    /// Uniform in `0..=max`, without modulo bias.
    pub fn int_inclusive(&mut self, max: u64) -> u64 {
        if max == u64::MAX {
            return self.next_u64();
        }
        let n = max + 1;
        let zone = u64::MAX - (u64::MAX % n) - 1;
        loop {
            let v = self.next_u64();
            if v <= zone {
                return v % n;
            }
        }
    }

    /// Uniform in `min..=max`.
    pub fn range_inclusive(&mut self, min: u64, max: u64) -> u64 {
        assert!(min <= max);
        min + self.int_inclusive(max - min)
    }

    /// Uniform index into a non-empty collection of `len` items.
    pub fn index(&mut self, len: usize) -> usize {
        assert!(len > 0);
        self.int_inclusive(len as u64 - 1) as usize
    }

    pub fn chance(&mut self, r: Ratio) -> bool {
        self.int_inclusive(r.denominator - 1) < r.numerator
    }

    pub fn boolean(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.index(items.len())]
    }

    /// Like [`Prng::pick`], `None` (drawing nothing) when there is nothing to pick.
    pub fn pick_opt<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        (!items.is_empty()).then(|| self.pick(items))
    }

    /// An index chosen with probability proportional to `weights[i]`. At least one weight must
    /// be positive.
    pub fn weighted(&mut self, weights: &[u64]) -> usize {
        let total: u64 = weights.iter().sum();
        assert!(total > 0, "all weights are zero");
        let mut roll = self.int_inclusive(total - 1);
        for (i, w) in weights.iter().enumerate() {
            if roll < *w {
                return i;
            }
            roll -= w;
        }
        unreachable!("roll below total")
    }

    /// Swarm weights for `n` kinds: a random non-empty subset gets weights in 1..=100, the rest
    /// 0. Some kinds are disabled for the whole run and the rest have very different
    /// probabilities, which reaches combinations uniform weights average away.
    pub fn swarm_weights(&mut self, n: usize) -> Vec<u64> {
        let enabled = self.range_inclusive(1, n as u64) as usize;
        let mut order: Vec<usize> = (0..n).collect();
        self.shuffle(&mut order);
        let mut weights = vec![0; n];
        for &i in &order[..enabled] {
            weights[i] = self.range_inclusive(1, 100);
        }
        weights
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.int_inclusive(i as u64) as usize;
            items.swap(i, j);
        }
    }

    /// Mostly small, occasionally large: `2^k - 1 + r` for a uniform `k` in `0..=max_bits`.
    pub fn int_skewed(&mut self, max_bits: u32) -> u64 {
        let bits = self.int_inclusive(max_bits as u64) as u32;
        if bits == 0 {
            return 0;
        }
        (1u64 << (bits - 1)) + self.int_inclusive((1u64 << (bits - 1)) - 1)
    }
}

/// A seed given as a number, or as a git commit hash (its first 16 hex digits), so CI can run
/// "the seed of this commit".
pub fn parse_seed(s: &str) -> Option<u64> {
    if let Ok(n) = s.parse::<u64>() {
        return Some(n);
    }
    let hex = s.trim();
    (hex.len() >= 16 && hex.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| u64::from_str_radix(&hex[..16], 16).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pinned outputs: a change here changes every seed's run, so it must be deliberate.
    #[test]
    fn outputs_are_pinned() {
        let mut p = Prng::from_seed(92);
        let got: Vec<u64> = (0..3).map(|_| p.next_u64()).collect();
        let mut q = Prng::from_seed(92);
        assert_eq!(got, (0..3).map(|_| q.next_u64()).collect::<Vec<_>>());
        assert_eq!(Prng::from_seed(92).int_inclusive(9), Prng::from_seed(92).int_inclusive(9));
        // Recorded from the first build of this generator.
        assert_eq!(got, [2727371348005577000, 4274804944298364230, 12380187680057677358], "output changed");
    }

    #[test]
    fn ranges_hold() {
        let mut p = Prng::from_seed(1);
        for _ in 0..10_000 {
            let v = p.range_inclusive(3, 7);
            assert!((3..=7).contains(&v));
            assert!(p.int_skewed(10) < 1024);
        }
        let w = p.swarm_weights(6);
        assert!(w.iter().any(|w| *w > 0) && w.iter().all(|w| *w <= 100));
    }

    #[test]
    fn seeds_parse_from_numbers_and_commits() {
        assert_eq!(parse_seed("42"), Some(42));
        assert_eq!(parse_seed("68d6e7b0123456789abcdef0123456789abcdef0"), Some(0x68d6e7b012345678));
        assert_eq!(parse_seed("xyz"), None);
    }
}
