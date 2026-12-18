//! Core install logic — reads the manifest, runs adapters concurrently, and writes the lock file.

use futures::stream::{FuturesUnordered, StreamExt};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use reqwest::Client;
use semver::{Version, VersionReq};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use std::sync::Arc;

use crate::adapters::github::is_version_range;
use crate::adapters::{apt as apt_adapter, dnf as dnf_adapter, get_adapter, is_installed_at};
use crate::bin_dir::ensure_bin_dir;
use crate::checksum::sha256_file;
use crate::config::lockfile::{LockEntry, LockFile};
use crate::config::manifest::{find_manifest_dir, BinaryEntry, LibraryEntry, Manifest};
use crate::error::GripError;
use crate::output;
use crate::platform::Platform;

/// UI options for [`run_install`].
#[derive(Clone, Copy, Debug)]
pub struct InstallOptions {
    pub quiet: bool,
    pub colored: bool,
    pub interactive: bool,
    /// Fail before installing if any entry has no version pin.
    /// Prevents silent auto-upgrades in CI.
    pub require_pins: bool,
    /// Print what would be installed, then stop without touching disk or `grip.lock`.
    pub dry_run: bool,
}

/// How [`run_install`] treats `grip.lock`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LockMode {
    /// Re-resolve entries that `grip.toml` moved away from and write the updated lock.
    Update,
    /// Fail before installing anything if `grip.lock` is out of date with `grip.toml`.
    Locked,
    /// Install what `grip.lock` records and never write it.
    Frozen,
}

impl LockMode {
    /// Map the `--locked` / `--frozen` CLI flags (mutually exclusive) to a mode.
    pub fn from_flags(locked: bool, frozen: bool) -> Self {
        if frozen {
            LockMode::Frozen
        } else if locked {
            LockMode::Locked
        } else {
            LockMode::Update
        }
    }
}

impl InstallOptions {
    fn plain_progress(&self) -> bool {
        !self.quiet && !self.interactive
    }
}

/// Summary of a completed install run.
#[derive(Debug)]
pub struct InstallResult {
    /// Names of binaries that were newly installed.
    pub installed: Vec<String>,
    /// Names of binaries that were already present and skipped.
    pub skipped: Vec<String>,
    /// Required binaries that failed to install, with their error messages.
    pub failed: Vec<(String, String)>,
    /// Optional binaries that failed to install, with their error messages.
    pub warned: Vec<(String, String)>,
    /// Entries where the binary name was auto-detected and back-patched into grip.toml.
    /// Each element is `(entry_name, detected_binary_name)`.
    pub binary_overrides: Vec<(String, String)>,
    /// Entries where extra binary names were auto-detected and back-patched into grip.toml.
    /// Each element is `(entry_name, detected_extra_names)`.
    pub extra_binary_overrides: Vec<(String, Vec<String>)>,
}

