# zspace — where did my ZFS space go?

`zspace` shows how the space of ZFS pools is used and lets you act on it, from the command line, a terminal UI, or a desktop GUI, locally or on remote hosts over ssh.

For every dataset, `used` is split into:

| colour | part | meaning |
|---|---|---|
| blue | **data** | live data of the dataset (`usedbydataset`) |
| amber | **snap unique** | blocks held by exactly one snapshot; deleting that snapshot frees them |
| red | **snap shared** | blocks held by several snapshots; freed only when *all* of them are gone (`usedbysnapshots − Σ snapshot used`) |
| grey | **children** | space used by descendant datasets |
| purple | **refreserv** | unused part of a `refreservation` |

Mark any set of snapshots to get the exact space that destroying them together would free (a `zfs destroy -nvp` dry run).

`zspace why` lists what else takes or pins space, warnings first, then largest first:

- **Reservations:** the unused part of a `refreservation` (typically a non-sparse volume) and of a `reservation`.
- **Snapshots that cannot be destroyed:** those with holds (with their tags) and those that clones depend on. `zfs destroy -n` does not report these, so zspace checks them in every destroy preview and refuses before zfs does.
- **Snapshot space:** per dataset, and summed per naming scheme (`autosnap_#-#-#_daily`) across datasets.
- **Pool level:** a checkpoint that keeps deleted data, space still being freed in the background, leaked space, deduplication (also when it is on without finding duplicates, or its table has reached `dedup_table_quota`), block cloning, and the gap between raw pool size and what datasets can use.
- **Settings that cost space:** `copies` above 1, and compression turned off.
- **Limits:** pools at 80% or more, and quotas used to 90% or more.

`zspace ratios` shows compression and deduplication, each where ZFS keeps it:

