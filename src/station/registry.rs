// SPDX-License-Identifier: GPL-3.0-or-later
//! Station registration adapted from PengVIn mods/spotify-radio/src/title.rs.
//! Publish under the title lock and restore only a table we still own.
use pengvin_mod::{Host, LogLevel};

use super::{HOOK_GATE, Ordering, STATION_KEY, STOCK_UNLOCKED, Services, WKTT_KEY};

const STOCK_COUNT: usize = 141;
/// The title's station table holds at most this many entries; an append
/// must leave room for one more.
const TABLE_CAPACITY: usize = 256;
const MANAGER: usize = 0xab5cdf8;
const TABLE: usize = 0x40;
const TOTAL: usize = 0x840;
const UNLOCKED: usize = 0x964;
const SILENT_KEY: u32 = 0xc774fde1;
const RADIO_LOCK: usize = 0xaad44e0;

pub(super) struct Registry {
    count: u64,
    index: u64,
    pub(super) stopped: bool,
    installed: Option<Installation>,
    mismatch_logged: bool,
    /// Failed re-install attempts after a published-counts mismatch,
    /// before giving up and stopping for good.
    reinstall_tries: u32,
}

struct Installation {
    manager: usize,
    station: usize,
    /// Slot the station was appended at (the unlocked count before install).
    slot: usize,
    /// Table counts before install, to spot a game rebuild back to stock.
    pre_total: usize,
    pre_unlocked: usize,
    /// Table counts after install.
    total: usize,
    unlocked: usize,
}

impl Registry {
    pub(super) fn new(host: Host) -> Result<Self, String> {
        let find = |name| {
            host.natives()
                .resolve(name)
                .filter(|&id| host.natives().exists(id))
                .ok_or_else(|| format!("Missing {name}"))
        };
        Ok(Self {
            count: find("AUDIO::GET_NUM_UNLOCKED_RADIO_STATIONS")?,
            index: find("AUDIO::GET_PLAYER_RADIO_STATION_INDEX")?,
            stopped: false,
            installed: None,
            mismatch_logged: false,
            reinstall_tries: 0,
        })
    }

    fn scalar(&self, s: &Services, id: u64) -> Option<u32> {
        // Both named radio queries take no arguments and return an integer.
        unsafe { s.host.natives().call::<1>(id, &[]) }.map(|v| v[0] as u32)
    }

