// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Keeps the packages of the workspace few. The rules are under "Before you
//! add a package" in `docs/dependency-upgrades.md`.

use regex::Regex;
use std::collections::{BTreeSet, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;
use toml::{Table, Value};

/// The most packages from outside that `Cargo.lock` may hold. An update brings
/// one or two now and then, so there is a little room. A pull request that
/// needs more raises this number and says why.
const MOST_OUTSIDE_PACKAGES: usize = 740;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("this crate is a folder of the workspace")
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_toml(name: &str) -> Table {
    read(&root().join(name))
        .parse()
        .unwrap_or_else(|error| panic!("{name}: {error}"))
}

/// The folder of every crate and its manifest. The fuzz targets are a
/// workspace of their own.
fn crates() -> Vec<(String, Table)> {
    let workspace = read_toml("Cargo.toml");
    let members = workspace["workspace"]["members"].as_array();
    members
        .expect("a list of folders")
        .iter()
        .filter_map(Value::as_str)
        .chain(["p2poolv2_lib/fuzz"])
        .map(|folder| (folder.into(), read_toml(&format!("{folder}/Cargo.toml"))))
        .collect()
}

/// What `manifest` declares under `kind`, also for single platforms.
fn declared<'a>(manifest: &'a Table, kind: &str) -> Vec<(&'a String, &'a Value)> {
    let platforms = manifest.get("target").and_then(Value::as_table);
    platforms
        .into_iter()
        .flat_map(Table::values)
        .filter_map(Value::as_table)
        .chain([manifest])
        .filter_map(|table| table.get(kind)?.as_table())
        .flatten()
        .collect()
}

/// Adds the Rust code at `path` to `code`, without comments. A crate inside a
/// folder has a manifest of its own and does not count.
fn add_code(path: &Path, code: &mut String) {
    if path.is_dir() {
        if !path.join("Cargo.toml").exists() {
            for entry in fs::read_dir(path).expect("a folder") {
                add_code(&entry.expect("an entry of the folder").path(), code);
            }
        }
    } else if path.extension() == Some(OsStr::new("rs")) {
        for line in read(path).lines() {
            code.push_str(line.split("//").next().unwrap_or_default());
            code.push('\n');
        }
    }
}

/// The code of the crate in `folder` that may use what is under `kind`.
fn code_for(kind: &str, folder: &str) -> String {
    let mut code = String::new();
    for entry in fs::read_dir(root().join(folder)).expect("the folder of a crate") {
        let path = entry.expect("an entry of the folder").path();
        let counts = match path.file_name().and_then(OsStr::to_str) {
            Some("target") => false,
            Some("build.rs") => kind == "build-dependencies",
            Some("tests" | "benches" | "examples") => kind == "dev-dependencies",
            _ => kind != "build-dependencies",
        };
        if counts {
            add_code(&path, &mut code);
        }
    }
    code
}

/// The first name of every path in `code`: `use NAME` or `NAME::`, not the
/// `NAME::` in `crate::NAME::` or in `.NAME::<T>()`.
fn first_names(code: &str) -> HashSet<&str> {
    Regex::new(r"(?m)\buse\s+(?:::)?(\w+)|(?:^|[^\w:.]|\.\.)(?:::)?(\w+)::")
        .expect("a pattern")
        .captures_iter(code)
        .filter_map(|found| found.get(1).or(found.get(2)))
        .map(|name| name.as_str())
        .collect()
}

#[test]
fn test_first_names_are_those_of_whole_paths() {
    let code = "use a::x;\nb::f(::c::D, &e::F { ..g::x() }, 0..h::X);\nx.y::<crate::z::T>();";
    let expected = ["a", "b", "c", "e", "g", "h", "crate"];
    assert_eq!(first_names(code), HashSet::from(expected));
}

#[test]
fn test_code_uses_every_declared_package() {
    let mut unused = Vec::new();
    for (folder, manifest) in crates() {
        for kind in ["dependencies", "dev-dependencies", "build-dependencies"] {
            let code = code_for(kind, &folder);
            let used = first_names(&code);
            for (package, _) in declared(&manifest, kind) {
                if !used.contains(package.replace('-', "_").as_str()) {
                    unused.push(format!("{folder}: {package} under [{kind}]"));
                }
            }
        }
    }
    assert!(
        unused.is_empty(),
        "no code uses these packages, take them out: {unused:#?}"
    );
}

/// Asks Cargo what goes into the programs when all of them are built, as for a
/// release. What a crate switches on under `[dev-dependencies]` is for its
/// tests alone and does not show there.
#[test]
fn test_no_program_gets_the_test_helpers() {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let tree = Command::new(cargo)
        .args(["tree", "--locked", "--workspace", "--edges", "normal,build"])
        .args(["--prefix", "none", "--format", "{p}\t{f}"])
        .current_dir(root())
        .output()
        .expect("Cargo runs");
    let complaint = String::from_utf8_lossy(&tree.stderr);
    assert!(tree.status.success(), "{complaint}");
    let packages = String::from_utf8(tree.stdout).expect("text");
    let wrong: BTreeSet<&str> = packages
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(_, features)| features.split(',').any(|feature| feature == "test-utils"))
        .map(|(package, _)| package)
        // The programs that measure this prototype are in no release.
        .filter(|package| !package.starts_with("p2poolv2_photon_payout "))
        .collect();
    assert!(
        wrong.is_empty(),
        "the programs get the `test-utils` of {wrong:#?}, which belong under [dev-dependencies]"
    );
}

#[test]
fn test_the_lock_file_does_not_grow_unseen() {
    let lock = read_toml("Cargo.lock");
    let outside = lock["package"]
        .as_array()
        .expect("a list of packages")
        .iter()
        .filter(|package| package.get("source").is_some())
        .count();
    assert!(
        outside <= MOST_OUTSIDE_PACKAGES,
        "Cargo.lock holds {outside} packages from outside, the limit is {MOST_OUTSIDE_PACKAGES}"
    );
}
