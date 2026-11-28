mod host_proof;

use std::io::Write;

fn main() {
    use host_proof::bounded_add;

    assert_eq!(bounded_add(20, 22, 42), Some(42));
    assert_eq!(bounded_add(20, 23, 42), None);
    assert_eq!(bounded_add(u64::MAX, 0, u64::MAX), Some(u64::MAX));
    assert_eq!(bounded_add(u64::MAX, 1, u64::MAX), None);
    std::io::stdout()
        .write_all(include_bytes!("host_proof.rs"))
        .expect("report the source compiled by stable Rust");
}
