mod policy;

use policy::{Action, GIB, Policy, SLOTS, Snapshot, Timers};
use rustix::fs::{FlockOperation, OFlags, flock, fstatvfs};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const DIR: &str = "/var/lib/dynamic-swap";

fn path(id: u8) -> String {
    format!("{DIR}/chunk-{id:02}.swap")
}

fn slot(name: &str) -> Option<u8> {
    let number = name.rsplit_once("/chunk-")?.1.strip_suffix(".swap")?;
    let id = number.parse::<u8>().ok()?;
    (id > 0 && id <= SLOTS && name == path(id)).then_some(id)
}

fn lock_directory() -> Result<File> {
    let dir = File::options()
        .read(true)
        .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
        .open(DIR)?;
    let m = dir.metadata()?;
    if m.uid() != 0 || m.mode() & 0o7777 != 0o700 {
        return Err(format!("{DIR} must be owned by root with mode 0700").into());
    }
    flock(&dir, FlockOperation::NonBlockingLockExclusive)?;
    Ok(dir)
}

fn check_file(name: &str) -> Result<u64> {
    let m = fs::symlink_metadata(name)?;
    if !m.is_file() || m.uid() != 0 || m.nlink() != 1 || m.mode() & 0o7777 != 0o600 {
        return Err(format!("refusing unsafe file {name}").into());
    }
    Ok(m.len())
}

fn bytes(kib: &str) -> Result<u64> {
    kib.parse::<u64>()?
        .checked_mul(1024)
        .ok_or("counter overflow".into())
}

fn meminfo(text: &str, key: &str) -> Result<u64> {
    let value = text
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|v| v.trim().strip_suffix(" kB"))
        .ok_or_else(|| format!("invalid /proc/meminfo entry {key}"))?;
    bytes(value)
}

fn parse_swaps(text: &str) -> Result<BTreeMap<u8, u64>> {
    let mut rows = text.lines();
    let header = rows.next().ok_or("empty /proc/swaps")?;
    if !header
        .split_whitespace()
        .eq(["Filename", "Type", "Size", "Used", "Priority"])
    {
        return Err("unexpected /proc/swaps header".into());
    }
    let mut active = BTreeMap::new();
    for row in rows {
        let fields: Vec<_> = row.split_whitespace().collect();
        let [name, kind, _, used, _] = fields.as_slice() else {
            return Err("unexpected /proc/swaps row".into());
        };
        if let Some(id) = slot(name)
            && (*kind != "file" || active.insert(id, bytes(used)?).is_some())
        {
            return Err(format!("invalid active swap {name}").into());
        }
    }
    Ok(active)
}

fn active() -> Result<BTreeMap<u8, u64>> {
    parse_swaps(&fs::read_to_string("/proc/swaps")?)
}

fn snapshot(dir: &File) -> Result<Snapshot> {
    let text = fs::read_to_string("/proc/meminfo")?;
    let disk = fstatvfs(dir)?;
    let mut used = active()?;
    used.retain(|id, _| check_file(&path(*id)).is_ok());
    Ok(Snapshot {
        available: meminfo(&text, "MemAvailable:")?,
        swap_free: meminfo(&text, "SwapFree:")?,
        swap_total: meminfo(&text, "SwapTotal:")?,
        disk_free: disk.f_bavail.saturating_mul(disk.f_frsize),
        used,
    })
}

fn remove_inactive(id: u8) -> Result<()> {
    let name = path(id);
    check_file(&name)?;
    if active()?.contains_key(&id) {
        return Err(format!("{name} still active").into());
    }
    fs::remove_file(&name)?;
    eprintln!("removed {name}");
    Ok(())
}

// Run on startup and after failed operations. A failed child may have changed kernel state.
fn reconcile() -> Result<()> {
    let used = active()?;
    for entry in fs::read_dir(DIR)? {
        let name = entry?.path();
        let Some(id) = name.to_str().and_then(slot) else {
            continue;
        };
        if let Err(err) = check_file(&path(id)) {
            eprintln!("{err}");
        } else if used.contains_key(&id) {
            eprintln!("adopted {}", path(id));
        } else if let Err(err) = remove_inactive(id) {
            eprintln!("cannot clean {}: {err}", path(id));
        }
    }
    Ok(())
}

