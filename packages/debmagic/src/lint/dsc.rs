//! The `.dsc` reader is [`debmagic_common::debian::dsc`]; lint re-exports it so
//! its Rules keep importing `crate::lint::dsc`.

pub(crate) use debmagic_common::debian::dsc::Dsc;
