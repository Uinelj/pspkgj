//! Platform-independent core of pkgp: everything that can be exercised on a
//! host with `cargo host-test`.
//!
//! - [`iso9660`]: just enough ISO 9660 to look files up inside a disc image.
//! - [`sfo`]: PARAM.SFO parameter reader.
//! - [`gameinfo`]: title and title ID of a PSP disc image.
//! - [`region`]: region of a PlayStation title ID.
//! - [`nps`]: reader for NoPayStation's `PSP_GAMES.tsv`, the database pkgj
//!   browses.
//! - [`aes`], [`lzrc`], [`pkg`], [`psar`]: PSP PKG item decryption and
//!   `NPUMDIMG` PSAR → ISO extraction.
//! - [`png`]: bounded PNG decoding to tiny cached RGBA cover thumbnails.

#![no_std]

extern crate alloc;

#[cfg(test)]
extern crate std;

/// Items from `alloc` that unit tests need but the `no_std` prelude lacks.
#[cfg(test)]
pub(crate) mod test_prelude {
    pub use alloc::{borrow::ToOwned, format, string::String, vec, vec::Vec};
}

pub mod aes;
pub mod download;
pub mod gameinfo;
pub mod iso9660;
pub mod lzrc;
pub mod nps;
pub mod pkg;
pub mod png;
pub mod psar;
pub mod region;
pub mod sfo;

#[cfg(test)]
pub(crate) mod test_util;
