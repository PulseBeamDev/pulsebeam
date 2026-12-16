use super::*;
use pulsebeam_runtime::time::Instant;
use std::ops::Bound::{Excluded, Unbounded};

#[derive(Clone)]
pub(super) struct SourceWait {
    pub(super) work: Preparation,
    pub(super) source: PublicationKey,
    pub(super) source_room: crate::entity::RoomId,
    pub(super) deadline: Instant,
}

impl NativeSession {
    pub(in crate::control) fn wake_source_wait(&mut self, reference: u64) {
        if self.source_waits.contains_key(&reference) {
            self.source_ready.insert(reference);
        }
    }

    pub(super) fn source_wait_changed(&mut self) {
        if self.source_waits.is_empty() {
            return;
        }
        if self.source_scan {
            self.source_rescan = true;
        } else {
            self.source_scan = true;
            self.source_cursor = None;
        }
    }

    pub(super) fn retain_source_wait(
        &mut self,
        work: Preparation,
        source: PublicationKey,
        source_room: crate::entity::RoomId,
    ) -> Result<(), OutputError> {
        if self.source_waits.contains_key(&work.reference) {
            return Err(OutputError::InvalidObservation);
        }
        // prepare_receiver prepays this scoped wait and its indexes before returning Waiting.
        let now = Instant::now();
        let deadline = now
            .checked_add(std::time::Duration::from_secs(30))
            .unwrap_or(now);
        self.mark_lookup_change(work.reference)?;
        self.source_deadlines.insert((deadline, work.reference));
        self.source_waits.insert(
            work.reference,
            SourceWait {
                work,
                source,
                source_room,
                deadline,
            },
        );
        Ok(())
    }

    fn remove_source_wait(&mut self, reference: u64) -> Result<SourceWait, OutputError> {
        self.mark_lookup_change(reference)?;
        let wait = self
            .source_waits
            .remove(&reference)
            .ok_or(OutputError::InvalidObservation)?;
        self.source_ready.remove(&reference);
        self.source_deadlines.remove(&(wait.deadline, reference));
        Ok(wait)
    }

    #[cfg(test)]
    pub(in crate::control) fn service_source_waits(
        &mut self,
        unix_now: u64,
        now: Instant,
        available: impl Fn(PublicationKey) -> bool,
    ) -> Result<(), OutputError> {
        self.service_source_waits_in_room(unix_now, now, |_, track| available(track))
    }

    pub(in crate::control) fn service_source_waits_in_room(
        &mut self,
        unix_now: u64,
        now: Instant,
        available: impl Fn(&str, PublicationKey) -> bool,
    ) -> Result<(), OutputError> {
        for _ in 0..16 {
            let Some(&(deadline, reference)) = self.source_deadlines.first() else {
                break;
            };
            if deadline > now {
                break;
            }
            let wait = self.remove_source_wait(reference)?;
            self.release_preparation_storage(wait.work, true)?;
            self.complete_projected(
                wait.work,
                Err(failure(wire::FailureCode::InternalFailure)),
                unix_now,
            )?;
        }
        for _ in 0..SELECT_WORK {
            let reference = if self.source_scan {
                let Some((&reference, _)) = self
                    .source_waits
                    .range((self.source_cursor.map_or(Unbounded, Excluded), Unbounded))
                    .next()
                else {
                    self.source_scan = self.source_rescan;
                    self.source_rescan = false;
                    self.source_cursor = None;
                    continue;
                };
                self.source_cursor = Some(reference);
                self.source_ready.remove(&reference);
                reference
            } else if let Some(reference) = self.source_ready.pop_first() {
                reference
            } else {
                break;
            };
            let wait = self
                .source_waits
                .get(&reference)
                .ok_or(OutputError::InvalidObservation)?;
            let stale = self.preparation_spec(&wait.work).is_none();
            if stale || available(wait.source_room.as_str(), wait.source) {
                let wait = self.remove_source_wait(reference)?;
                self.observe_deferral(super::super::ExecutionDeferral {
                    work: wait.work,
                    retained_sequence: None,
                })?;
            }
        }
        if self.source_waits.is_empty() {
            self.source_scan = false;
            self.source_rescan = false;
            self.source_cursor = None;
        }
        Ok(())
    }
}
