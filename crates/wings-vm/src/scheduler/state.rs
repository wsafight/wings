use super::ready::WakeSignal;
use super::*;
use crate::RequestOutcome;

impl State {
    pub(super) fn open(&self) -> Result<(), String> {
        if self.closed {
            Err(crate::VmError::SchedulerClosed.into())
        } else {
            Ok(())
        }
    }

    pub(super) fn pid(&self, scheduler: u64, index: usize) -> SchedulerPid {
        SchedulerPid {
            scheduler,
            slot: index as u32,
            generation: self.slots[index].generation,
        }
    }

    pub(super) fn actor(&self, identity: u64, pid: SchedulerPid) -> Result<&Actor, String> {
        self.actor_checked(identity, pid).map_err(String::from)
    }

    pub(super) fn actor_checked(
        &self,
        identity: u64,
        pid: SchedulerPid,
    ) -> Result<&Actor, crate::VmError> {
        if identity != pid.scheduler {
            return Err(crate::VmError::ForeignPid);
        }
        self.slots
            .get(pid.slot as usize)
            .filter(|slot| slot.generation == pid.generation)
            .and_then(|slot| slot.actor.as_ref())
            .ok_or(crate::VmError::StalePid)
    }

    pub(super) fn actor_mut(
        &mut self,
        identity: u64,
        pid: SchedulerPid,
    ) -> Result<&mut Actor, String> {
        self.actor_mut_checked(identity, pid).map_err(String::from)
    }

    pub(super) fn actor_mut_checked(
        &mut self,
        identity: u64,
        pid: SchedulerPid,
    ) -> Result<&mut Actor, crate::VmError> {
        if identity != pid.scheduler {
            return Err(crate::VmError::ForeignPid);
        }
        self.slots
            .get_mut(pid.slot as usize)
            .filter(|slot| slot.generation == pid.generation)
            .and_then(|slot| slot.actor.as_mut())
            .ok_or(crate::VmError::StalePid)
    }

    pub(super) fn record_exit(&mut self, capability: i64, reason: i64) {
        let idx = self.recent_exit_cursor % self.recent_exits.len();
        self.recent_exits[idx] = (capability, reason);
        self.recent_exit_cursor = self.recent_exit_cursor.wrapping_add(1);
    }

    pub(super) fn lookup_recent_exit(&self, capability: i64) -> Option<i64> {
        let len = self.recent_exits.len();
        for offset in 0..len {
            let idx = self.recent_exit_cursor.wrapping_add(len - 1 - offset) % len;
            let (cap, reason) = self.recent_exits[idx];
            if cap == capability && cap > 0 {
                return Some(reason);
            }
        }
        None
    }

    #[cfg(test)]
    pub(super) fn retire(&mut self, identity: u64, pid: SchedulerPid) -> Option<Actor> {
        self.retire_with_reason(identity, pid, 0)
            .map(RetiredActor::into_actor)
    }

    pub(super) fn retire_with_reason(
        &mut self,
        identity: u64,
        pid: SchedulerPid,
        exit_reason: i64,
    ) -> Option<RetiredActor> {
        let dead_capability = self.actor(identity, pid).ok()?.capability();
        self.record_exit(dead_capability, exit_reason);
        let slot = &mut self.slots[pid.slot as usize];
        let actor = slot.actor.take()?;
        let was_queued = {
            let mut exec = actor.mailbox.exec_lock();
            exec.retired = true;
            let queued = exec.queued || actor.mailbox.is_active_or_queued();
            exec.queued = false;
            queued
        };
        if was_queued {
            self.run_queues.remove_ready_slot(pid.slot as usize);
        }
        slot.generation = slot.generation.checked_add(1).unwrap_or(0);
        self.release_slot(pid.slot as usize);
        self.requests.retire_actor(pid, Instant::now());
        let retired_timers = Vec::new();
        let mut retired_monitors: Option<Box<MonitorEntry>> = None;
        let mut remaining_owned = actor.owned_monitors;
        // O(watchers_of_pid): only visit monitors attached to this exiting slot.
        let mut watchers = self.slots[pid.slot as usize].monitors.take();
        let mut pending_monitors = self.pending_monitors.take();
        while let Some(mut node) = watchers {
            watchers = node.next.take();
            if node.owner == pid {
                self.monitor_count -= 1;
                remaining_owned = remaining_owned.saturating_sub(1);
                node.next = retired_monitors;
                retired_monitors = Some(node);
            } else {
                if let Some(watcher_actor) = self
                    .slots
                    .get_mut(node.owner.slot as usize)
                    .and_then(|s| s.actor.as_mut())
                {
                    watcher_actor.owned_monitors = watcher_actor.owned_monitors.saturating_sub(1);
                }
                node.reason = Some(exit_reason);
                node.next = pending_monitors;
                pending_monitors = Some(node);
            }
        }
        self.pending_monitors = pending_monitors;
        // Only scan other slots if this exiting actor actually owned live monitors.
        if remaining_owned > 0 {
            for target_slot in self.slots.iter_mut() {
                if remaining_owned == 0 {
                    break;
                }
                let mut mon_cursor = &mut target_slot.monitors;
                while mon_cursor.is_some() {
                    if mon_cursor.as_ref().expect("monitor node").owner == pid {
                        let mut removed = mon_cursor.take().expect("removed monitor");
                        *mon_cursor = removed.next.take();
                        self.monitor_count -= 1;
                        remaining_owned = remaining_owned.saturating_sub(1);
                        removed.next = retired_monitors;
                        retired_monitors = Some(removed);
                        if remaining_owned == 0 {
                            break;
                        }
                    } else {
                        mon_cursor = &mut mon_cursor.as_mut().expect("monitor node").next;
                    }
                }
            }
        }
        let mut pending_cursor = &mut self.pending_monitors;
        while pending_cursor.is_some() {
            if pending_cursor.as_ref().expect("pending monitor").owner == pid {
                let mut removed = pending_cursor.take().expect("removed pending monitor");
                *pending_cursor = removed.next.take();
                self.monitor_count -= 1;
                removed.next = retired_monitors;
                retired_monitors = Some(removed);
            } else {
                pending_cursor = &mut pending_cursor.as_mut().expect("pending monitor").next;
            }
        }
        Some(RetiredActor {
            actor,
            timers: retired_timers,
            monitors: retired_monitors,
        })
    }