| | per dataset | whole pool only |
|---|---|---|
| **compression** | setting `compression`; `compressratio` (with snapshots and descendants) and `refcompressratio` (current data alone); about how much it saves | – (see the pool's root dataset) |
| **deduplication** | setting `dedup` | `dedupratio`; table size and `dedup_table_quota` (OpenZFS 2.3+) |
| **block cloning** (`cp --reflink`) | – | space saved and stored (OpenZFS 2.2+) |

The settings only affect newly written data, so a ratio can differ from what the current setting would achieve. The same values are in the details of the TUI and GUI, and `zspace pools` shows the pool-wide ones.

Clones are marked in `zspace tree`, and `zspace snaps` shows what blocks each snapshot.

## Usage

```sh
zspace pools                          # pools: size, allocation, fragmentation, dedup ratio, health
zspace ratios [DATASET] [-d 1]        # compression, dedup and copies: settings and what they achieve
zspace tree rpool -d 2 --sort snap    # dataset tree with breakdown bars
zspace snaps tank/home --sort used    # snapshots: unique, written, referenced
zspace reclaim tank/home@a%c          # bytes freed by destroying a..c (or tank/home@a,b)
zspace why [DATASET]                  # everything that takes or pins space without being plain data
zspace users tank/home [--groups]     # space per user, group or project (usually needs --sudo)
zspace tui                            # interactive ncdu-style terminal UI
zspace gui [DATASET]                  # desktop GUI with treemap and snapshot timeline

zspace -H root@nas -H backup tree     # several remote hosts (system ssh, BatchMode)
zspace --json tree tank               # machine-readable output; -p for exact bytes
```

Changes, each previewed first (dry run plus the exact `zfs` command), then confirmed:

```sh
zspace snap create tank/home@before-upgrade [-r]
zspace snap destroy tank/home@old1,old2      # or tank/home@first%last
zspace set tank/home quota=200G refreservation=none
zspace destroy tank/scratch [-r]             # you have to type the dataset name to confirm
```

`-n/--dry-run` only shows the preview, and `-y/--yes` skips the prompt (a recursive dataset destroy also needs `--force`). `--sudo` runs changes through `sudo -n` (locally or on the remote host). Reading needs no privileges. Every applied change is appended to `~/.local/state/zspace/audit.log`. Pool-level operations (`zpool destroy`, rollback) are deliberately out of scope.

### Terminal UI keys

`↵/→` open, `←` up, `s` snapshots, `w` where did the space go, `space` mark, `a`/`x` mark all/none, `d` destroy marked, `c` create snapshot, `p` set quota/reservation, `D` destroy dataset, `o` sort, `R` reload, `Tab` next host, `?` help, `q` quit.

## Install

From the `zfs-space` APT repository of [deb-repos](https://github.com/linuxrrze/deb-repos) (amd64, arm64):

```sh
sudo install -d -m 0755 /etc/apt/keyrings
sudo curl -fsSLo /etc/apt/keyrings/deb-repos.asc https://linuxrrze.github.io/deb-repos/deb-repos.asc
sudo tee /etc/apt/sources.list.d/zfs-space.sources <<EOF
Types: deb
URIs: mirror+https://linuxrrze.github.io/deb-repos/zfs-space/mirrors.txt
Suites: stable
Components: main
Architectures: $(dpkg --print-architecture)
Signed-By: /etc/apt/keyrings/deb-repos.asc
EOF
sudo apt update
sudo apt install zspace       # CLI + terminal UI (servers)
sudo apt install zspace-gui   # CLI + terminal UI + desktop GUI (instead of zspace)
```

Or download a `.deb` from the [releases](https://github.com/linuxrrze/zfs-space/releases) and install it with `sudo apt install ./<file>.deb`.

From source (current stable Rust):

```sh
cargo install --path crates/zspace                  # CLI + TUI
cargo install --path crates/zspace --features gui   # + GUI
```

## Layout

| crate | content |
|---|---|
| `crates/zspace-core` | executors (local, ssh, mock), `zfs`/`zpool` parsers (JSON for OpenZFS ≥ 2.3, `-Hp` TSV for older), dataset tree, space analysis, change operations, audit log |
| `crates/zspace-tui` | ratatui terminal UI |
| `crates/zspace-gui` | eframe/egui desktop GUI |
| `crates/zspace` | the `zspace` binary (clap CLI); features `tui` (default) and `gui` |

## Remote hosts

zspace runs the system `ssh`, so your `~/.ssh/config`, keys, agent and known hosts apply. It has to log in without asking for anything: check with `ssh <host> true`.

- If the login takes longer than 60 seconds (20 for the network connection), zspace gives up and says why, for example because a key agent waits for a PIN or a shared connection (`ControlMaster`) is stuck.
- Once logged in, a `zfs` or `zpool` command may take as long as it needs, which can be minutes on a busy host with many snapshots. Only a connection that has been dead for two minutes is dropped.
- The TUI and GUI open at once and read all hosts in parallel, showing how long each has been loading. Connecting (GUI) and previews can be cancelled; a change that is being applied can continue in the background.
- If the connection is lost while a change is running, the error says that you need to check whether it was carried out.

## Compatibility with ZFS versions

zspace only runs the `zfs` and `zpool` commands and adapts to what it finds on each host:

- OpenZFS 2.3 and newer are read through JSON output; older versions, and hosts where JSON turns out not to work, through tab-separated `-Hp` output.
- A property an older `zfs` does not know is left out and shown as 0. If it is one zspace cannot work without (such as `used`), it stops with an "incompatible zfs" error.
- Pool properties that came with OpenZFS 2.2 or 2.3 (block cloning, deduplication table) are only requested from hosts that have them, and left out elsewhere.
- Whenever it falls back, or the tools and the kernel module report different versions, it prints a warning (CLI: on stderr; TUI and GUI: in the status line).
- Output it cannot interpret is an error naming the dataset, property, value and ZFS version. It is never silently shown as 0.
- A missing `zfs`, an unreachable ssh host and a `sudo` that asks for a password each get their own message.

Tested against real output of OpenZFS 2.4 only (and that before clones, holds and the pool-level properties were read); the behaviour with other versions is covered by simulated output in the unit tests.

## Development

```sh
cargo test --workspace --all-features
cargo clippy --workspace --all-features --all-targets -- -D warnings
cargo fmt --check
```

The parsers are tested against real `zfs list` output captured from a host and a synthetic pool with snapshots and a zvol (`crates/zspace-core/tests/fixtures`).

One test is ignored by default because it needs OpenZFS and root (or passwordless sudo). It creates a 512 MiB file-backed pool `zspace-e2e-<pid>` in the temp directory, takes and destroys snapshots through zspace, compares each predicted reclaim with the real drop in `usedbysnapshots`, and destroys the pool again:

```sh
cargo test -p zspace-core --test e2e_reclaim -- --ignored --nocapture
```

## Releases

Pushing a tag `vX.Y.Z` (matching the workspace version) runs `.github/workflows/release.yml`, which

1. builds `zspace` and `zspace-gui` .debs for amd64 and arm64 on Ubuntu 22.04 (glibc 2.35, so they also install on Debian 12 and newer Ubuntu releases),
2. attaches them to a GitHub release.

The APT repository is not part of this project: [deb-repos](https://github.com/linuxrrze/deb-repos) indexes and signs new releases. The release workflow starts it with the secret `DEB_REPOS_TOKEN` (a fine-grained token for `linuxrrze/deb-repos` with only *Actions: read and write*); without it, deb-repos finds the release itself within about 3 hours. It ignores drafts and prereleases, and expects the .debs to be named `<package>_<version>_<arch>.deb`, as `cargo deb` does.

## License

GPL-3.0-or-later: GNU General Public License, version 3 or (at your option) any later version. See [LICENSE](LICENSE).
