//! The `.buildinfo` reader is [`debmagic_common::debian::buildinfo`]; lint
//! re-exports it so its Rules keep importing `crate::lint::buildinfo`.

pub(crate) use debmagic_common::debian::buildinfo::Buildinfo;
