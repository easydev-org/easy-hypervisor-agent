//! THE ONLY per-OS code. Everything else is portable. Rust analogue of the Go agent's
//! `platform_other.go` / `platform_windows.go`: choose the shell, spawn/reap/kill a child, power off,
//! and answer "am I root". The concrete `Command`/`Child` types are provided by the selected backend.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{
    command_argv, command_shell, do_shutdown, is_root, mode_bits, read_at,
    set_create_mode, spawn, write_at, Child, Command,
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{
    command_argv, command_shell, do_shutdown, is_root, mode_bits, read_at,
    set_create_mode, spawn, write_at, Child, Command,
};
