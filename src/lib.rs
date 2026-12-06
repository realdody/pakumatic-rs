//! pakumatic as a library: everything except the terminal UI, for programs
//! that drive updates themselves (such as a server panel).
//!
//! The `pakumatic` binary compiles these same modules for its CLI and TUI.

pub mod apply;
pub mod curseforge;
pub mod flame_key;
pub mod mrpack;
pub mod net;
pub mod plan;
pub mod serverpack;
pub mod session;
pub mod state;
pub mod util;
