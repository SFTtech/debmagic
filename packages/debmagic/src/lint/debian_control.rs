//! `debian/control` as lintian reads it (first paragraph is source, later
//! named paragraphs are installables): the reading lives in
//! `debmagic_common::debian::control`. Re-exported so Rules keep their paths.

pub(crate) use debmagic_common::debian::control::{
    ControlParagraph, DebianControl, InstallablePackageType,
};
pub(crate) use debmagic_common::debian::deb822::unfold;
