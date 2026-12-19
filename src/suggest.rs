//! `grip suggest` — discover unmanaged CLI tools from shell history, project
//! scripts, CI YAML, and source code.
//!
//! Also exposes [`parse_dockerfile_packages`], [`classify`], and
//! [`verify_packages_sync`] as a public API consumed by `grip init`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use crate::config::manifest::{find_manifest_dir, Manifest};
use crate::error::GripError;
use crate::output;

// ── Dockerfile import types ───────────────────────────────────────────────────

/// Which package manager installed the package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PkgManager {
    Apt,
    Dnf,
}

/// A package parsed from a Dockerfile `RUN` install line, with optional version pin.
#[derive(Debug, Clone)]
pub struct DockerfilePackage {
    pub name: String,
    /// Version pin captured from the Dockerfile (e.g. `1.6-2.1ubuntu3` for `jq=1.6-2.1ubuntu3`).
    pub version: Option<String>,
    pub manager: PkgManager,
}

/// Whether a package is a runnable binary tool or a library / build dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    Binary,
    Library,
}

/// A package that has passed at least one verification layer and is safe to import.
#[derive(Debug, Clone)]
pub struct VerifiedPkg {
    pub name: String,
    pub version: Option<String>,
    pub manager: PkgManager,
    pub kind: EntryKind,
    /// On-PATH command name when it differs from the package name (e.g. `"rg"` for `"ripgrep"`).
    pub binary_cmd: Option<String>,
    /// GitHub repo identified by the curated list (e.g. `"BurntSushi/ripgrep"`).
    /// May be cleared by Layer-C validation when the repo does not exist.
    pub github_repo: Option<String>,
    /// Verification source: `"curated"`, `"apt-cache"`, or `"dnf info"`.
    pub via: String,
}

impl VerifiedPkg {
    /// Short string name for the package manager (`"apt"` or `"dnf"`).
    pub fn manager_str(&self) -> &'static str {
        match self.manager {
            PkgManager::Apt => "apt",
            PkgManager::Dnf => "dnf",
        }
    }
}

// ── Dockerfile import public API ──────────────────────────────────────────────

/// Parse a Dockerfile at `path` and return all packages found in
/// `RUN apt-get install` / `RUN dnf install` lines.
///
/// Version pins (`pkg=1.2.3`) are captured; packages that appear more than
/// once are deduplicated (first occurrence wins).
pub fn parse_dockerfile_packages(path: &Path) -> Vec<DockerfilePackage> {
    let Ok(content) = fs::read_to_string(path) else {
        return vec![];
    };
    parse_dockerfile_content_typed(&content)
}

/// Parse Dockerfile content string — shared by [`parse_dockerfile_packages`] and tests.
fn parse_dockerfile_content_typed(content: &str) -> Vec<DockerfilePackage> {
    let logical_lines = dockerfile_logical_lines(content);
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<DockerfilePackage> = Vec::new();

    for line in &logical_lines {
        let trimmed = line.trim();
        if let Some(rest) =
            extract_pkg_manager_install(trimmed, &["apt-get install", "apt install"])
        {
            for pkg in parse_versioned_pkg_list(rest, PkgManager::Apt) {
                if seen.insert(pkg.name.clone()) {
                    out.push(pkg);
                }
            }
        }
        if let Some(rest) =
            extract_pkg_manager_install(trimmed, &["dnf install", "microdnf install"])
        {
            for pkg in parse_versioned_pkg_list(rest, PkgManager::Dnf) {
                if seen.insert(pkg.name.clone()) {
                    out.push(pkg);
                }
            }
        }
    }
    out
}

/// Join a Dockerfile's backslash continuations into one line per instruction. Comment lines
/// are dropped first, as Docker does, so a comment inside a `RUN` list does not end it.
fn dockerfile_logical_lines(content: &str) -> Vec<String> {
    let mut logical_lines = Vec::new();
    let mut buf = String::new();
    for line in content.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        if let Some(head) = line.strip_suffix('\\') {
            buf.push_str(head);
            buf.push(' ');
        } else {
            buf.push_str(line);
            logical_lines.push(std::mem::take(&mut buf));
        }
    }
    if !buf.is_empty() {
        logical_lines.push(buf);
    }
    logical_lines
}

/// Parse a space-separated package list, preserving `=`-style version pins.
fn parse_versioned_pkg_list(args: &str, manager: PkgManager) -> Vec<DockerfilePackage> {
    let mut out = Vec::new();
    for token in args.split_whitespace() {
        if token.starts_with('-') {
            continue;
        }
        let (name, version) = if let Some((n, v)) = token.split_once('=') {
            (
                n,
                if v.is_empty() {
                    None
                } else {
                    Some(v.to_string())
                },
            )
        } else {
            (token, None)
        };
        if is_valid_tool_name(name) {
            out.push(DockerfilePackage {
                name: name.to_string(),
                version,
                manager: manager.clone(),
            });
        }
    }
    out
}

// ── Classify ──────────────────────────────────────────────────────────────────

/// Package names that are always libraries / build dependencies, never runnable binaries.
static LIBRARY_EXACT: &[&str] = &[
    "build-essential",
    "pkg-config",
    "ca-certificates",
    "ca-certs",
    "gcc",
    "g++",
    "cc",
    "c++",
    "make",
    "cmake",
    "ninja-build",
    "autoconf",
    "automake",
    "libtool",
    "m4",
    "bison",
    "flex",
    "linux-libc-dev",
    "gpg-agent",
    "gnupg",
    "gnupg2",
    "git",
    "curl",
    "wget",
    "python3-dev",
    "python-dev",
    "python3-setuptools",
    "clang",
    "llvm",
    "binutils",
    "perl",
    "perl-core",
    "locales",
    "zlib1g-dev",
    "openssl",
    "debianutils",
    "unzip",
    "zip",
    "xz-utils",
    "tar",
    "software-properties-common",
    "apt-transport-https",
    "apt-utils",
    "lsb-release",
];

/// Package names that look library-like but intentionally install user-facing CLIs.
static BINARY_EXACT: &[&str] = &[
    "libheif-examples",
    "librsvg2-bin",
    "libimage-exiftool-perl",
    "libreoffice-writer",
    "libreoffice-calc",
    "libreoffice-impress",
];

/// Classify a package name as a [`EntryKind::Binary`] tool or [`EntryKind::Library`].
///
/// Conservative on the binary side: a misclassified binary fails at install time
/// with a clear adapter error; a misclassified library just won't get a `.bin/` symlink.
pub fn classify(name: &str) -> EntryKind {
    if BINARY_EXACT.contains(&name) {
        return EntryKind::Binary;
    }
    if name.starts_with("fonts-") || name.starts_with("font-") || name.starts_with("ttf-") {
        return EntryKind::Library;
    }
    if name.starts_with("lib") {
        return EntryKind::Library;
    }
    if name.ends_with("-dev") || name.ends_with("-devel") || name.ends_with("-headers") {
        return EntryKind::Library;
    }
    if LIBRARY_EXACT.contains(&name) {
        return EntryKind::Library;
    }
    EntryKind::Binary
}

struct PkgMeta {
    section: String,
    description: String,
}

fn classify_from_pkg_meta(name: &str, meta: &PkgMeta) -> EntryKind {
    if BINARY_EXACT.contains(&name) {
        return EntryKind::Binary;
    }
    let bare_section = meta
        .section
        .rsplit_once('/')
        .map(|(_, s)| s)
        .unwrap_or(&meta.section);
    if let Some(kind) = apt_section_kind(bare_section) {
        return kind;
    }
    if let Some(kind) = description_kind(&meta.description) {
        return kind;
    }
    classify(name)
}

fn apt_section_kind(section: &str) -> Option<EntryKind> {
    match section {
        "libs" | "libdevel" | "oldlibs" | "debug" | "doc" | "introspection" | "fonts"
        | "localization" | "translations" | "kernel" => Some(EntryKind::Library),
        "admin" | "cli-mono" | "comm" | "editors" | "electronics" | "games" | "graphics"
        | "hamradio" | "httpd" | "mail" | "math" | "net" | "news" | "otherosfs" | "science"
        | "shells" | "sound" | "text" | "utils" | "vcs" | "video" | "web" | "x11" | "xfce"
        | "gnome" | "kde" | "education" => Some(EntryKind::Binary),
        _ => None,
    }
}

fn description_kind(description: &str) -> Option<EntryKind> {
    let lib_words = [
        "library",
        "libraries",
        "header files",
        "header file",
        "development files",
        "bindings for",
        "binding for",
        "module for",
        "plugin for",
        "extension for",
        "runtime for",
        "data for",
        "font",
        "fonts",
    ];
    let bin_words = [
        "command-line",
        "command line",
        "command for",
        "tool for",
        "tool to",
        "tools for",
        "tools to",
        "utility for",
        "utility to",
        "utilities for",
        "application",
        "converter",
        "viewer",
        "editor",
        "manager",
        "client",
        "daemon",
        "server",
    ];
    for w in &lib_words {
        if description.contains(w) {
            return Some(EntryKind::Library);
        }
    }
    for w in &bin_words {
        if description.contains(w) {
            return Some(EntryKind::Binary);
        }
    }
    None
}

// ── Verification ──────────────────────────────────────────────────────────────

