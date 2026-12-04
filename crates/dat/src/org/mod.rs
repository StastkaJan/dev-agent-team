//! The laptop's link to the org service (relay spec §7.5): `data/org/org.json` and `data/org/token`, the
//! `OrgClient` against the service's API, and the `dat org` commands.
pub mod cli;
pub mod client;
pub mod files;