/// Run a full install pass.
///
/// - `mode`: whether `grip.lock` may be updated, must already match, or is read-only.
/// - `verify`: re-verify the SHA-256 of already-installed binaries against the lock file.
/// - `tag`: when `Some`, only install entries that carry this tag.
pub async fn run_install(
    mode: LockMode,
    verify: bool,
    tag: Option<&str>,
    root: Option<PathBuf>,
    ui: InstallOptions,
) -> Result<InstallResult, GripError> {
    let project_root = match root {
        Some(r) => r,
        None => {
            let cwd = std::env::current_dir()?;
            find_manifest_dir(&cwd).ok_or(GripError::ManifestNotFound)?
        }
    };

    let manifest_path = project_root.join("grip.toml");
    let lock_path = project_root.join("grip.lock");
    let bin_dir = project_root.join(".bin");

    let manifest = Manifest::load(&manifest_path)?;
    let mut lock = LockFile::load(&lock_path)?;
    let platform = Platform::current();

    if manifest.binaries.is_empty() && manifest.libraries.is_empty() {
        if !ui.quiet {
            let has_dockerfile = ["Dockerfile", "dockerfile", "Containerfile"]
                .iter()
                .any(|n| project_root.join(n).exists())
                || std::fs::read_dir(&project_root)
                    .ok()
                    .map(|entries| {
                        entries.flatten().any(|e| {
                            let fname = e.file_name();
                            let name = fname.to_string_lossy().to_ascii_lowercase();
                            name.starts_with("dockerfile") || name.ends_with(".dockerfile")
                        })
                    })
                    .unwrap_or(false);
            if has_dockerfile {
                eprintln!(
                    "hint: grip.toml is empty — run `grip init` to import packages from your Dockerfile."
                );
            } else {
                eprintln!(
                    "hint: grip.toml is empty — try `grip suggest --path src/` to discover candidates."
                );
            }
        }
        return Ok(InstallResult {
            installed: vec![],
            skipped: vec![],
            failed: vec![],
            warned: vec![],
            binary_overrides: vec![],
            extra_binary_overrides: vec![],
        });
    }

    // --require-pins: fail before touching the network if any entry floats.
    if ui.require_pins {
        let unpinned: Vec<String> = manifest
            .binaries
            .iter()
            .filter(|(_, e)| !e.is_version_pinned())
            .map(|(name, _)| name.clone())
            .collect();
        if !unpinned.is_empty() {
            return Err(crate::error::GripError::UnpinnedEntries {
                names: unpinned.join(", "),
            });
        }
    }

    // Frozen installs what grip.lock records, so only a tool missing from it is out of date.
    let stale: Vec<String> = stale_entries(&manifest, &lock, platform.os_str(), tag)
        .into_iter()
        .filter(|name| mode != LockMode::Frozen || lock.get(name).is_none())
        .collect();
    if mode != LockMode::Update && !stale.is_empty() {
        return Err(GripError::LockOutdated {
            names: stale.join(", "),
        });
    }

    let mut outcome = InstallResult {
        installed: vec![],
        skipped: vec![],
        failed: vec![],
        warned: vec![],
        binary_overrides: vec![],
        extra_binary_overrides: vec![],
    };

    // Collect required flags before processing entries.
    let required_flags: HashMap<String, bool> = manifest
        .binaries
        .iter()
        .map(|(n, e)| (n.clone(), e.meta().is_required()))
        .collect();

    // First pass: split into skipped vs to-install.
    let mut to_install: Vec<(String, _)> = Vec::new();

    for (name, entry) in &manifest.binaries {
        let meta = entry.meta();

        if !meta.matches_platform(platform.os_str()) {
            outcome.skipped.push(name.clone());
            continue;
        }

        if let Some(t) = tag {
            if !meta.has_tag(t) {
                continue;
            }
        }

        let bin_path = bin_dir.join(name);
        let is_stale = stale.contains(name);
        if let Some(lock_entry) = lock.get(name) {
            // All extras recorded in the lock must exist on disk.
            let lock_extras_ok = lock_entry
                .extra_binaries
                .iter()
                .all(|b| bin_dir.join(b).exists());
            // All extras declared in the manifest must also exist on disk.
            // This catches the case where extra_binaries was added to grip.toml
            // after the last install, so the lock entry predates the field.
            let manifest_extras_ok = entry
                .extra_binaries()
                .iter()
                .all(|b| bin_dir.join(b).exists());
            if !is_stale && bin_path.exists() && lock_extras_ok && manifest_extras_ok {
                if verify || mode != LockMode::Update {
                    if let Some(expected) = &lock_entry.sha256 {
                        let got = sha256_file(&bin_path).map_err(GripError::Io)?;
                        if &got != expected {
                            return Err(GripError::ChecksumMismatch {
                                expected: expected.clone(),
                                got,
                            });
                        }
                    }
                }
                outcome.skipped.push(name.clone());
                continue;
            }
        }

        // Install the locked version unless grip.toml moved away from it.
        let entry = match lock.get(name) {
            Some(locked) if !is_stale => entry.pin_version(&locked.version),
            _ => entry.clone(),
        };
        to_install.push((name.clone(), entry));
    }

    // Libraries: split into skipped vs to-install.
    let library_required_flags: HashMap<String, bool> = manifest
        .libraries
        .iter()
        .map(|(n, e)| (n.clone(), e.meta().is_required()))
        .collect();

    let mut libs_to_install: Vec<(String, LibraryEntry)> = Vec::new();

    for (name, entry) in &manifest.libraries {
        let meta = entry.meta();

        if !meta.matches_platform(platform.os_str()) {
            outcome.skipped.push(name.clone());
            continue;
        }

        if let Some(t) = tag {
            if !meta.has_tag(t) {
                continue;
            }
        }

        if lock.get_library(name).is_some() {
            let on_system = match entry {
                LibraryEntry::Apt(a) => is_installed_at(
                    a.version.as_deref(),
                    apt_adapter::installed_version(&a.package),
                ),
                LibraryEntry::Dnf(d) => is_installed_at(
                    d.version.as_deref(),
                    dnf_adapter::installed_version(&d.package),
                ),
            };
            if on_system {
                outcome.skipped.push(name.clone());
                continue;
            }
            // Removed from the system, or installed at another version than pinned — reinstall.
        }

        libs_to_install.push((name.clone(), entry.clone()));
    }

    if ui.dry_run {
        if !ui.quiet {
            print_planned_installs(&to_install, &libs_to_install);
        }
        return Ok(outcome);
    }

    ensure_bin_dir(&project_root)?;

    let cache: Option<Arc<crate::cache::Cache>> = match crate::cache::Cache::open() {
        None => None,
        Some(Ok(c)) => Some(Arc::new(c)),
        Some(Err(_)) => None,
    };

    let client = Client::builder()
        .user_agent("grip/0.1")
        .build()
        .map_err(GripError::Http)?;

    // Split into system PM installs (apt/dnf — must be sequential to avoid lock contention)
    // and download-based installs (github/url — safe to run concurrently).
    let mut pm_installs: Vec<(String, _)> = Vec::new();
    let mut download_installs: Vec<(String, _)> = Vec::new();
    for item in to_install {
        match &item.1 {
            crate::config::manifest::BinaryEntry::Apt(_)
            | crate::config::manifest::BinaryEntry::Dnf(_) => pm_installs.push(item),
            _ => download_installs.push(item),
        }
    }

    let total = pm_installs.len() + download_installs.len();

    // Set up multi-progress display.
    let mp = MultiProgress::new();
    let spinner_style = ProgressStyle::with_template(output::install_spinner_template(ui.colored))
        .unwrap()
        .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", " "]);

    if total > 0 && !ui.quiet {
        let noun = if total == 1 { "binary" } else { "binaries" };
        if ui.plain_progress() {
            eprintln!("Installing {total} {noun}...");
        } else {
            mp.println(format!("  Installing {total} {noun}...\n")).ok();
        }
    }

    let mut pb_map: HashMap<String, ProgressBar> = HashMap::new();

    // ── Sequential pass: system package manager binaries ───────────────────
    for (idx, (name, entry)) in pm_installs.into_iter().enumerate() {
        let pb = if ui.quiet {
            ProgressBar::hidden()
        } else {
            mp.add(ProgressBar::new_spinner())
        };
        if !ui.quiet {
            pb.set_style(spinner_style.clone());
        }
        pb.set_prefix(format!("[{}/{}]", idx + 1, total));
        pb.set_message(format!("{name}  resolving..."));
        pb.enable_steady_tick(Duration::from_millis(80));
        pb_map.insert(name.clone(), pb.clone());
        if ui.plain_progress() {
            eprintln!("[{}/{}] {name}: resolving...", idx + 1, total);
        }

        let adapter = get_adapter(&entry, cache.clone());
        let res = if !adapter.is_supported() {
            pb.finish_with_message(format!(
                "{} {name}  skipped — unsupported platform",
                output::dim(ui.colored, "-")
            ));
            Err(GripError::UnsupportedPlatform {
                adapter: adapter.name().to_string(),
            })
        } else {
            adapter
                .install(&name, &entry, &bin_dir, &client, pb, ui.colored)
                .await
        };

        handle_install_result(
            name,
            res,
            &bin_dir,
            &required_flags,
            &mut lock,
            &mut outcome,
        );
    }

    // ── Concurrent pass: download-based binaries ────────────────────────────
    let pm_count = pb_map.len(); // offset for display index
    let mut futures: FuturesUnordered<_> = FuturesUnordered::new();

    for (idx, (name, entry)) in download_installs.into_iter().enumerate() {
        let pb = if ui.quiet {
            ProgressBar::hidden()
        } else {
            mp.add(ProgressBar::new_spinner())
        };
        if !ui.quiet {
            pb.set_style(spinner_style.clone());
        }
        pb.set_prefix(format!("[{}/{}]", pm_count + idx + 1, total));
        pb.set_message(format!("{name}  resolving..."));
        pb.enable_steady_tick(Duration::from_millis(80));
        if ui.plain_progress() {
            eprintln!("[{}/{}] {name}: resolving...", pm_count + idx + 1, total);
        }

        pb_map.insert(name.clone(), pb.clone());

        let bin_dir = bin_dir.clone();
        let client = client.clone();
        let colored = ui.colored;
        let cache = cache.clone();

        futures.push(async move {
            let adapter = get_adapter(&entry, cache);
            if !adapter.is_supported() {
                pb.finish_with_message(format!(
                    "{} {name}  skipped — unsupported platform",
                    output::dim(colored, "-")
                ));
                return (
                    name.clone(),
                    Err(GripError::UnsupportedPlatform {
                        adapter: adapter.name().to_string(),
                    }),
                );
            }
            let res = adapter
                .install(&name, &entry, &bin_dir, &client, pb, colored)
                .await;
            (name, res)
        });
    }

    while let Some((name, res)) = futures.next().await {
        handle_install_result(
            name,
            res,
            &bin_dir,
            &required_flags,
            &mut lock,
            &mut outcome,
        );
    }

    let lib_total = libs_to_install.len();
    if lib_total > 0 && !ui.quiet {
        let noun = if lib_total == 1 {
            "library"
        } else {
            "libraries"
        };
        if ui.plain_progress() {
            eprintln!("Installing {lib_total} {noun}...");
        } else {
            mp.println(format!("  Installing {lib_total} {noun}...\n"))
                .ok();
        }
    }

    // Libraries are installed sequentially to avoid package manager lock contention.
    for (idx, (name, entry)) in libs_to_install.into_iter().enumerate() {
        let pb = if ui.quiet {
            indicatif::ProgressBar::hidden()
        } else {
            mp.add(indicatif::ProgressBar::new_spinner())
        };
        if !ui.quiet {
            pb.set_style(spinner_style.clone());
        }
        pb.set_prefix(format!("[{}/{}]", idx + 1, lib_total));
        pb.set_message(format!("{name}  resolving..."));
        pb.enable_steady_tick(std::time::Duration::from_millis(80));
        if ui.plain_progress() {
            eprintln!("[{}/{}] {name}: resolving...", idx + 1, lib_total);
        }

        let result = match &entry {
            LibraryEntry::Apt(a) => {
                if !platform.is_linux() {
                    Err(GripError::UnsupportedPlatform {
                        adapter: "apt".to_string(),
                    })
                } else {
                    apt_adapter::install_apt_library(&name, a, &client, pb.clone(), ui.colored)
                        .await
                }
            }
            LibraryEntry::Dnf(d) => {
                if !platform.is_linux() || !which_exists("dnf") {
                    Err(GripError::UnsupportedPlatform {
                        adapter: "dnf".to_string(),
                    })
                } else {
                    dnf_adapter::install_dnf_library(&name, d, &client, pb.clone(), ui.colored)
                        .await
                }
            }
        };

        match result {
            Ok(lock_entry) => {
                outcome.installed.push(name);
                lock.upsert_library(lock_entry);
            }
            Err(GripError::UnsupportedPlatform { .. }) => {
                outcome.skipped.push(name);
            }
            Err(e) => {
                let required = library_required_flags.get(&name).copied().unwrap_or(true);
                if required {
                    outcome.failed.push((name, e.to_string()));
                } else {
                    outcome.warned.push((name, e.to_string()));
                }
            }
        }
    }

    let should_save_lock = match mode {
        LockMode::Update => true,
        LockMode::Locked => !outcome.installed.is_empty(),
        LockMode::Frozen => false,
    };
    if should_save_lock {
        lock.save(&lock_path)?;
    }

    // Back-patch grip.toml with any auto-detected binary names and extra binaries
    // so subsequent runs don't need to re-detect.
    if !outcome.binary_overrides.is_empty() || !outcome.extra_binary_overrides.is_empty() {
        let mut manifest = Manifest::load(&manifest_path)?;
        for (entry_name, detected_binary) in &outcome.binary_overrides {
            match manifest.binaries.get_mut(entry_name) {
                Some(crate::config::manifest::BinaryEntry::Dnf(d)) if d.binary.is_none() => {
                    d.binary = Some(detected_binary.clone());
                }
                Some(crate::config::manifest::BinaryEntry::Apt(a)) if a.binary.is_none() => {
                    a.binary = Some(detected_binary.clone());
                }
                _ => {}
            }
        }
        for (entry_name, extras) in &outcome.extra_binary_overrides {
            match manifest.binaries.get_mut(entry_name) {
                Some(crate::config::manifest::BinaryEntry::Dnf(d))
                    if d.extra_binaries.is_none() =>
                {
                    d.extra_binaries = Some(extras.clone());
                }
                Some(crate::config::manifest::BinaryEntry::Apt(a))
                    if a.extra_binaries.is_none() =>
                {
                    a.extra_binaries = Some(extras.clone());
                }
                _ => {}
            }
        }
        manifest.save(&manifest_path)?;
    }

    Ok(outcome)
}

