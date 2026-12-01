use std::str::FromStr;

/// A bounded execution-time limit. Each caller defines its default and range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parallelism<const DEFAULT: usize, const MAX: usize>(usize);

impl<const DEFAULT: usize, const MAX: usize> Parallelism<DEFAULT, MAX> {
    pub fn get(self) -> usize {
        self.0
    }
}

impl<const DEFAULT: usize, const MAX: usize> Default for Parallelism<DEFAULT, MAX> {
    fn default() -> Self {
        const { assert!(DEFAULT >= 1 && DEFAULT <= MAX) };
        Self(DEFAULT)
    }
}

impl<const DEFAULT: usize, const MAX: usize> FromStr for Parallelism<DEFAULT, MAX> {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .parse::<usize>()
            .ok()
            .filter(|value| (1..=MAX).contains(value))
            .map(Self)
            .ok_or_else(|| format!("expected an integer from 1 to {MAX}"))
    }
}
