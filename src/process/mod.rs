#[cfg(unix)]
pub mod exec;
pub mod input;
#[allow(clippy::module_inception)]
pub mod process;
pub mod process_spec;
#[cfg(unix)]
pub mod unix_process;
#[cfg(unix)]
pub mod unix_processes_waiter;
#[cfg(windows)]
pub mod win_cmdline;
#[cfg(windows)]
pub mod win_process;

#[cfg(unix)]
pub type NativeProcess = unix_process::UnixProcess;
#[cfg(windows)]
pub type NativeProcess = win_process::WinProcess;
