//! Echo VR's Android app, put together on this PC: the original app from the CDN with the
//! changes EVR-Runtime publishes for it ([`kit`], [`manifest`]), signed with the headset's
//! own key ([`key`], [`sign`]). No Java and no Android tools are needed.

pub mod key;
pub mod kit;
pub mod manifest;
pub mod sign;