    pub(super) fn finish(&mut self, key: RequestKey, outcome: RequestOutcome) {
        self.requests.finish_in_state(key, outcome);
    }

    pub(super) fn cancel(
        &mut self,
        owner: SchedulerPid,
        capability: i64,
    ) -> Result<(), crate::VmError> {
        self.requests.cancel_in_state(owner, capability)
    }

    pub(super) fn maintain(&mut self, identity: u64) -> WakeSignal {
        let now = Instant::now();
        if !self.requests.has_maintain_work(now) && self.pending_monitors.is_none() {
            return WakeSignal::NONE;
        }
        let mut wake = WakeSignal::NONE;
        {
            let mut pending = self.pending_monitors.take();
            let mut kept_head: Option<Box<MonitorEntry>> = None;
            let mut kept_tail = &mut kept_head;
            while let Some(mut entry) = pending {
                pending = entry.next.take();
                let Some(reason) = entry.reason else {
                    let slot = kept_tail.insert(entry);
                    kept_tail = &mut slot.next;
                    continue;
                };
                let owner = entry.owner;
                let can_deliver = match self.actor(identity, owner) {
                    Ok(actor) => {
                        !actor.stopping && actor.mailbox.count() < actor.mailbox.capacity()
                    }
                    Err(_) => {
                        self.monitor_count -= 1;
                        drop(entry);
                        continue;
                    }
                };
                if !can_deliver {
                    let slot = kept_tail.insert(entry);
                    kept_tail = &mut slot.next;
                    continue;
                }
                let (charge_bytes, charge_msg, charge_gated) = entry.envelope_charge.into_raw();
                let message = Envelope::from_parts(
                    entry.handler_index as u16,
                    entry.fast_eligible,
                    &[entry.target_capability, reason],
                    entry.max_steps,
                    None,
                    Reply::NONE,
                    charge_bytes,
                    charge_msg,
                    charge_gated,
                )
                .expect("monitor inline envelope");
                let owner_actor = self.actor_mut(identity, owner).expect("monitor owner");
                match owner_actor.mailbox.push_admitted(message) {
                    None => {
                        self.monitor_count -= 1;
                        wake = wake.combine(self.enqueue(owner));
                    }
                    Some(mut message) => {
                        entry.envelope_charge = message.take_charge_handle(owner_actor.account());
                        let slot = kept_tail.insert(entry);
                        kept_tail = &mut slot.next;
                    }
                }
            }
            self.pending_monitors = kept_head;
        }
        wake.combine(self.maintain_requests(identity, now))
    }

    pub(super) fn target(
        &self,
        identity: u64,
        capability: i64,
    ) -> Result<SchedulerPid, crate::VmError> {
        let (index, generation) = wings_abi::decode_capability(identity, capability)
            .ok_or(crate::VmError::InvalidCapability)?;
        let slot = self
            .slots
            .get(index)
            .filter(|slot| slot.generation == generation)
            .ok_or(crate::VmError::InvalidCapability)?;
        if slot.actor.as_ref().is_some_and(|actor| !actor.stopping) {
            Ok(self.pid(identity, index))
        } else {
            Err(crate::VmError::InvalidCapability)
        }
    }
}
