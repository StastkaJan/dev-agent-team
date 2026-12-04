//! Host app packages are independent of per-run workflow bundles.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppPackage { Coding, Reviews, Chat }

pub fn defaults() -> Vec<AppPackage> {
    vec![AppPackage::Coding, AppPackage::Reviews, AppPackage::Chat]
}

#[derive(Serialize)]
pub struct Features {
    pub tickets: bool,
    pub coding: bool,
    pub reviews: bool,
    pub chat: bool,
}

pub fn features(packages: &[AppPackage]) -> Features {
    Features {
        tickets: true,
        coding: packages.contains(&AppPackage::Coding),
        reviews: packages.contains(&AppPackage::Reviews),
        chat: packages.contains(&AppPackage::Chat),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ticket_core_is_always_available_and_packages_are_independent() {
        for (packages, coding, reviews) in [
            (vec![], false, false),
            (vec![AppPackage::Coding], true, false),
            (vec![AppPackage::Reviews], false, true),
            (defaults(), true, true),
        ] {
            let f = features(&packages);
            assert!(f.tickets);
            assert_eq!(f.chat, packages.contains(&AppPackage::Chat));
            assert_eq!((f.coding, f.reviews), (coding, reviews));
        }
        assert!(serde_json::from_str::<Vec<AppPackage>>(r#"["unknown"]"#).is_err());
    }
}
