//! The checksum readers are [`debmagic_common::checksums`]; lint re-exports them so its
//! Rules keep importing `crate::lint::checksums`.

pub(crate) use debmagic_common::checksums::{FileList, Hash};
