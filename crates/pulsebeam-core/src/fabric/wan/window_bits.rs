pub const WINDOW_SPAN: u64 = 0x8000;
const WINDOW_MASK: u64 = WINDOW_SPAN - 1;
const KNOWN_EXTENSIONS: u16 = 0x03fc;

pub(super) const fn start_for(position: u64) -> u64 {
    position & !WINDOW_MASK
}

pub(super) fn valid_policy(forms: u8, emission: u16) -> bool {
    forms & !3 == 0 && emission & !KNOWN_EXTENSIONS == 0 && (forms != 0 || emission == 0)
}