/// Process the result of a single binary install and update `outcome` and `lock` accordingly.
fn handle_install_result(
    name: String,
    res: Result<LockEntry, GripError>,
    bin_dir: &Path,
    required_flags: &HashMap<String, bool>,
    lock: &mut LockFile,
    outcome: &mut InstallResult,
) {
    let res = res.and_then(|installed| check_against_lock(lock.get(&name), installed, bin_dir));
    match res {
        Ok(lock_entry) => {
            if let Some(detected) = lock_entry.auto_binary.clone() {
                outcome.binary_overrides.push((name.clone(), detected));
            }
            if !lock_entry.auto_extra_binaries.is_empty() {
                outcome
                    .extra_binary_overrides
                    .push((name.clone(), lock_entry.auto_extra_binaries.clone()));
            }
            outcome.installed.push(name);
            lock.upsert(lock_entry);
        }
        Err(GripError::UnsupportedPlatform { .. }) => {
            outcome.skipped.push(name);
        }
        Err(e) => {
            let required = required_flags.get(&name).copied().unwrap_or(true);
            if required {
                outcome.failed.push((name, e.to_string()));
            } else {
                outcome.warned.push((name, e.to_string()));
            }
        }
    }
}

/// Fail when a fresh download of the artifact recorded in `grip.lock` hashes differently,
/// and remove what was just installed. Entries without a URL (apt/dnf) are left to the
/// package manager's own signature checks.
fn check_against_lock(
    previous: Option<&LockEntry>,
    installed: LockEntry,
    bin_dir: &Path,
) -> Result<LockEntry, GripError> {
    let Some(previous) = previous else {
        return Ok(installed);
    };
    let is_same_artifact = previous.url.is_some() && previous.url == installed.url;
    let (Some(expected), Some(got)) = (&previous.sha256, &installed.sha256) else {
        return Ok(installed);
    };
    if !is_same_artifact || expected == got {
        return Ok(installed);
    }
    for binary in std::iter::once(&installed.name).chain(&installed.extra_binaries) {
        std::fs::remove_file(bin_dir.join(binary)).ok();
    }
    Err(GripError::ChecksumMismatch {
        expected: expected.clone(),
        got: got.clone(),
    })
}

