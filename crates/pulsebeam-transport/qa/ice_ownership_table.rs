//! Emit the production binding decisions over the finite owner alphabet.
use std::io::{self, Write};

use pulsebeam_steer::ownership::{Change, Update, owns};

// Zero is an unbound slot; the other values name successive owners of a slot.
const OWNERS: std::ops::RangeInclusive<u8> = 1..=3;
const SLOTS: std::ops::RangeInclusive<u8> = 0..=3;

fn tuple(values: impl Iterator<Item = impl ToString>) -> String {
    let values = values.map(|value| value.to_string()).collect::<Vec<_>>();
    format!("<<{}>>", values.join(", "))
}

fn lookup_row(slot: u8) -> String {
    tuple(OWNERS.map(|expected| {
        if owns((slot != 0).then_some(&slot), &expected) {
            "TRUE"
        } else {
            "FALSE"
        }
    }))
}

fn change_row(slot: u8, kind: u8, expected: u8) -> String {
    tuple(OWNERS.map(|next| {
        let change = match kind {
            1 => Change::Bind(next),
            2 => Change::Withdraw(expected),
            _ => Change::Replace { expected, next },
        };
        match change.decide((slot != 0).then_some(&slot)) {
            Update::Keep => slot,
            Update::Clear => 0,
            Update::Install(owner) => owner,
        }
    }))
}

fn main() -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(output, "---- MODULE IceOwnershipRust ----")?;
    writeln!(output, "Lookup == {}", tuple(SLOTS.map(lookup_row)))?;
    writeln!(
        output,
        "Changes == {}",
        tuple(SLOTS.map(|slot| tuple(
            (1..=3).map(|kind| tuple(OWNERS.map(|expected| change_row(slot, kind, expected))))
        )))
    )?;
    writeln!(output, "====")
}
