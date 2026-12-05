//! Self-restart support for the "Restart Server" control.
//!
//! Python re-executes its own interpreter with os.execv, so the server comes
//! back with no supervisor. A plain exit() is enough on a systemd host but
//! leaves a Windows install dead, which is what users reported as "restart
//! just shuts it down".

use std::ffi::OsString;

/// Replace or respawn this process. Returns false when the replacement could
/// not be started (the caller then falls back to exiting).
#[cfg(unix)]
pub fn restart_process() -> bool {
    use std::os::unix::process::CommandExt;

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // exec() only returns on failure: it replaces this image, keeping the
    // supervisor's view of the process (systemd still sees one PID).
    let err = std::process::Command::new(exe).args(args).exec();
    tracing::error!("restart exec failed: {}", err);
    false
}

/// Windows has no exec(); spawn the replacement and give it a short delay so
/// the old process can release the listening port first (main.rs honours
/// RH_RESTART_DELAY_MS before binding).
#[cfg(windows)]
pub fn restart_process() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match std::process::Command::new(exe)
        .args(args)
        .env("RH_RESTART_DELAY_MS", "1500")
        .spawn()
    {
        Ok(_) => true,
        Err(e) => {
            tracing::error!("restart spawn failed: {}", e);
            false
        }
    }
}
