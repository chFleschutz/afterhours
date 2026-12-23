//! Tauri embeds the page from `web/dist` and does not compile without that folder, so a checkout
//! whose page was never built gets a placeholder. `cargo test` and `cargo clippy` need no Node.

use std::{fs, path::Path};

const PLACEHOLDER: &str = "<!doctype html><title>afterhours</title><p>The page is not built: run npm run build in web.</p>";

fn main() {
    let page = Path::new("web/dist/index.html");
    if !page.exists() {
        fs::create_dir_all("web/dist").expect("cannot create web/dist");
        fs::write(page, PLACEHOLDER).expect("cannot write web/dist/index.html");
    }
    // Vite names its files after their content, so a new page means new files.
    println!("cargo:rerun-if-changed=web/dist");
    tauri_build::build();
}
