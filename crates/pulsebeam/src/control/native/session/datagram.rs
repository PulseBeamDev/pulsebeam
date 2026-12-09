use std::num::NonZeroU64;

use super::*;
use wire::{control_intent::Action, control_result::Outcome, resource_spec::Declaration};

// The row owns execution. This entry retains only the current request and the
// information that must outlive row collection. Never evict a lifetime while
// its connection can still deliver a delayed datagram.
pub(super) struct ControlEntry {
    intent: wire::ControlIntent,
    instance: Option<wire::LiteRtpInstance>,
    binding: Option<NonZeroU64>,
    consumed: bool,
    version: u64,
    rejection: Option<wire::FailureCode>,
}

impl ControlEntry {
    fn bytes(intent: &wire::ControlIntent, instance: Option<&wire::LiteRtpInstance>) -> usize {
        std::mem::size_of::<(Self, u64, u64)>()
            .saturating_add(intent.encoded_len())
            .saturating_add(instance.map_or(0, prost::Message::encoded_len))
    }

    pub(super) fn revision(&self) -> u64 {
        self.intent.revision
    }

    pub(super) fn collect(&mut self, row: &Row) {
        self.version = self.version.max(row.version);
        let retired = row.owned.as_ref().is_some_and(|owned| owned.retired);
        self.consumed |= retired;
        if retired || self.rejection.is_none() {
            self.rejection = terminal_failure(row, self.revision());
        }
    }
}

impl NativeSession {
    pub(super) fn control_revision(&self, resource: u64) -> Option<u64> {
        self.control_intents
            .get(&resource)
            .map(ControlEntry::revision)
    }

    pub(super) fn reject_control(
        &mut self,
        resource: u64,
        code: wire::FailureCode,
    ) -> Result<(), InputError> {
        self.control_intents
            .get_mut(&resource)
            .ok_or(OutputError::InvalidObservation)?
            .rejection = Some(code);
        Ok(())
    }

    /// Apply a canonical decoded standalone intent, only on the datagram path.
    /// Resolve only a new present value, never a stale input, replay, or retirement.
    /// Resolution is read-only: validate the negotiated profile and attachment scope
    /// and return the spec with its binding ID. The existing command path installs it.
    /// Ignore revision errors for stale or changed replays. Capacity errors are
    /// connection-fatal: forgetting history would permit reuse.
    pub(crate) fn apply_control_intent(
        &mut self,
        intent: wire::ControlIntent,
        instance: Option<wire::LiteRtpInstance>,
        unix_now: u64,
        resolve: impl FnOnce(
            &wire::ControlIntent,
            Option<NonZeroU64>,
        ) -> Result<(wire::ResourceSpec, NonZeroU64), wire::FailureCode>,
    ) -> Result<(Option<ExecutionCommand>, Option<wire::ControlResult>), InputError> {
        let resource = intent.resource;
        let revision = intent.revision;
        if self.closed || resource == 0 || revision == 0 || intent.action.is_none() {
            return Err(InputError::Revision);
        }
        if let Some(entry) = self.control_intents.get(&resource) {
            if revision < entry.revision()
                || revision == entry.revision()
                    && (entry.intent != intent || entry.instance != instance)
            {
                return Err(InputError::Revision);
            }
            if revision == entry.revision() {
                return Ok((None, self.control_result(resource, unix_now)));
            }
        }
        if !self.authorization_current(unix_now) {
            return Err(OutputError::AuthorizationExpired.into());
        }
        if intent.encoded_len() > wire::datagram::MAX_CONTROL_BYTES {
            return Err(InputError::Capacity);
        }

        let key = Key::Owned(resource);
        let owned = self.rows.get(&key).and_then(|row| row.owned.as_ref());
        let current = self.control_intents.get(&resource);
        let consumed =
            current.is_some_and(|entry| entry.consumed) || owned.is_some_and(|owned| owned.retired);
        let binding = current.and_then(|entry| entry.binding);
        let replace = current.map_or(0, |entry| {
            ControlEntry::bytes(&entry.intent, entry.instance.as_ref())
        });
        let retire = matches!(intent.action, Some(Action::Retire(_)));
        let cutoff = retire && owned.is_some_and(|owned| !owned.retired);
        self.charge(replace, ControlEntry::bytes(&intent, instance.as_ref()))
            .map_err(|_| InputError::Capacity)?;
        // Even rejected new values fence pending work on the preceding revision.
        // Resolution itself must not install media; only the execution path does.
        use wire::desired_state::Value;
        let (target, next_binding, rejection) = if retire {
            (cutoff.then_some(Value::Absent(true)), None, None)
        } else if consumed {
            (None, None, Some(wire::FailureCode::ResourceGone))
        } else {
            match resolve(&intent, binding) {
                Ok((spec, id)) if matches_attachment(&intent, &spec, binding, id) => {
                    (Some(Value::Present(Box::new(spec))), Some(id), None)
                }
                Ok(_) | Err(wire::FailureCode::Unspecified) => {
                    (None, None, Some(wire::FailureCode::InvalidConfiguration))
                }
                Err(code) => (None, None, Some(code)),
            }
        };
        let version = self.next_version()?;
        self.control_intents.insert(
            resource,
            ControlEntry {
                intent,
                instance,
                binding,
                consumed: consumed || retire,
                version,
                rejection,
            },
        );
        let mut command = None;
        if let Some(value) = target {
            if self.apply_desired(
                resource,
                wire::DesiredState {
                    revision,
                    value: Some(value),
                },
                DesiredInput::Datagram,
            )? {
                command = Some(self.retirement_command(resource)?);
            }
            if let Some(binding) = next_binding
                && self.rows.get(&key).is_some_and(|row| row.owned.is_some())
                && let Some(entry) = self.control_intents.get_mut(&resource)
            {
                entry.binding = Some(binding);
            }
        }
        if self.source_waits.contains_key(&resource) {
            self.source_wait_changed();
        }
        self.collect(&key);
        Ok((command, self.control_result(resource, unix_now)))
    }

