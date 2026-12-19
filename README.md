<p align="center">
  <img src="docs/grip.svg" width="96" alt="grip icon">
</p>

<h1 align="center">grip</h1>

<p align="center">
  <b>Lockfiles for CLI tools.</b><br>
  Pin the jq, kubectl, shellcheck and apt packages your repo needs, and install the same ones everywhere.
</p>

<p align="center">
  <a href="https://github.com/omnone/grip/actions/workflows/release.yml"><img src="https://github.com/omnone/grip/actions/workflows/release.yml/badge.svg" alt="Release"></a>
  <a href="https://github.com/omnone/grip/releases/latest"><img src="https://img.shields.io/github/v/release/omnone/grip" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/rust-stable-orange.svg" alt="Rust stable">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-green.svg" alt="MIT license"></a>
</p>

grip is `Cargo.lock` for the tools outside your language's package manager. Declare them in
`grip.toml`, from GitHub Releases, direct URLs, `apt` or `dnf`. grip installs them into the
project's `.bin/` and records the exact version, URL and SHA-256 of each in `grip.lock`, so
every developer, CI job and Docker build gets the same tools.

<p align="center">
  <img src="docs/demo.gif" alt="grip init, suggest, add, tree and run in a terminal">
</p>

## Quick start

```bash
mkdir -p ~/.local/bin && curl -fsSL https://github.com/omnone/grip/releases/latest/download/grip-$(uname -m)-linux -o ~/.local/bin/grip && chmod +x ~/.local/bin/grip

grip init                                  # create grip.toml, ignore .bin/
grip suggest                               # find tools your scripts and CI call but don't declare
grip add jqlang/jq koalaman/shellcheck     # install into .bin/ and lock them
git add grip.toml grip.lock                # teammates and CI then run: grip sync --locked
```