    pub(super) fn register(&mut self, s: &Services) -> Result<bool, &'static str> {
        let Some(manager) = s.ptr(s.base + MANAGER) else {
            return Ok(false);
        };
        // Snapshot the install record so the checks below can update it.
        let installed = self.installed.as_ref().map(|i| {
            (
                i.manager,
                i.station,
                i.slot,
                i.pre_total,
                i.pre_unlocked,
                i.total,
                i.unlocked,
            )
        });
        let mut reinstalling = false;
        if let Some((
            inst_manager,
            inst_station,
            inst_slot,
            pre_total,
            pre_unlocked,
            inst_total,
            inst_unlocked,
        )) = installed
        {
            let manager_ok = inst_manager == manager;
            let slot_ok = s.ptr(manager + TABLE + inst_slot * 8) == Some(inst_station);
            // Counts may grow past ours when another mod appends after us;
            // only shrinking below our published counts is suspicious.
            let counts_ok = s
                .u32(manager + TOTAL)
                .is_some_and(|n| n as usize >= inst_total)
                && s.u32(manager + UNLOCKED)
                    .is_some_and(|n| n as usize >= inst_unlocked);
            if manager_ok && slot_ok && counts_ok {
                self.mismatch_logged = false;
                self.reinstall_tries = 0;
                return Ok(true);
            }
            // The game may have rebuilt the radio registry (e.g. after a
            // load), resetting it to the pre-install counts and wiping our
            // entry. Re-install then. If the counts are neither published
            // nor pre-install, the game is mid-rebuild: wait and retry next
            // tick instead of stopping for good.
            if s.ptr(s.base + MANAGER) == Some(manager)
                && s.u32(manager + TOTAL) == Some(pre_total as u32)
                && s.u32(manager + UNLOCKED) == Some(pre_unlocked as u32)
            {
                s.host.log(
                    LogLevel::Info,
                    &format!(
                        "Radio registry rebuilt (manager {manager_ok}, slot {slot_ok}, \
                         counts {counts_ok}); re-installing NaVIdrome"
                    ),
                );
                self.installed = None;
                self.mismatch_logged = false;
                self.reinstall_tries = 0;
                reinstalling = true;
            } else {
                // The slot or manager moved, or the counts drifted below
                // what we published (the game may reorder the table or
                // rebuild it without resetting counts). Re-adopt our
                // entry if it is still in the table, otherwise re-install
                // from scratch a few times before giving up. Published
                // counts are kept as our own baseline: the game's counts
                // may legitimately grow and shrink again, so adopting
                // them would make a later shrink look like a mismatch.
                let (Some(total), Some(unlocked)) =
                    (s.u32(manager + TOTAL), s.u32(manager + UNLOCKED))
                else {
                    return Ok(false);
                };
                let (total, unlocked) = (total as usize, unlocked as usize);
                let found = (0..total.min(TABLE_CAPACITY))
                    .find(|&i| s.ptr(manager + TABLE + i * 8) == Some(inst_station));
                if let Some(found_slot) = found {
                    if let Some(installed) = &mut self.installed {
                        installed.slot = found_slot;
                        installed.manager = manager;
                    }
                    s.host.log(
                        LogLevel::Info,
                        &format!(
                            "NaVIdrome station moved from slot {inst_slot} to {found_slot}; \
                             re-adopted"
                        ),
                    );
                    self.reinstall_tries = 0;
                    return Ok(true);
                }
                if self.reinstall_tries < 3 {
                    self.reinstall_tries += 1;
                    s.host.log(
                        LogLevel::Warn,
                        &format!(
                            "radio registry changed (manager {manager_ok}, slot {slot_ok}, \
                             total {total}, unlocked {unlocked}); re-installing NaVIdrome \
                             (attempt {})",
                            self.reinstall_tries
                        ),
                    );
                    self.installed = None;
                    reinstalling = true;
                } else if counts_ok {
                    return Err("radio registry changed");
                } else {
                    // Below our published counts: the game may still be
                    // rebuilding. Wait rather than stopping for good.
                    if !self.mismatch_logged {
                        self.mismatch_logged = true;
                        s.host.log(
                            LogLevel::Warn,
                            &format!(
                                "Radio registry mismatch (manager {manager_ok}, slot {slot_ok}, \
                                 published counts {counts_ok}; total {total}, unlocked \
                                 {unlocked}); retrying",
                            ),
                        );
                    }
                    return Ok(false);
                }
            }
        }

