use alloc::{string::String, vec, vec::Vec};

use serde::Deserialize;

use super::Credential;
use crate::{Generation, HttpEffect, HttpHeader, HttpRequest, HttpResponse, OperationId};

pub(super) const MAX_CREATE_BODY_BYTES: usize = 262_144;
pub(super) fn idempotency_header(namespace: [u8; 16], generation: Generation) -> HttpHeader {
    // XOR an injective encoding of the generation into a randomly seeded UUIDv4 image.
    let [a, b, c, d, e, f, g, h] = generation.get().to_be_bytes();
    let mut bytes = namespace;
    for (byte, mask) in
        bytes
            .iter_mut()
            .zip([a >> 6, 0, 0, 0, 0, 0, 0, 0, a & 0x3f, b, c, d, e, f, g, h])
    {
        *byte ^= mask;
    }
    let [_, _, _, _, _, _, version, _, variant, ..] = &mut bytes;
    *version = (*version & 0x0f) | 0x40;
    *variant = (*variant & 0x3f) | 0x80;
    let mut value = String::with_capacity(36);
    for (index, byte) in bytes.into_iter().enumerate() {
        use core::fmt::Write;
        if matches!(index, 4 | 6 | 8 | 10) {
            value.push('-');
        }
        let _ = write!(value, "{byte:02x}");
    }
    HttpHeader {
        name: "Idempotency-Key".into(),
        value,
    }
}

pub(super) fn attempt_unavailable(response: &HttpResponse) -> bool {
    #[derive(Deserialize)]
    struct Problem<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
    }
    response.status == 410
        && response.body.len() <= 1_024
        && serde_json::from_slice::<Problem<'_>>(&response.body).is_ok_and(|problem| {
            problem.kind == pulsebeam_proto::state::ATTEMPT_UNAVAILABLE_PROBLEM
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Error {
    InvalidRequest,
    RequestPending,
    RetryExhausted,
    RequestAccepted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiptState {
    Pending,
    Uncertain,
    Complete,
}

struct Receipt {
    operation: OperationId,
    state: ReceiptState,
}

pub(super) struct AcceptedReceipts {
    pub(super) endpoint: String,
    generation: Generation,
    operations: Vec<OperationId>,
}

impl AcceptedReceipts {
    pub(super) fn is_latest_receipt(
        &self,
        operation: OperationId,
        latest: Option<Generation>,
    ) -> bool {
        latest == Some(self.generation) && self.operations.contains(&operation)
    }
}

pub(super) fn cleanup_capacity(orphans: &[OrphanedCreate]) -> u8 {
    let used = orphans.iter().map(|claim| claim.operations.len()).sum();
    u8::try_from(super::MAX_ORPHANED_CREATES.saturating_sub(used)).unwrap_or(u8::MAX)
}

pub(super) struct OrphanedCreate {
    pub(super) operations: Vec<OperationId>,
    pub(super) credential: Credential,
    pub(super) endpoint: String,
    pub(super) predecessor: Option<String>,
}

pub(super) struct CreateRequest {
    pub(super) operation: OperationId,
    pub(super) credential: Credential,
    pub(super) issued_at: core::time::Duration,
    generation: Generation,
    pub(super) request: HttpRequest,
    pub(super) predecessor: Option<String>,
    maximum_attempts: u8,
    receipts: Vec<Receipt>,
    uncertain: bool,
    accepted: bool,
}

impl core::fmt::Debug for CreateRequest {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("CreateRequest([REDACTED])")
    }
}

impl CreateRequest {
    pub(super) fn capture(
        operation: OperationId,
        credential: Credential,
        generation: Generation,
        request: HttpRequest,
        predecessor: Option<String>,
        maximum_attempts: u8,
    ) -> Result<(Self, HttpEffect), Error> {
        if maximum_attempts == 0 || request.body.len() > MAX_CREATE_BODY_BYTES {
            return Err(Error::InvalidRequest);
        }
        let captured = Self {
            operation,
            credential,
            issued_at: core::time::Duration::ZERO,
            generation,
            request,
            predecessor,
            maximum_attempts,
            receipts: vec![Receipt {
                operation,
                state: ReceiptState::Pending,
            }],
            uncertain: false,
            accepted: false,
        };
        let effect = captured.effect();
        Ok((captured, effect))
    }

    fn effect(&self) -> HttpEffect {
        HttpEffect::Request {
            operation: self.operation,
            generation: Some(self.generation),
            request: self.request.clone(),
        }
    }

    pub(super) fn into_orphan(self, mut cancel: impl FnMut(OperationId)) -> Option<OrphanedCreate> {
        let operations: Vec<_> = self
            .receipts
            .into_iter()
            .filter_map(|receipt| {
                match receipt.state {
                    ReceiptState::Pending => cancel(receipt.operation),
                    ReceiptState::Complete => return None,
                    ReceiptState::Uncertain => {}
                }
                Some(receipt.operation)
            })
            .collect();
        (!operations.is_empty()).then_some(OrphanedCreate {
            operations,
            credential: self.credential,
            endpoint: self.request.uri,
            predecessor: self.predecessor,
        })
    }