    pub(crate) fn control_media_instance(&self, resource: u64) -> Option<wire::LiteRtpInstance> {
        use wire::{publication_spec::Kind, track_binding::Transport};
        let row = self.rows.get(&Key::Owned(resource))?.owned.as_ref()?;
        let binding = match row.declaration.declaration.as_ref()? {
            Declaration::Publication(publication) => match publication.kind.as_ref()? {
                Kind::Audio(audio) => audio.binding.as_ref()?,
                Kind::Video(video) => video.binding.as_ref()?,
                Kind::Data(data) => data.binding.as_ref()?,
            },
            Declaration::Subscription(subscription) => subscription.binding.as_ref()?,
            _ => return None,
        };
        let Transport::Rtp(parameters) = binding.transport.as_ref()? else {
            return None;
        };
        let [encoding] = parameters.encodings.as_slice() else {
            return None;
        };
        Some(wire::LiteRtpInstance {
            mid: parameters.mid.clone(),
            primary: encoding.ssrc?,
            repair: encoding.rtx_ssrc,
            cname: parameters.rtcp.as_ref()?.cname.clone(),
        })
    }

    /// Materialize only the latest observation for this exact resource. The
    /// caller can reoffer this result after loss without replaying execution.
    pub(crate) fn control_result(
        &self,
        resource: u64,
        unix_now: u64,
    ) -> Option<wire::ControlResult> {
        if self.closed {
            return None;
        }
        let entry = self.control_intents.get(&resource)?;
        let row = self.rows.get(&Key::Owned(resource));
        let owned = row.and_then(|row| row.owned.as_ref());
        if owned.is_some_and(|owned| owned.cutoff_pending) {
            return None;
        }
        let outcome = if matches!(entry.intent.action, Some(Action::Retire(_))) {
            Outcome::Retired(wire::control_result::Retired {})
        } else if let Some(retired) = row.filter(|_| owned.is_some_and(|owned| owned.retired)) {
            Outcome::Gone(failure(
                terminal_failure(retired, entry.revision())
                    .unwrap_or(wire::FailureCode::ResourceGone),
            ))
        } else if entry.consumed {
            Outcome::Gone(failure(
                entry.rejection.unwrap_or(wire::FailureCode::ResourceGone),
            ))
        } else if let Some(code) = entry.rejection {
            Outcome::Failure(failure(code))
        } else {
            let row = row?;
            if row.value.evaluated_revision != entry.revision() {
                return None;
            } else if let Some(error) = &row.value.rejection {
                Outcome::Failure(error.clone())
            } else {
                let Some(wire::confirmed_state::Value::Owned(live)) = row.value.value.as_ref()
                else {
                    return None;
                };
                if !self.authorization_current(unix_now) || !self.owned_may_continue(resource) {
                    return None;
                }
                match live.execution() {
                    wire::ExecutionStatus::Installed | wire::ExecutionStatus::Disabled => {
                        Outcome::Live(wire::ControlLive {
                            publication_id: live.track.as_ref()?.publication_id.clone(),
                            binding_id: entry.binding?.get(),
                        })
                    }
                    wire::ExecutionStatus::Failed => {
                        Outcome::Failure(live.execution_failure.clone()?)
                    }
                    _ => return None,
                }
            }
        };
        Some(wire::ControlResult {
            resource,
            revision: entry.revision(),
            version: row.map_or(entry.version, |row| row.version.max(entry.version)),
            outcome: Some(outcome),
        })
    }
}

fn terminal_failure(row: &Row, revision: u64) -> Option<wire::FailureCode> {
    let error = row.value.rejection.as_ref()?;
    (row.value.evaluated_revision == revision
        || row.owned.as_ref().is_some_and(|owned| {
            matches!(
                owned.cutoff_reason,
                wire::AbsenceReason::PermissionRevoked | wire::AbsenceReason::CreateRejected
            )
        }))
    .then(|| error.code())
}

fn matches_attachment(
    intent: &wire::ControlIntent,
    spec: &wire::ResourceSpec,
    current_binding: Option<NonZeroU64>,
    resolved_binding: NonZeroU64,
) -> bool {
    if current_binding.is_some_and(|current| current != resolved_binding) {
        return false;
    }
    match (&intent.action, &spec.declaration) {
        (Some(Action::Publication(intent)), Some(Declaration::Publication(declared))) => {
            declared.track_id == intent.name
                && (match &declared.kind {
                    Some(wire::publication_spec::Kind::Data(data)) => Some(data.delivery),
                    _ => None,
                }) == intent.data_delivery
                && spec.settings == intent.settings
                && intent
                    .binding_id
                    .is_none_or(|binding| binding == resolved_binding.get())
        }
        (Some(Action::Subscription(intent)), Some(Declaration::Subscription(declared))) => {
            declared.source_room == intent.room
                && declared.publication_id == intent.publication_id
                && spec.settings == intent.settings
                && intent
                    .binding_id
                    .is_none_or(|binding| binding == resolved_binding.get())
        }
        _ => false,
    }
}
