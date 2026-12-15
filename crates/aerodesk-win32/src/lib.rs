#![cfg(windows)]

mod capture;
mod desktop;
mod desktop_lock;
mod glow;
mod identity;
mod input;
mod pipe;
mod session;
mod target;

pub use desktop::{Accessibility, WindowsDesktop};
pub use desktop_lock::DesktopMutex;
pub use identity::{enable_physical_pixels, session_id};
pub use pipe::{PipeListener, WinConnection, WinPipeClient};
