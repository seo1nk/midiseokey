//! Builds what people download. The same command runs on GitHub and at home.
//!
//! ```sh
//! cargo xtask dist        # the app, a zip and an installer, in target/dist
//! cargo xtask licenses    # only THIRD_PARTY_LICENSES.txt
//! cargo xtask icons       # the icon files, after a change to the drawing
//! ```

mod dist;
mod icons;
mod licenses;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

type Result<T = ()> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let task = std::env::args().nth(1);
    let result = match task.as_deref() {
        Some("dist") => dist::make(),
        Some("licenses") => licenses::write().map(|path| println!("{}", path.display())),
        Some("icons") => icons::write().map(|paths| {
            for path in paths {
                println!("{}", path.display());
            }
        }),
        _ => Err("Use `cargo xtask dist`, `licenses` or `icons`.".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn root() -> PathBuf {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    here.parent().unwrap_or(here).to_path_buf()
}

fn cargo() -> Command {
    let mut cargo = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cargo.current_dir(root());
    cargo
}

fn run(command: &mut Command) -> Result {
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{command:?} failed: {status}")),
        Err(err) => Err(format!("cannot run {command:?}: {err}")),
    }
}

fn output(command: &mut Command) -> Result<Vec<u8>> {
    let out = command
        .output()
        .map_err(|err| format!("cannot run {command:?}: {err}"))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let error = String::from_utf8_lossy(&out.stderr);
    Err(format!("{command:?} failed: {error}"))
}

/// Names the file or folder in an error.
fn at(path: &Path) -> impl FnOnce(std::io::Error) -> String {
    move |err| format!("{}: {err}", path.display())
}
