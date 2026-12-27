//! The app as the owner starts it. All of it is in the library: see `app.rs`.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;
use std::sync::Arc;

use afterhours::app::{self, Base};
use afterhours::engine::Pipeline;
use afterhours::tools::PcTools;

fn main() -> ExitCode {
    app::main(|_| {
        Ok(Base {
            tools: Arc::new(PcTools),
            engine: Arc::new(Pipeline),
        })
    })
}
