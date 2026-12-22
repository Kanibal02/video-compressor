//! Windows shell integration for the Video Compressor desktop app, independent of any UI
//! toolkit:
//!
//! - [`acquire`]: single instance with file forwarding ("Send to" while the app is open).
//! - [`bring_to_front`]: raise the app's window without synthetic input.
//! - [`clipboard::copy_files`]: put output files on the clipboard for Ctrl+V into Discord or
//!   Explorer.
//! - [`reveal_in_explorer`], [`open_with_default_app`], [`open_url`], [`beep`].
//! - Shortcuts: [`create_shortcut`], [`read_shortcut`] and the "Send to" entry
//!   ([`sendto_install`], [`sendto_remove`], [`sendto_installed`]).
//! - [`installed_fonts`]: font families with their files.
//! - [`set_app_user_model_id`] for taskbar grouping, [`is_dark_mode`] for the system theme.
//!
//! The app is Windows-only; on other targets everything compiles and returns
//! [`Error::Unsupported`] (or `false`/`None`).
//!
//! Typical start-up:
//! ```no_run
//! # fn main() -> vidcomp_shell::Result<()> {
//! use vidcomp_shell::{APP_USER_MODEL_ID, Startup};
//! let files: Vec<std::path::PathBuf> = std::env::args_os().skip(1).map(Into::into).collect();
//! let _ = vidcomp_shell::set_app_user_model_id(APP_USER_MODEL_ID);
//! let instance = match vidcomp_shell::acquire(APP_USER_MODEL_ID, &files) {
//!     Ok(Startup::Forwarded) => return Ok(()), // the open window has the files now
//!     Ok(Startup::Primary(instance)) => Some(instance),
//!     Err(_) => None, // run standalone rather than lose the files
//! };
//! // In the UI: instance.set_notify(move || ctx.request_repaint()), then each frame
//! // `for paths in instance.drain() { add(paths); bring_to_front(hwnd); }`.
//! # drop(instance); Ok(()) }
//! ```

pub mod clipboard;
mod desktop;
mod error;
mod fonts;
mod instance;
mod shortcut;
#[cfg(windows)]
mod win;

pub use desktop::{
    APP_USER_MODEL_ID, beep, bring_to_front, is_dark_mode, open_url, open_with_default_app,
    reveal_in_explorer, set_app_user_model_id,
};
pub use error::{Error, Result};
pub use fonts::{FontFamily, installed_fonts};
pub use instance::{Instance, MAX_MESSAGE_BYTES, Startup, acquire};
pub use shortcut::{
    SHORTCUT_DESCRIPTION, SHORTCUT_NAME, Shortcut, create_shortcut, read_shortcut, sendto_dir,
    sendto_install, sendto_installed, sendto_remove, start_menu_programs_dir,
};
