//! Region of a PlayStation title, derived from its title ID.
//!
//! This is a port of pkgj's `pkgi_get_region`, restricted to the prefixes that
//! matter on PSP.

/// Sales region encoded in the first four characters of a title ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    Asia,
    Europe,
    Japan,
    Usa,
    International,
    Unknown,
}

impl Region {
    /// Classifies a title ID such as `"ULUS-10012"`.
    pub fn from_title_id(title_id: &str) -> Region {
        let Some(prefix) = title_id.as_bytes().get(..4) else {
            return Region::Unknown;
        };

        match prefix {
            // PSP: UCAS, ULAS, UCKS, ULKS. PSN: NPHG, NPHH, NPHZ.
            b"NPHI" | b"NPHJ" | b"NPHG" | b"NPHH" | b"NPHZ" | b"UCAS" | b"ULAS" | b"UCKS"
            | b"ULKS" | b"PCSD" | b"PCSH" | b"NPQA" => Region::Asia,

            // PSP: UCES, ULES. PSN: NPEG, NPEH, NPEX, NPEZ.
            b"NPEE" | b"NPEF" | b"NPEG" | b"NPEH" | b"NPEX" | b"NPEZ" | b"UCES" | b"ULES"
            | b"PCSB" | b"PCSF" | b"NPOA" => Region::Europe,

            // PSP: UCJB, UCJM, UCJS, ULJM, ULJS. PSN: NPJG, NPJH.
            b"NPJI" | b"NPJJ" | b"NPJG" | b"NPJH" | b"UCJB" | b"UCJM" | b"UCJS" | b"ULJM"
            | b"ULJS" | b"PCSC" | b"PCSG" | b"NPPA" => Region::Japan,

            // PSP: UCUS, ULUS. PSN: NPUG, NPUH, NPUX, NPUZ.
            b"NPUF" | b"NPUI" | b"NPUJ" | b"NPUG" | b"NPUH" | b"NPUX" | b"NPUZ" | b"UCUS"
            | b"ULUS" | b"PCSA" | b"PCSE" | b"NPNA" => Region::Usa,

            b"NPXS" | b"PCSI" => Region::International,

            _ => Region::Unknown,
        }
    }

    /// Short label for display.
    pub fn code(self) -> &'static str {
        match self {
            Region::Asia => "AS",
            Region::Europe => "EU",
            Region::Japan => "JP",
            Region::Usa => "US",
            Region::International => "IN",
            Region::Unknown => "--",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disc_and_psn_prefixes() {
        assert_eq!(Region::from_title_id("ULUS-10012"), Region::Usa);
        assert_eq!(Region::from_title_id("UCUS-98612"), Region::Usa);
        assert_eq!(Region::from_title_id("NPUH-10012"), Region::Usa);
        assert_eq!(Region::from_title_id("ULES-00123"), Region::Europe);
        assert_eq!(Region::from_title_id("UCES-00342"), Region::Europe);
        assert_eq!(Region::from_title_id("NPEG-00042"), Region::Europe);
        assert_eq!(Region::from_title_id("ULJS-00078"), Region::Japan);
        assert_eq!(Region::from_title_id("UCJS-10007"), Region::Japan);
        assert_eq!(Region::from_title_id("UCAS-40233"), Region::Asia);
        assert_eq!(Region::from_title_id("UCKS-41052"), Region::Asia);
    }

    #[test]
    fn unknown_ids() {
        assert_eq!(Region::from_title_id(""), Region::Unknown);
        assert_eq!(Region::from_title_id("AB"), Region::Unknown);
        assert_eq!(Region::from_title_id("XXXX-00000"), Region::Unknown);
        assert_eq!(Region::Unknown.code(), "--");
    }
}
