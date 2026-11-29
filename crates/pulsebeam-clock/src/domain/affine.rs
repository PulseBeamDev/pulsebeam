use super::Error;
use crate::time::{ceil_div, narrow};

pub(super) const PPM: i128 = 1_000_000;

#[derive(Clone, Copy)]
pub(super) struct Point {
    pub(super) x: i128,
    pub(super) y: i64,
}

#[derive(Clone, Copy)]
pub(super) struct Line {
    pub(super) origin: Point,
    pub(super) units: i128,
    pub(super) per: i128,
}

impl Line {
    pub(super) fn at(self, x: i128) -> Result<i64, Error> {
        narrow(self.wide_at(x)?)
    }

    pub(super) fn wide_at(self, x: i128) -> Result<i128, Error> {
        let (floor, _) = self.floor_and_residue(x)?;
        Ok(floor)
    }

    pub(super) fn floor_and_residue(self, x: i128) -> Result<(i128, i128), Error> {
        let delta = x.checked_sub(self.origin.x).ok_or(Error::Overflow)?;
        let (scaled, residue) = affine_scale(delta, self.units, self.per)?;
        let floor = i128::from(self.origin.y)
            .checked_add(scaled)
            .ok_or(Error::Overflow)?;
        Ok((floor, residue))
    }
}

/// Floor the local RTT midpoint, including odd-RTT half ties. Enclose
/// reference error and half the bound on the difference of path delays.
pub(super) fn exchange_center(
    received: i64,
    rtt: u64,
    asymmetry: u64,
    reference_error: u64,
) -> Result<(i64, u64), Error> {
    let midpoint = i128::from(received)
        .checked_sub(i128::from(rtt.div_ceil(2)))
        .ok_or(Error::Overflow)?;
    let radius = reference_error
        .checked_add(asymmetry.div_ceil(2))
        .and_then(|n| n.checked_add(rtt % 2))
        .ok_or(Error::Overflow)?;
    Ok((narrow(midpoint)?, radius))
}

/// Enclose the source-to-local projection given bounded source and anchor
/// error and bounded rate deviation from 1. Age can only widen the bound.
pub(super) fn global_uncertainty(
    anchor: Point,
    assigned: Point,
    age: u64,
    source_error: u64,
    anchor_error: u64,
    ppm: u32,
) -> Result<u64, Error> {
    let delta = assigned.x.checked_sub(anchor.x).ok_or(Error::Overflow)?;
    let nominal = i128::from(anchor.y)
        .checked_add(delta)
        .ok_or(Error::Overflow)?;
    anchor_error
        .checked_add(drift_error(
            delta
                .checked_abs()
                .ok_or(Error::Overflow)?
                .max(i128::from(age)),
            ppm,
        )?)
        .and_then(|n| n.checked_add(source_error))
        .and_then(|n| n.checked_add(drift_error(i128::from(source_error), ppm).ok()?))
        .and_then(|n| n.checked_add(u64::try_from(nominal.abs_diff(i128::from(assigned.y))).ok()?))
        .ok_or(Error::Overflow)
}

/// The nominal slope is ns per RTP tick. Reserve one tick for phase and
/// two ns for the nominal floor and that floor's effect on the drift term.
pub(super) fn report_uncertainty(
    nominal: Line,
    tick: i128,
    assigned: i64,
    anchor_error: u64,
    ppm: u32,
) -> Result<u64, Error> {
    let center = nominal.at(tick)?;
    let tick_interval = ceil_div(nominal.units, nominal.per)?;
    let span = i128::from(center.abs_diff(nominal.origin.y))
        .checked_add(tick_interval)
        .ok_or(Error::Overflow)?;
    let drift = drift_error(span, ppm)?;
    let quantization = u64::try_from(tick_interval).map_err(|_| Error::Overflow)?;
    anchor_error
        .checked_add(drift)
        .and_then(|n| n.checked_add(assigned.abs_diff(center)))
        .and_then(|n| n.checked_add(quantization))
        .and_then(|n| n.checked_add(2))
        .ok_or(Error::Overflow)
}

fn drift_error(span: i128, ppm: u32) -> Result<u64, Error> {
    let product = span.checked_mul(i128::from(ppm)).ok_or(Error::Overflow)?;
    u64::try_from(ceil_div(product, PPM)?).map_err(|_| Error::Overflow)
}

