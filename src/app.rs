//! From the command line to the open window: the same for afterhours itself (`main.rs`) and for
//! the trial on invented projects (`examples/demo.rs`), which only bring what they stand on.

use std::env;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Context;

use crate::home::{self, Home};
use crate::host::{Host, Parts};
use crate::launch::{self, Autostart, NoAutostart, Open, RunKey};
use crate::project::Engine;
use crate::tools::Tools;
use crate::{awake, log, plugin, shell};

/// What the app stands on.
pub struct Base {
    pub tools: Arc<dyn Tools>,
    pub engine: Arc<dyn Engine>,
}

/// The whole of `main`. Nothing may run before it. `base` is called once this is the only app on
/// its data.
pub fn main(base: impl FnOnce(&Home) -> anyhow::Result<Base> + Send + 'static) -> ExitCode {
    let run = launch::begin().map(|open| {
        run(open, base).unwrap_or_else(|error| {
            launch::say_why(&format!("{error:#}"));
            ExitCode::FAILURE
        })
    });
    run.unwrap_or_else(|code| code)
}

fn run(
    open: Open,
    base: impl FnOnce(&Home) -> anyhow::Result<Base> + Send + 'static,
) -> anyhow::Result<ExitCode> {
    let home = Home::find()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    tauri::async_runtime::set(runtime.handle().clone());
    let start = shell::Start {
        open,
        data: home.root().to_owned(),
        instance: home.instance(),
    };
    let handle = runtime.handle().clone();
    let code = shell::run(start, move || {
        let _runtime = handle.enter();
        start_host(home, base)
    })?;
    // The host has closed and saved. What still hangs ends with the process.
    runtime.shutdown_background();
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}

/// This is the only app of its name now, so it may take the data root.
fn start_host(
    home: Home,
    base: impl FnOnce(&Home) -> anyhow::Result<Base>,
) -> anyhow::Result<Host> {
    let root = home.root().to_owned();
    // The owner may have quit it a moment ago, and it still ends its sessions.
    let lock = home.lock_within(shell::END_WITHIN)?.with_context(|| {
        format!(
            "Another afterhours still uses the data in {}. Quit it, or end it in the Task Manager, \
             and start afterhours again.",
            root.display()
        )
    })?;
    // Windows keeps a folder that is the working directory of a program: the owner could neither
    // move nor delete the one they started afterhours in.
    env::set_current_dir(&root).with_context(|| format!("cannot use {}", root.display()))?;
    log::start(&home.log_file())?;
    tracing::info!(
        "afterhours {} with the data in {}",
        env!("CARGO_PKG_VERSION"),
        root.display()
    );
    let plugin = plugin::install(&root)?;
    let Base { tools, engine } = base(&home)?;
    let host = Host::start(Parts {
        home,
        lock,
        plugin,
        tools,
        engine,
        autostart: autostart(),
        exe: env::current_exe()?,
    })?;
    awake::spawn(host.runs());
    Ok(host)
}

/// Windows starts the app without its environment, so one that was given another data root by it
/// would come up with the owner's.
fn autostart() -> Arc<dyn Autostart> {
    if env::var_os(home::ROOT_VARIABLE).is_some() {
        Arc::new(NoAutostart)
    } else {
        Arc::new(RunKey)
    }
}