        // Append after whatever stations are currently unlocked, instead
        // of hard-binding a fixed slot: another mod may have appended
        // first, and the game may legitimately carry extra stations.
        let total = s.u32(manager + TOTAL).ok_or("unreadable station count")? as usize;
        let unlocked = s
            .u32(manager + UNLOCKED)
            .ok_or("unreadable unlocked count")? as usize;
        if total < STOCK_COUNT
            || unlocked < STOCK_UNLOCKED
            || unlocked > total
            || total + 1 > TABLE_CAPACITY
        {
            return Err("unsupported registry counts");
        }
        if !self
            .scalar(s, self.count)
            .is_some_and(|n| n as usize == unlocked)
        {
            return Ok(false);
        }
        // Existing broadcast indices stay unchanged. Wait only for a hidden
        // receiver, whose index will shift, rather than requiring radio OFF.
        let index = self
            .scalar(s, self.index)
            .ok_or("radio index unavailable")?;
        if index >= unlocked as u32 && index != 255 {
            return Ok(false);
        }
        let lock = RadioLock::acquire(s, manager).ok_or("radio lock unavailable")?;
        let installed = match lock.install(total, unlocked) {
            Ok(installed) => installed,
            Err(error) if reinstalling => {
                s.host.log(
                    LogLevel::Warn,
                    &format!("NaVIdrome re-install failed ({error}); retrying"),
                );
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let slot = installed.slot;
        self.installed = Some(installed);
        self.reinstall_tries = 0;
        HOOK_GATE.store(1, Ordering::Release);
        s.host.log(
            LogLevel::Info,
            &format!("Added NaVIdrome at index {slot}, retained all {total} stations"),
        );
        Ok(true)
    }

    pub(super) fn restore(&mut self, s: &Services) {
        let Some(installed) = &self.installed else {
            return;
        };
        let Some(lock) = RadioLock::acquire(s, installed.manager) else {
            return;
        };
        let Some(manager) =
            (s.ptr(s.base + MANAGER) == Some(installed.manager)).then_some(installed.manager)
        else {
            return;
        };
        let (Some(total), Some(unlocked)) = (s.u32(manager + TOTAL), s.u32(manager + UNLOCKED))
        else {
            return;
        };
        let (total, unlocked) = (total as usize, unlocked as usize);
        if installed.slot >= total || unlocked > total || total > TABLE_CAPACITY {
            return;
        }
        if s.ptr(manager + TABLE + installed.slot * 8) != Some(installed.station) {
            return;
        }
        // Remove our slot, shifting only the hidden tail back, and drop
        // the counts again. Never restore a snapshot over another mod's
        // later append.
        let mut current = vec![0; total * 8];
        if lock.services.bytes(manager + TABLE, &mut current).is_none() {
            return;
        }
        let mut next = Vec::with_capacity((total - 1) * 8);
        next.extend_from_slice(&current[..installed.slot * 8]);
        next.extend_from_slice(&current[(installed.slot + 1) * 8..]);
        // Write the full table width so the vacated tail slot is zeroed too.
        let mut restored = vec![0; total * 8];
        restored[..next.len()].copy_from_slice(&next);
        lock.write(TABLE, &restored);
        lock.write(TOTAL, &((total - 1) as u32).to_le_bytes());
        lock.write(UNLOCKED, &((unlocked - 1) as u32).to_le_bytes());
        // The title may still hold references to the station and its descriptor.
        self.installed = None;
    }
}

struct RadioLock<'a> {
    services: &'a Services,
    manager: usize,
}

impl Drop for RadioLock<'_> {
    fn drop(&mut self) {
        let s = self.services;
        if s.call(0x4d9dab0, &[(s.base + RADIO_LOCK) as u64]).is_none() {
            s.host.log(LogLevel::Error, "Title lock release failed");
        }
    }
}

impl<'a> RadioLock<'a> {
    fn acquire(services: &'a Services, manager: usize) -> Option<Self> {
        services.call(0x4b40, &[(services.base + RADIO_LOCK) as u64])?;
        Some(Self { services, manager })
    }

    fn counts_match(&self, total: usize, unlocked: usize) -> bool {
        self.services.ptr(self.services.base + MANAGER) == Some(self.manager)
            && self.services.u32(self.manager + TOTAL) == Some(total as u32)
            && self.services.u32(self.manager + UNLOCKED) == Some(unlocked as u32)
    }

