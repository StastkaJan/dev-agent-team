//! Worker self-update (relay spec §9): signed releases (R2a), the install layout and `setup --local` (R2b), the update engine (R2c), the hello's compatibility decision (R2d).

pub mod version;
pub mod keys;
pub mod manifest;
pub mod cli;
#[cfg(test)]
pub mod testing;