    pub(super) fn failed(&mut self, operation: OperationId) -> bool {
        let Some(receipt) = self.receipts.iter_mut().find(|receipt| {
            receipt.operation == operation && receipt.state == ReceiptState::Pending
        }) else {
            return false;
        };
        receipt.state = ReceiptState::Uncertain;
        self.uncertain = true;
        operation == self.operation
    }

    pub(super) fn responded(&mut self, operation: OperationId, uncertain: bool) -> Option<bool> {
        let receipt = self.receipts.iter_mut().find(|receipt| {
            receipt.operation == operation && receipt.state != ReceiptState::Complete
        })?;
        receipt.state = ReceiptState::Complete;
        self.uncertain |= uncertain;
        Some(self.uncertain)
    }

    pub(super) fn retry(&mut self, operation: OperationId) -> Result<HttpEffect, Error> {
        if self.accepted {
            return Err(Error::RequestAccepted);
        }
        if self
            .receipts
            .iter()
            .any(|receipt| receipt.operation == operation)
        {
            return Err(Error::InvalidRequest);
        }
        if self
            .receipts
            .last()
            .is_some_and(|receipt| receipt.state == ReceiptState::Pending)
        {
            return Err(Error::RequestPending);
        }
        if self.receipts.len() >= usize::from(self.maximum_attempts) {
            return Err(Error::RetryExhausted);
        }
        self.receipts.push(Receipt {
            operation,
            state: ReceiptState::Pending,
        });
        self.operation = operation;
        Ok(self.effect())
    }

    pub(super) fn is_latest_receipt(
        &self,
        operation: OperationId,
        latest: Option<Generation>,
    ) -> bool {
        latest == Some(self.generation)
            && self
                .receipts
                .iter()
                .any(|receipt| receipt.operation == operation)
    }

    pub(super) fn accepted_receipts(&self) -> AcceptedReceipts {
        AcceptedReceipts {
            endpoint: self.request.uri.clone(),
            generation: self.generation,
            operations: self
                .receipts
                .iter()
                .map(|receipt| receipt.operation)
                .collect(),
        }
    }

    pub(super) fn can_retry(&self) -> bool {
        !self.accepted && self.receipts.len() < usize::from(self.maximum_attempts)
    }

    pub(super) fn accept(&mut self) -> Vec<OperationId> {
        let pending = self
            .receipts
            .iter()
            .filter_map(|receipt| {
                (receipt.state == ReceiptState::Pending).then_some(receipt.operation)
            })
            .collect();
        for receipt in &mut self.receipts {
            receipt.state = ReceiptState::Complete;
        }
        self.accepted = true;
        pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::IdGenerator;

    fn credential() -> Credential {
        Credential {
            token: String::from("captured-secret"),
            revision: 7,
        }
    }

    fn request() -> HttpRequest {
        HttpRequest {
            method: crate::HttpMethod::Post,
            uri: String::from("https://example.test/api/v1/native"),
            headers: vec![HttpHeader {
                name: String::from("Authorization"),
                value: String::from("Bearer captured-secret"),
            }],
            body:
                br#"{ "profile":"pulsebeam.media.v1", "room":"selected", "offer":"original\r\n" }"#
                    .to_vec(),
        }
    }

    fn frame(effect: HttpEffect, operation: OperationId, generation: Generation) -> HttpRequest {
        let HttpEffect::Request {
            operation: actual,
            generation: peer,
            request,
        } = effect
        else {
            panic!("expected an HTTP request");
        };
        assert_eq!(actual, operation);
        assert_eq!(peer, Some(generation));
        request
    }

    #[test]
    fn exact_request_is_reused_and_new_generations_have_distinct_keys() {
        let mut ids = IdGenerator::new();
        let generation = ids.generation();
        let initial = ids.operation();
        let retry = ids.operation();
        let mut original = request();
        original
            .headers
            .push(idempotency_header([1; 16], generation));
        let (mut captured, effect) =
            CreateRequest::capture(initial, credential(), generation, original.clone(), None, 2)
                .unwrap();
        assert_eq!(frame(effect, initial, generation), original);
        assert_eq!(captured.retry(retry), Err(Error::RequestPending));
        assert!(captured.failed(initial));
        assert_eq!(
            frame(captured.retry(retry).unwrap(), retry, generation),
            original
        );
        assert_eq!(captured.responded(initial, false), Some(true));
        assert_eq!(captured.accept(), vec![retry]);
        assert_eq!(captured.responded(retry, false), None);
        assert_eq!(captured.retry(ids.operation()), Err(Error::RequestAccepted));
        assert_ne!(
            original.headers[1],
            idempotency_header([1; 16], ids.generation())
        );
    }
}
