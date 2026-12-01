//! What installing a `uv` worker's environment downloads, read from its `uv.lock`
//! (ADR-0015 §4: the question before an install names the size).
//!
//! An estimate, and an upper bound in practice: the packages the project needs (its
//! dependencies, transitively, never its dev groups), each counted as the largest wheel
//! in the lock that fits this platform. Environment markers are not evaluated, so a
//! package only another platform installs is counted too. uv's cache can make the real
//! download smaller, down to nothing. The Python interpreter is not in the lock and is
//! not counted.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

/// The operating system and CPU a wheel is chosen for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WheelPlatform {
    /// `std::env::consts::OS`: `windows`, `linux`, `macos`.
    pub os: &'static str,
    /// `std::env::consts::ARCH`: `x86_64`, `aarch64`.
    pub arch: &'static str,
}

impl WheelPlatform {
    /// The machine this runs on.
    pub fn current() -> Self {
        Self {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
        }
    }

    /// Whether a wheel file name (`<name>-<version>-<python>-<abi>-<platform>.whl`)
    /// installs here. Pure-Python wheels (`any`) install everywhere.
    pub fn fits(&self, wheel: &str) -> bool {
        let Some(platform) = wheel
            .strip_suffix(".whl")
            .and_then(|w| w.rsplit('-').next())
        else {
            return false;
        };
        // A compressed tag set (`manylinux_2_27_x86_64.manylinux_2_28_x86_64`) fits if
        // any of its tags does.
        platform.split('.').any(|tag| self.fits_tag(tag))
    }

    fn fits_tag(&self, tag: &str) -> bool {
        if tag == "any" {
            return true;
        }
        match (self.os, self.arch) {
            ("windows", "x86_64") => tag == "win_amd64",
            ("windows", "aarch64") => tag == "win_arm64",
            ("linux", arch) => {
                (tag.starts_with("manylinux") || tag.starts_with("linux_")) && tag.ends_with(arch)
            }
            ("macos", arch) => {
                let arch = if arch == "aarch64" { "arm64" } else { arch };
                tag.starts_with("macosx_") && (tag.ends_with(arch) || tag.ends_with("universal2"))
            }
            _ => false,
        }
    }
}

/// What an install would download, by [`download`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Download {
    /// Packages from an index, counted.
    pub packages: usize,
    /// Their wheels' (or, with no wheel for this platform, their source archives')
    /// sizes added up, in bytes.
    pub bytes: u64,
    /// Packages whose size the lock does not give for this platform.
    pub unknown: Vec<String>,
}

#[derive(Deserialize)]
struct Lock {
    #[serde(default)]
    package: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    #[serde(default)]
    source: BTreeMap<String, toml::Value>,
    #[serde(default)]
    dependencies: Vec<Dependency>,
    sdist: Option<Artifact>,
    #[serde(default)]
    wheels: Vec<Artifact>,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
}

#[derive(Deserialize)]
struct Artifact {
    url: Option<String>,
    filename: Option<String>,
    size: Option<u64>,
}

impl Artifact {
    fn file_name(&self) -> Option<&str> {
        self.filename
            .as_deref()
            .or_else(|| self.url.as_deref()?.rsplit('/').next())
    }
}

/// What installing the project locked by `lock` (a `uv.lock`'s text) downloads on
/// `platform`. The project is the lock's editable or virtual package; what it depends
/// on is walked from there, so dev groups are left out as `uv sync --no-dev` leaves
/// them out.
pub fn download(lock: &str, platform: WheelPlatform) -> Result<Download, String> {
    let lock: Lock = toml::from_str(lock).map_err(|e| format!("cannot read uv.lock: {e}"))?;
    let local = |p: &Package| {
        p.source.contains_key("editable")
            || p.source.contains_key("virtual")
            || p.source.contains_key("directory")
            || p.source.contains_key("path")
    };
    let mut by_name: BTreeMap<&str, Vec<&Package>> = BTreeMap::new();
    for p in &lock.package {
        by_name.entry(p.name.as_str()).or_default().push(p);
    }
    let roots: Vec<&Package> = lock
        .package
        .iter()
        .filter(|p| p.source.contains_key("editable") || p.source.contains_key("virtual"))
        .collect();
    if roots.is_empty() {
        return Err("uv.lock has no editable or virtual project to install".into());
    }

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut todo: Vec<&str> = roots.iter().map(|p| p.name.as_str()).collect();
    let mut out = Download::default();
    while let Some(name) = todo.pop() {
        if !seen.insert(name) {
            continue;
        }
        // A name locked at two versions (a fork by marker) is counted by its largest.
        let versions = by_name.get(name).map(Vec::as_slice).unwrap_or_default();
        for p in versions {
            todo.extend(p.dependencies.iter().map(|d| d.name.as_str()));
        }
        if versions.is_empty() || versions.iter().all(|p| local(p)) {
            continue;
        }
        out.packages += 1;
        let size = versions.iter().filter_map(|p| size_of(p, platform)).max();
        match size {
            Some(bytes) => out.bytes += bytes,
            None => out.unknown.push(name.to_string()),
        }
    }
    out.unknown.sort();
    Ok(out)
}

/// The largest wheel of `p` that fits `platform`, else its source archive.
fn size_of(p: &Package, platform: WheelPlatform) -> Option<u64> {
    p.wheels
        .iter()
        .filter(|w| w.file_name().is_some_and(|f| platform.fits(f)))
        .filter_map(|w| w.size)
        .max()
        .or_else(|| p.sdist.as_ref()?.size)
}