/// Names of binaries in `grip.toml` that `grip.lock` does not match: missing from the lock,
/// locked from another source, or locked at a version the manifest no longer allows.
/// Only entries for `os` (and carrying `tag`, when given) are checked. No network access.
pub fn stale_entries(
    manifest: &Manifest,
    lock: &LockFile,
    os: &str,
    tag: Option<&str>,
) -> Vec<String> {
    manifest
        .binaries
        .iter()
        .filter(|(_, entry)| entry.meta().matches_platform(os))
        .filter(|(_, entry)| tag.is_none_or(|t| entry.meta().has_tag(t)))
        .filter(|(name, entry)| match lock.get(name) {
            Some(locked) => !binary_matches_lock(entry, locked),
            None => true,
        })
        .map(|(name, _)| name.clone())
        .collect()
}

fn binary_matches_lock(entry: &BinaryEntry, locked: &LockEntry) -> bool {
    if locked.source != entry.source_label() {
        return false;
    }
    match entry {
        BinaryEntry::Apt(a) => is_pin_met(a.version.as_deref(), &locked.version),
        BinaryEntry::Dnf(d) => is_pin_met(d.version.as_deref(), &locked.version),
        BinaryEntry::Github(g) => match g.version.as_deref() {
            Some(range) if is_version_range(range) => range_matches(range, &locked.version),
            pin => is_pin_met(pin, &locked.version),
        },
        // `grip lock` records the URL as the version; `grip sync` records it in `url`.
        BinaryEntry::Url(u) => locked.url.as_deref().unwrap_or(&locked.version) == u.url,
    }
}