/// Feasible coordinates in an exact scaled space. Advancing the prior
/// intersection keeps older constraints without retaining observations.
#[derive(Clone, Copy)]
pub(super) struct DriftInterval {
    lo: i128,
    hi: i128,
}

impl DriftInterval {
    pub(super) fn measured(y: i64, radius: u64, scale: i128) -> Result<Self, Error> {
        let y = i128::from(y);
        let radius = i128::from(radius);
        let scale_edge =
            |n: Option<i128>| n.and_then(|n| n.checked_mul(scale)).ok_or(Error::Overflow);
        Ok(Self {
            lo: scale_edge(y.checked_sub(radius))?,
            hi: scale_edge(y.checked_add(radius))?,
        })
    }

    // For source/global the nominal slope is 1, scaled by PPM.
    // For RTP/source it is 1e9 / rate, scaled by rate * PPM.
    pub(super) fn displacement(nominal: i128, drift_ppm: u32) -> Result<Self, Error> {
        let drift = i128::from(drift_ppm);
        let edge = |factor: Option<i128>| {
            factor
                .and_then(|n| n.checked_mul(nominal))
                .ok_or(Error::Overflow)
        };
        Ok(Self {
            lo: edge(PPM.checked_sub(drift))?,
            hi: edge(PPM.checked_add(drift))?,
        })
    }

    pub(super) fn advance(self, displacement: Self) -> Result<Self, Error> {
        Ok(Self {
            lo: self
                .lo
                .checked_add(displacement.lo)
                .ok_or(Error::Overflow)?,
            hi: self
                .hi
                .checked_add(displacement.hi)
                .ok_or(Error::Overflow)?,
        })
    }

    pub(super) fn intersect(self, other: Self) -> Result<Self, Error> {
        let lo = self.lo.max(other.lo);
        let hi = self.hi.min(other.hi);
        if lo > hi {
            return Err(Error::OutOfWindow);
        }
        Ok(Self { lo, hi })
    }

    pub(super) fn clamp(self, value: i128) -> i128 {
        value.clamp(self.lo, self.hi)
    }
}

/// Signed Euclidean quotient and residue with a positive ratio. The fallback
/// keeps quotient and remainder separately rather than storing a 256-bit
/// product. It has a fixed limit of 128 iterations regardless of stream length.
pub(super) fn affine_scale(delta: i128, units: i128, per: i128) -> Result<(i128, i128), Error> {
    if units <= 0 || per <= 0 {
        return Err(Error::Invalid);
    }
    if let Some(value) = delta.checked_mul(units) {
        return Ok((value.div_euclid(per), value.rem_euclid(per)));
    }
    let divisor = u128::try_from(per).map_err(|_| Error::Invalid)?;
    let units = u128::try_from(units).map_err(|_| Error::Invalid)?;
    let magnitude = delta.unsigned_abs();
    let whole = magnitude
        .checked_mul(units.div_euclid(divisor))
        .ok_or(Error::Overflow)?;
    let factor = units.rem_euclid(divisor);
    let mut quotient = 0_u128;
    let mut residue = 0_u128;
    for bit in (0..u128::BITS).rev() {
        let doubled = residue.checked_mul(2).ok_or(Error::Overflow)?;
        quotient = quotient
            .checked_mul(2)
            .and_then(|q| q.checked_add(doubled.div_euclid(divisor)))
            .ok_or(Error::Overflow)?;
        residue = doubled.rem_euclid(divisor);
        if (magnitude >> bit) & 1 != 0 {
            let added = residue.checked_add(factor).ok_or(Error::Overflow)?;
            quotient = quotient
                .checked_add(added.div_euclid(divisor))
                .ok_or(Error::Overflow)?;
            residue = added.rem_euclid(divisor);
        }
    }
    let mut quotient = quotient.checked_add(whole).ok_or(Error::Overflow)?;
    if delta < 0 && residue != 0 {
        quotient = quotient.checked_add(1).ok_or(Error::Overflow)?;
        residue = divisor.checked_sub(residue).ok_or(Error::Overflow)?;
    }
    let signed = if delta < 0 && quotient == i128::MIN.unsigned_abs() {
        i128::MIN
    } else {
        let q = i128::try_from(quotient).map_err(|_| Error::Overflow)?;
        if delta < 0 {
            q.checked_neg().ok_or(Error::Overflow)?
        } else {
            q
        }
    };
    Ok((
        signed,
        i128::try_from(residue).map_err(|_| Error::Overflow)?,
    ))
}
