//! The `.changes` reader is [`debmagic_common::debian::changes`]; lint
//! re-exports it so its Rules keep importing `crate::lint::changes`.

pub(crate) use debmagic_common::debian::changes::Changes;