/// An unpinned entry accepts whatever version is locked.
fn is_pin_met(pin: Option<&str>, locked_version: &str) -> bool {
    pin.is_none_or(|pin| pin == locked_version)
}

fn range_matches(range: &str, locked_version: &str) -> bool {
    let (Ok(req), Ok(version)) = (VersionReq::parse(range), Version::parse(locked_version)) else {
        return false;
    };
    req.matches(&version)
}

fn print_planned_installs(
    binaries: &[(String, BinaryEntry)],
    libraries: &[(String, LibraryEntry)],
) {
    if binaries.is_empty() && libraries.is_empty() {
        println!("Nothing to install.");
        return;
    }
    for (name, _) in binaries {
        println!("Would install {name}");
    }
    for (name, _) in libraries {
        println!("Would install library {name}");
    }
}

pub(crate) fn which_exists(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|dir| dir.join(cmd).is_file()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn opts(require_pins: bool) -> InstallOptions {
        InstallOptions {
            quiet: true,
            colored: false,
            interactive: false,
            require_pins,
            dry_run: false,
        }
    }

    #[test]
    fn plain_progress_is_enabled_only_for_non_interactive_non_quiet_runs() {
        let mut opts = InstallOptions {
            quiet: false,
            colored: false,
            interactive: false,
            require_pins: false,
            dry_run: false,
        };
        assert!(opts.plain_progress());

        opts.interactive = true;
        assert!(!opts.plain_progress());

        opts.interactive = false;
        opts.quiet = true;
        assert!(!opts.plain_progress());
    }

    // ── require_pins guard ────────────────────────────────────────────────────

    #[tokio::test]
    async fn require_pins_passes_when_all_pinned() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[binaries]
jq = { source = "github", repo = "jqlang/jq", version = "1.7.1" }
"#;
        std::fs::write(tmp.path().join("grip.toml"), toml).unwrap();

        // jq is pinned so the guard passes; the install may succeed or fail for
        // other reasons (network) but must NOT fail with UnpinnedEntries.
        let result = run_install(
            LockMode::Update,
            false,
            None,
            Some(tmp.path().to_path_buf()),
            opts(true),
        )
        .await;
        if let Err(e) = result {
            assert!(
                !matches!(e, crate::error::GripError::UnpinnedEntries { .. }),
                "expected no UnpinnedEntries error, got: {e:?}"
            );
        }
    }

    #[tokio::test]
    async fn require_pins_fails_when_entry_has_no_version() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[binaries]