/// Maps common apt/dnf package names to the command-name key used in [`KNOWN_TOOLS`]
/// when the package name differs from the executable name.
static PACKAGE_TO_CMD: &[(&str, &str)] = &[
    ("ripgrep", "rg"),
    ("fd-find", "fd"),
    ("silversearcher-ag", "ag"),
    ("bat", "bat"),
    ("exa", "exa"),
    ("eza", "eza"),
    ("lsd", "lsd"),
    ("dust", "dust"),
    ("duf", "duf"),
    ("gdu", "gdu"),
    ("delta", "delta"),
    ("starship", "starship"),
    ("direnv", "direnv"),
    ("zoxide", "zoxide"),
    ("hadolint", "hadolint"),
    ("shellcheck", "shellcheck"),
    ("shfmt", "shfmt"),
    ("golangci-lint", "golangci-lint"),
    ("tflint", "tflint"),
    ("semgrep", "semgrep"),
    ("kubectl", "kubectl"),
    ("helm", "helm"),
    ("k9s", "k9s"),
    ("libheif-examples", "heif-convert"),
    ("librsvg2-bin", "rsvg-convert"),
    ("libimage-exiftool-perl", "exiftool"),
    ("libreoffice-writer", "libreoffice"),
    ("libreoffice-calc", "libreoffice"),
    ("libreoffice-impress", "libreoffice"),
    ("flux", "flux"),
    ("terraform", "terraform"),
    ("vault", "vault"),
    ("packer", "packer"),
    ("cosign", "cosign"),
    ("syft", "syft"),
    ("grype", "grype"),
    ("trivy", "trivy"),
    ("age", "age"),
    ("goreleaser", "goreleaser"),
    ("earthly", "earthly"),
    ("dive", "dive"),
    ("just", "just"),
    ("hyperfine", "hyperfine"),
    ("tokei", "tokei"),
    ("jq", "jq"),
    ("yq", "yq"),
    ("fzf", "fzf"),
    ("gitleaks", "gitleaks"),
    ("trufflehog", "trufflehog"),
    ("lazygit", "lazygit"),
    ("gitui", "gitui"),
    ("gh", "gh"),
    ("hub", "hub"),
    ("act", "act"),
    ("btm", "btm"),
    ("procs", "procs"),
    ("bandwhich", "bandwhich"),
    ("mise", "mise"),
    ("uv", "uv"),
    ("uvx", "uvx"),
    ("ruff", "ruff"),
    ("pyright", "pyright"),
    ("opa", "opa"),
    ("conftest", "conftest"),
    ("grpcurl", "grpcurl"),
    ("buf", "buf"),
    ("xh", "xh"),
    ("hurl", "hurl"),
    ("mkcert", "mkcert"),
    ("osv-scanner", "osv-scanner"),
    ("crane", "crane"),
    ("gron", "gron"),
    ("dasel", "dasel"),
    ("difft", "difft"),
    ("eksctl", "eksctl"),
    ("kustomize", "kustomize"),
    ("argocd", "argocd"),
    ("pulumi", "pulumi"),
    ("ag", "ag"),
];

pub fn classify_dockerfile_packages(names: Vec<String>, manager: PkgManager) -> Vec<VerifiedPkg> {
    let pkg_to_cmd: HashMap<&str, &str> = PACKAGE_TO_CMD.iter().map(|&(p, c)| (p, c)).collect();
    names
        .into_iter()
        .map(|name| {
            let kind = classify(&name);
            let cmd_name = pkg_to_cmd
                .get(name.as_str())
                .copied()
                .unwrap_or(name.as_str());
            let binary_cmd = if kind == EntryKind::Binary && cmd_name != name.as_str() {
                Some(cmd_name.to_string())
            } else {
                None
            };
            VerifiedPkg {
                name,
                version: None,
                manager: manager.clone(),
                kind,
                binary_cmd,
                github_repo: None,
                via: "heuristic".to_string(),
            }
        })
        .collect()
}

/// Curated match, then apt/dnf probe. Remaining names are returned unverified; Dockerfile
/// importers may call [`classify_dockerfile_packages`].
pub fn verify_packages_sync(packages: Vec<DockerfilePackage>) -> (Vec<VerifiedPkg>, Vec<String>) {
    let known = known_tools();
    let pkg_to_cmd: HashMap<&str, &str> = PACKAGE_TO_CMD.iter().map(|&(p, c)| (p, c)).collect();

    let mut verified: Vec<VerifiedPkg> = Vec::new();
    let mut unverified: Vec<String> = Vec::new();

    for pkg in packages {
        let cmd_name: &str = pkg_to_cmd
            .get(pkg.name.as_str())
            .copied()
            .unwrap_or(pkg.name.as_str());

        if let Some((repo, _desc)) = known.get(cmd_name) {
            let kind = classify(&pkg.name);
            let binary_cmd = if cmd_name != pkg.name.as_str() {
                Some(cmd_name.to_string())
            } else {
                None
            };
            verified.push(VerifiedPkg {
                name: pkg.name,
                version: pkg.version,
                manager: pkg.manager,
                kind,
                binary_cmd,
                github_repo: Some((*repo).to_string()),
                via: "curated".to_string(),
            });
            continue;
        }

        if let Some(meta) = probe_host_pkg_mgr(&pkg.name, &pkg.manager) {
            let kind = classify_from_pkg_meta(&pkg.name, &meta);
            let binary_cmd = if kind == EntryKind::Binary && cmd_name != pkg.name.as_str() {
                Some(cmd_name.to_string())
            } else {
                None
            };
            let via = match pkg.manager {
                PkgManager::Apt => "apt-cache",
                PkgManager::Dnf => "dnf info",
            }
            .to_string();
            verified.push(VerifiedPkg {
                name: pkg.name,
                version: pkg.version,
                manager: pkg.manager,
                kind,
                binary_cmd,
                github_repo: None,
                via,
            });
            continue;
        }

        unverified.push(pkg.name);
    }

    (verified, unverified)
}

