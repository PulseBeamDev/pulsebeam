#![cfg_attr(not(test), deny(unsafe_code))]
//! Runtime services own task, mailbox and socket synchronization. Application
//! services exchange bounded work and exclusively own mutable packet state.
#![allow(clippy::disallowed_types)]
#![cfg_attr(
    test,
    allow(
        clippy::unreachable,
        clippy::string_slice,
        clippy::disallowed_methods,
        clippy::float_cmp,
        clippy::arithmetic_side_effects,
    )
)]

pub mod buggify;
pub mod fatal;
pub mod net;
pub mod rand;
pub mod role;
pub mod rt;
pub mod sync;
pub mod system;
pub mod task;
pub mod testing;
pub mod time;

pub use tokio::{join, main, pin, select, signal, test, try_join};

/// Async I/O operations used at integration boundaries.
pub mod io {
    pub use tokio::io::{
        AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy_bidirectional, duplex, split,
    };
}

/// Implementation detail required by the reexported harness macros.
#[doc(hidden)]
pub mod __harness {
    pub use tokio::pin;
    pub mod runtime {
        pub use tokio::runtime::Builder;
    }
}
