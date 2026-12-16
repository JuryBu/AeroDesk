#![cfg(windows)]

mod capsule;
mod capture;
mod clipboard;
mod desktop;
mod desktop_lock;
mod glow;
mod identity;
mod input;
mod pipe;
mod session;
mod target;

pub use capsule::VisualOptions;
pub use desktop::{Accessibility, WindowsDesktop};
pub use desktop_lock::DesktopMutex;
pub use identity::{enable_physical_pixels, session_id};
pub use input::Takeover;
pub use pipe::{PipeListener, WinConnection, WinPipeClient};
