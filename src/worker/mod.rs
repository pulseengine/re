//! Confined workers: a child `re exec` under zwinger, in its own git worktree, reaching the
//! model only through a loopback relay.

pub mod profile;
pub mod relay;
pub mod run;
pub mod worktree;
