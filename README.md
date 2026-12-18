# grip

[![MIT License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust stable](https://img.shields.io/badge/rust-stable-orange.svg)](https://rustup.rs/)

**Lock your project tools like you lock your code dependencies.**

grip is a per-project dependency manager for the command-line tools and system
packages your repo needs to build, test, lint, release, or run in CI. Declare
`jq`, `kubectl`, `shellcheck`, `ripgrep`, `libssl-dev`, or any other required
tool once, then install the exact same versions everywhere.

It works across the sources projects already use — GitHub Releases, direct
download URLs, `apt`, `dnf`, and more — and records every resolved artifact in
`grip.lock` with its version, URL, and SHA-256.

Declare your tools in `grip.toml`. Run `grip sync`. Every developer, CI job,
and Docker build gets the same versions, with no setup wiki, no "latest" drift,
and no machine-specific guessing. GitHub and URL tools are also checked byte for
byte against the SHA-256 in `grip.lock`.

---

## Common commands

```sh
# ── Setup ──────────────────────────────────────────────────────────────────────
grip init                                # create grip.toml and .gitignore entry
grip suggest                             # discover tools referenced but not declared
grip add jq ripgrep shellcheck           # add apt/dnf packages and install them
grip add BurntSushi/ripgrep              # GitHub shorthand (owner/repo)
grip add jq@1.7.1 --repo jqlang/jq \
         --source github                 # pin a specific version
grip remove jq                           # remove a tool from toml, lock, and .bin/

# ── Install & run ──────────────────────────────────────────────────────────────
grip sync                                # install all missing tools
grip sync --locked                       # CI: fail if grip.lock would change
grip sync --frozen                       # install exactly what is in grip.lock
grip sync --check                        # verify .bin/ matches lock; no install
grip run jq '.name' package.json         # run a tool with .bin/ on PATH
eval "$(grip env)"                       # add .bin/ to current shell session

# ── Lock management ────────────────────────────────────────────────────────────
grip tree                                # list installed tools with versions
grip lock                                # resolve versions → write grip.lock
grip lock --check                        # assert lock is up to date (CI)
grip lock --upgrade                      # re-resolve all to latest → update lock
grip lock --upgrade-package kubectl      # re-resolve one tool → update lock
grip lock --upgrade --dry-run            # preview what would change
grip lock pin                            # write installed versions into grip.toml
grip lock verify                         # re-hash .bin/ vs lock (tamper check)

# ── Export & security ──────────────────────────────────────────────────────────
grip export --format dockerfile          # Dockerfile RUN lines from grip.lock
grip export --format cyclonedx -o s.json # CycloneDX SBOM to file
grip audit                               # CVE scan via OSV database

# ── CI (in order) ──────────────────────────────────────────────────────────────
grip suggest --check                     # fail if any tool is undeclared
grip lock --check                        # fail if lockfile is stale
grip sync --locked --require-pins        # install; fail if lock or pins would change
grip lock verify                         # detect tampering post-install
```

---

## What grip is for

Use grip when your project depends on tools that usually live outside your
language package manager:

- CLI utilities used by scripts, Makefiles, hooks, or CI workflows
- Release and infrastructure tools such as `kubectl`, `terraform`, or `protoc`
- System packages from `apt` or `dnf` that your Dockerfile currently installs
- Libraries such as `libssl-dev` or `pkg-config` that native builds need

Instead of documenting "please install these first", commit `grip.toml` and
`grip.lock`. New machines and CI runners can reproduce the toolchain with one
command.

---

## The problem

Every project depends on CLI tools but there is no standard way to manage them:

- README says "install `jq >= 1.6`" — everyone installs something slightly different
- CI pulls the *latest* release — until a breaking change breaks the build
- Dockerfiles have versions copy-pasted from a wiki that nobody updates
- A new teammate spends an afternoon installing things manually before they can run the project
- `apt` and `dnf` packages are scattered across Dockerfiles, bootstrap scripts, and CI YAML

This is a dependency problem, and it deserves a real solution.

---

## The solution

Three pieces, one workflow:

- A **manifest** (`grip.toml`) — declare which tools the project needs and where to get them
- A **lockfile** (`grip.lock`) — records the exact version, download URL, and SHA-256 of every tool
- One command (`grip sync`) — installs everything reproducibly from the lockfile

Commit both files. Every developer runs `grip sync` after pulling. CI runs
`grip sync --locked`. Dockerfiles can be generated from the lockfile. That is
the entire workflow.

---

## How grip compares

mise, asdf and aqua already pin CLI tool versions per project; if all you need is language
runtimes and popular GitHub tools, they cover it. grip is for what they leave out:

- `apt` and `dnf` packages and `-dev` libraries in the same file as GitHub and URL tools
- importing the packages an existing Dockerfile installs (`grip init`), and exporting
  `RUN` lines back from the lock (`grip export --format dockerfile`)
- finding the tools your scripts, Makefiles and CI already call (`grip suggest`)
- an SBOM and an OSV vulnerability scan straight from `grip.lock`

---

## Quickstart

```sh
# 1. Set up grip in your project (run once, from the project root)
$ grip init
Created grip.toml
Created .gitignore with .bin/

# 2. Discover tools your project already uses but hasn't declared
$ grip suggest

  Suggested additions to grip.toml

  ✦  jq                    grip add jqlang/jq  —  JSON processor
                           ↳ found in: .github/workflows/release.yml

  ✦  shellcheck            grip add koalaman/shellcheck  —  Shell script linter
                           ↳ found in: Makefile

# 3. Add a tool — grip downloads and installs it immediately
$ grip add jq@1.7.1 --repo jqlang/jq --source github
Added 'jq' to [binaries] in grip.toml

  1 installed  (1.2s)

# 4. See what is installed
$ grip tree

  Installed binaries (from grip.lock)

  NAME               VERSION        SOURCE     INSTALLED AT
  ------------------------------------------------------------------
  jq                 1.7.1          github     2026-03-14 09:41

# 5. Commit the manifest and lockfile so everyone gets the same thing
$ git add grip.toml grip.lock
$ git commit -m "add dev tools"
```

Generate Dockerfile instructions from the lockfile — no grip required in the image:

```sh
$ grip export --format dockerfile
```

```dockerfile
RUN curl -fsSL -o /usr/local/bin/jq \
    "https://github.com/jqlang/jq/releases/download/jq-1.7.1/jq-linux-amd64" \
    && chmod +x /usr/local/bin/jq
```

Paste the output into your `Dockerfile`. The URL and version come straight from `grip.lock`, so they stay in sync as you update tools.

**On a teammate's machine** — after `git pull`, a single command installs everything:

```sh
$ grip sync --locked
  1 installed  (1.1s)
```

`--locked` stops before installing anything if `grip.lock` is out of date with `grip.toml`,
and every GitHub or URL download must match the SHA-256 in `grip.lock`. No silent version
drift in CI.

---

## Integrating grip into a Dockerfile project

If your project already has a `Dockerfile` with `RUN apt-get install` or `RUN dnf install` lines,
`grip init` can import those packages automatically:

```sh
# 1. Run grip init in the project root — auto-detects Dockerfile
$ grip init

Created grip.toml
Added .bin/ to .gitignore

Found Dockerfile — 14 apt packages.
Verifying against curated tools and host package manager…

  Verified — will import (11):
    binary   jq            1.6-2.1          via apt  (curated)
    binary   ripgrep                        via apt  (curated)  → cmd `rg`
    library  libssl-dev    1.1.1n-0+deb11u5 via apt
    library  pkg-config                     via apt  (curated)
    library  build-essential                via apt  (curated)
    ...

  Skipped (not verified) — review manually (3):
    some-internal-tool   not found in curated list or host package manager

  Import the 11 verified entries into grip.toml? [Y/n]
```

```sh
# 2. Install inside the same Docker base image; this writes grip.lock
$ docker run --rm -v "$PWD":/work -w /work debian:bookworm \
    sh -c 'apt-get update && apt-get install -y curl ca-certificates && \
           curl -fsSL https://github.com/omnone/grip/releases/latest/download/grip-x86_64-linux \
                -o /usr/local/bin/grip && chmod +x /usr/local/bin/grip && \
           grip sync'

# 3. Replace the apt-get install block in your Dockerfile
$ grip export --format dockerfile

# 4. Commit
$ git add grip.toml grip.lock Dockerfile
```

After this, every developer and CI run gets the same packages via `grip sync`.

See [EXAMPLES.md](docs/EXAMPLES.md) for the full walkthrough including multi-Dockerfile projects,
`grip init --offline`, and the CI setup.

---

## Day-to-day workflow

### Run a tool without changing your shell PATH

Use `grip run` for one-off invocations. Pass `--` to avoid ambiguity between grip flags
and tool flags:

```sh
$ grip run jq --version
jq-1.7.1
$ grip run -- fd --hidden .
```

### Add your project's `.bin/` to PATH for the current shell session

```sh
$ eval "$(grip env)"
$ jq --version
jq-1.7.1
```

### Check that what is installed matches the lockfile

`grip sync --check` verifies installed binaries against the lockfile and reports consistency
issues — orphaned lock entries, unpinned versions, and missing SHA-256 hashes — without
installing or modifying anything.

```sh
$ grip sync --check

  Checking installed binaries…

  ✓  jq

  All 1 checks passed
```

If any consistency issues are found, they appear in a separate section and the command
exits non-zero:

```sh
$ grip sync --check

  Checking installed binaries…

  ✓  jq

  Consistency issues

  ⚠  binary 'kubectl' (github) has no version pin — run `grip lock pin` to fix

  1 check passed, 1 consistency issue
```

### Pin unpinned tools to their installed versions

```sh
$ grip lock pin              # write exact versions from grip.lock into grip.toml
$ grip lock pin --dry-run    # preview what would be pinned without modifying grip.toml
```

Entries not yet in `grip.lock` are skipped with a warning — run `grip sync` first, then
re-run `grip lock pin`.

### See what has newer versions available

```sh
$ grip lock --upgrade --dry-run

  BINARY    INSTALLED   LATEST    STATUS
  ───────────────────────────────────────
  jq        1.7.1       1.7.1     up to date
  kubectl   1.30.2      1.31.0    outdated
  terraform 1.6.6       1.8.1     outdated
```

Run `grip lock --upgrade-package kubectl` then `grip sync` to upgrade a single tool, or
`grip lock --upgrade` then `grip sync` to upgrade everything.

### Remove a tool

```sh
$ grip remove jq
  ✓  removed .bin/jq
  ✓  removed 'jq' from [binaries] in grip.toml
```

---

## Example `grip.toml`

```toml
# Pin an exact version from GitHub Releases
[binaries.jq]
source  = "github"
repo    = "jqlang/jq"
version = "1.7.1"

# Use a semver range — grip resolves to the highest matching release
# and pins the resolved version in grip.lock
[binaries.fd]
source  = "github"
repo    = "sharkdp/fd"
version = "^10"

# Install from the system package manager (apt or dnf)
[binaries.ripgrep]
source  = "apt"
package = "ripgrep"
binary  = "rg"        # the on-PATH command differs from the package name

# Install from a direct URL (SHA-256 is recorded in grip.lock)
[binaries.protoc]
source  = "url"
url     = "https://github.com/protocolbuffers/protobuf/releases/download/v26.1/protoc-26.1-linux-x86_64.zip"
binary  = "protoc"    # file name to pick out of the archive

# Declare a system library (no binary symlink, just ensures the package is present)
[libraries.libssl-dev]
source  = "apt"
package = "libssl-dev"
```

You never edit `grip.lock` by hand — grip maintains it automatically.

---

## CI

### Recommended setup

```sh
grip suggest --check                        # fail if any tool is used but not declared
grip lock --check                           # fail if grip.lock is not up-to-date
grip sync --locked --require-pins           # install; fail if lock would change or any version floats
grip lock verify                            # re-hash every .bin/ binary; catch tampering
```

`grip suggest --check` fails the job if any tool referenced in scripts or CI YAML is not
declared in `grip.toml`. `grip lock --check` asserts, without network access, that every
tool in `grip.toml` is locked at a version its pin allows. `grip sync --locked` runs the
same check before installing, and fails any download whose SHA-256 differs from
`grip.lock`. `grip lock verify` re-hashes every binary in `.bin/`
against the recorded SHA-256 without re-downloading, catching tampering between sync and
execution.

For generating lock-accurate Dockerfile instructions, see [Quickstart](#quickstart).

---

## Features

- **Reproducible installs** — `grip.lock` records the exact version of every tool, plus the download URL and SHA-256 for GitHub and URL tools. A re-download that hashes differently is refused.
- **Project-local where possible** — GitHub and URL tools land in `.bin/` at the project root and nothing else is touched. `apt` and `dnf` packages are installed system-wide (with `sudo`) and linked into `.bin/`.
- **Mixed sources** — four source types are currently supported: `github`, `url`, `apt`, and `dnf`, all declared in a single `grip.toml`.
- **Fast installs** — a local download cache avoids re-fetching; multiple tools install concurrently.
- **Semver ranges** — `version = "^1.30"` resolves to the highest matching release and locks the result.
- **Supply chain protection** — optional GPG verification, tamper detection, and floating-version enforcement. See [SECURITY.md](docs/SECURITY.md).

### SBOM generation

`grip export` can emit a Software Bill of Materials directly from `grip.lock` — no network
access needed:

```sh
$ grip export --format cyclonedx > sbom.json
$ grip export --format spdx > sbom.spdx.json
$ grip export --format cyclonedx -o sbom.json   # write to file
```

CycloneDX 1.5 and SPDX 2.3 are both supported.

### Vulnerability scanning

`grip audit` cross-references every installed tool against the [OSV database](https://osv.dev/) and exits non-zero on findings:

```sh
$ grip audit
  · Querying OSV for 3 installed tools…

  ✗ 1 vulnerability finding found

  ✗  terraform  1.6.6
     GHSA-xxxx-xxxx-xxxx  CVE-2024-xxxxx  <advisory summary>

  Run `grip lock --upgrade-package <name>` to upgrade a vulnerable tool.
```

It exits `1` when anything is found; pass `--no-fail` to only report.

Add `grip audit` to CI to block deploys when new CVEs are published against your declared
tools. Run `grip lock --upgrade-package terraform` then `grip sync` to upgrade a vulnerable
tool.

---

## Installation

Prebuilt binaries are published for Linux on x86_64 and aarch64. On macOS, build from
source; the `apt` and `dnf` sources are Linux-only there. Windows is not supported.

```sh
curl -fsSL https://github.com/omnone/grip/releases/latest/download/grip-$(uname -m)-linux -o ~/.local/bin/grip && chmod +x ~/.local/bin/grip
```

Or build from source with the Rust stable toolchain. Install Rust if you don't have it:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Clone and install:

```sh
git clone https://github.com/omnone/grip.git
cd grip
cargo install --path .    # installs grip into ~/.cargo/bin (already on your PATH)
```

Or build a release binary and place it wherever you like:

```sh
cargo build --release
sudo cp target/release/grip /usr/local/bin/grip
```

Verify:

```sh
grip --version
```

---

## Security

grip supports layered supply chain protections:

- **GPG signature verification** — add `gpg_fingerprint` to any `github` or `url` entry to verify the release asset signature before installing.
- **Lock hash check** — a re-download of a GitHub or URL tool must match the SHA-256 in `grip.lock`, or the install fails and the binary is removed.
- **Post-install tamper detection** — `grip lock verify` re-hashes every `.bin/` binary against `grip.lock` without re-downloading anything.
- **Version pin enforcement** — `grip sync --require-pins` fails before touching the network if any entry floats to "latest".
- **Health checks** — `grip sync --check` detects orphaned lock entries, missing SHA-256 hashes, and unpinned entries in addition to verifying installed binaries.

See [SECURITY.md](docs/SECURITY.md) for the full guide.

---

## CLI reference

For the full command reference — all flags, source types, shell integration, and CI guidance — see [COMMANDS.md](docs/COMMANDS.md).

---

## Recipes

For copy-pasteable examples covering Dockerfile import, GitHub releases, apt/dnf, pinning, and CI setup see [EXAMPLES.md](docs/EXAMPLES.md).

---

## Contributing

See [CONTRIBUTING.md](docs/CONTRIBUTING.md) for how to build, run the test suites, and add new adapters.

---

## License

[MIT](LICENSE)
