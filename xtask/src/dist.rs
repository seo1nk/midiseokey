//! The app, a zip of it and an installer.
use crate::{Result, at, licenses, root, run};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Oldest macOS that the app starts on, as in the PRD.
const MACOS: &str = "13.0";

fn build(target: &str) -> Result<PathBuf> {
    let mut cargo = crate::cargo();
    cargo
        .args(["build", "--release", "--locked", "-p", "midiseokey"])
        .args(["--target", target])
        .env("MACOSX_DEPLOYMENT_TARGET", MACOS);
    if target.contains("windows") {
        // A new computer lacks the Visual C++ runtime.
        cargo.env(
            "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS",
            "-C target-feature=+crt-static",
        );
    }
    run(&mut cargo)?;
    let name = format!("midiseokey{}", std::env::consts::EXE_SUFFIX);
    Ok(root()
        .join("target")
        .join(target)
        .join("release")
        .join(name))
}

pub(crate) fn make() -> Result {
    let dist = root().join("target/dist");
    // Nothing from an earlier build may slip in.
    if dist.exists() {
        fs::remove_dir_all(&dist).map_err(at(&dist))?;
    }
    fs::create_dir_all(&dist).map_err(at(&dist))?;
    let files = if cfg!(target_os = "macos") {
        macos(&dist)?
    } else if cfg!(windows) {
        windows(&dist)?
    } else {
        return Err("Downloads can be built on macOS and Windows only.".into());
    };
    for file in files {
        let size = fs::metadata(&file).map_err(at(&file))?.len();
        println!("{} ({:.1} MB)", file.display(), size as f64 / 1e6);
    }
    Ok(())
}

/// A folder with everything but the app itself.
fn stage(dist: &Path, name: &str, system: &str) -> Result<PathBuf> {
    let stage = dist.join(name);
    fs::create_dir_all(&stage).map_err(at(&stage))?;
    let root = root();
    let readme = format!("packaging/{system}/README.txt");
    for (from, to) in [
        (root.join(readme), "README.txt"),
        (root.join("LICENSE-MIT"), "LICENSE-MIT.txt"),
        (root.join("LICENSE-APACHE"), "LICENSE-APACHE.txt"),
        (root.join("assets/README.md"), "PIANO.txt"),
        (licenses::write()?, "THIRD_PARTY_LICENSES.txt"),
    ] {
        fs::copy(&from, stage.join(to)).map_err(at(&from))?;
    }
    Ok(stage)
}

fn macos(dist: &Path) -> Result<Vec<PathBuf>> {
    let name = format!("midiseokey-{VERSION}-macos-universal");
    let stage = stage(dist, &name, "macos")?;
    let app = stage.join("midiseokey.app");
    let programs = app.join("Contents/MacOS");
    fs::create_dir_all(&programs).map_err(at(&programs))?;
    let mut lipo = Command::new("lipo");
    lipo.arg("-create");
    for target in ["aarch64-apple-darwin", "x86_64-apple-darwin"] {
        lipo.arg(build(target)?);
    }
    run(lipo.arg("-output").arg(programs.join("midiseokey")))?;
    let plist = root().join("packaging/macos/Info.plist");
    let text = fs::read_to_string(&plist).map_err(at(&plist))?;
    let text = text.replace("{VERSION}", VERSION).replace("{MACOS}", MACOS);
    let plist = app.join("Contents/Info.plist");
    fs::write(&plist, text).map_err(at(&plist))?;
    let resources = app.join("Contents/Resources");
    fs::create_dir_all(&resources).map_err(at(&resources))?;
    let icon = root().join("packaging/icon/midiseokey.icns");
    fs::copy(&icon, resources.join("midiseokey.icns")).map_err(at(&icon))?;
    // Apple silicon only starts signed programs. This signature names nobody.
    run(Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(&app))?;
    run(Command::new("codesign")
        .args(["--verify", "--strict"])
        .arg(&app))?;

    let zip = dist.join(format!("{name}.zip"));
    run(Command::new("ditto")
        .args(["-c", "-k", "--keepParent"])
        .arg(&stage)
        .arg(&zip))?;

    let content = dist.join("pkg");
    let installed = content.join("Applications/midiseokey.app");
    run(Command::new("ditto").arg(&app).arg(&installed))?;
    // The installer would otherwise update a copy that was moved elsewhere.
    let parts = dist.join("parts.plist");
    run(Command::new("pkgbuild")
        .args(["--analyze", "--root"])
        .arg(&content)
        .arg(&parts))?;
    run(Command::new("plutil")
        .args(["-replace", "0.BundleIsRelocatable", "-bool", "NO"])
        .arg(&parts))?;
    let pkg = dist.join(format!("{name}.pkg"));
    run(Command::new("pkgbuild")
        .arg("--root")
        .arg(&content)
        .arg("--component-plist")
        .arg(&parts)
        .args(["--identifier", "io.github.seo1nk.midiseokey.pkg"])
        .args(["--version", VERSION, "--install-location", "/"])
        .arg(&pkg))?;
    Ok(vec![zip, pkg])
}

fn windows(dist: &Path) -> Result<Vec<PathBuf>> {
    let name = format!("midiseokey-{VERSION}-windows-x64");
    let stage = stage(dist, &name, "windows")?;
    let program = build("x86_64-pc-windows-msvc")?;
    fs::copy(&program, stage.join("midiseokey.exe")).map_err(at(&program))?;

    let zip = dist.join(format!("{name}.zip"));
    // The tar of Git comes first in PATH there and cannot write a zip.
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    run(Command::new(Path::new(&system).join(r"System32\tar.exe"))
        .args(["-a", "-c", "-f"])
        .arg(&zip)
        .arg("-C")
        .arg(dist)
        .arg(&name))?;

    let define = |name: &str, value: &dyn std::fmt::Display| format!("/D{name}={value}");
    run(Command::new(inno_setup()?)
        .arg("/Q")
        .arg(define("Version", &VERSION))
        .arg(define("SourceDir", &stage.display()))
        .arg(define("OutputDir", &dist.display()))
        .arg(root().join("packaging/windows/midiseokey.iss")))?;
    let setup = dist.join(format!("{name}-setup.exe"));
    Ok(vec![zip, setup])
}

/// Inno Setup 6. The computers of GitHub have it.
fn inno_setup() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("ISCC") {
        return Ok(path.into());
    }
    ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .flat_map(|base| ["", "Programs"].map(|dir| Path::new(&base).join(dir)))
        .map(|dir| dir.join("Inno Setup 6").join("ISCC.exe"))
        .find(|path| path.exists())
        .ok_or_else(|| {
            "Inno Setup 6 was not found. Run `winget install JRSoftware.InnoSetup`, \
             or set ISCC to the path of ISCC.exe."
                .into()
        })
}
