//! Runs other people's work on the host's machine, inside a sandbox, and never
//! outside one.

pub mod hardware;
pub mod inference;
pub mod sandbox;
pub mod workload;

pub use hardware::{Gpu, Hardware};
pub use sandbox::{Backend, Running, SandboxSpec};
