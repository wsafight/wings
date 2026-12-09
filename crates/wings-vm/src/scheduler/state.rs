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
        // Retire the slot permanently once its generation would leave the
        // capability field, so no stale capability can ever match again.
        let next_gen = slot
            .generation
            .checked_add(1)
            .filter(|&next| next <= wings_abi::MAX_ACTOR_GENERATION)
            .unwrap_or(0);
        slot.generation = next_gen;
        slot.creating = false;
        self.slot_pool.retire_slot(pid.slot as usize, next_gen);
        self.requests.retire_actor(pid, Instant::now());
        let retired_timers = Vec::new();
        let retired_monitors = self
            .monitors
            .on_actor_retire(&mut self.slots, pid, exit_reason);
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
        if !self.requests.has_maintain_work(now) && !self.monitors.has_pending() {
            return WakeSignal::NONE;
        }
        let wake = self.deliver_pending_monitors(identity);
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