fn probe_host_pkg_mgr(name: &str, manager: &PkgManager) -> Option<PkgMeta> {
    match manager {
        PkgManager::Apt => {
            if !crate::installer::which_exists("apt-cache") {
                return None;
            }
            let out = std::process::Command::new("apt-cache")
                .args(["show", name])
                .output()
                .ok()?;
            if !out.status.success() || out.stdout.is_empty() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let section = stdout
                .lines()
                .find(|l| l.starts_with("Section:"))
                .and_then(|l| l.strip_prefix("Section:"))
                .map(|s| s.trim().to_lowercase())
                .unwrap_or_else(|| "utils".to_string());
            let description = stdout
                .lines()
                .find(|l| l.starts_with("Description:"))
                .and_then(|l| l.strip_prefix("Description:"))
                .map(|s| s.trim().to_lowercase())
                .unwrap_or_default();
            Some(PkgMeta {
                section,
                description,
            })
        }
        PkgManager::Dnf => {
            if !crate::installer::which_exists("dnf") {
                return None;
            }
            let out = std::process::Command::new("dnf")
                .args(["info", "--quiet", name])
                .output()
                .ok()?;
            if !out.status.success() || out.stdout.is_empty() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let section = stdout
                .lines()
                .find(|l| l.starts_with("Group") && l.contains(':'))
                .and_then(|l| l.split_once(':').map(|(_, value)| value))
                .map(|s| s.trim().to_lowercase())
                .unwrap_or_else(|| "utils".to_string());
            let description = stdout
                .lines()
                .find(|l| l.starts_with("Summary") && l.contains(':'))
                .and_then(|l| l.split_once(':').map(|(_, value)| value))
                .map(|s| s.trim().to_lowercase())
                .unwrap_or_default();
            Some(PkgMeta {
                section,
                description,
            })
        }
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Options for `grip suggest`.
pub struct SuggestOptions {
    /// Extra paths to scan for subprocess/exec calls in source code.
    pub scan_paths: Vec<PathBuf>,
    /// Scan shell history files (bash, zsh, fish). Off by default — opt-in with --history.
    pub history: bool,
    pub quiet: bool,
    pub color: bool,
}

/// Main entry point for `grip suggest`.
/// Returns the number of suggestions found (non-zero means unmanaged tools were detected).
pub fn run_suggest(root: Option<PathBuf>, opts: SuggestOptions) -> Result<usize, GripError> {
    let project_root = match root {
        Some(r) => r,
        None => {
            let cwd = std::env::current_dir()?;
            find_manifest_dir(&cwd).unwrap_or(cwd)
        }
    };

    let manifest_path = project_root.join("grip.toml");
    let already_declared: HashSet<String> = if manifest_path.exists() {
        let m = Manifest::load(&manifest_path)?;
        m.binaries
            .keys()
            .cloned()
            .chain(m.libraries.keys().cloned())
            .collect()
    } else {
        HashSet::new()
    };

    let builtins = system_builtins();

    let mut raw: HashMap<String, Vec<(String, usize)>> = HashMap::new();

    if opts.history {
        for (name, count) in scan_shell_history() {
            raw.entry(name)
                .or_default()
                .push(("shell history".to_string(), count));
        }
    }

    for (name, label) in scan_project_files(&project_root) {
        accumulate(&mut raw, name, label);
    }

    for (name, label) in scan_source_code(&opts.scan_paths) {
        accumulate(&mut raw, name, label);
    }

    let mut candidates: BTreeMap<String, Vec<(String, usize)>> = BTreeMap::new();

    for (name, occ) in raw {
        if name.len() < 2 || name.starts_with('-') {
            continue;
        }
        if builtins.contains(name.as_str()) {
            continue;
        }
        if already_declared.contains(&name) {
            continue;
        }
        candidates.insert(name, occ);
    }

    let n = candidates.len();

    if !opts.quiet {
        print_suggestions(&candidates, opts.color);
    }

    Ok(n)
}

fn print_suggestions(candidates: &BTreeMap<String, Vec<(String, usize)>>, color: bool) {
    println!();
    if candidates.is_empty() {
        println!(
            "  {}",
            output::dim(color, "No unmanaged tools found in the scanned sources.")
        );
        println!();
        return;
    }

    println!(
        "  {}",
        output::dim(color, "Suggested additions to grip.toml")
    );
    println!();

    let known = known_tools();
    for (name, occ) in candidates {
        let found: Vec<String> = occ
            .iter()
            .map(|(lbl, cnt)| {
                if *cnt > 1 {
                    format!("{lbl} ({cnt}×)")
                } else {
                    lbl.clone()
                }
            })
            .collect();
        let found_str = found.join(", ");

        let via = how_to_add(name, occ, &known);
        let bullet = if via.has_add_command() {
            output::green(color, "✦")
        } else {
            output::yellow(color, "?")
        };
        println!("  {bullet}  {name:<20}  {}", via.describe(name));
        println!(
            "     {:<20}  {}",
            "",
            output::dim(color, &format!("↳ found in: {found_str}"))
        );
        println!();
    }

    let n = candidates.len();
    let sep = output::dim(color, &"─".repeat(60));
    println!("  {sep}");
    println!(
        "  {} suggestion{}  {}",
        output::green(color, &n.to_string()),
        if n == 1 { "" } else { "s" },
        output::dim(color, "· run a `grip add` line above to add that tool")
    );
    println!();
}

/// How a suggested tool can be added to `grip.toml`.
#[derive(Debug, PartialEq)]
enum AddVia {
    /// In grip's curated list, with a known GitHub source.
    Github {
        repo: &'static str,
        description: &'static str,
    },
    /// Named in a Dockerfile `apt` / `dnf` install line.
    DockerfilePackage { manager: &'static str },
    /// On PATH, installed by this host's system package.
    HostPackage(String),
    /// On PATH but not from a system package (pip, cargo, a manual install).
    Unpackaged(PathBuf),
    /// Not on PATH.
    NotInstalled,
}

impl AddVia {
    fn has_add_command(&self) -> bool {
        !matches!(self, AddVia::Unpackaged(_) | AddVia::NotInstalled)
    }

    /// The `grip add` line for `name`, or why there is none.
    fn describe(&self, name: &str) -> String {
        match self {
            AddVia::Github { repo, description } => {
                format!("grip add {repo}  —  {description}")
            }
            AddVia::DockerfilePackage { manager } => {
                let library_flag = if classify(name) == EntryKind::Library {
                    " --library"
                } else {
                    ""
                };
                format!("grip add {name} --source {manager}{library_flag}")
            }
            AddVia::HostPackage(package) if package == name => format!("grip add {name}"),
            AddVia::HostPackage(package) => format!("grip add {name} --package {package}"),
            AddVia::Unpackaged(path) => {
                format!("installed at {}, not from a system package", path.display())
            }
            AddVia::NotInstalled => "not installed on this machine".to_string(),
        }
    }
}

fn how_to_add(
    name: &str,
    found_in: &[(String, usize)],
    known: &HashMap<&'static str, (&'static str, &'static str)>,
) -> AddVia {
    if let Some(&(repo, description)) = known.get(name) {
        return AddVia::Github { repo, description };
    }
    if let Some(manager) = dockerfile_manager(found_in) {
        return AddVia::DockerfilePackage { manager };
    }
    let Some(path) = crate::adapters::dnf::find_in_path(name) else {
        return AddVia::NotInstalled;
    };
    match owning_package(name, &path) {
        Some(package) => AddVia::HostPackage(package),
        None => AddVia::Unpackaged(path),
    }
}

/// The package manager of the Dockerfile install line that named this package, if any.
/// Matches the ` (apt)` / ` (dnf)` suffix that [`scan_dockerfile`] puts on its labels.
fn dockerfile_manager(found_in: &[(String, usize)]) -> Option<&'static str> {
    found_in.iter().find_map(|(label, _)| {
        if label.ends_with(" (apt)") {
            Some("apt")
        } else if label.ends_with(" (dnf)") {
            Some("dnf")
        } else {
            None
        }
    })
}

/// The system package that installed `command` (found at `path`): `rpm -qf` on dnf hosts,
/// `dpkg -S` on apt hosts. The same order as `grip add` picks its default source.
fn owning_package(command: &str, path: &Path) -> Option<String> {
    if crate::installer::which_exists("dnf") {
        let out = std::process::Command::new("rpm")
            .args(["-qf", "--queryformat", "%{NAME}\n"])
            .arg(path)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        return String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(str::to_string);
    }
    if crate::installer::which_exists("dpkg") {
        // A glob, because on usrmerge hosts dpkg lists `/sbin/x` while PATH finds `/usr/sbin/x`.
        let out = std::process::Command::new("dpkg")
            .args(["-S", &format!("*bin/{command}")])
            .output()
            .ok()?;
        return parse_dpkg_search(&String::from_utf8_lossy(&out.stdout));
    }
    None
}

/// The first package in `dpkg -S` output, such as `e2fsprogs: /sbin/tune2fs` or
/// `libc-bin:amd64, musl: /usr/bin/ldd`.
fn parse_dpkg_search(output: &str) -> Option<String> {
    let line = output.lines().find(|l| !l.starts_with("diversion "))?;
    let (packages, _path) = line.split_once(": ")?;
    let first = packages.split(", ").next()?;
    // Drop the `:amd64` architecture qualifier.
    let name = first.split(':').next()?;
    (!name.is_empty()).then(|| name.to_string())
}

// ── Shell history ─────────────────────────────────────────────────────────────

/// Scan bash, zsh, and fish history files.
/// Returns tool_name → occurrence count.
fn scan_shell_history() -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let home = match std::env::var_os("HOME") {
        Some(h) => PathBuf::from(h),
        None => return counts,
    };
    let paths = [
        home.join(".bash_history"),
        home.join(".zsh_history"),
        home.join(".local/share/fish/fish_history"),
    ];
    for path in &paths {
        if !path.exists() {
            continue;
        }
        if let Ok(bytes) = fs::read(path) {
            for line in String::from_utf8_lossy(&bytes).lines() {
                if let Some(name) = extract_command_name(line) {
                    *counts.entry(name).or_default() += 1;
                }
            }
        }
    }
    counts
}

// ── Project file scanning ─────────────────────────────────────────────────────

/// Scan Makefile, scripts/, .github/workflows/, and Dockerfiles relative to `root`.
/// Calls to shell functions defined in the scanned scripts are dropped.
fn scan_project_files(root: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut defined_functions = HashSet::new();

    for name in &["Makefile", "makefile", "GNUmakefile"] {
        let p = root.join(name);
        if p.is_file() {
            scan_makefile(&p, root, &mut out);
        }
    }

    for dir_name in &["scripts", "script", "bin", "hack", "tools"] {
        let d = root.join(dir_name);
        if d.is_dir() {
            scan_shell_dir(&d, root, &mut out, &mut defined_functions);
        }
    }

    let workflows = root.join(".github/workflows");
    if workflows.is_dir() {
        scan_ci_yaml_dir(&workflows, root, &mut out);
    }

    scan_dockerfiles(root, &mut out);

    out.retain(|(name, _)| !defined_functions.contains(name));
    out
}

fn rel_label(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string()
}

fn scan_makefile(path: &Path, root: &Path, out: &mut Vec<(String, String)>) {
    let label = rel_label(path, root);
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    for line in shell_logical_lines(&content) {
        if !line.starts_with('\t') {
            continue;
        }
        let recipe = line.trim().trim_start_matches(['@', '-']);
        for command in shell_commands(recipe) {
            if let Some(name) = extract_command_name(command) {
                out.push((name, label.clone()));
            }
        }
    }
}

fn scan_shell_dir(
    dir: &Path,
    root: &Path,
    out: &mut Vec<(String, String)>,
    defined_functions: &mut HashSet<String>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if matches!(ext, "sh" | "bash" | "zsh") || has_shell_shebang(&p) {
            scan_shell_file(&p, root, out, defined_functions);
        }
    }
}

fn has_shell_shebang(path: &Path) -> bool {
    let Ok(f) = fs::File::open(path) else {
        return false;
    };
    let mut r = BufReader::new(f);
    let mut first = String::new();
    let _ = r.read_line(&mut first);
    first.starts_with("#!")
        && (first.contains("/sh")
            || first.contains("/bash")
            || first.contains("/zsh")
            || first.contains("env sh")
            || first.contains("env bash")
            || first.contains("env zsh"))
}

fn scan_shell_file(
    path: &Path,
    root: &Path,
    out: &mut Vec<(String, String)>,
    defined_functions: &mut HashSet<String>,
) {
    let label = rel_label(path, root);
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    for line in shell_logical_lines(&content) {
        let commands_text = match shell_function_definition(&line) {
            Some(name) => {
                defined_functions.insert(name);
                line.split_once('{').map_or("", |(_, body)| body)
            }
            None => line.as_str(),
        };
        for command in shell_commands(commands_text) {
            if let Some(name) = extract_command_name(command) {
                out.push((name, label.clone()));
            }
        }
    }
}

/// The name a line defines as a shell function (`name() {`, `function name {`), if any.
fn shell_function_definition(line: &str) -> Option<String> {
    let line = line.trim();
    let name = match line.strip_prefix("function ") {
        Some(rest) => rest
            .trim_start()
            .split(|c: char| c.is_whitespace() || c == '(')
            .next()?,
        None => line.split_once("()")?.0.trim_end(),
    };
    is_valid_tool_name(name).then(|| name.to_lowercase())
}

/// Split shell text into logical command lines: backslash continuations and quoted strings
/// spanning several lines become one line, and heredoc bodies are dropped.
fn shell_logical_lines(content: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut open_quote: Option<char> = None;
    let mut heredoc_end: Option<String> = None;
    for line in content.lines() {
        if let Some(end) = &heredoc_end {
            if line.trim() == end {
                heredoc_end = None;
            }
            continue;
        }
        open_quote = open_quote_after(line, open_quote);
        if open_quote.is_some() {
            current.push_str(line);
            current.push(' ');
            continue;
        }
        if let Some(head) = line.strip_suffix('\\') {
            current.push_str(head);
            current.push(' ');
            continue;
        }
        current.push_str(line);
        heredoc_end = heredoc_delimiter(&current);
        lines.push(std::mem::take(&mut current));
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Split a logical shell line into its commands at unquoted `;`, `|` and `&` (so also `&&`,
/// `||`), but not at the `&` of a redirection (`2>&1`, `&>log`). A `#` comment ends the line.
fn shell_commands(line: &str) -> Vec<&str> {
    let line = strip_case_pattern(line);
    let bytes = line.as_bytes();
    let mut commands = Vec::new();
    let mut open_quote: Option<u8> = None;
    let mut start = 0;
    let mut end = bytes.len();
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        let is_redirection = byte == b'&'
            && ((i > 0 && matches!(bytes[i - 1], b'>' | b'<')) || bytes.get(i + 1) == Some(&b'>'));
        match (open_quote, byte) {
            (Some(b'\''), b'\'') => open_quote = None,
            (Some(b'\''), _) => {}
            (_, b'\\') => i += 1,
            (Some(_), b'"') => open_quote = None,
            (Some(_), _) => {}
            (None, b'\'' | b'"') => open_quote = Some(byte),
            (None, b'#') if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                end = i;
                break;
            }
            (None, b'&') if is_redirection => {}
            (None, b';' | b'|' | b'&') => {
                commands.push(&line[start..i]);
                start = i + 1;
            }
            (None, _) => {}
        }
        i += 1;
    }
    commands.push(&line[start..end]);
    commands
}

/// Drop a `case` arm's pattern (`x86_64|amd64)`) so the command after it is read instead.
fn strip_case_pattern(line: &str) -> &str {
    let trimmed = line.trim_start();
    let first_word = trimmed.split_whitespace().next().unwrap_or("");
    let is_case_pattern =
        first_word.contains(')') && !first_word.starts_with(['(', '$', '`', '"', '\'']);
    match trimmed.find(')') {
        Some(end) if is_case_pattern => &trimmed[end + 1..],
        _ => line,
    }
}

/// Follow `'` and `"` through one line, starting inside `open` (a quote left open by earlier
/// lines), and return the quote still open at its end. A `#` comment ends the scan, so an
/// apostrophe in a comment opens nothing.
fn open_quote_after(line: &str, mut open: Option<char>) -> Option<char> {
    let mut chars = line.chars();
    let mut previous = ' ';
    while let Some(c) = chars.next() {
        match (open, c) {
            (Some('\''), '\'') => open = None,
            (Some('\''), _) => {}
            (_, '\\') => {
                chars.next();
            }
            (Some('"'), '"') => open = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => open = Some(c),
            (None, '#') if previous.is_whitespace() => break,
            (None, _) => {}
        }
        previous = c;
    }
    open
}

/// The word that ends a heredoc started on this line (`<<EOF`, `<<-'EOF'`), if any.
/// A here-string (`<<<`) starts no heredoc.
fn heredoc_delimiter(line: &str) -> Option<String> {
    let (_, rest) = line.split_once("<<")?;
    if rest.starts_with('<') {
        return None;
    }
    let rest = rest.strip_prefix('-').unwrap_or(rest).trim_start();
    let word = rest.split_whitespace().next()?;
    let word = word.trim_matches(|c| c == '\'' || c == '"');
    let is_identifier = word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    is_identifier.then(|| word.to_string())
}

fn scan_ci_yaml_dir(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if matches!(ext, "yml" | "yaml") {
            scan_ci_yaml(&p, root, out);
        }
    }
}