jq = { source = "github", repo = "jqlang/jq" }
"#;
        std::fs::write(tmp.path().join("grip.toml"), toml).unwrap();

        let err = run_install(
            LockMode::Update,
            false,
            None,
            Some(tmp.path().to_path_buf()),
            opts(true),
        )
        .await
        .unwrap_err();

        assert!(
            matches!(err, crate::error::GripError::UnpinnedEntries { .. }),
            "expected UnpinnedEntries, got: {err:?}"
        );
        assert!(err.to_string().contains("jq"));
    }

    #[tokio::test]
    async fn require_pins_lists_all_unpinned_names() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[binaries]
jq = { source = "github", repo = "jqlang/jq" }
rg = { source = "github", repo = "BurntSushi/ripgrep" }
fd = { source = "github", repo = "sharkdp/fd", version = "9.0.0" }
"#;
        std::fs::write(tmp.path().join("grip.toml"), toml).unwrap();

        let err = run_install(
            LockMode::Update,
            false,
            None,
            Some(tmp.path().to_path_buf()),
            opts(true),
        )
        .await
        .unwrap_err();

        let msg = err.to_string();
        // jq and rg are unpinned; fd is pinned
        assert!(msg.contains("jq"), "expected jq in: {msg}");
        assert!(msg.contains("rg"), "expected rg in: {msg}");
        assert!(!msg.contains("fd"), "fd should not be in: {msg}");
    }

    #[tokio::test]
    async fn require_pins_allows_url_entries_without_version() {
        // URL entries are always considered pinned — the URL is the pin.
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[binaries]
mytool = { source = "url", url = "https://example.com/mytool-1.0" }
"#;
        std::fs::write(tmp.path().join("grip.toml"), toml).unwrap();

        // The guard passes; the install will likely fail for other reasons but
        // must NOT fail with UnpinnedEntries.
        let result = run_install(
            LockMode::Update,
            false,
            None,
            Some(tmp.path().to_path_buf()),
            opts(true),
        )
        .await;
        if let Err(e) = result {
            assert!(
                !matches!(e, crate::error::GripError::UnpinnedEntries { .. }),
                "URL entries should never be flagged as unpinned, got: {e:?}"
            );
        }
    }

    #[tokio::test]
    async fn no_require_pins_does_not_block_unpinned_entries() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[binaries]
