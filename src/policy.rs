use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::Duration;

pub const GIB: u64 = 1 << 30;
pub const SLOTS: u8 = 99;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    grow_below_gib: u64,
    pub chunk_gib: u64,
    max_total_gib: u64,
    disk_reserve_gib: u64,
    shrink_above_gib: u64,
    hold_seconds: u32,
    cooldown_seconds: u32,
}

impl Policy {
    pub fn parse(text: &str) -> crate::Result<Self> {
        let p: Self = toml::from_str(text)?;
        if p.grow_below_gib == 0
            || p.shrink_above_gib <= p.grow_below_gib
            || p.shrink_above_gib > u64::from(u32::MAX)
            || p.disk_reserve_gib == 0
            || p.disk_reserve_gib > u64::from(u32::MAX)
            || p.chunk_gib == 0
            || p.chunk_gib > p.max_total_gib
            || p.max_total_gib > u64::from(u32::MAX)
            || p.max_total_gib / p.chunk_gib > u64::from(SLOTS)
            || p.hold_seconds == 0
            || p.cooldown_seconds == 0
        {
            return Err("invalid swap thresholds, limits or timers".into());
        }
        Ok(p)
    }
}

pub type Bytes = u64;
pub struct Snapshot {
    pub available: Bytes,
    pub swap_free: Bytes,
    pub swap_total: Bytes,
    pub disk_free: Bytes,
    pub used: BTreeMap<u8, Bytes>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Action {
    Grow,
    Shrink(u8),
    Wait,
    AtCap,
    DiskLow,
}

#[derive(Default)]
pub struct Timers {
    high_since: Option<Duration>,
    next_shrink: Duration,
}

impl Timers {
    pub fn shrink_finished(&mut self, p: &Policy, now: Duration) {
        self.next_shrink = now + Duration::from_secs(p.cooldown_seconds.into());
    }

    pub fn interrupt_hold(&mut self) {
        self.high_since = None;
    }

    pub fn decide(&mut self, p: &Policy, s: &Snapshot, now: Duration) -> Action {
        if s.available <= p.shrink_above_gib * GIB {
            self.high_since = None;
        }
        if s.available.saturating_add(s.swap_free) < p.grow_below_gib * GIB {
            if s.swap_total > (p.max_total_gib - p.chunk_gib) * GIB {
                return Action::AtCap;
            }
            if s.disk_free < (p.disk_reserve_gib + p.chunk_gib) * GIB {
                return Action::DiskLow;
            }
            return Action::Grow;
        }
        if s.available > p.shrink_above_gib * GIB {
            let since = *self.high_since.get_or_insert(now);
            if now - since >= Duration::from_secs(p.hold_seconds.into())
                && now >= self.next_shrink
                && let Some((&id, &used)) = s.used.iter().rev().min_by_key(|(_, used)| **used)
                && s.available.saturating_sub(used) > p.grow_below_gib * GIB
            {
                return Action::Shrink(id);
            }
        }
        Action::Wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Duration as D;

    const DEFAULTS: &str = include_str!("../dynamic-swap.toml");

    fn snapshot() -> Snapshot {
        Snapshot {
            available: 4 * GIB,
            swap_free: 2 * GIB,
            swap_total: 22 * GIB,
            disk_free: 17 * GIB,
            used: BTreeMap::from([(1, GIB), (2, 0)]),
        }
    }

    #[test]
    fn growth_needs_pressure_and_room_for_the_entire_chunk() {
        let p = Policy::parse(DEFAULTS).unwrap();
        let mut s = snapshot();
        let mut t = Timers::default();
        assert_eq!(t.decide(&p, &s, D::ZERO), Action::Wait);
        s.swap_free -= 1024;
        assert_eq!(t.decide(&p, &s, D::ZERO), Action::Grow);
        s.disk_free -= 1;
        assert_eq!(t.decide(&p, &s, D::ZERO), Action::DiskLow);
        s.disk_free += 1;
        s.swap_total += 1024;
        assert_eq!(t.decide(&p, &s, D::ZERO), Action::AtCap);
    }

    #[test]
    fn a_dip_restarts_the_hold_then_least_used_goes_first() {
        let p = Policy::parse(DEFAULTS).unwrap();
        let mut s = snapshot();
        let mut t = Timers::default();
        s.available = 11 * GIB;
        t.decide(&p, &s, D::ZERO);
        s.available = 10 * GIB;
        t.decide(&p, &s, D::from_secs(500));
        s.available += GIB;
        t.decide(&p, &s, D::from_secs(501));
        assert_eq!(t.decide(&p, &s, D::from_secs(1100)), Action::Wait);
        assert_eq!(t.decide(&p, &s, D::from_secs(1101)), Action::Shrink(2));
        t.shrink_finished(&p, D::from_secs(1103));
        s.used.remove(&2);
        assert_eq!(t.decide(&p, &s, D::from_secs(1162)), Action::Wait);
        assert_eq!(t.decide(&p, &s, D::from_secs(1163)), Action::Shrink(1));
    }

    #[test]
    fn equally_empty_files_retire_lowest_priority_first() {
        let p = Policy::parse(DEFAULTS).unwrap();
        let mut s = snapshot();
        s.available = 11 * GIB;
        s.used.insert(1, 0);
        let mut t = Timers::default();
        t.decide(&p, &s, D::ZERO);
        assert_eq!(t.decide(&p, &s, D::from_secs(600)), Action::Shrink(2));
    }

    #[test]
    fn swapoff_must_leave_the_growth_margin_in_ram() {
        let p = Policy::parse(DEFAULTS).unwrap();
        let mut s = snapshot();
        let mut t = Timers::default();
        s.available = 11 * GIB;
        s.used = BTreeMap::from([(1, 5 * GIB)]);
        t.decide(&p, &s, D::ZERO);
        assert_eq!(t.decide(&p, &s, D::from_secs(600)), Action::Wait);
    }

    #[test]
    fn invalid_policy_is_rejected_before_polling() {
        assert!(Policy::parse(&DEFAULTS.replace("chunk_gib = 2", "chunk_gib = 0")).is_err());
        assert!(Policy::parse(&format!("{DEFAULTS}typo = 1")).is_err());
    }
}
