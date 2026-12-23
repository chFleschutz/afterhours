//! Keeps the PC awake while something runs: Windows would otherwise sleep in the middle of an
//! unattended session, because it counts only the owner's input as use. While nothing runs the
//! PC may sleep. The screen may turn off always.

use tokio::sync::watch;

/// Keeps the PC awake while `runs` says so, until its sender is gone.
pub fn spawn(mut runs: watch::Receiver<bool>) {
    // Windows ties the request to the thread that makes it, so one thread makes them all.
    let (wanted, requests) = std::sync::mpsc::channel::<bool>();
    let thread = std::thread::Builder::new().name("keep-awake".to_owned());
    if let Err(error) = thread.spawn(move || requests.into_iter().for_each(keep_awake)) {
        tracing::warn!("cannot keep the PC awake while an issue runs: {error}");
        return;
    }
    tokio::spawn(async move {
        let mut last = false;
        loop {
            let now = *runs.borrow_and_update();
            if now != last && wanted.send(now).is_err() {
                return;
            }
            last = now;
            if runs.changed().await.is_err() {
                return;
            }
        }
    });
}

#[cfg(windows)]
fn keep_awake(on: bool) {
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };
    let flags = if on {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    // SAFETY: a plain call without pointers.
    if unsafe { SetThreadExecutionState(flags) } == 0 {
        tracing::warn!(
            "Windows refused to {} awake",
            if on { "stay" } else { "stop staying" }
        );
    }
}

#[cfg(not(windows))]
fn keep_awake(_on: bool) {}