jq = { source = "github", repo = "jqlang/jq" }
"#;
        std::fs::write(tmp.path().join("grip.toml"), toml).unwrap();

        // Without require_pins the guard is skipped — install may fail for other
        // reasons (network offline in CI) but not with UnpinnedEntries.
        let result = run_install(
            LockMode::Update,
            false,
            None,
            Some(tmp.path().to_path_buf()),
            opts(false),
        )
        .await;
        if let Err(e) = result {
            assert!(
                !matches!(e, crate::error::GripError::UnpinnedEntries { .. }),
                "should not get UnpinnedEntries without flag, got: {e:?}"
            );
        }
    }

    // ── stale_entries ─────────────────────────────────────────────────────────

    fn manifest(toml: &str) -> Manifest {
        toml::from_str(toml).unwrap()
    }

    fn lock_with(entry: LockEntry) -> LockFile {
        LockFile {
            entries: vec![entry],
            library_entries: vec![],
        }
    }

    fn locked(name: &str, version: &str, source: &str, url: Option<&str>) -> LockEntry {
        LockEntry {
            name: name.to_string(),
            version: version.to_string(),
            source: source.to_string(),
            url: url.map(str::to_string),
            sha256: Some("aaa".to_string()),
            installed_at: chrono::Utc::now(),
            extra_binaries: vec![],
            auto_binary: None,
            auto_extra_binaries: vec![],
        }
    }

    const JQ_PINNED: &str = r#"
[binaries]
jq = { source = "github", repo = "jqlang/jq", version = "1.7.1" }
"#;

    #[test]
    fn stale_when_missing_from_lock() {
        let stale = stale_entries(&manifest(JQ_PINNED), &LockFile::default(), "linux", None);
        assert_eq!(stale, vec!["jq"]);
    }

    #[test]
    fn not_stale_when_lock_matches_pin() {
        let lock = lock_with(locked("jq", "1.7.1", "github", None));
        assert!(stale_entries(&manifest(JQ_PINNED), &lock, "linux", None).is_empty());
    }

    #[test]
    fn stale_when_pin_changed_in_manifest() {
        let lock = lock_with(locked("jq", "1.6", "github", None));
        assert_eq!(
            stale_entries(&manifest(JQ_PINNED), &lock, "linux", None),
            vec!["jq"]
        );
    }

    #[test]
    fn stale_when_source_changed() {
        let lock = lock_with(locked("jq", "1.7.1", "apt", None));
        assert_eq!(
            stale_entries(&manifest(JQ_PINNED), &lock, "linux", None),
            vec!["jq"]
        );
    }

    #[test]
    fn unpinned_entry_accepts_any_locked_version() {
        let m = manifest(
            r#"
[binaries]
jq = { source = "dnf", package = "jq" }
"#,
        );
        let lock = lock_with(locked("jq", "1.8.1-3.fc43", "dnf", None));
        assert!(stale_entries(&m, &lock, "linux", None).is_empty());
    }

    #[test]
    fn semver_range_checks_the_locked_version() {
        let m = manifest(
            r#"
[binaries]
jq = { source = "github", repo = "jqlang/jq", version = "^1.7" }
"#,
        );
        let in_range = lock_with(locked("jq", "1.7.1", "github", None));
        assert!(stale_entries(&m, &in_range, "linux", None).is_empty());
        let out_of_range = lock_with(locked("jq", "1.6.0", "github", None));
        assert_eq!(stale_entries(&m, &out_of_range, "linux", None), vec!["jq"]);
    }

    #[test]
    fn url_entry_is_stale_only_when_the_url_changed() {
        let m = manifest(
            r#"
[binaries]
tool = { source = "url", url = "https://example.com/tool-2" }
"#,
        );
        let synced = lock_with(locked(
            "tool",
            "abc",
            "url",
            Some("https://example.com/tool-2"),
        ));
        assert!(stale_entries(&m, &synced, "linux", None).is_empty());
        let lock_only = lock_with(locked("tool", "https://example.com/tool-2", "url", None));
        assert!(stale_entries(&m, &lock_only, "linux", None).is_empty());
        let old_url = lock_with(locked(
            "tool",
            "abc",
            "url",
            Some("https://example.com/tool-1"),
        ));
        assert_eq!(stale_entries(&m, &old_url, "linux", None), vec!["tool"]);
    }

    #[test]
    fn entries_for_other_platforms_or_tags_are_ignored() {
        let m = manifest(
            r#"
[binaries]
jq = { source = "github", repo = "jqlang/jq", platforms = ["darwin"] }
rg = { source = "github", repo = "BurntSushi/ripgrep", tags = ["ci"] }
"#,
        );
        let lock = LockFile::default();
        assert_eq!(stale_entries(&m, &lock, "linux", None), vec!["rg"]);
        assert!(stale_entries(&m, &lock, "linux", Some("dev")).is_empty());
    }

    // ── check_against_lock ────────────────────────────────────────────────────

    const JQ_URL: &str = "https://example.com/jq-1.7.1";

    fn installed_with_sha(sha: &str, bin_dir: &Path) -> LockEntry {
        std::fs::write(bin_dir.join("jq"), b"binary").unwrap();
        LockEntry {
            sha256: Some(sha.to_string()),
            ..locked("jq", "1.7.1", "github", Some(JQ_URL))
        }
    }

    #[test]
    fn same_artifact_with_new_hash_fails_and_is_removed() {
        let tmp = TempDir::new().unwrap();
        let previous = locked("jq", "1.7.1", "github", Some(JQ_URL));
        let installed = installed_with_sha("bbb", tmp.path());

        let err = check_against_lock(Some(&previous), installed, tmp.path()).unwrap_err();

        assert!(matches!(err, GripError::ChecksumMismatch { .. }));
        assert!(!tmp.path().join("jq").exists());
    }

    #[test]
    fn same_artifact_with_same_hash_passes() {
        let tmp = TempDir::new().unwrap();
        let previous = locked("jq", "1.7.1", "github", Some(JQ_URL));
        let installed = installed_with_sha("aaa", tmp.path());
        assert!(check_against_lock(Some(&previous), installed, tmp.path()).is_ok());
    }

    #[test]
    fn different_artifact_is_not_compared() {
        let tmp = TempDir::new().unwrap();
        let previous = locked("jq", "1.6", "github", Some("https://example.com/jq-1.6"));
        let installed = installed_with_sha("bbb", tmp.path());
        assert!(check_against_lock(Some(&previous), installed, tmp.path()).is_ok());
    }

    #[test]
    fn entries_without_url_are_not_compared() {
        let tmp = TempDir::new().unwrap();
        let previous = locked("jq", "1.7.1", "apt", None);
        let installed = LockEntry {
            sha256: Some("bbb".to_string()),
            ..locked("jq", "1.7.1", "apt", None)
        };
        assert!(check_against_lock(Some(&previous), installed, tmp.path()).is_ok());
    }

    // ── lock modes and dry run ────────────────────────────────────────────────

    // Port 9 (discard) on localhost refuses connections, so installs fail fast without network.
    const UNREACHABLE_TOOL: &str = r#"
