//! suzuri's terminal core: no UI, no Tauri. A `Pane` owns one shell
//! (PTY actor + reader + frame thread) and hands binary frames to a sink.

pub mod block;
pub mod cwd;
pub mod echo;
pub mod engine;
pub mod fg;
pub mod frame;
pub mod ghostty;
pub mod images;
pub mod input;
pub mod palette;
pub mod pane;
pub mod protocols;
pub mod shell;

pub use engine::{Engine, EngineEvent, Link, SelectKind};
pub use fg::{clean_name, program_behind};
pub use ghostty::{Ghostty, set_clipboard_reader};
pub use input::{MouseEvent, MouseKind};
pub use pane::{Out, Pane, PaneConfig, Sink, State, Submit};
