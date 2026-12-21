#[path = "../src/fabric/canonical/selection.rs"]
mod selection;
use selection::{Classification, Decision, Priority, Selection};

#[kani::proof]
fn branch() {
    let count: u8 = kani::any();
    kani::assume(count > 0 && count <= 32);
    let all = u32::MAX >> (32 - count);
    let protected = kani::any::<u32>() & all;
    let discardable = kani::any::<u32>() & all & !protected;
    let demand: u32 = kani::any();
    let kind: u8 = kani::any();
    let classification = match kind {
        0 => Classification::Ordinary,
        1 => Classification::Carrier,
        _ => Classification::Explicit {
            discardable,
            protected,
        },
    };
    let packet = Selection {
        count,
        classification,
    };
    let whole = demand == u32::MAX;
    let invalid = kind > 1 && !whole && demand > all;
    let selected = demand & all;
    let priority = if kind == 1 {
        Priority::Protect
    } else if invalid || kind == 0 {
        Priority::Ordinary
    } else if selected & (discardable | protected) == 0 {
        if whole {
            Priority::Ordinary
        } else {
            Priority::Prune
        }
    } else if selected & protected == 0 {
        Priority::ShedFirst
    } else {
        Priority::Protect
    };
    kani::cover!(
        kind > 1 && whole && protected | discardable == 0,
        "whole all-zero vector"
    );
    kani::cover!(
        invalid && selected & protected != 0,
        "out-of-range mixed selection"
    );
    kani::cover!(
        kind > 1 && demand == 0x8000_0000 && priority == Priority::Protect,
        "target 31 protected"
    );
    kani::cover!(kind == 1 && demand == 0, "carrier withdrawn");
    kani::cover!(kind == 1 && demand != 0, "carrier requested");
    let expected = (demand != 0).then_some(Decision {
        priority,
        invalid_selection: invalid,
    });
    assert!(
        packet.select(demand) == expected,
        "priority and invalid selection match current authorized targets"
    );
}