[binaries]
tool = { source = "url", url = "http://127.0.0.1:9/tool" }
"#;

    #[tokio::test]
    async fn locked_mode_fails_before_installing_when_lock_is_stale() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("grip.toml"), UNREACHABLE_TOOL).unwrap();

        let err = run_install(
            LockMode::Locked,
            false,
            None,
            Some(tmp.path().to_path_buf()),
            opts(false),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, GripError::LockOutdated { .. }));
        assert!(!tmp.path().join(".bin").exists());
    }

    #[tokio::test]
    async fn frozen_mode_never_writes_the_lock() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("grip.toml"), UNREACHABLE_TOOL).unwrap();
        let lock_path = tmp.path().join("grip.lock");
        let lock = "[[binary]]\nname = \"tool\"\nversion = \"1.0\"\nsource = \"url\"\nurl = \"http://127.0.0.1:9/old\"\ninstalled_at = \"2026-01-01T00:00:00Z\"\n";
        std::fs::write(&lock_path, lock).unwrap();

        run_install(
            LockMode::Frozen,
            false,
            None,
            Some(tmp.path().to_path_buf()),
            opts(false),
        )
        .await
        .unwrap();

        assert_eq!(std::fs::read_to_string(&lock_path).unwrap(), lock);
    }

    #[tokio::test]
    async fn frozen_mode_fails_when_a_tool_is_missing_from_the_lock() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("grip.toml"), UNREACHABLE_TOOL).unwrap();

        let err = run_install(
            LockMode::Frozen,
            false,
            None,
            Some(tmp.path().to_path_buf()),
            opts(false),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, GripError::LockOutdated { .. }));
        assert!(!tmp.path().join("grip.lock").exists());
    }

    #[tokio::test]
    async fn dry_run_touches_nothing_on_disk() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("grip.toml"), UNREACHABLE_TOOL).unwrap();
        let ui = InstallOptions {
            dry_run: true,
            ..opts(false)
        };

        let result = run_install(
            LockMode::Update,
            false,
            None,
            Some(tmp.path().to_path_buf()),
            ui,
        )
        .await
        .unwrap();

        assert!(result.installed.is_empty() && result.failed.is_empty());
        assert!(!tmp.path().join(".bin").exists());
        assert!(!tmp.path().join("grip.lock").exists());
    }
}
