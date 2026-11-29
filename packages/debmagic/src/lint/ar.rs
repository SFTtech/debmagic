//! The `ar` reader is [`debmagic_common::ar`]; lint re-exports it so its
//! Rules keep importing `crate::lint::ar`.

pub(crate) use debmagic_common::ar::{is_archive, members};
