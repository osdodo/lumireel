//! The agent terminal, ported from syro (crates/core/src/term.rs + crates/app/src/pane/terminal.rs).

mod session;
pub mod status;
mod view;

pub use session::{TermSession, TermSize, TermSpec};
pub use status::AgentStatus;
pub use view::{TerminalEvent, TerminalView};
