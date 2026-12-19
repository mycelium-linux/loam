# Install loam

## Shell installer

The release workflow publishes `loam-installer.sh` beside the archives:

```sh
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/mycelium-linux/loam/releases/latest/download/loam-installer.sh | sh
```

It installs into `~/.local` by default:

```text
~/.local/bin/loam
~/.local/bin/loamd
~/.local/bin/loam-mcp
~/.local/bin/loam-ble-host
~/.local/share/loam/wit/
~/.local/share/man/man1/loam.1
~/.local/share/man/man1/loamd.1
```

Use a different prefix or pin a release:

```sh
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/mycelium-linux/loam/releases/latest/download/loam-installer.sh \
  | sh -s -- --prefix "$HOME/.loam"
```

```sh
LOAM_VERSION=v0.1.0 sh scripts/install.sh --prefix "$HOME/.loam"
```

The installer verifies the published SHA-256 unless `--no-verify` is passed.

## Release tarball

Download the archive for your platform from the latest GitHub release, verify
its checksum, and place the binaries on `PATH`:

```sh
tag=v0.1.0
target=aarch64-apple-darwin   # or x86_64-apple-darwin, x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu
curl -fLO "https://github.com/mycelium-linux/loam/releases/download/${tag}/loam-${tag}-${target}.tar.gz"
curl -fLO "https://github.com/mycelium-linux/loam/releases/download/${tag}/loam-${tag}-${target}.tar.gz.sha256"
shasum -a 256 -c "loam-${tag}-${target}.tar.gz.sha256"
tar -xzf "loam-${tag}-${target}.tar.gz"
sudo install -m 755 "loam-${tag}-${target}/bin/"* /usr/local/bin/
sudo cp -R "loam-${tag}-${target}/share/loam/wit" /usr/local/share/loam/
sudo install -m 644 "loam-${tag}-${target}/share/man/man1/"* /usr/local/share/man/man1/
loam doctor
```

The archive contains:

```text
bin/loam
bin/loamd
bin/loam-mcp
bin/loam-ble-host
share/loam/wit/
share/man/man1/loam.1
share/man/man1/loamd.1
LICENSE-APACHE
LICENSE-MIT
README.md
```

## Homebrew

The tap is not published yet. Until it is, use the shell installer or a
release tarball.

## From source

```sh
cargo build --release -p loam --features surface -p loam-ble-host
mkdir -p "$HOME/.local/bin" "$HOME/.local/share/man/man1"
install -m 755 target/release/loam target/release/loamd \
  target/release/loam-mcp target/release/loam-ble-host "$HOME/.local/bin/"
install -m 644 docs/man/loam.1 docs/man/loamd.1 "$HOME/.local/share/man/man1/"
loam doctor
```

The `loam` binary requires the `surface` feature; `loamd` requires the `wasi`
feature, which is on by default.

## Check

```sh
loam doctor
loamd --help
man loam
man loamd
```

`loam doctor` reports the runtime version and the capabilities linked into this
build.

## Tested Soil + Loam editable preview (Linux x86-64 glibc)

Pinned test candidate: Loam `v0.1.0-soil-smyx.5`, Soil
`a820066d8c386f4e105a439861c2182ef0f33838`, runtime component
`01a9b8b143f685e8babe5258ac56e6a5adb1b794`. Apple Silicon and Linux ARM64 are
unverified until the release workflow publishes and tests those assets.

The installer at `https://soil-lang.org/install.sh` installs Loam plus the
Soil sources and Tend tools into an isolated kit. `tend run` starts one source
live image under `loamd`, and `tend repl` attaches to the same image. No
account, network service, or credentials are required.

```sh
curl -fsSLo install.sh https://soil-lang.org/install.sh
less install.sh
sh install.sh
KIT="$HOME/.local/share/soil-kit/01a9b8b143f685e8babe5258ac56e6a5adb1b794-v0.1.0-soil-smyx.5"
export PATH="$KIT/bin:$PATH"
loam doctor
cd "$(mktemp -d)"
tend init spore hello
cd hello
tend run --port 8799
# open http://127.0.0.1:8799/?image=preview
```

Click `+`, edit the source definition to change the title, and press Apply
source. Counter state and the preview URL stay unchanged; reload reads the
same state and edited source back. In another terminal, attach to the same
image:

```sh
printf '%s\n' '(tend-preview/status)' '(tend-preview/action "inc")' | tend repl
```

One repeatable smoke command (installed in KIT) runs the full flow without
Python:

```sh
tend-smoke
```

### Explicit workspace grant

`loam run --workspace DIR` preopens exactly `DIR` at guest `.` read/write for
that command invocation. It does not preopen home, `/tmp`, or any parent, and
the flag is explicit in the run request. Tend uses this grant for project
scaffolding, preparation, and the source image runtime; no ambient host
filesystem is linked.

The preview shell is a static surface whose source manifest declares the
`loam:image` grant. Only such a surface may call the local
`/api/image/eval` and `/api/image/status` bridge. The preview image manifest
(`.tend/image/spore.soil`) declares a native surface entry and the
`loam:image` grant; it receives no Records, network, credentials, or Unibus
authority.

### Troubleshooting

If the preview does not start, inspect `.tend/run/loamd.log` and
`.tend/run/image.json`, and run `loamd image list --socket
.tend/run/loamd.sock`. If the port is busy, pass another `--port`. A failed
install leaves the printed directory for inspection; move only that versioned
directory aside before retrying. To uninstall, remove the KIT PATH entry and
move only that KIT directory to the trash. Ctrl-C or `tend-smoke` stops the
isolated `loamd` it started.

### Agent onboarding prompt

Install released Soil + Loam from https://soil-lang.org/install.sh into an
isolated HOME/prefix with no preexisting Soil in PATH. Add the printed KIT/bin
to PATH and run `loam doctor`. From an empty directory run `tend init spore
hello`, `cd hello`, start `tend run --port 8799`, and verify
`http://127.0.0.1:8799/?image=preview`: readback state 0/title, click + to
reach state 1, edit the source title and Apply while state stays 1 and URL
stays unchanged, reload to verify readback, then pipe `(tend-preview/action
"inc")` and `(tend-preview/status)` through `tend repl` and verify state 2 on
the same image. Finish with `tend-smoke`. Use Soil for compiler/Tend/UI/REPL
and native Loam capabilities only; do not add Python. Grant only the project
workspace via `--workspace`; do not change production services or use external
credentials.

See [package-providers.md](package-providers.md) and the proposed
[soil-packages WIT](soil-packages-proposal.md).