    fn table(&self, entries: usize) -> Result<Vec<u8>, &'static str> {
        let mut bytes = vec![0; entries * 8];
        self.services
            .bytes(self.manager + TABLE, &mut bytes)
            .ok_or("unreadable station table")?;
        Ok(bytes)
    }

    fn write(&self, offset: usize, bytes: &[u8]) -> bool {
        // SAFETY: Only the validated pointer table and its two counts are written
        // while this guard holds the title's radio lock.
        unsafe {
            self.services
                .host
                .memory()
                .write(self.manager + offset, bytes)
        }
    }

    fn install(&self, total: usize, unlocked: usize) -> Result<Installation, &'static str> {
        if !self.counts_match(total, unlocked) {
            return Err("radio registry changed");
        }
        let original = self.table(total + 1)?;
        let descriptor = self.descriptor(total, unlocked)?;
        let station = self.construct(descriptor)?;
        let mut published = self.table(total + 1)?;
        if published != original || !self.counts_match(total, unlocked) {
            return Err("station changed during construction");
        }

        // Append just after the visible stations. Only hidden indices move.
        published.copy_within(unlocked * 8..total * 8, (unlocked + 1) * 8);
        published[unlocked * 8..(unlocked + 1) * 8]
            .copy_from_slice(&(station as u64).to_le_bytes());
        if !self.write(TABLE, &published)
            || !self.write(TOTAL, &((total + 1) as u32).to_le_bytes())
            || !self.write(UNLOCKED, &((unlocked + 1) as u32).to_le_bytes())
        {
            // Try all three writes even if one fails. Include the unused tail slot.
            self.write(TABLE, &original);
            self.write(TOTAL, &(total as u32).to_le_bytes());
            self.write(UNLOCKED, &(unlocked as u32).to_le_bytes());
            return Err("station publication failed, attempted rollback");
        }
        super::wheel::set_station_ordinal(unlocked.saturating_sub(STOCK_UNLOCKED));
        Ok(Installation {
            station,
            slot: unlocked,
            pre_total: total,
            pre_unlocked: unlocked,
            total: total + 1,
            unlocked: unlocked + 1,
            manager: self.manager,
        })
    }

    fn descriptor(&self, total: usize, unlocked: usize) -> Result<Box<[u8; 80]>, &'static str> {
        let s = self.services;
        let manager = self.manager;
        let mut descriptor = None;
        let mut order = 0u32;
        let mut found_ours = false;
        for i in 0..total {
            let station = s.ptr(manager + TABLE + i * 8).ok_or("unreadable station")?;
            let data = s.ptr(station + 0x360).ok_or("unreadable descriptor")?;
            let key = s.u32(data + 8).ok_or("unreadable station key")?;
            let flags = s.u32(data + 1).ok_or("unreadable flags")?;
            if s.u8(data) != Some(0x10) || (key == WKTT_KEY) != (i == 20) {
                return Err("unsupported registry identity");
            }
            if key == STATION_KEY {
                found_ours = true;
            }
            if i < STOCK_UNLOCKED && flags & 0x3c != 0 {
                return Err("unexpected stock station flags");
            }
            if i == 20 && s.u32(data + 12) != Some(22000) {
                return Err("unsupported station order");
            }
            if i < unlocked {
                order = order.max(s.u32(data + 12).ok_or("unreadable station order")?);
            }
            if key == SILENT_KEY && flags & 0x3c == 0x10 && s.u32(data + 0x3c) == Some(0) {
                let mut template = Box::new([0; 80]);
                s.bytes(data, &mut *template).ok_or("unreadable template")?;
                template[1..5].copy_from_slice(&(flags & !0x3c).to_le_bytes());
                template[8..12].copy_from_slice(&STATION_KEY.to_le_bytes());
                descriptor = Some(template);
            }
        }
        if found_ours {
            return Err("station already registered");
        }
        let mut descriptor = descriptor.ok_or("silent station template missing")?;
        let next_order = order.checked_add(1000).ok_or("station order overflow")?;
        descriptor[12..16].copy_from_slice(&next_order.to_le_bytes());
        Ok(descriptor)
    }

    fn construct(&self, descriptor: Box<[u8; 80]>) -> Result<usize, &'static str> {
        let s = self.services;
        let station = s
            .call(0x4f97130, &[0x660])
            .filter(|v| *v != 0)
            .ok_or("station allocation failed")? as usize;
        // The title constructor retains the descriptor even on a later fault. Pin it now.
        let descriptor = Box::leak(descriptor);
        s.call(0x1984410, &[station as u64, descriptor.as_ptr() as u64])
            .ok_or("station construction fault")?;
        s.call(0x242ecb0, &[station as u64])
            .ok_or("station initialization fault")?;
        Ok(station)
    }
}
