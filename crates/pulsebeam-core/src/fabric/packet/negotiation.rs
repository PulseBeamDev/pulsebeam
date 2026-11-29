/// Required bits constrain the agreement, not individual packet presence.
pub(super) fn extensions(registered: u16, a: (u16, u16), b: (u16, u16)) -> Option<u16> {
    let (a_supported, a_required) = a;
    let (b_supported, b_required) = b;
    let allowed = registered & a_supported & b_supported;
    ((a_required | b_required) & !allowed == 0).then_some(allowed)
}
