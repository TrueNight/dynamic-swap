# dynamic-swap

A small Rust daemon that adds Linux swap files when memory runs low and
returns the disk space when demand falls. It works alongside existing swap
files and partitions. It never edits `/etc/fstab`.

For example, keep 2 GiB of permanent swap and let the daemon add up to
eleven 2 GiB files during a large build. When enough RAM is available again,
the daemon retires those files one at a time.

## How it works

Every second, `dynamic-swap` reads `MemAvailable` and `SwapFree` from
`/proc/meminfo`. If their sum falls below 6 GiB, it adds one file and
checks again immediately. Each allocation must fit under the total swap
cap and leave the configured disk reserve free.

After available RAM stays above 10 GiB for ten minutes, the daemon picks
the least-used file it manages. It checks that bringing those pages back
would leave more than 6 GiB of available RAM. It runs `swapoff`, verifies
the file is absent from `/proc/swaps`, then deletes it.

A burst of memory demand can outpace the daemon. Keep enough permanent
swap for startup and sudden spikes. Other processes can consume the disk
reserve after a check.

## Build

Use a recent stable Rust toolchain with Cargo on Linux. The tests run
without root privileges and leave the host's swap configuration untouched.

```sh
git clone https://github.com/TrueNight/dynamic-swap.git
cd dynamic-swap
cargo test --locked
cargo build --release --locked
```

## Install with systemd

The service runs as root with `CAP_SYS_ADMIN`. It needs a filesystem that
supports swap files, such as ext4, under `/var/lib/dynamic-swap`. Check
that your util-linux installation provides `/usr/sbin/mkswap` with
`--file` and `--size`, plus `/usr/sbin/swapon` and `/usr/sbin/swapoff`.

**Reserve the state directory for this daemon.** On startup it adopts
active files and removes inactive ones named `chunk-01.swap` through
`chunk-99.swap` that match its ownership and permission checks. Keep this
directory visible at the same path in `/proc/swaps` across service restarts.
A private bind mount can hide the original path.

For a first install, review [the defaults](dynamic-swap.toml) before
starting the service. On a machine with 10 GiB of RAM or less, lower the
growth and shrink thresholds so the shrink condition can be reached.

```sh
sudo install -d -o root -g root -m 0700 /var/lib/dynamic-swap
sudo install -m 0755 target/release/dynamic-swap /usr/local/sbin/dynamic-swap
sudo install -m 0644 dynamic-swap.toml /etc/dynamic-swap.toml
sudo install -m 0644 dynamic-swap.service /etc/systemd/system/dynamic-swap.service
sudo systemctl daemon-reload
sudo systemctl enable --now dynamic-swap.service
```

## Configure

Edit `/etc/dynamic-swap.toml` and run `sudo systemctl restart dynamic-swap`.
All seven keys are required. The daemon rejects unknown keys.

| Key | Default | Meaning |
| --- | ---: | --- |
| `grow_below_gib` | 6 | Grow below this much available RAM plus free swap. |
| `chunk_gib` | 2 | Size of each new swap file. |
| `max_total_gib` | 24 | Limit for growth, including all active swap on the host. |
| `disk_reserve_gib` | 15 | Minimum disk space to leave free after each allocation. |
| `shrink_above_gib` | 10 | Available RAM must stay above this level to shrink. |
| `hold_seconds` | 600 | Time above the shrink threshold before the first removal. |
| `cooldown_seconds` | 60 | Minimum wait between removals. |

The shrink threshold must exceed the growth threshold. Lowering the cap
blocks new allocations above it. Existing files still follow the normal
shrink policy.

## Monitor or stop

```sh
swapon --show
systemctl status dynamic-swap
sudo journalctl -u dynamic-swap -f
```

`AtCap` means another file would exceed the swap limit. `DiskLow` means
it would leave too little disk space.

Run `sudo systemctl disable --now dynamic-swap` to stop automatic management.
Active files remain in use. To reclaim their space, check `free -h` first.
Run `sudo swapoff` with one managed file path at a time, then confirm
the path has disappeared from `swapon --show` before deleting the file.
Stop if memory runs low or `swapoff` fails.

## License

[MIT](LICENSE) © 2026 Mike Frolov <mike@frolov.dev>
