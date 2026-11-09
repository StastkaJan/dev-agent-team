//! Worker self-update (relay spec §9): signed releases (R2a), the install layout and `setup --local` (R2b), the update engine (R2c), the hello's compatibility decision (R2d).

pub mod version;
pub mod keys;
pub mod manifest;
pub mod cli;
pub mod fetch;
pub mod unpack;
pub mod layout;
pub mod state;
pub mod stage;
pub mod sys;
pub mod install;
pub mod drain;
pub mod local;
#[cfg(test)]
pub mod testing;
pub mod settings;
pub mod attempt;
pub mod engine;
pub mod apply;
pub mod compat;
pub mod decide;
pub mod judge;