fn run(tool: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(tool).args(args).status()?;
    if !status.success() {
        return Err(format!("{tool} {args:?} failed with {status}").into());
    }
    Ok(())
}

fn grow(s: &Snapshot, size: u64) -> Result<()> {
    // Only a missing directory entry is safe. A dangling symlink also fails Path::exists().
    let id = (1..=SLOTS)
        .find(|id| {
            !s.used.contains_key(id)
                && fs::symlink_metadata(path(*id)).is_err_and(|e| e.kind() == ErrorKind::NotFound)
        })
        .ok_or("no available swap slots")?;
    let name = path(id);
    let priority = 100 - id;
    run(
        "/usr/sbin/mkswap",
        &["--file", "--size", &size.to_string(), &name],
    )?;
    if check_file(&name)? != size {
        return Err(format!("unexpected size for {name}").into());
    }
    run(
        "/usr/sbin/swapon",
        &["--priority", &priority.to_string(), &name],
    )?;
    if !active()?.contains_key(&id) {
        return Err(format!("{name} not active after swapon").into());
    }
    eprintln!("enabled {name} size={size} priority={priority}");
    Ok(())
}

fn apply(action: Action, s: &Snapshot, p: &Policy) -> Result<()> {
    match action {
        Action::Grow => grow(s, p.chunk_gib * GIB),
        Action::Shrink(id) => {
            let name = path(id);
            check_file(&name)?;
            run("/usr/sbin/swapoff", &[&name])?;
            remove_inactive(id)
        }
        _ => Ok(()),
    }
}

fn main() -> Result<()> {
    let policy = Policy::parse(&fs::read_to_string("/etc/dynamic-swap.toml")?)?;
    let dir = lock_directory()?;
    let start = Instant::now();
    let mut timers = Timers::default();
    let mut previous = None;
    let mut recover = true;
    let mut grow_after = Duration::ZERO;
    loop {
        let result = (|| -> Result<Action> {
            if recover {
                reconcile()?;
            }
            let s = snapshot(&dir)?;
            let action = timers.decide(&policy, &s, start.elapsed());
            if action == Action::Grow && start.elapsed() < grow_after {
                return Ok(Action::Wait);
            }
            if previous != Some(action) {
                eprintln!(
                    "{action:?} available={} swap_free={} swap_total={} disk_free={}",
                    s.available, s.swap_free, s.swap_total, s.disk_free
                );
            }
            let result = apply(action, &s, &policy);
            match action {
                Action::Shrink(_) => timers.shrink_finished(&policy, start.elapsed()),
                Action::Grow if result.is_err() => {
                    grow_after = start.elapsed() + Duration::from_secs(10)
                }
                _ => {}
            }
            result?;
            Ok(action)
        })();
        recover = result.is_err();
        previous = result.as_ref().ok().copied();
        match result {
            Ok(Action::Grow) => continue,
            Ok(_) => sleep(Duration::from_secs(1)),
            Err(err) => {
                eprintln!("{err}");
                timers.interrupt_hold();
                sleep(Duration::from_secs(1));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_adopt_canonical_state_paths() {
        let input = format!(
            "Filename Type Size Used Priority\n/swapbase file 256 0 100\n\
            {DIR}/chunk-01.swap file 256 42 99\n{DIR}/chunk-1.swap file 256 0 3\n\
            /tmp/chunk-02.swap file 256 0 1"
        );
        assert_eq!(
            parse_swaps(&input).unwrap(),
            BTreeMap::from([(1, 42 * 1024)])
        );
    }

    #[test]
    fn unreadable_swap_list_is_not_evidence_that_files_are_inactive() {
        assert!(parse_swaps("Filename Type Size Used Priority\n/partial file").is_err());
    }
}