For macOS, see [Install](#install).

## How it works

```mermaid
flowchart LR
    A["grip.toml<br/>(what you need)"] --> B["grip lock<br/>(resolve versions)"]
    B --> C["grip.lock<br/>(version, URL, SHA-256)"]
    C --> D["grip sync<br/>(download, check hash)"]
    D --> E[".bin/ in your project"]
    C --> F["grip export<br/>(Dockerfile RUN lines, SBOM)"]
```

Each tool comes from one of four sources:

- **GitHub Releases and direct URLs**: grip downloads the asset for your OS and CPU into
  `.bin/`. A later download whose SHA-256 differs from `grip.lock` is refused.
- **apt and dnf**: grip installs the package system-wide and links the command into `.bin/`,
  so Dockerfile packages and `-dev` libraries live in the same file as the rest.

Run a tool with `grip run jq --version`, or put `.bin/` on your PATH with `eval "$(grip env)"`.

## How grip compares

mise, asdf and aqua already pin CLI tool versions per project. If all you need is language
runtimes and popular GitHub tools, use them. grip is for what they leave out:

|                                                      | grip | mise | asdf | aqua |
| ---------------------------------------------------- | :--: | :--: | :--: | :--: |
| Pin tool versions per project                        |  ✅  |  ✅  |  ✅  |  ✅  |
| Lockfile with download checksums                     |  ✅  |  ✅  |  ❌  |  ✅  |
| `apt` / `dnf` packages and `-dev` libraries          |  ✅  |  ❌  |  ❌  |  ❌  |
| Import from a Dockerfile, export `RUN` lines         |  ✅  |  ❌  |  ❌  |  ❌  |
| Find tools your scripts and CI use but don't declare |  ✅  |  ❌  |  ❌  |  ❌  |
| SBOM (CycloneDX, SPDX) from the lockfile             |  ✅  |  ❌  |  ❌  |  ❌  |
| Vulnerability scan against OSV                       |  ✅  |  ❌  |  ❌  |  ❌  |
| Language runtimes, shims, switch on `cd`             |  ❌  |  ✅  |  ✅  |  ✅  |
| Prebuilt for macOS                                   |  ❌  |  ✅  |  ✅  |  ✅  |

## Features

- One manifest for GitHub release binaries, direct downloads, `apt` and `dnf` packages, and system libraries
- Exact versions or semver ranges (`version = "^10"`), always locked to one resolved version
- `grip suggest` finds tools your Makefiles, scripts and CI workflows call but `grip.toml` doesn't declare
- `grip init` imports the packages a Dockerfile installs; `grip export --format dockerfile` writes `RUN` lines back
- SHA-256 checks on every GitHub and URL download, `grip lock verify` to re-hash `.bin/`, optional GPG signature checks
- CycloneDX and SPDX SBOMs and an OSV vulnerability scan, straight from `grip.lock`
- Concurrent installs and a local download cache

## Install

Prebuilt binaries are published for Linux on x86_64 and aarch64:

```bash
mkdir -p ~/.local/bin && curl -fsSL https://github.com/omnone/grip/releases/latest/download/grip-$(uname -m)-linux -o ~/.local/bin/grip && chmod +x ~/.local/bin/grip
```

Each [release](https://github.com/omnone/grip/releases) lists the binaries and their SHA-256
checksums.

<details>
<summary>macOS, or build from source</summary>

With the Rust stable toolchain ([rustup](https://rustup.rs/)):

```bash
cargo install --locked --git https://github.com/omnone/grip
```

On macOS the `github` and `url` sources work; `apt` and `dnf` are Linux-only. Windows is not
supported.

</details>

## Usage

### `grip.toml`

```toml
[binaries.jq]                 # an exact version from GitHub Releases
source  = "github"
repo    = "jqlang/jq"
version = "1.7.1"

[binaries.fd]                 # a semver range; grip.lock pins the release it resolves to
source  = "github"
repo    = "sharkdp/fd"
version = "^10"

[binaries.ripgrep]            # a package from apt (or dnf)
source  = "apt"
package = "ripgrep"
binary  = "rg"                # the command differs from the package name

[binaries.protoc]             # a direct download; grip.lock records its SHA-256
source  = "url"
url     = "https://github.com/protocolbuffers/protobuf/releases/download/v26.1/protoc-26.1-linux-x86_64.zip"
binary  = "protoc"            # the file to take out of the archive

[libraries.libssl-dev]        # a system library: installed, no command linked
source  = "apt"
package = "libssl-dev"
```

grip writes `grip.lock` itself; you never edit it by hand.

### Docker

If your `Dockerfile` has `RUN apt-get install` or `RUN dnf install` lines, `grip init` offers
to import those packages. Going the other way, `grip export --format dockerfile` prints `RUN`
lines with the exact URLs and versions from `grip.lock`, so the image needs no grip. It downloads
each file as-is, so it suits single-file binaries; archives such as `.tar.gz` are not unpacked yet:

```dockerfile
RUN curl -fsSL -o /usr/local/bin/jq \
    "https://github.com/jqlang/jq/releases/download/jq-1.7.1/jq-linux-amd64" \
    && chmod +x /usr/local/bin/jq
```

[EXAMPLES.md](docs/EXAMPLES.md#1-bootstrap-from-a-dockerfile) walks through a full Dockerfile project.

### CI

```bash
grip suggest --check                 # fail if a tool is used but not declared
grip lock --check                    # fail if grip.lock is stale (no network)
grip sync --locked --require-pins    # install; fail if the lock would change or a version floats
grip lock verify                     # re-hash every .bin/ binary against grip.lock
grip audit                           # fail on known vulnerabilities (OSV)
```

<details>
<summary>All commands</summary>

```bash
grip init                                # create grip.toml and .gitignore entry
grip suggest                             # discover tools referenced but not declared
grip add jq ripgrep shellcheck           # add apt/dnf packages and install them
grip add BurntSushi/ripgrep              # GitHub shorthand (owner/repo)
grip add jq@1.7.1 --repo jqlang/jq \
         --source github                 # pin a specific version
grip remove jq                           # remove a tool from toml, lock, and .bin/

grip sync                                # install all missing tools
grip sync --locked                       # CI: fail if grip.lock would change
grip sync --frozen                       # install exactly what is in grip.lock
grip sync --check                        # verify .bin/ matches lock; no install
grip run jq '.name' package.json         # run a tool with .bin/ on PATH
eval "$(grip env)"                       # add .bin/ to current shell session

grip tree                                # list installed tools with versions
grip lock                                # resolve versions → write grip.lock
grip lock --check                        # assert lock is up to date (CI)
grip lock --upgrade                      # re-resolve all to latest → update lock
grip lock --upgrade-package kubectl      # re-resolve one tool → update lock
grip lock --upgrade --dry-run            # preview what would change
grip lock pin                            # write installed versions into grip.toml
grip lock verify                         # re-hash .bin/ vs lock (tamper check)

grip export --format dockerfile          # Dockerfile RUN lines from grip.lock
grip export --format cyclonedx -o s.json # CycloneDX SBOM to file
grip audit                               # vulnerability scan via OSV
```

</details>

See [COMMANDS.md](docs/COMMANDS.md) for every option and the full `grip.toml` reference.

## Good to know

- **Commit `grip.toml` and `grip.lock`.** `.bin/` is gitignored; `grip sync` rebuilds it from the lock.
- **apt and dnf need root.** grip installs those packages system-wide with `sudo`. GitHub and URL tools stay inside the project and need no root.
- **Hashes cover downloads.** GitHub and URL tools are checked against the SHA-256 in `grip.lock`. For `apt` and `dnf`, grip locks the package version and leaves signature checks to the package manager.
- **`grip audit` knows what OSV knows.** OSV covers distribution packages well, but few tools that ship as GitHub release binaries.
- **Linux first.** Prebuilt binaries are Linux-only, and `apt` and `dnf` only exist there.

[SECURITY.md](docs/SECURITY.md) covers the threat model, GPG verification and a hardened CI setup.

## Development

```bash
git clone https://github.com/omnone/grip.git
cd grip
cargo build                                          # debug build in target/debug/grip
cargo test                                           # unit tests, no network
cargo fmt --check && cargo clippy --all-targets -- -D warnings
make test-integration                                # apt, dnf, github and url suites in Docker
```

<details>
<summary>Project layout and releasing</summary>

```
src/
├── main.rs          # command routing and implementations
├── cli.rs           # clap argument definitions
├── installer.rs     # concurrent installs
├── adapters/        # one file per source: github, url, apt, dnf
├── config/          # grip.toml and grip.lock types
├── suggest.rs       # finding undeclared tools
└── ...              # audit, SBOM, checksums, GPG and helpers
tests/               # integration suites and their Dockerfiles
```

[OVERVIEW.md](docs/OVERVIEW.md) explains the code in more detail.

**Releasing:**
1. Set the new `version` in `Cargo.toml`, run `cargo check` so `Cargo.lock` follows, and commit both.
2. Push to `master`, then run the **Release** workflow (`gh workflow run release.yml`).

The workflow fails if that version is already released. It then runs `cargo fmt --check`,
clippy, the tests with `--locked` and the Docker integration suites, builds x86_64 (static)
and aarch64 Linux binaries, and publishes them with a `checksums.txt` as a GitHub release.

</details>

## Contributing

Issues and pull requests are welcome. Please make sure `cargo fmt --check`, clippy and
`cargo test` pass, and add tests for new behavior. [CONTRIBUTING.md](docs/CONTRIBUTING.md)
explains how to run the integration suites and add a new source.

## License

[MIT](LICENSE). If grip is useful to you, a ⭐ on GitHub is appreciated.
