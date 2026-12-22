//! The licenses of everything that is compiled into the app.
use crate::{Result, at, cargo, output, root};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const PREFIXES: [&str; 6] = [
    "license",
    "licence",
    "copying",
    "notice",
    "copyright",
    "unlicense",
];

struct Package<'a> {
    name: String,
    license: &'a str,
    source: &'a str,
    texts: Vec<String>,
}

/// Writes `target/dist/THIRD_PARTY_LICENSES.txt`.
pub(crate) fn write() -> Result<PathBuf> {
    let version = output(Command::new("rustc").arg("-vV"))?;
    let version = String::from_utf8_lossy(&version);
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .ok_or("rustc does not name its host")?;
    let json = output(
        cargo()
            .args(["metadata", "--format-version", "1", "--locked"])
            .args(["--filter-platform", host]),
    )?;
    let metadata: Value = serde_json::from_slice(&json).map_err(|err| err.to_string())?;
    let text = render(&packages(&metadata)?);
    let dist = root().join("target/dist");
    fs::create_dir_all(&dist).map_err(at(&dist))?;
    let path = dist.join("THIRD_PARTY_LICENSES.txt");
    fs::write(&path, text).map_err(at(&path))?;
    Ok(path)
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// Follows the dependencies of the app. Build tools and macros stay out of it.
fn packages(metadata: &Value) -> Result<Vec<Package<'_>>> {
    let by_id = |all| -> HashMap<&str, &Value> { list(all).map(|v| (text(&v["id"]), v)).collect() };
    let all = by_id(&metadata["packages"]);
    let nodes = by_id(&metadata["resolve"]["nodes"]);
    let own: BTreeSet<_> = list(&metadata["workspace_members"]).map(text).collect();
    let is_macro = |id| {
        all.get(id).is_some_and(|package| {
            list(&package["targets"])
                .flat_map(|target| list(&target["kind"]))
                .any(|kind| kind == "proc-macro")
        })
    };
    let app = own.iter().find(|id| all[**id]["name"] == "midiseokey");
    let mut open = vec![*app.ok_or("The app is not in the workspace.")?];
    let mut seen = BTreeSet::new();
    while let Some(id) = open.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(node) = nodes.get(id) else { continue };
        for dependency in list(&node["deps"]) {
            let id = text(&dependency["pkg"]);
            let used = list(&dependency["dep_kinds"]).any(|kind| kind["kind"].is_null());
            if used && !is_macro(id) {
                open.push(id);
            }
        }
    }
    let mut packages: Vec<_> = seen.difference(&own).map(|id| package(all[id])).collect();
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(packages)
}

fn package(package: &Value) -> Package<'_> {
    let folder = Path::new(text(&package["manifest_path"])).parent();
    let mut files: Vec<PathBuf> = folder
        .and_then(|folder| fs::read_dir(folder).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let name = name.to_lowercase();
            PREFIXES.iter().any(|prefix| name.starts_with(prefix))
        })
        .collect();
    if let (Some(folder), Some(file)) = (folder, package["license_file"].as_str()) {
        files.push(folder.join(file));
    }
    files.sort();
    files.dedup();
    Package {
        name: format!("{} {}", text(&package["name"]), text(&package["version"])),
        license: package["license"].as_str().unwrap_or("see its text"),
        source: text(&package["repository"]),
        texts: files
            .iter()
            .filter_map(|file| fs::read_to_string(file).ok())
            .map(|text| text.trim().replace("\r\n", "\n"))
            .collect(),
    }
}

fn render(packages: &[Package<'_>]) -> String {
    let mut out = format!(
        "midiseokey contains the following {} packages. Each belongs to its authors.\n\
         The piano sound has its own license, in PIANO.txt.\n\n",
        packages.len()
    );
    // Many packages share one text.
    let mut users: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut without = Vec::new();
    for package in packages {
        let Package {
            name,
            license,
            source,
            texts,
        } = package;
        let _ = writeln!(out, "- {name} | {license} | {source}");
        if texts.is_empty() {
            without.push(package);
        }
        for text in texts {
            users.entry(text).or_default().push(name);
        }
    }
    let line = "-".repeat(72);
    for (text, names) in users {
        let _ = writeln!(out, "\n{line}\n{}\n\n{text}", names.join(", "));
    }
    if !without.is_empty() {
        let _ = writeln!(
            out,
            "\n{line}\nThese packages come without a text. \
             Their licenses are at https://spdx.org/licenses/.\n"
        );
        for Package { name, license, .. } in without {
            let _ = writeln!(out, "- {name} | {license}");
        }
    }
    out
}