/// `25.4 MB`, `812 kB`: decimal units, as download sizes are usually given.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["kB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1000.0;
    let mut unit = 0;
    while v >= 1000.0 && unit < UNITS.len() - 1 {
        v /= 1000.0;
        unit += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", UNITS[unit])
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: WheelPlatform = WheelPlatform {
        os: "windows",
        arch: "x86_64",
    };
    const LINUX: WheelPlatform = WheelPlatform {
        os: "linux",
        arch: "x86_64",
    };
    const MAC: WheelPlatform = WheelPlatform {
        os: "macos",
        arch: "aarch64",
    };

    #[test]
    fn wheels_fit_by_their_platform_tag() {
        let fits = |p: WheelPlatform, w: &str| p.fits(w);
        assert!(fits(WIN, "rdkit-2026.9.2-cp312-cp312-win_amd64.whl"));
        assert!(!fits(WIN, "numpy-2.5.5-cp312-cp312-win32.whl"));
        assert!(!fits(WIN, "numpy-2.5.5-cp312-cp312-win_arm64.whl"));
        assert!(fits(WIN, "pytest-9.2.0-py3-none-any.whl"));
        assert!(fits(
            LINUX,
            "numpy-2.5.5-cp312-cp312-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl"
        ));
        assert!(!fits(
            LINUX,
            "numpy-2.5.5-cp312-cp312-musllinux_1_2_x86_64.whl"
        ));
        assert!(!fits(
            LINUX,
            "rdkit-2026.9.2-cp312-cp312-manylinux_2_28_aarch64.whl"
        ));
        assert!(fits(
            MAC,
            "rdkit-2026.9.2-cp312-cp312-macosx_11_0_arm64.whl"
        ));
        assert!(fits(MAC, "x-1-cp312-cp312-macosx_10_9_universal2.whl"));
        assert!(!fits(MAC, "numpy-2.5.5-cp312-cp312-macosx_14_0_x86_64.whl"));
        assert!(!fits(WIN, "not-a-wheel.tar.gz"));
    }

    const LOCK: &str = r#"
version = 1
requires-python = "==3.12.*"

[[package]]
name = "proj"
version = "0.1.0"
source = { editable = "." }
dependencies = [{ name = "big" }, { name = "pure" }]

[package.dev-dependencies]
dev = [{ name = "devtool" }]

[[package]]
name = "big"
version = "1"
source = { registry = "https://pypi.org/simple" }
dependencies = [{ name = "pure" }, { name = "src-only" }]
wheels = [
    { url = "https://x/big-1-cp312-cp312-win_amd64.whl", hash = "sha256:00", size = 2000000 },
    { url = "https://x/big-1-cp312-cp312-manylinux_2_28_x86_64.whl", hash = "sha256:01", size = 3000000 },
]

[[package]]
name = "pure"
version = "2"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://x/pure-2.tar.gz", hash = "sha256:02", size = 999 }
wheels = [{ url = "https://x/pure-2-py3-none-any.whl", hash = "sha256:03", size = 500 }]

[[package]]
name = "src-only"
version = "3"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://x/src-only-3.tar.gz", hash = "sha256:04", size = 70 }

[[package]]
name = "devtool"
version = "4"
source = { registry = "https://pypi.org/simple" }
wheels = [{ url = "https://x/devtool-4-py3-none-any.whl", hash = "sha256:05", size = 100000000 }]
"#;

    #[test]
    fn counts_what_the_project_needs_here_and_never_its_dev_group() {
        // big (this platform's wheel) + pure (its wheel, once) + src-only (its sdist);
        // not devtool, not the project itself.
        let d = download(LOCK, WIN).unwrap();
        assert_eq!(
            d,
            Download {
                packages: 3,
                bytes: 2_000_000 + 500 + 70,
                unknown: vec![]
            }
        );
        assert_eq!(download(LOCK, LINUX).unwrap().bytes, 3_000_000 + 500 + 70);
        // No macOS wheel and no sdist for `big`: counted, and named as unknown.
        let mac = download(LOCK, MAC).unwrap();
        assert_eq!((mac.packages, mac.bytes), (3, 570));
        assert_eq!(mac.unknown, vec!["big".to_string()]);
    }

    #[test]
    fn a_lock_without_a_project_is_an_error() {
        let e = download("version = 1\n", WIN).unwrap_err();
        assert!(e.contains("no editable or virtual project"), "{e}");
        assert!(download("not toml [", WIN).is_err());
    }

    /// The shipped RDKit worker: RDKit, numpy and pillow, tens of megabytes, on every
    /// platform CI runs, and pytest (dev) is not among them.
    #[test]
    fn the_rdkit_worker_downloads_rdkit_numpy_and_pillow() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../workers/rdkit/uv.lock");
        let lock = std::fs::read_to_string(path).unwrap();
        for p in [WIN, LINUX, MAC] {
            let d = download(&lock, p).unwrap();
            assert_eq!(d.packages, 3, "{p:?}: {d:?}");
            assert!(d.unknown.is_empty(), "{p:?}: {d:?}");
            assert!((20_000_000..200_000_000).contains(&d.bytes), "{p:?}: {d:?}");
        }
    }

    #[test]
    fn sizes_read_in_decimal_units() {
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(812_000), "812 kB");
        assert_eq!(human_size(25_410_207), "25.4 MB");
        assert_eq!(human_size(141_000_000), "141 MB");
        assert_eq!(human_size(2_500_000_000), "2.5 GB");
    }
}