fn scan_ci_yaml(path: &Path, root: &Path, out: &mut Vec<(String, String)>) {
    let label = rel_label(path, root);
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    for script in ci_run_scripts(&content) {
        for line in shell_logical_lines(&script) {
            for command in shell_commands(&line) {
                if let Some(name) = extract_command_name(command) {
                    out.push((name, label.clone()));
                }
            }
        }
    }
}

/// The shell scripts under a CI file's `run:` keys: the inline value, or the block indented
/// below `run: |`.
fn ci_run_scripts(content: &str) -> Vec<String> {
    let mut scripts = Vec::new();
    // Column of the open block's `run:` key, and the script collected so far.
    let mut block: Option<(usize, String)> = None;
    for line in content.lines() {
        if let Some((key_column, script)) = &mut block {
            let indent = line.len() - line.trim_start().len();
            if line.trim().is_empty() || indent > *key_column {
                script.push_str(line.trim_start());
                script.push('\n');
                continue;
            }
            scripts.push(std::mem::take(script));
            block = None;
        }
        let key = line.trim_start().trim_start_matches("- ");
        let Some(value) = key.strip_prefix("run:") else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() || value.starts_with(['|', '>']) {
            block = Some((line.len() - key.len(), String::new()));
        } else {
            scripts.push(value.trim_matches('"').trim_matches('\'').to_string());
        }
    }
    if let Some((_, script)) = block {
        scripts.push(script);
    }
    scripts
}

// ── Dockerfile scanning ───────────────────────────────────────────────────────

/// Issue 4: Walk `root` for Dockerfiles and extract package names from
/// `RUN apt-get install` / `RUN dnf install` lines.
fn scan_dockerfiles(root: &Path, out: &mut Vec<(String, String)>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        let is_dockerfile = fname.eq_ignore_ascii_case("dockerfile")
            || fname.to_ascii_lowercase().starts_with("dockerfile.")
            || ext.eq_ignore_ascii_case("dockerfile");
        if is_dockerfile {
            scan_dockerfile(&p, root, out);
        }
    }
}

fn scan_dockerfile(path: &Path, root: &Path, out: &mut Vec<(String, String)>) {
    let label = rel_label(path, root);
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };

    for line in &dockerfile_logical_lines(&content) {
        let trimmed = line.trim();
        if let Some(rest) =
            extract_pkg_manager_install(trimmed, &["apt-get install", "apt install"])
        {
            for pkg in parse_pkg_list(rest) {
                out.push((pkg, format!("{label} (apt)")));
            }
        }
        if let Some(rest) =
            extract_pkg_manager_install(trimmed, &["dnf install", "microdnf install"])
        {
            for pkg in parse_pkg_list(rest) {
                out.push((pkg, format!("{label} (dnf)")));
            }
        }
    }
}

/// Return the text after the first matching install command prefix inside a `RUN` line.
fn extract_pkg_manager_install<'a>(line: &'a str, commands: &[&str]) -> Option<&'a str> {
    let after_run = if line.len() >= 4 && line[..4].eq_ignore_ascii_case("run ") {
        line[4..].trim()
    } else {
        return None;
    };
    for segment in after_run.split("&&") {
        let seg = strip_leading_shell_assignments(segment.trim());
        for cmd in commands {
            if seg.len() >= cmd.len() && seg[..cmd.len()].eq_ignore_ascii_case(cmd) {
                return Some(&seg[cmd.len()..]);
            }
        }
    }
    None
}

fn strip_leading_shell_assignments(mut segment: &str) -> &str {
    loop {
        let trimmed = segment.trim_start();
        let Some(word_end) = trimmed.find(char::is_whitespace) else {
            return trimmed;
        };
        let word = &trimmed[..word_end];
        if !is_shell_assignment(word) {
            return trimmed;
        }
        segment = &trimmed[word_end..];
    }
}

fn is_shell_assignment(word: &str) -> bool {
    let Some((name, _value)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Parse a space-separated package list, stripping flags and version suffixes.
fn parse_pkg_list(args: &str) -> Vec<String> {
    args.split_whitespace()
        .filter(|t| !t.starts_with('-')) // drop flags like -y, --no-install-recommends
        .filter_map(|t| {
            let name = t.split('=').next().unwrap_or(t);
            if is_valid_tool_name(name) {
                Some(name.to_string())
            } else {
                None
            }
        })
        .collect()
}

/// Scan source files under the given paths for subprocess / exec calls and
/// binary path literals.
fn scan_source_code(paths: &[PathBuf]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for p in paths {
        let base = if p.is_file() {
            p.parent()
                .map(|parent| parent.to_path_buf())
                .unwrap_or_else(|| p.clone())
        } else {
            p.clone()
        };
        walk_source(p, &base, &mut out);
    }
    out
}

fn walk_source(path: &Path, base: &Path, out: &mut Vec<(String, String)>) {
    if path.is_file() {
        scan_source_file(path, base, out);
    } else if path.is_dir() {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            let fname = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname.starts_with('.')
                || matches!(
                    fname,
                    "target"
                        | "node_modules"
                        | "vendor"
                        | "__pycache__"
                        | "dist"
                        | "build"
                        | ".git"
                )
            {
                continue;
            }
            walk_source(&child, base, out);
        }
    }
}

/// Describes how to detect binary invocations in a particular language.
struct LanguageScanner {
    extensions: &'static [&'static str],
    patterns: &'static [&'static str],
}

/// Registry of all supported language scanners.
static LANGUAGE_SCANNERS: &[LanguageScanner] = &[
    LanguageScanner {
        extensions: &["py"],
        patterns: &[
            "subprocess.run([\"",
            "subprocess.call([\"",
            "subprocess.check_call([\"",
            "subprocess.check_output([\"",
            "subprocess.Popen([\"",
            "Popen([\"",
            "subprocess.getoutput(\"",
            "subprocess.getstatusoutput(\"",
            "os.system(\"",
            "os.popen(\"",
            "os.execvp(\"",
            "os.execv(\"",
            "os.execl(\"",
            "os.execlp(\"",
            "shutil.which(\"",
        ],
    },
    LanguageScanner {
        extensions: &["rs"],
        patterns: &["Command::new(\"", "command::new(\""],
    },
    LanguageScanner {
        extensions: &["js", "ts", "mjs", "cjs", "jsx", "tsx"],
        patterns: &[
            "exec(\"",
            "execSync(\"",
            "execFile(\"",
            "execFileSync(\"",
            "spawn(\"",
            "spawnSync(\"",
            "execa(\"",
        ],
    },
    LanguageScanner {
        extensions: &["go"],
        patterns: &["exec.Command(\"", "exec.LookPath(\""],
    },
    LanguageScanner {
        extensions: &["rb"],
        patterns: &[
            "system(\"",
            "IO.popen(\"",
            "Open3.capture3(\"",
            "Open3.capture2(\"",
            "Open3.capture2e(\"",
            "Open3.popen3(\"",
        ],
    },
];

fn scan_source_file(path: &Path, base: &Path, out: &mut Vec<(String, String)>) {
    let rel = path.strip_prefix(base).unwrap_or(path);
    let label: String = if rel.as_os_str().is_empty() {
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string())
    } else {
        rel.to_string_lossy().to_string()
    };

    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

    let is_shell = matches!(ext, "sh" | "bash" | "zsh");
    let is_lang = matches!(
        ext,
        "rs" | "py" | "js" | "ts" | "mjs" | "cjs" | "jsx" | "tsx" | "go" | "rb"
    );
    let is_paths_only = matches!(
        ext,
        "yml" | "yaml" | "toml" | "json" | "mk" | "dockerfile" | "conf" | "cfg" | "ini"
    ) || (ext.is_empty()
        && matches!(
            fname,
            "Dockerfile" | "Makefile" | "makefile" | "GNUmakefile" | "Justfile"
        ));

    if !is_shell && !is_lang && !is_paths_only {
        return;
    }

    let Ok(content) = fs::read_to_string(path) else {
        return;
    };

    let mut seen: HashSet<String> = HashSet::new();

    if is_shell {
        for name in scan_binary_paths(&content) {
            let name = name.to_string();
            if seen.insert(name.clone()) {
                out.push((name, label.clone()));
            }
        }
        return;
    }

    if is_lang {
        let scanner = LANGUAGE_SCANNERS
            .iter()
            .find(|s| s.extensions.contains(&ext));
        let patterns: &[&str] = scanner.map(|s| s.patterns).unwrap_or(&[]);

        for pattern in patterns {
            let skip = pattern.len();
            let mut pos = 0;
            while pos < content.len() {
                let Some(found) = content[pos..].find(pattern) else {
                    break;
                };
                let start = pos + found + skip;
                if start < content.len() {
                    if let Some(end) = content[start..].find('"') {
                        let raw = &content[start..start + end];
                        let first = raw.split_whitespace().next().unwrap_or(raw);
                        let name = first.rsplit('/').next().unwrap_or(first);
                        if is_valid_tool_name(name) && seen.insert(name.to_string()) {
                            out.push((name.to_string(), label.clone()));
                        }
                    }
                }
                pos += found + pattern.len();
            }
        }
    }

    for name in scan_binary_paths(&content) {
        let name = name.to_string();
        if seen.insert(name.clone()) {
            out.push((name, label.clone()));
        }
    }
}

/// Find absolute binary-path references (`/usr/bin/jq`, `/usr/local/bin/kubectl`, …).
/// Returns a slice of tool-name `&str`s borrowed from `content`.
fn scan_binary_paths(content: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut pos = 0;
    while let Some(found) = content[pos..].find("/bin/") {
        let name_start = pos + found + 5;
        if name_start < content.len() {
            let rest = &content[name_start..];
            let end = rest
                .find(|c: char| !c.is_alphanumeric() && c != '-' && c != '_' && c != '.')
                .unwrap_or(rest.len());
            let name = &rest[..end];
            if is_valid_tool_name(name) {
                names.push(name);
            }
        }
        pos += found + 5;
    }
    names
}

/// Aggregate (name, label) findings into the raw map.
fn accumulate(raw: &mut HashMap<String, Vec<(String, usize)>>, name: String, label: String) {
    let entry = raw.entry(name).or_default();
    if let Some(slot) = entry.iter_mut().find(|(l, _)| *l == label) {
        slot.1 += 1;
    } else {
        entry.push((label, 1));
    }
}

/// Shell keywords that a command can follow on the same line.
const SHELL_PREFIX_KEYWORDS: &[&str] = &["if", "then", "else", "elif", "while", "until", "do", "!"];

/// Shell keywords that start no command.
const SHELL_SYNTAX_WORDS: &[&str] = &[
    "fi", "done", "esac", "case", "for", "in", "function", "select",
];

/// A command with one of these extensions is a script file, not an installable tool.
const SCRIPT_EXTENSIONS: &[&str] = &["sh", "bash", "zsh", "py", "pl", "rb"];

/// Extract the leading command name from a shell-like line.
/// Returns `None` for blank lines, comments, variable assignments, etc.
fn extract_command_name(line: &str) -> Option<String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let line = if line.starts_with(": ") && line.contains(';') {
        line.split_once(';')?.1.trim()
    } else {
        line
    };
    let line = if let Some(rest) = line.strip_prefix("- cmd:") {
        rest.trim()
    } else {
        line
    };
    if line.starts_with("when:") {
        return None;
    }

    let mut tokens = line.split_whitespace();
    let mut token = tokens.next()?;
    // `if grep …`, `then make …`: the command follows the keyword.
    while SHELL_PREFIX_KEYWORDS.contains(&token) {
        token = tokens.next()?;
    }
    if SHELL_SYNTAX_WORDS.contains(&token) {
        return None;
    }
    // A relative path (`./configure`, `scripts/build.sh`) runs a file from the repo itself.
    if token.contains('/') && !token.starts_with('/') {
        return None;
    }
    let token = token.rsplit('/').next().unwrap_or(token);
    if SCRIPT_EXTENSIONS
        .iter()
        .any(|ext| token.ends_with(&format!(".{ext}")))
    {
        return None;
    }

    if token.starts_with('$')
        || token.starts_with('-')
        || token.starts_with('!')
        || token.starts_with('"')
        || token.starts_with('\'')
        || token.starts_with('(')
        || token.starts_with('{')
        || token.starts_with('[')
        || token.starts_with('`')
        || token.contains('=')
        || token.contains('>')
        || token.contains('<')
        || token.ends_with(':')
    {
        return None;
    }

    if !is_valid_tool_name(token) {
        return None;
    }

    Some(token.to_lowercase())
}

fn is_valid_tool_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() < 64
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Known tools: (command_name, github_repo, short_description)
static KNOWN_TOOLS: &[(&str, &str, &str)] = &[
    ("jq", "jqlang/jq", "JSON processor"),
    ("yq", "mikefarah/yq", "YAML/JSON/TOML processor"),
    ("gron", "tomnomnom/gron", "Flatten JSON to greppable lines"),
    (
        "dasel",
        "TomWright/dasel",
        "Query/update JSON, YAML, TOML, CSV",
    ),
    ("rg", "BurntSushi/ripgrep", "Fast grep alternative"),
    ("fd", "sharkdp/fd", "Fast find alternative"),
    ("fzf", "junegunn/fzf", "Fuzzy finder"),
    ("ag", "ggreer/the_silver_searcher", "Fast code search"),
    ("bat", "sharkdp/bat", "cat with syntax highlighting"),
    ("delta", "dandavison/delta", "Better git diff"),
    ("difft", "Wilfred/difftastic", "Structural diff"),
    ("eza", "eza-community/eza", "Modern ls replacement"),
    ("exa", "ogham/exa", "Modern ls replacement (legacy)"),
    ("lsd", "lsd-rs/lsd", "ls with file icons"),
    ("zoxide", "ajeetdsouza/zoxide", "Smarter cd command"),
    ("dust", "bootandy/dust", "Intuitive du"),
    ("duf", "muesli/duf", "Better df"),
    ("gdu", "dundee/gdu", "Disk usage analyser"),
    ("xh", "ducaale/xh", "Friendly HTTP client"),
    (
        "hurl",
        "Orange-OpenSource/hurl",
        "HTTP requests from text files",
    ),
    ("procs", "dalance/procs", "Modern ps"),
    ("btm", "ClementTsang/bottom", "System resource monitor"),
    ("bandwhich", "imsnif/bandwhich", "Network usage by process"),
    ("lazygit", "jesseduffield/lazygit", "Terminal UI for git"),
    ("gitui", "extrawurst/gitui", "Fast terminal git UI"),
    ("gh", "cli/cli", "GitHub CLI"),
    ("hub", "mislav/hub", "GitHub workflow CLI"),
    (
        "gitleaks",
        "gitleaks/gitleaks",
        "Scan for secrets in git repos",
    ),
    (
        "trufflehog",
        "trufflesecurity/trufflehog",
        "Find leaked credentials",
    ),
    ("just", "casey/just", "Command runner (make alternative)"),
    (
        "hyperfine",
        "sharkdp/hyperfine",
        "Command-line benchmarking",
    ),
    ("tokei", "XAMPPRocky/tokei", "Count lines of code"),
    ("shellcheck", "koalaman/shellcheck", "Shell script linter"),
    ("shfmt", "mvdan/sh", "Shell script formatter"),
    ("hadolint", "hadolint/hadolint", "Dockerfile linter"),
    ("k9s", "derailed/k9s", "Kubernetes TUI"),
    ("kubectl", "kubernetes/kubectl", "Kubernetes CLI"),
    ("helm", "helm/helm", "Kubernetes package manager"),
    (
        "kustomize",
        "kubernetes-sigs/kustomize",
        "Kubernetes config customization",
    ),
    ("flux", "fluxcd/flux2", "GitOps for Kubernetes"),
    ("argocd", "argoproj/argo-cd", "GitOps CD tool"),
    ("eksctl", "eksctl/eksctl", "Amazon EKS CLI"),
    ("terraform", "hashicorp/terraform", "Infrastructure as code"),
    ("vault", "hashicorp/vault", "Secrets management"),
    ("packer", "hashicorp/packer", "Machine image builder"),
    ("pulumi", "pulumi/pulumi", "Infrastructure as code"),
    ("act", "nektos/act", "Run GitHub Actions locally"),
    ("cosign", "sigstore/cosign", "Container image signing"),
    ("syft", "anchore/syft", "SBOM generator"),
    ("grype", "anchore/grype", "Vulnerability scanner"),
    ("trivy", "aquasecurity/trivy", "Security scanner"),
    ("mkcert", "FiloSottile/mkcert", "Local TLS certificates"),
    ("age", "FiloSottile/age", "Simple file encryption"),
    (
        "osv-scanner",
        "google/osv-scanner",
        "Open-source vulnerability scanner",
    ),
    ("golangci-lint", "golangci/golangci-lint", "Go meta-linter"),
    ("tflint", "terraform-linters/tflint", "Terraform linter"),
    ("semgrep", "semgrep/semgrep", "Code analysis tool"),
    ("opa", "open-policy-agent/opa", "Open Policy Agent"),
    (
        "conftest",
        "open-policy-agent/conftest",
        "Policy testing for config files",
    ),
    ("grpcurl", "fullstorydev/grpcurl", "cURL for gRPC"),
    ("buf", "bufbuild/buf", "Protobuf toolchain"),
    ("goreleaser", "goreleaser/goreleaser", "Release automation"),
    ("earthly", "earthly/earthly", "Build automation"),
    ("dive", "wagoodman/dive", "Explore Docker image layers"),
    (
        "crane",
        "google/go-containerregistry",
        "Container registry CLI",
    ),
    ("starship", "starship-rs/starship", "Cross-shell prompt"),
    ("direnv", "direnv/direnv", "Per-directory env vars"),
    ("mise", "jdx/mise", "Dev tools version manager"),
    ("uv", "astral-sh/uv", "Fast Python package manager"),
    ("uvx", "astral-sh/uv", "Run Python tools via uv"),
    ("ruff", "astral-sh/ruff", "Fast Python linter and formatter"),
    ("pyright", "microsoft/pyright", "Python static type checker"),
];

fn known_tools() -> HashMap<&'static str, (&'static str, &'static str)> {
    KNOWN_TOOLS.iter().map(|&(n, r, d)| (n, (r, d))).collect()
}

/// Standard Unix tools, shell builtins, and language runtimes — never suggest these.
fn system_builtins() -> HashSet<&'static str> {
    [
        "bash",
        "sh",
        "zsh",
        "fish",
        "dash",
        "ksh",
        "tcsh",
        "csh",
        "ash",
        "nu",
        "elvish",
        "echo",
        "printf",
        "read",
        "export",
        "source",
        "eval",
        "exec",
        "set",
        "unset",
        "alias",
        "unalias",
        "return",
        "exit",
        "break",
        "continue",
        "shift",
        "builtin",
        "local",
        "declare",
        "readonly",
        "typeset",
        "let",
        "trap",
        "umask",
        "ulimit",
        "getopts",
        "shopt",
        "print",
        "ls",
        "cat",
        "cp",
        "mv",
        "rm",
        "mkdir",
        "rmdir",
        "ln",
        "chmod",
        "chown",
        "chgrp",
        "touch",
        "stat",
        "find",
        "locate",
        "file",
        "basename",
        "dirname",
        "realpath",
        "readlink",
        "grep",
        "egrep",
        "fgrep",
        "sed",
        "awk",
        "gawk",
        "mawk",
        "cut",
        "sort",
        "uniq",
        "tr",
        "head",
        "tail",
        "wc",
        "diff",
        "patch",
        "comm",
        "join",
        "paste",
        "column",
        "fold",
        "fmt",
        "nl",
        "pr",
        "expand",
        "unexpand",
        "split",
        "csplit",
        "truncate",
        "tar",
        "gzip",
        "gunzip",
        "bzip2",
        "bunzip2",
        "xz",
        "unxz",
        "zip",
        "unzip",
        "zstd",
        "curl",
        "wget",
        "nc",
        "netcat",
        "ssh",
        "scp",
        "sftp",
        "rsync",
        "ftp",
        "telnet",
        "git",
        "svn",
        "hg",
        "cvs",
        "fossil",
        "make",
        "cmake",
        "ninja",
        "meson",
        "bazel",
        "ant",
        "python",
        "python3",
        "python2",
        "pip",
        "pip3",
        "pipenv",
        "poetry",
        "virtualenv",
        "conda",
        "mamba",
        "node",
        "nodejs",
        "npm",
        "yarn",
        "pnpm",
        "npx",
        "deno",
        "bun",
        "tsc",
        "ruby",
        "gem",
        "bundle",
        "bundler",
        "rake",
        "go",
        "gofmt",
        "gopls",
        "cargo",
        "rustc",
        "rustup",
        "rustfmt",
        "javac",
        "java",
        "mvn",
        "gradle",
        "kotlin",
        "kotlinc",
        "clang",
        "clang++",
        "gcc",
        "g++",
        "cc",
        "c++",
        "ld",
        "ar",
        "nm",
        "objdump",
        "strip",
        "ranlib",
        "ldd",
        "docker",
        "podman",
        "buildah",
        "containerd",
        "runc",
        "skopeo",
        "env",
        "printenv",
        "tee",
        "xargs",
        "parallel",
        "seq",
        "yes",
        "tput",
        "date",
        "cal",
        "time",
        "sleep",
        "sync",
        "base64",
        "install",
        "chroot",
        "setsid",
        "mapfile",
        "readarray",
        "wait",
        "timeout",
        "watch",
        "kill",
        "pkill",
        "killall",
        "ps",
        "top",
        "htop",
        "pgrep",
        "nice",
        "renice",
        "nohup",
        "id",
        "whoami",
        "groups",
        "su",
        "sudo",
        "doas",
        "pwd",
        "cd",
        "pushd",
        "popd",
        "dirs",
        "true",
        "false",
        "test",
        ":",
        ".",
        "vim",
        "vi",
        "nano",
        "emacs",
        "code",
        "nvim",
        "neovim",
        "less",
        "more",
        "most",
        "man",
        "info",
        "help",
        "which",
        "whereis",
        "type",
        "command",
        "hash",
        "uname",
        "hostname",
        "hostnamectl",
        "lsb_release",
        "mount",
        "umount",
        "df",
        "du",
        "free",
        "lsblk",
        "ip",
        "ifconfig",
        "ping",
        "traceroute",
        "ss",
        "netstat",
        "dig",
        "nslookup",
        "host",
        "gpg",
        "gpg2",
        "openssl",
        "ssh-keygen",
        "ssh-agent",
        "ssh-add",
        "cron",
        "crontab",
        "at",
        "strace",
        "ltrace",
        "gdb",
        "lldb",
        "valgrind",
        "perf",
        "apt",
        "apt-get",
        "dpkg",
        "yum",
        "dnf",
        "rpm",
        "zypper",
        "pacman",
        "brew",
        "snap",
        "flatpak",
        "nix",
        "systemctl",
        "journalctl",
        "service",
        "lsof",
        "fuser",
        "iostat",
        "vmstat",
        "sar",
        "cmp",
        "md5sum",
        "sha1sum",
        "sha256sum",
        "sha512sum",
        "cksum",
        "bc",
        "dc",
        "expr",
        "factor",
        "dd",
        "pv",
        "tmux",
        "screen",
        "w",
        "who",
        "last",
        "uptime",
        "open",
        "xdg-open",
        "xclip",
        "xsel",
        "pbcopy",
        "pbpaste",
        "dmesg",
        "lsmod",
        "modprobe",
        "mktemp",
        "iconv",
        "locale",
        "grip", // don't suggest grip itself
        "pwsh",
        "powershell",
        "cmd",
        "nmap",
        "ping6",
        "arping",
        "tracepath",
        "hexdump",
        "xxd",
        "od",
        "strings",
        "diff3",
        "colordiff",
        "mail",
        "sendmail",
        "fc",
        "history",
        "jobs",
        "bg",
        "fg",
        "wait",
    ]
    .iter()
    .cloned()
    .collect()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_plain_command() {
        assert_eq!(extract_command_name("jq --arg x y"), Some("jq".into()));
    }

    #[test]
    fn extract_zsh_history_line() {
        assert_eq!(
            extract_command_name(": 1234567890:0;fd . --type f"),
            Some("fd".into())
        );
    }

    #[test]
    fn extract_fish_history_line() {
        assert_eq!(
            extract_command_name("- cmd: rg 'pattern' src/"),
            Some("rg".into())
        );
    }

    #[test]
    fn skip_comment() {
        assert!(extract_command_name("# this is a comment").is_none());
    }

    #[test]
    fn skip_variable_assignment() {
        assert!(extract_command_name("FOO=bar jq").is_none());
    }

    #[test]
    fn skip_blank_line() {
        assert!(extract_command_name("   ").is_none());
    }

    #[test]
    fn skip_yaml_key() {
        assert!(extract_command_name("run:").is_none());
        assert!(extract_command_name("steps:").is_none());
    }

    #[test]
    fn strip_absolute_path_prefix() {
        assert_eq!(
            extract_command_name("/usr/local/bin/jq --help"),
            Some("jq".into())
        );
    }

    #[test]
    fn skip_relative_path_to_repo_file() {
        assert!(extract_command_name("./bin/jq --help").is_none());
        assert!(extract_command_name("scripts/build.sh --release").is_none());
    }

    #[test]
    fn command_after_shell_keyword_is_extracted() {
        assert_eq!(
            extract_command_name("if grep -q x f; then"),
            Some("grep".into())
        );
        assert_eq!(
            extract_command_name("then shellcheck a.sh"),
            Some("shellcheck".into())
        );
        assert_eq!(extract_command_name("if ! jq . f; then"), Some("jq".into()));
    }

    #[test]
    fn shell_syntax_words_are_not_commands() {
        for line in [
            "fi",
            "done",
            "esac",
            "else",
            "then",
            "case $x in",
            "for f in *; do",
        ] {
            assert!(extract_command_name(line).is_none(), "{line}");
        }
    }

    #[test]
    fn logical_lines_join_backslash_continuations() {
        let lines =
            shell_logical_lines("apt-get purge -y \\\n  wolfram-engine \\\n  scratch\njq .\n");
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("apt-get purge"));
        assert!(lines[0].contains("scratch"));
        assert_eq!(lines[1], "jq .");
    }

    #[test]
    fn logical_lines_drop_heredoc_bodies() {
        let script = "cat <<'EOF' > out\nyou should not see this\nEOF\ncat <<-END\n\tmore text\n\tEND\nrg x\n";
        let lines = shell_logical_lines(script);
        assert_eq!(lines, vec!["cat <<'EOF' > out", "cat <<-END", "rg x"]);
    }

    #[test]
    fn here_string_is_not_a_heredoc() {
        let lines = shell_logical_lines("grep x <<< \"$v\"\nfd y\n");
        assert_eq!(lines, vec!["grep x <<< \"$v\"", "fd y"]);
    }

    #[test]
    fn logical_lines_join_multiline_quoted_strings() {
        let script = "echo \"Usage: tool\n  you pass a file\n\"\nshellcheck a.sh\n";
        let lines = shell_logical_lines(script);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("echo"));
        assert_eq!(lines[1], "shellcheck a.sh");
    }

    #[test]
    fn shell_commands_split_at_unquoted_separators() {
        assert_eq!(
            shell_commands("cd x && make; ufw allow 1 | tee log || true"),
            vec![
                "cd x ",
                "",
                " make",
                " ufw allow 1 ",
                " tee log ",
                "",
                " true"
            ]
        );
        assert_eq!(
            shell_commands("echo 'a; b' \"c | d\""),
            vec!["echo 'a; b' \"c | d\""]
        );
        assert_eq!(shell_commands("make # lint; test"), vec!["make "]);
        assert_eq!(
            shell_commands("make 2>&1 | tee log"),
            vec!["make 2>&1 ", " tee log"]
        );
        assert_eq!(shell_commands("make >&build.log"), vec!["make >&build.log"]);
        assert_eq!(shell_commands("make &>build.log"), vec!["make &>build.log"]);
    }

    #[test]
    fn one_line_function_body_is_scanned() {
        let tmp = tempfile::TempDir::new().unwrap();
        let script = tmp.path().join("lib.sh");
        fs::write(&script, "pretty() { jq . \"$1\"; }\n").unwrap();
        let mut found = Vec::new();
        let mut functions = HashSet::new();
        scan_shell_file(&script, tmp.path(), &mut found, &mut functions);
        assert!(functions.contains("pretty"));
        assert_eq!(found, vec![("jq".to_string(), "lib.sh".to_string())]);
    }

    #[test]
    fn dockerfile_labels_carry_the_package_manager() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dockerfile = tmp.path().join("Dockerfile");
        fs::write(&dockerfile, "RUN apt-get install -y jq\n").unwrap();
        let mut found = Vec::new();
        scan_dockerfile(&dockerfile, tmp.path(), &mut found);
        let found_in: Vec<(String, usize)> =
            found.into_iter().map(|(_, label)| (label, 1)).collect();
        assert_eq!(dockerfile_manager(&found_in), Some("apt"));
    }

    #[test]
    fn case_arm_patterns_are_not_commands() {
        assert_eq!(
            shell_commands("  x86_64|amd64) ARCH=amd64 ;;"),
            vec![" ARCH=amd64 ", "", ""]
        );
        assert_eq!(shell_commands("start) do_start ;;")[0], " do_start ");
        assert_eq!(shell_commands("(cd x && make)")[0], "(cd x ");
    }

    #[test]
    fn dockerfile_comment_inside_run_list_keeps_the_list() {
        let lines = dockerfile_logical_lines(
            "RUN apt-get install -y \\\n    jq \\\n    # Without these LibreOffice\n    # reflows\n    poppler-utils\n",
        );
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("poppler-utils"));
        assert!(!lines[0].contains("LibreOffice"));
    }

    #[test]
    fn add_lines_for_each_source() {
        let github = AddVia::Github {
            repo: "sharkdp/fd",
            description: "Fast find alternative",
        };
        assert_eq!(
            github.describe("fd"),
            "grip add sharkdp/fd  —  Fast find alternative"
        );
        let apt = AddVia::DockerfilePackage { manager: "apt" };
        assert_eq!(apt.describe("jq"), "grip add jq --source apt");
        assert_eq!(
            apt.describe("libssl-dev"),
            "grip add libssl-dev --source apt --library"
        );
        let same_name = AddVia::HostPackage("jq".into());
        assert_eq!(same_name.describe("jq"), "grip add jq");
        let other_name = AddVia::HostPackage("e2fsprogs".into());
        assert_eq!(
            other_name.describe("tune2fs"),
            "grip add tune2fs --package e2fsprogs"
        );
        assert!(!AddVia::NotInstalled.has_add_command());
        assert!(!AddVia::Unpackaged(PathBuf::from("/x/y")).has_add_command());
    }

    #[test]
    fn how_to_add_prefers_curated_then_dockerfile() {
        let known = known_tools();
        let from_dockerfile = vec![("Dockerfile (dnf)".to_string(), 1)];
        assert!(matches!(
            how_to_add("fd", &from_dockerfile, &known),
            AddVia::Github { .. }
        ));
        assert_eq!(
            how_to_add("openssl-devel", &from_dockerfile, &known),
            AddVia::DockerfilePackage { manager: "dnf" }
        );
        let from_script = vec![("scripts/a.sh".to_string(), 1)];
        assert_eq!(
            how_to_add("grip-no-such-command-xyz", &from_script, &known),
            AddVia::NotInstalled
        );
    }

    #[test]
    fn parse_dpkg_search_takes_the_first_package() {
        assert_eq!(
            parse_dpkg_search("e2fsprogs: /sbin/tune2fs\n"),
            Some("e2fsprogs".into())
        );
        assert_eq!(
            parse_dpkg_search("libc-bin:amd64, musl: /usr/bin/ldd\n"),
            Some("libc-bin".into())
        );
        assert_eq!(
            parse_dpkg_search("diversion by dash from: /bin/sh\ndash: /bin/sh\n"),
            Some("dash".into())
        );
        assert_eq!(parse_dpkg_search(""), None);
    }

    #[test]
    fn script_files_are_not_tools() {
        assert!(extract_command_name("/root/custom_startup.sh").is_none());
        assert!(extract_command_name("/opt/tool/run.py --x").is_none());
    }

    #[test]
    fn apostrophe_in_comment_opens_no_quote() {
        let lines = shell_logical_lines("make # don't worry\njq .\n");
        assert_eq!(lines, vec!["make # don't worry", "jq ."]);
    }

    #[test]
    fn shell_function_definitions_are_recognised() {
        assert_eq!(
            shell_function_definition("check_fstab() {"),
            Some("check_fstab".into())
        );
        assert_eq!(
            shell_function_definition("do_start () {"),
            Some("do_start".into())
        );
        assert_eq!(
            shell_function_definition("function bootstrap {"),
            Some("bootstrap".into())
        );
        assert_eq!(
            shell_function_definition("function zero() {"),
            Some("zero".into())
        );
        assert!(shell_function_definition("echo \"a()\"").is_none());
    }

    #[test]
    fn ci_run_scripts_reads_inline_and_block_values() {
        let yaml = "steps:\n  - run: make lint\n  - name: Test\n    run: |\n      shellcheck a.sh\n\n      jq . f\n  - name: Don't stop\n    uses: x/y@v1\n";
        let scripts = ci_run_scripts(yaml);
        assert_eq!(scripts, vec!["make lint", "shellcheck a.sh\n\njq . f\n"]);
    }

    #[test]
    fn project_scan_skips_local_functions_heredocs_and_package_lists() {
        let tmp = tempfile::TempDir::new().unwrap();
        let scripts = tmp.path().join("scripts");
        std::fs::create_dir(&scripts).unwrap();
        std::fs::write(
            scripts.join("setup.sh"),
            "#!/bin/bash\n\
             check_partitions() {\n  lsblk\n}\n\
             if check_partitions; then\n  shellcheck x.sh\nfi\n\
             cat <<EOF\nyou need to reboot\nEOF\n\
             apt-get purge -y \\\n  wolfram-engine \\\n  scratch\n\
             ./scripts/other.sh\n\
             if [ -n \"$x\" ]; then \\\n  ufw allow 22; \\\n  dpkg-deb -x a.deb out; \\\nfi\n",
        )
        .unwrap();

        let names: Vec<String> = scan_project_files(tmp.path())
            .into_iter()
            .map(|(name, _)| name)
            .collect();

        assert_eq!(
            names,
            vec!["lsblk", "shellcheck", "cat", "apt-get", "ufw", "dpkg-deb"]
        );
    }

    #[test]
    fn is_valid_tool_name_rejects_empty_and_numeric_start() {
        assert!(!is_valid_tool_name(""));
        assert!(!is_valid_tool_name("123tool"));
    }

    #[test]
    fn is_valid_tool_name_accepts_hyphen_and_underscore() {
        assert!(is_valid_tool_name("golangci-lint"));
        assert!(is_valid_tool_name("osv_scanner"));
    }

    #[test]
    fn known_tools_has_expected_entries() {
        let m = known_tools();
        assert!(m.contains_key("jq"));
        assert!(m.contains_key("rg"));
        assert!(m.contains_key("kubectl"));
    }

    #[test]
    fn system_builtins_excludes_tools() {
        let b = system_builtins();
        assert!(b.contains("grep"));
        assert!(b.contains("curl"));
        assert!(!b.contains("jq"));
        assert!(!b.contains("fd"));
    }

    #[test]
    fn binary_paths_detects_usr_bin() {
        let names = scan_binary_paths("run /usr/bin/jq --arg x y");
        assert_eq!(names, vec!["jq"]);
    }

    #[test]
    fn binary_paths_detects_usr_local_bin() {
        let names = scan_binary_paths("exec /usr/local/bin/kubectl get pods");
        assert_eq!(names, vec!["kubectl"]);
    }

    #[test]
    fn binary_paths_detects_multiple_in_same_content() {
        let content = "PATH=/usr/bin/rg:/usr/local/bin/fd";
        let names = scan_binary_paths(content);
        assert!(names.contains(&"rg"), "expected rg in {names:?}");
        assert!(names.contains(&"fd"), "expected fd in {names:?}");
    }

    #[test]
    fn binary_paths_skips_invalid_names() {
        let names = scan_binary_paths("/usr/bin/123bad");
        assert!(names.is_empty());
    }

    #[test]
    fn binary_paths_handles_no_matches() {
        assert!(scan_binary_paths("no binary paths here").is_empty());
    }

    #[test]
    fn run_suggest_returns_zero_for_empty_scan() {
        use std::fs;
        let dir = std::env::temp_dir().join("grip_suggest_test_empty");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let opts = SuggestOptions {
            scan_paths: vec![],
            history: false,
            quiet: true,
            color: false,
        };
        let count = super::run_suggest(Some(dir.clone()), opts).unwrap();
        assert_eq!(
            count, 0,
            "empty project with no history should yield 0 suggestions"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_suggest_detects_binary_path_in_source_file() {
        use std::fs;
        let dir = std::env::temp_dir().join("grip_suggest_test_detect");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let src = dir.join("script.py");
        fs::write(
            &src,
            "import subprocess\nsubprocess.run(['/usr/bin/jq', '.'])\n",
        )
        .unwrap();

        let opts = SuggestOptions {
            scan_paths: vec![src],
            history: false,
            quiet: true,
            color: false,
        };
        let count = super::run_suggest(Some(dir.clone()), opts).unwrap();
        assert!(
            count > 0,
            "jq reference should produce at least one suggestion"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_suggest_skips_already_declared_tools() {
        use std::fs;
        let dir = std::env::temp_dir().join("grip_suggest_test_declared");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        fs::write(
            dir.join("grip.toml"),
            "[binaries.jq]\nsource = \"github\"\nrepo = \"jqlang/jq\"\n",
        )
        .unwrap();

        let src = dir.join("script.py");
        fs::write(
            &src,
            "import subprocess\nsubprocess.run(['/usr/bin/jq', '.'])\n",
        )
        .unwrap();

        let opts = SuggestOptions {
            scan_paths: vec![src],
            history: false,
            quiet: true,
            color: false,
        };
        let count = super::run_suggest(Some(dir.clone()), opts).unwrap();
        assert_eq!(
            count, 0,
            "jq is declared in grip.toml — should not be suggested"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_suggest_check_semantics_nonzero_means_findings() {
        use std::fs;
        let dir = std::env::temp_dir().join("grip_suggest_test_check");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let src = dir.join("main.py");
        fs::write(
            &src,
            "import subprocess\nsubprocess.run([\"fd\", \".\", \"--type\", \"f\"])\n",
        )
        .unwrap();

        let opts = SuggestOptions {
            scan_paths: vec![src],
            history: false,
            quiet: true,
            color: false,
        };
        let count = super::run_suggest(Some(dir.clone()), opts).unwrap();
        assert!(
            count > 0,
            "fd found via subprocess.run should result in a non-zero suggestion count"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_lib_prefix() {
        assert_eq!(classify("libssl-dev"), EntryKind::Library);
        assert_eq!(classify("libpq5"), EntryKind::Library);
    }

    #[test]
    fn classify_binary_packages_with_lib_prefix() {
        assert_eq!(classify("libheif-examples"), EntryKind::Binary);
        assert_eq!(classify("librsvg2-bin"), EntryKind::Binary);
        assert_eq!(classify("libimage-exiftool-perl"), EntryKind::Binary);
        assert_eq!(classify("libreoffice-writer"), EntryKind::Binary);
    }

    #[test]
    fn apt_section_kind_maps_definitive_library_sections() {
        assert_eq!(apt_section_kind("libs"), Some(EntryKind::Library));
        assert_eq!(apt_section_kind("libdevel"), Some(EntryKind::Library));
        assert_eq!(apt_section_kind("fonts"), Some(EntryKind::Library));
        assert_eq!(apt_section_kind("debug"), Some(EntryKind::Library));
        assert_eq!(apt_section_kind("doc"), Some(EntryKind::Library));
        assert_eq!(apt_section_kind("localization"), Some(EntryKind::Library));
        assert_eq!(apt_section_kind("utils"), Some(EntryKind::Binary));
        assert_eq!(apt_section_kind("graphics"), Some(EntryKind::Binary));
        assert_eq!(apt_section_kind("admin"), Some(EntryKind::Binary));
        assert_eq!(apt_section_kind("perl"), None);
        assert_eq!(apt_section_kind("python"), None);
        assert_eq!(apt_section_kind("misc"), None);
    }

    #[test]
    fn description_kind_picks_library_keywords() {
        assert_eq!(
            description_kind("shared library for parsing XML"),
            Some(EntryKind::Library)
        );
        assert_eq!(
            description_kind("development files for libssl"),
            Some(EntryKind::Library)
        );
        assert_eq!(
            description_kind("TrueType font collection"),
            Some(EntryKind::Library)
        );
    }

    #[test]
    fn description_kind_picks_binary_keywords() {
        assert_eq!(
            description_kind("command-line JSON processor"),
            Some(EntryKind::Binary)
        );
        assert_eq!(
            description_kind("tool for converting HEIF images"),
            Some(EntryKind::Binary)
        );
        assert_eq!(
            description_kind("SVG converter and renderer"),
            Some(EntryKind::Binary)
        );
    }

    #[test]
    fn description_kind_returns_none_when_no_signal() {
        assert_eq!(description_kind("ripgrep"), None);
        assert_eq!(description_kind(""), None);
    }

    #[test]
    fn classify_from_pkg_meta_binary_exact_wins_over_section() {
        let meta = PkgMeta {
            section: "perl".to_string(),
            description: "perl bindings for the exiftool library".to_string(),
        };
        assert_eq!(
            classify_from_pkg_meta("libimage-exiftool-perl", &meta),
            EntryKind::Binary
        );
    }

    #[test]
    fn classify_from_pkg_meta_uses_section_for_clear_cases() {
        let libs_meta = PkgMeta {
            section: "libs".to_string(),
            description: "".to_string(),
        };
        assert_eq!(
            classify_from_pkg_meta("somelib", &libs_meta),
            EntryKind::Library
        );

        let utils_meta = PkgMeta {
            section: "utils".to_string(),
            description: "".to_string(),
        };
        assert_eq!(
            classify_from_pkg_meta("mytool", &utils_meta),
            EntryKind::Binary
        );
    }

    #[test]
    fn classify_from_pkg_meta_strips_component_prefix() {
        let meta = PkgMeta {
            section: "non-free/fonts".to_string(),
            description: "".to_string(),
        };
        assert_eq!(
            classify_from_pkg_meta("ttf-mscorefonts-installer", &meta),
            EntryKind::Library
        );
    }

    #[test]
    fn classify_from_pkg_meta_uses_description_for_ambiguous_section() {
        let meta = PkgMeta {
            section: "misc".to_string(),
            description: "command-line tool for processing archives".to_string(),
        };
        assert_eq!(classify_from_pkg_meta("archiver", &meta), EntryKind::Binary);

        let lib_meta = PkgMeta {
            section: "python".to_string(),
            description: "python library for database access".to_string(),
        };
        assert_eq!(
            classify_from_pkg_meta("python3-psycopg2", &lib_meta),
            EntryKind::Library
        );
    }

    #[test]
    fn classify_font_packages_as_libraries() {
        assert_eq!(classify("fonts-liberation"), EntryKind::Library);
        assert_eq!(classify("fonts-noto"), EntryKind::Library);
        assert_eq!(classify("fonts-open-sans"), EntryKind::Library);
        assert_eq!(classify("ttf-mscorefonts-installer"), EntryKind::Library);
    }

    #[test]
    fn binary_package_overrides_map_to_real_command_names() {
        let mappings: HashMap<&str, &str> = PACKAGE_TO_CMD.iter().copied().collect();
        assert_eq!(mappings.get("libheif-examples"), Some(&"heif-convert"));
        assert_eq!(mappings.get("librsvg2-bin"), Some(&"rsvg-convert"));
        assert_eq!(mappings.get("libimage-exiftool-perl"), Some(&"exiftool"));
        assert_eq!(mappings.get("libreoffice-writer"), Some(&"libreoffice"));
    }

    #[test]
    fn classify_dev_suffix() {
        assert_eq!(classify("python3-dev"), EntryKind::Library);
        assert_eq!(classify("openssl-devel"), EntryKind::Library);
        assert_eq!(classify("zlib-headers"), EntryKind::Library);
    }

    #[test]
    fn classify_curated_build_deps() {
        assert_eq!(classify("build-essential"), EntryKind::Library);
        assert_eq!(classify("pkg-config"), EntryKind::Library);
        assert_eq!(classify("ca-certificates"), EntryKind::Library);
    }

    #[test]
    fn classify_binary_tools() {
        assert_eq!(classify("jq"), EntryKind::Binary);
        assert_eq!(classify("ripgrep"), EntryKind::Binary);
        assert_eq!(classify("kubectl"), EntryKind::Binary);
        assert_eq!(classify("hadolint"), EntryKind::Binary);
    }

    #[test]
    fn parse_simple_apt_list() {
        let content = "FROM debian:bookworm\nRUN apt-get install -y jq ripgrep\n";
        let pkgs = parse_dockerfile_content_typed(content);
        assert_eq!(pkgs.len(), 2);
        assert_eq!(pkgs[0].name, "jq");
        assert_eq!(pkgs[1].name, "ripgrep");
        assert!(pkgs.iter().all(|p| p.manager == PkgManager::Apt));
    }

    #[test]
    fn parse_apt_with_version_pin() {
        let content = "RUN apt-get install -y --no-install-recommends jq=1.6-2.1ubuntu3 curl\n";
        let pkgs = parse_dockerfile_content_typed(content);
        let jq = pkgs.iter().find(|p| p.name == "jq").unwrap();
        assert_eq!(jq.version.as_deref(), Some("1.6-2.1ubuntu3"));
        let curl = pkgs.iter().find(|p| p.name == "curl").unwrap();
        assert!(curl.version.is_none());
    }

    #[test]
    fn parse_line_continuation() {
        let content = "RUN apt-get install -y \\\n    jq \\\n    libssl-dev \\\n    pkg-config\n";
        let pkgs = parse_dockerfile_content_typed(content);
        let names: Vec<&str> = pkgs.iter().map(|p| p.name.as_str()).collect();
        assert!(names.contains(&"jq"), "expected jq in {names:?}");
        assert!(
            names.contains(&"libssl-dev"),
            "expected libssl-dev in {names:?}"
        );
        assert!(
            names.contains(&"pkg-config"),
            "expected pkg-config in {names:?}"
        );
    }

    #[test]
    fn parse_apt_after_shell_assignment_in_chained_run() {
        let content = "RUN set -e && \\\n    apt-get update && \\\n    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \\\n    libxml2 \\\n    python3-psycopg2 \\\n    ffmpeg \\\n    less && \\\n    apt-get autoremove -y && \\\n    rm -rf /var/lib/apt/lists/*\n";
        let pkgs = parse_dockerfile_content_typed(content);
        let names: Vec<&str> = pkgs.iter().map(|p| p.name.as_str()).collect();
        assert!(names.contains(&"libxml2"), "expected libxml2 in {names:?}");
        assert!(
            names.contains(&"python3-psycopg2"),
            "expected python3-psycopg2 in {names:?}"
        );
        assert!(names.contains(&"ffmpeg"), "expected ffmpeg in {names:?}");
        assert!(names.contains(&"less"), "expected less in {names:?}");
        assert!(
            !names.contains(&"autoremove"),
            "must not include later apt-get command in {names:?}"
        );
    }

    #[test]
    fn parse_dnf_install() {
        let content = "RUN dnf install -y jq kubectl\n";
        let pkgs = parse_dockerfile_content_typed(content);
        assert!(pkgs.iter().all(|p| p.manager == PkgManager::Dnf));
        let names: Vec<&str> = pkgs.iter().map(|p| p.name.as_str()).collect();
        assert!(names.contains(&"jq"));
        assert!(names.contains(&"kubectl"));
    }

    #[test]
    fn parse_deduplicates_across_run_lines() {
        let content = "RUN apt-get install -y jq\nRUN apt-get install -y jq curl\n";
        let pkgs = parse_dockerfile_content_typed(content);
        let jq_count = pkgs.iter().filter(|p| p.name == "jq").count();
        assert_eq!(jq_count, 1, "jq should appear only once");
    }

    #[test]
    fn parse_skips_flags() {
        let content = "RUN apt-get install -y --no-install-recommends -q jq\n";
        let pkgs = parse_dockerfile_content_typed(content);
        assert!(
            pkgs.iter().all(|p| !p.name.starts_with('-')),
            "flags must not appear as package names"
        );
    }

    #[test]
    fn verify_layer_a_known_tool_by_name() {
        let pkgs = vec![DockerfilePackage {
            name: "jq".to_string(),
            version: None,
            manager: PkgManager::Apt,
        }];
        let (verified, skipped) = verify_packages_sync(pkgs);
        assert_eq!(verified.len(), 1, "jq should be verified by curated list");
        assert!(skipped.is_empty());
        assert_eq!(verified[0].via, "curated");
    }

    #[test]
    fn verify_layer_a_package_to_cmd_mapping() {
        let pkgs = vec![DockerfilePackage {
            name: "ripgrep".to_string(),
            version: None,
            manager: PkgManager::Apt,
        }];
        let (verified, skipped) = verify_packages_sync(pkgs);
        assert!(
            skipped.is_empty(),
            "ripgrep should be verified via PACKAGE_TO_CMD → rg"
        );
        assert_eq!(verified[0].binary_cmd.as_deref(), Some("rg"));
    }

    #[test]
    fn verify_unknown_package_is_unverified() {
        let pkgs = vec![DockerfilePackage {
            name: "somecustom-internal-pkg-xyz".to_string(),
            version: None,
            manager: PkgManager::Apt,
        }];
        let (verified, unverified) = verify_packages_sync(pkgs);
        assert!(
            verified.len() + unverified.len() == 1,
            "exactly one outcome per package"
        );
    }

    #[test]
    fn verify_preserves_version_pin() {
        let pkgs = vec![DockerfilePackage {
            name: "jq".to_string(),
            version: Some("1.6-2.1".to_string()),
            manager: PkgManager::Apt,
        }];
        let (verified, _) = verify_packages_sync(pkgs);
        assert_eq!(verified[0].version.as_deref(), Some("1.6-2.1"));
    }

    #[test]
    fn classify_library_package_from_verify() {
        let pkgs = vec![DockerfilePackage {
            name: "libssl-dev".to_string(),
            version: None,
            manager: PkgManager::Apt,
        }];
        let (verified, _) = verify_packages_sync(pkgs);
        for v in &verified {
            assert_eq!(v.kind, EntryKind::Library, "libssl-dev must be Library");
        }
    }
}
